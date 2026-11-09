use std::sync::{atomic::AtomicI32, Arc};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::PgPool;
use thiserror::Error;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::ExecutionSelector;

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum DrainMode {
    #[default]
    Drain,
    Reconcile,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct DrainRequest {
    #[serde(default = "default_drain_target")]
    pub target: String,
    pub strategy_key: String,
    pub cutoff: DateTime<Utc>,
    pub dry_run: bool,
    pub mode: DrainMode,
    #[serde(default)]
    pub execution: ExecutionSelector,
}

fn default_drain_target() -> String {
    "ssd".into()
}

impl DrainRequest {
    pub fn validate_target(&self) -> Result<(), DrainExecutionError> {
        if self.target != "ssd" {
            return Err(DrainExecutionError::new(
                "drain_target_unavailable",
                "only the ssd drain target is available; S3 publication is not enabled",
                false,
            ));
        }
        Ok(())
    }
}

/// A job's storage binding, captured at admission rather than recomputed on retry.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct DrainStorageIdentity {
    pub filesystem_root: std::path::PathBuf,
    pub source_environment: Option<String>,
    pub source_instance: Option<String>,
}

impl DrainStorageIdentity {
    pub fn from_environment(root: &std::path::Path) -> Result<Self, DrainExecutionError> {
        Self::new(
            root,
            std::env::var("INGESTER_SOURCE_ENVIRONMENT").ok(),
            std::env::var("INGESTER_DEPLOYMENT_ID").ok(),
        )
    }

    fn new(
        root: &std::path::Path,
        source_environment: Option<String>,
        source_instance: Option<String>,
    ) -> Result<Self, DrainExecutionError> {
        if !root.is_absolute()
            || source_environment
                .as_deref()
                .is_some_and(|value| !matches!(value, "development" | "production"))
            || source_instance
                .as_ref()
                .is_some_and(|value| value.trim().is_empty())
        {
            return Err(DrainExecutionError::new(
                "drain_storage_identity_invalid",
                "drain storage requires an absolute root and valid source identity",
                false,
            ));
        }
        Ok(Self {
            filesystem_root: root.to_owned(),
            source_environment,
            source_instance,
        })
    }

    pub fn verify_worker(&self, actual: &Self) -> Result<(), DrainExecutionError> {
        if self != actual {
            return Err(DrainExecutionError::new(
                "drain_storage_identity_mismatch",
                "worker storage or source identity differs from the admitted drain job",
                false,
            ));
        }
        Ok(())
    }
}

