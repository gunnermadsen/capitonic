use super::s3::*;
use crate::domain::{ArchiveIntegrity, DrainTargetAdapter, S3DrainDestination};
use aws_smithy_runtime_api::client::{
    http::{
        HttpClient, HttpConnector, HttpConnectorFuture, HttpConnectorSettings, SharedHttpConnector,
    },
    orchestrator::{HttpRequest, HttpResponse},
    runtime_components::RuntimeComponents,
};
use aws_smithy_types::body::SdkBody;
use sha2::{Digest, Sha256};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};
use tokio_util::sync::CancellationToken;

const SOURCE_FILE: &str = "verified-chunks-v1/year=2026/month=10/day=28/file.parquet";

#[derive(Debug)]
struct Reply {
    method: &'static str,
    status: u16,
    body: Vec<u8>,
    conditional: bool,
    etag: bool,
}
#[derive(Clone, Debug)]
struct Replay(Arc<Mutex<VecDeque<Reply>>>);
impl HttpClient for Replay {
    fn http_connector(
        &self,
        _: &HttpConnectorSettings,
        _: &RuntimeComponents,
    ) -> SharedHttpConnector {
        SharedHttpConnector::new(self.clone())
    }
}
impl HttpConnector for Replay {
    fn call(&self, request: HttpRequest) -> HttpConnectorFuture {
        let reply = self
            .0
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected S3 request");
        assert_eq!(request.method(), reply.method);
        if reply.conditional {
            assert_eq!(request.headers().get("if-none-match"), Some("*"));
        }
        let mut response = HttpResponse::new(
            reply.status.try_into().unwrap(),
            SdkBody::from(reply.body.clone()),
        );
        response
            .headers_mut()
            .insert("content-length", reply.body.len().to_string());
        if reply.etag {
            response.headers_mut().insert("etag", "\"part-etag\"");
        }
        HttpConnectorFuture::new(async move { Ok(response) })
    }
}
fn reply(method: &'static str, status: u16, body: &[u8]) -> Reply {
    Reply {
        method,
        status,
        body: body.to_vec(),
        conditional: false,
        etag: false,
    }
}
fn setup(replies: Vec<Reply>, directory: &std::path::Path) -> (S3DrainTarget, Replay) {
    let replay = Replay(Arc::new(Mutex::new(replies.into())));
    let config = aws_sdk_s3::Config::builder()
        .behavior_version(aws_sdk_s3::config::BehaviorVersion::latest())
        .region(aws_sdk_s3::config::Region::new("us-west-2"))
        .credentials_provider(aws_sdk_s3::config::Credentials::new(
            "test", "test", None, None, "test",
        ))
        .retry_config(aws_sdk_s3::config::retry::RetryConfig::disabled())
        .http_client(replay.clone())
        .build();
    (
        S3DrainTarget::for_test(
            aws_sdk_s3::Client::from_conf(config),
            S3DrainDestination {
                bucket: "archive-dev".into(),
                region: "us-west-2".into(),
                prefix: "verified/development/test/dataset".into(),
            },
            directory.to_owned(),
        ),
        replay,
    )
}
fn integrity(bytes: &[u8]) -> ArchiveIntegrity {
    ArchiveIntegrity {
        sha256: hex::encode(Sha256::digest(bytes)),
        byte_size: bytes.len() as i64,
    }
}

