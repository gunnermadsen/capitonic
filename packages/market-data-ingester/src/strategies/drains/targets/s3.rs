use std::{
    future::Future,
    path::{Path, PathBuf},
    time::Duration,
};

use async_trait::async_trait;
use aws_sdk_s3::{
    primitives::{ByteStream, Length},
    types::{CompletedMultipartUpload, CompletedPart},
    Client,
};
use sha2::{Digest, Sha256};
use tokio::{
    fs,
    io::{AsyncReadExt, AsyncWriteExt},
};
use tokio_util::sync::CancellationToken;

use super::super::common::{check_free_space, invalid, io_error};
use crate::domain::{
    ArchiveIntegrity, DrainExecutionError, DrainTargetAdapter, S3DrainDestination,
};

const PART_BYTES: usize = 8 * 1024 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);

pub(crate) struct S3DrainTarget {
    client: Client,
    destination: S3DrainDestination,
    staging: PathBuf,
}

impl S3DrainTarget {
    #[cfg(test)]
    pub(super) fn for_test(
        client: Client,
        destination: S3DrainDestination,
        staging: PathBuf,
    ) -> Self {
        Self {
            client,
            destination,
            staging,
        }
    }

    pub(crate) async fn new(
        destination: S3DrainDestination,
        staging: PathBuf,
        shutdown: &CancellationToken,
    ) -> Result<Self, DrainExecutionError> {
        destination.validate()?;
        let config = tokio::select! {
            _ = shutdown.cancelled() => return Err(cancelled()),
            result = tokio::time::timeout(REQUEST_TIMEOUT,
                aws_config::defaults(aws_config::BehaviorVersion::latest())
                    .region(aws_sdk_s3::config::Region::new(destination.region.clone())).load()) =>
                result.map_err(|_| DrainExecutionError::new("drain_s3_configuration_timeout", "AWS configuration timed out", true))?,
        };
        let config = aws_sdk_s3::config::Builder::from(&config)
            .timeout_config(
                aws_sdk_s3::config::timeout::TimeoutConfig::builder()
                    .operation_timeout(REQUEST_TIMEOUT)
                    .build(),
            )
            .build();
        Ok(Self {
            client: Client::from_conf(config),
            destination,
            staging,
        })
    }

    async fn exists(
        &self,
        key: &str,
        shutdown: &CancellationToken,
    ) -> Result<bool, DrainExecutionError> {
        let operation = async {
            match self
                .client
                .head_object()
                .bucket(&self.destination.bucket)
                .key(key)
                .send()
                .await
            {
                Ok(_) => Ok(true),
                Err(error)
                    if error
                        .raw_response()
                        .is_some_and(|r| r.status().as_u16() == 404) =>
                {
                    Ok(false)
                }
                Err(error) => Err(error),
            }
        };
        request(operation, shutdown).await
    }

