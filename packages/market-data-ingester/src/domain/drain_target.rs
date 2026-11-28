//! Storage operations shared by registered drain strategies.
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use super::DrainExecutionError;

pub struct ArchiveIntegrity {
    pub sha256: String,
    pub byte_size: i64,
}

/// Storage adapters never select or remove database rows and never mark jobs complete.
#[async_trait]
pub trait DrainTargetAdapter: Send + Sync {
    async fn preflight(
        &self,
        source_bytes: i64,
        shutdown: &CancellationToken,
    ) -> Result<(), DrainExecutionError>;

    /// Publish exactly the validated bytes, then verify before returning success.
    async fn publish(
        &self,
        staged_file: &Path,
        relative_key: &str,
        expected: &ArchiveIntegrity,
        shutdown: &CancellationToken,
    ) -> Result<(), DrainExecutionError>;

    async fn verify(
        &self,
        relative_key: &str,
        expected: &ArchiveIntegrity,
        shutdown: &CancellationToken,
    ) -> Result<(), DrainExecutionError>;

    /// Return verified local bytes for the existing Parquet/source-parity checks.
    async fn materialize_verified(
        &self,
        relative_key: &str,
        expected: &ArchiveIntegrity,
        staging_directory: &Path,
        shutdown: &CancellationToken,
    ) -> Result<PathBuf, DrainExecutionError>;
}