#[tokio::test]
async fn preflight_accepts_worker_temp_storage() {
    let dir = tempfile::tempdir().unwrap();
    let staging = dir.path().join("staging");
    let (target, replay) = setup(vec![reply("HEAD", 200, b"")], &staging);

    target
        .preflight(0, &CancellationToken::new())
        .await
        .unwrap();

    assert!(staging.is_dir());
    assert!(replay.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn upload_is_conditional_and_materialization_checks_remote_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let bytes = b"verified archive";
    let staged = dir.path().join("input");
    tokio::fs::write(&staged, bytes).await.unwrap();
    let mut put = reply("PUT", 200, b"");
    put.conditional = true;
    let (target, replay) = setup(
        vec![
            reply("HEAD", 404, b""),
            put,
            reply("GET", 200, bytes),
            reply("GET", 200, bytes),
        ],
        dir.path(),
    );
    let shutdown = CancellationToken::new();
    target
        .publish(&staged, SOURCE_FILE, &integrity(bytes), &shutdown)
        .await
        .unwrap();
    assert!(!staged.exists());
    let path = target
        .materialize_verified(SOURCE_FILE, &integrity(bytes), dir.path(), &shutdown)
        .await
        .unwrap();
    assert_eq!(tokio::fs::read(path).await.unwrap(), bytes);
    assert!(replay.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn conflicting_remote_bytes_fail_without_overwrite_or_staging_removal() {
    let dir = tempfile::tempdir().unwrap();
    let staged = dir.path().join("input");
    tokio::fs::write(&staged, b"good").await.unwrap();
    let (target, replay) = setup(
        vec![reply("HEAD", 200, b""), reply("GET", 200, b"evil")],
        dir.path(),
    );
    let error = target
        .publish(
            &staged,
            SOURCE_FILE,
            &integrity(b"good"),
            &CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, "drain_object_conflict");
    assert!(staged.exists());
    assert!(replay.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn failed_upload_and_cancelled_upload_cannot_succeed() {
    let dir = tempfile::tempdir().unwrap();
    let staged = dir.path().join("input");
    tokio::fs::write(&staged, b"good").await.unwrap();
    let mut put = reply("PUT", 200, b"");
    put.conditional = true;
    let (target, replay) = setup(
        vec![
            reply("HEAD", 404, b""),
            reply("PUT", 403, b"<Error><Code>AccessDenied</Code></Error>"),
            reply("HEAD", 404, b""),
            put,
            reply("GET", 200, b"good"),
        ],
        dir.path(),
    );
    let shutdown = CancellationToken::new();
    let error = target
        .publish(&staged, SOURCE_FILE, &integrity(b"good"), &shutdown)
        .await
        .unwrap_err();
    assert_eq!(error.code, "drain_s3_request_failed");
    assert!(error.retryable);
    assert!(staged.exists());
    target
        .publish(&staged, SOURCE_FILE, &integrity(b"good"), &shutdown)
        .await
        .unwrap();
    assert!(!staged.exists());
    assert!(replay.0.lock().unwrap().is_empty());
    let (target, replay) = setup(vec![], dir.path());
    let shutdown = CancellationToken::new();
    shutdown.cancel();
    assert!(target
        .publish(&staged, SOURCE_FILE, &integrity(b"good"), &shutdown)
        .await
        .is_err());
    assert!(replay.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn retry_reuses_matching_object_without_uploading() {
    let dir = tempfile::tempdir().unwrap();
    let staged = dir.path().join("input");
    tokio::fs::write(&staged, b"good").await.unwrap();
    let (target, replay) = setup(
        vec![reply("HEAD", 200, b""), reply("GET", 200, b"good")],
        dir.path(),
    );
    target
        .publish(
            &staged,
            SOURCE_FILE,
            &integrity(b"good"),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(replay.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn multipart_completion_is_conditional_and_verified() {
    let dir = tempfile::tempdir().unwrap();
    let bytes = vec![42u8; 8 * 1024 * 1024 + 1];
    let staged = dir.path().join("input");
    tokio::fs::write(&staged, &bytes).await.unwrap();
    let mut part = reply("PUT", 200, b"");
    part.etag = true;
    let mut last = reply("PUT", 200, b"");
    last.etag = true;
    let mut complete = reply(
        "POST",
        200,
        b"<CompleteMultipartUploadResult><ETag>complete</ETag></CompleteMultipartUploadResult>",
    );
    complete.conditional = true;
    let (target,replay)=setup(vec![reply("HEAD",404,b""),reply("POST",200,b"<InitiateMultipartUploadResult><UploadId>upload</UploadId></InitiateMultipartUploadResult>"),part,last,complete,reply("GET",200,&bytes)],dir.path());
    target
        .publish(
            &staged,
            SOURCE_FILE,
            &integrity(&bytes),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(replay.0.lock().unwrap().is_empty());
}