    async fn multipart(
        &self,
        staged_file: &Path,
        key: &str,
        expected: &ArchiveIntegrity,
        shutdown: &CancellationToken,
    ) -> Result<(), DrainExecutionError> {
        let created = request(
            self.client
                .create_multipart_upload()
                .bucket(&self.destination.bucket)
                .key(key)
                .send(),
            shutdown,
        )
        .await?;
        let upload_id = created
            .upload_id()
            .ok_or_else(|| {
                invalid(
                    "drain_s3_upload_id_missing",
                    "S3 did not return an upload identity",
                )
            })?
            .to_owned();
        let mut abort = AbortUpload {
            client: self.client.clone(),
            bucket: self.destination.bucket.clone(),
            key: key.into(),
            upload_id: upload_id.clone(),
            armed: true,
        };
        let mut remaining = expected.byte_size;
        let part_bytes = (expected.byte_size + 9_999) / 10_000;
        let part_bytes = part_bytes.max(PART_BYTES as i64);
        let mut parts = Vec::new();
        while remaining > 0 {
            if shutdown.is_cancelled() {
                return Err(cancelled());
            }
            let length = remaining.min(part_bytes);
            let body = ByteStream::read_from()
                .path(staged_file)
                .offset((expected.byte_size - remaining) as u64)
                .length(Length::Exact(length as u64))
                .build()
                .await
                .map_err(io_error)?;
            let number = i32::try_from(parts.len() + 1).map_err(io_error)?;
            let part = request(
                self.client
                    .upload_part()
                    .bucket(&self.destination.bucket)
                    .key(key)
                    .upload_id(&upload_id)
                    .part_number(number)
                    .body(body)
                    .send(),
                shutdown,
            )
            .await?;
            let etag = part.e_tag().ok_or_else(|| {
                invalid(
                    "drain_s3_part_receipt_missing",
                    "S3 did not return a part receipt",
                )
            })?;
            parts.push(
                CompletedPart::builder()
                    .part_number(number)
                    .e_tag(etag)
                    .build(),
            );
            remaining -= length;
        }
        let complete = async {
            match self
                .client
                .complete_multipart_upload()
                .bucket(&self.destination.bucket)
                .key(key)
                .upload_id(&upload_id)
                .if_none_match("*")
                .multipart_upload(
                    CompletedMultipartUpload::builder()
                        .set_parts(Some(parts))
                        .build(),
                )
                .send()
                .await
            {
                Ok(_) => Ok(true),
                Err(error)
                    if error
                        .raw_response()
                        .is_some_and(|r| matches!(r.status().as_u16(), 409 | 412)) =>
                {
                    Ok(false)
                }
                Err(error) => Err(error),
            }
        };
        if request(complete, shutdown).await? {
            abort.armed = false;
        }
        // A concurrent publication is accepted only after full remote hash verification.
        Ok(())
    }

    async fn download(
        &self,
        relative: &str,
        expected: &ArchiveIntegrity,
        local: Option<&Path>,
        shutdown: &CancellationToken,
    ) -> Result<(), DrainExecutionError> {
        let key = self.destination.object_key(relative, &expected.sha256)?;
        let response = request(
            self.client
                .get_object()
                .bucket(&self.destination.bucket)
                .key(&key)
                .send(),
            shutdown,
        )
        .await?;
        if response.content_length() != Some(expected.byte_size) {
            return Err(invalid(
                "drain_object_conflict",
                "S3 object size differs from the verified archive",
            ));
        }
        let mut output = match local {
            Some(path) => Some(fs::File::create(path).await.map_err(io_error)?),
            None => None,
        };
        let mut reader = response.body.into_async_read();
        let mut buffer = vec![0; 256 * 1024];
        let mut digest = Sha256::new();
        let mut count = 0i64;
        loop {
            let size = request(reader.read(&mut buffer), shutdown).await?;
            if size == 0 {
                break;
            }
            count += size as i64;
            if count > expected.byte_size {
                return Err(invalid(
                    "drain_object_conflict",
                    "S3 returned excess archive bytes",
                ));
            }
            digest.update(&buffer[..size]);
            if let Some(file) = output.as_mut() {
                file.write_all(&buffer[..size]).await.map_err(io_error)?;
            }
        }
        if count != expected.byte_size || hex::encode(digest.finalize()) != expected.sha256 {
            return Err(invalid(
                "drain_object_conflict",
                "S3 archive checksum differs from the verified source file",
            ));
        }
        if let Some(file) = output.as_mut() {
            file.flush().await.map_err(io_error)?;
        }
        Ok(())
    }
}

#[async_trait]
impl DrainTargetAdapter for S3DrainTarget {
    async fn preflight(
        &self,
        source_bytes: i64,
        shutdown: &CancellationToken,
    ) -> Result<(), DrainExecutionError> {
        fs::create_dir_all(&self.staging).await.map_err(io_error)?;
        check_free_space(&self.staging, source_bytes.saturating_mul(2))?;
        request(
            self.client
                .head_bucket()
                .bucket(&self.destination.bucket)
                .send(),
            shutdown,
        )
        .await?;
        Ok(())
    }