impl DrainMode {
    pub fn removes_source_data(self) -> bool {
        self == Self::Drain
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Drain => "drain",
            Self::Reconcile => "reconcile",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct DrainDescriptor {
    pub strategy_key: Arc<str>,
    pub relation: Arc<str>,
    pub contract_version: i32,
}

#[derive(Clone)]
pub struct DrainContext {
    pub target: Arc<dyn super::DrainTargetAdapter>,
    pub staging_directory: std::path::PathBuf,
    pub pool: PgPool,
    pub job_id: Uuid,
    pub lease_token: Uuid,
    pub worker_id: Arc<str>,
    pub shutdown: CancellationToken,
    pub active_read_pid: Arc<AtomicI32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DrainOutcome {
    pub rows_exported: i64,
    pub rows_removed: i64,
    pub objects_published: i64,
    pub bytes_written: i64,
    pub summary: Value,
}

#[derive(Debug, Error)]
#[error("{message}")]
pub struct DrainExecutionError {
    pub code: &'static str,
    pub message: String,
    pub retryable: bool,
}

impl DrainExecutionError {
    pub fn new(code: &'static str, message: impl Into<String>, retryable: bool) -> Self {
        Self {
            code,
            message: message.into(),
            retryable,
        }
    }
}

#[async_trait]
pub trait DrainWorkerStrategy: Send + Sync {
    fn descriptor(&self) -> &DrainDescriptor;
    fn storage_root(&self) -> &std::path::Path;
    fn validate_request(&self, request: &DrainRequest) -> Result<(), DrainExecutionError>;
    async fn execute_drain(
        &self,
        context: DrainContext,
        request: DrainRequest,
    ) -> Result<DrainOutcome, DrainExecutionError>;
}

#[cfg(test)]
mod tests {
    use super::{DrainMode, DrainRequest};

    #[test]
    fn destructive_fields_must_be_explicit() {
        let omitted: Result<DrainRequest, _> = serde_json::from_value(serde_json::json!({
            "strategy_key": "dataset",
            "cutoff": "2026-01-01T00:00:00Z"
        }));
        assert!(omitted.is_err());
        let omitted_dry_run: Result<DrainRequest, _> = serde_json::from_value(serde_json::json!({
            "strategy_key": "dataset",
            "cutoff": "2026-01-01T00:00:00Z",
            "mode": "drain"
        }));
        assert!(omitted_dry_run.is_err());
        let explicit: DrainRequest = serde_json::from_value(serde_json::json!({
            "strategy_key": "dataset",
            "cutoff": "2026-01-01T00:00:00Z",
            "mode": "drain",
            "dry_run": false
        }))
        .unwrap();
        assert!(explicit.mode.removes_source_data());
    }

    #[test]
    fn reconcile_mode_is_copy_only() {
        let request: DrainRequest = serde_json::from_value(serde_json::json!({
            "strategy_key": "dataset",
            "cutoff": "2026-01-01T00:00:00Z",
            "mode": "reconcile",
            "dry_run": false
        }))
        .unwrap();
        assert_eq!(request.mode, DrainMode::Reconcile);
        assert!(!request.mode.removes_source_data());
    }

    #[test]
    fn drain_request_rejects_unknown_fields() {
        let request: Result<DrainRequest, _> = serde_json::from_value(serde_json::json!({
            "strategy_key": "dataset",
            "cutoff": "2026-01-01T00:00:00Z",
            "mode": "drain",
            "dry_run": true,
            "delete_source": true
        }));
        assert!(request.is_err());
    }
    #[test]
    fn omitted_target_preserves_ssd_and_remote_targets_fail_closed() {
        let base = serde_json::json!({
            "strategy_key": "dataset", "cutoff": "2026-01-01T00:00:00Z",
            "mode": "reconcile", "dry_run": false
        });
        let request: DrainRequest = serde_json::from_value(base.clone()).unwrap();
        assert_eq!(request.target, "ssd");
        request.validate_target().unwrap();
        for target in ["s3-development", "s3-production", "s3", "", "unknown"] {
            for mode in ["reconcile", "drain"] {
                for dry_run in [false, true] {
                    let mut value = base.clone();
                    value["target"] = target.into();
                    value["mode"] = mode.into();
                    value["dry_run"] = dry_run.into();
                    let request: DrainRequest = serde_json::from_value(value).unwrap();
                    let error = request.validate_target().unwrap_err();
                    assert_eq!(error.code, "drain_target_unavailable");
                    assert!(!error.retryable);
                }
            }
        }
    }

    #[test]
    fn persisted_storage_rejects_destination_and_source_drift() {
        use super::DrainStorageIdentity;
        use std::path::Path;
        let original = DrainStorageIdentity::new(
            Path::new("/archive/dataset"),
            Some("development".into()),
            Some("dev-db".into()),
        )
        .unwrap();
        let persisted: DrainStorageIdentity =
            serde_json::from_value(serde_json::to_value(&original).unwrap()).unwrap();
        persisted.verify_worker(&original).unwrap();
        let mut changed = original.clone();
        changed.filesystem_root = "/another/archive".into();
        assert!(persisted.verify_worker(&changed).is_err());
        changed = original.clone();
        changed.source_environment = Some("production".into());
        assert!(persisted.verify_worker(&changed).is_err());
        changed = original.clone();
        changed.source_instance = Some("restored-db".into());
        assert!(persisted.verify_worker(&changed).is_err());
        assert!(DrainStorageIdentity::new(Path::new("relative"), None, None).is_err());
        assert!(
            DrainStorageIdentity::new(Path::new("/archive"), Some("typo".into()), None).is_err()
        );
        assert!(DrainStorageIdentity::new(Path::new("/archive"), None, Some(" ".into())).is_err());
        let unknown = DrainStorageIdentity::new(Path::new("/archive"), None, None).unwrap();
        assert!(unknown.source_environment.is_none());
        assert!(unknown.source_instance.is_none());
    }
}