    async fn publish(
        &self,
        staged_file: &Path,
        relative_key: &str,
        expected: &ArchiveIntegrity,
        shutdown: &CancellationToken,
    ) -> Result<(), DrainExecutionError> {
        let key = self
            .destination
            .object_key(relative_key, &expected.sha256)?;
        if expected.byte_size <= 0 || expected.byte_size > 5 * 1024_i64.pow(4) {
            return Err(invalid(
                "drain_s3_object_size",
                "archive exceeds the S3 5 TiB object size limit",
            ));
        }
        if !self.exists(&key, shutdown).await? {
            if expected.byte_size <= PART_BYTES as i64 {
                let body = ByteStream::from_path(staged_file).await.map_err(io_error)?;
                let put = async {
                    match self
                        .client
                        .put_object()
                        .bucket(&self.destination.bucket)
                        .key(&key)
                        .if_none_match("*")
                        .body(body)
                        .send()
                        .await
                    {
                        Ok(_) => Ok(()),
                        Err(error)
                            if error
                                .raw_response()
                                .is_some_and(|r| matches!(r.status().as_u16(), 409 | 412)) =>
                        {
                            Ok(())
                        }
                        Err(error) => Err(error),
                    }
                };
                request(put, shutdown).await?;
            } else {
                self.multipart(staged_file, &key, expected, shutdown)
                    .await?;
            }
        }
        self.verify(relative_key, expected, shutdown).await?;
        fs::remove_file(staged_file).await.map_err(io_error)
    }

    async fn verify(
        &self,
        relative_key: &str,
        expected: &ArchiveIntegrity,
        shutdown: &CancellationToken,
    ) -> Result<(), DrainExecutionError> {
        self.download(relative_key, expected, None, shutdown).await
    }

    async fn materialize_verified(
        &self,
        relative_key: &str,
        expected: &ArchiveIntegrity,
        staging_directory: &Path,
        shutdown: &CancellationToken,
    ) -> Result<PathBuf, DrainExecutionError> {
        fs::create_dir_all(staging_directory)
            .await
            .map_err(io_error)?;
        let temporary = staging_directory.join(format!("{}.download", uuid::Uuid::new_v4()));
        if let Err(error) = self
            .download(relative_key, expected, Some(&temporary), shutdown)
            .await
        {
            let _ = fs::remove_file(&temporary).await;
            return Err(error);
        }
        let final_path = staging_directory.join("verified.parquet");
        fs::rename(&temporary, &final_path)
            .await
            .map_err(io_error)?;
        Ok(final_path)
    }
}

fn cancelled() -> DrainExecutionError {
    DrainExecutionError::new("drain_cancelled", "S3 operation cancelled", true)
}

async fn request<T, E: std::fmt::Display>(
    operation: impl Future<Output = Result<T, E>>,
    shutdown: &CancellationToken,
) -> Result<T, DrainExecutionError> {
    if shutdown.is_cancelled() {
        return Err(cancelled());
    }
    tokio::select! {
        biased;
        _ = shutdown.cancelled() => Err(cancelled()),
        result = tokio::time::timeout(REQUEST_TIMEOUT, operation) => match result {
            Ok(result) => result.map_err(|e| DrainExecutionError::new("drain_s3_request_failed", e.to_string(), true)),
            Err(_) => Err(DrainExecutionError::new("drain_s3_timeout", "S3 request timed out", true)),
        }
    }
}

/// Abort on cancellation, lease loss, or upload failure without delaying worker shutdown.
struct AbortUpload {
    client: Client,
    bucket: String,
    key: String,
    upload_id: String,
    armed: bool,
}
impl Drop for AbortUpload {
    fn drop(&mut self) {
        if self.armed {
            let operation = self
                .client
                .abort_multipart_upload()
                .bucket(&self.bucket)
                .key(&self.key)
                .upload_id(&self.upload_id)
                .send();
            tokio::spawn(async move {
                let _ = tokio::time::timeout(Duration::from_secs(10), operation).await;
            });
        }
    }
}
