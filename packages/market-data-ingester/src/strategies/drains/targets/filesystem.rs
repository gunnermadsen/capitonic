use std::path::{Component, Path, PathBuf};

use async_trait::async_trait;
use tokio::fs;
use tokio_util::sync::CancellationToken;

use super::super::common::{
    install_verified_file, invalid, io_error, preflight_lake_root, verify_hash,
};
use crate::domain::{ArchiveIntegrity, DrainExecutionError, DrainTargetAdapter};

pub(crate) struct FilesystemDrainTarget {
    root: PathBuf,
}

impl FilesystemDrainTarget {
    pub(crate) fn new(root: PathBuf) -> Self {
        Self { root }
    }

    fn path(&self, relative: &str) -> Result<PathBuf, DrainExecutionError> {
        if relative.is_empty()
            || Path::new(relative)
                .components()
                .any(|part| !matches!(part, Component::Normal(_)))
        {
            return Err(invalid(
                "drain_path_invalid",
                "archive key must be a relative path without traversal",
            ));
        }
        Ok(self.root.join(relative))
    }
}

fn check_cancelled(shutdown: &CancellationToken) -> Result<(), DrainExecutionError> {
    if shutdown.is_cancelled() {
        return Err(DrainExecutionError::new(
            "drain_cancelled",
            "drain storage operation cancelled",
            true,
        ));
    }
    Ok(())
}

#[async_trait]
impl DrainTargetAdapter for FilesystemDrainTarget {
    async fn preflight(
        &self,
        source_bytes: i64,
        shutdown: &CancellationToken,
    ) -> Result<(), DrainExecutionError> {
        check_cancelled(shutdown)?;
        preflight_lake_root(&self.root, source_bytes).await
    }

    async fn publish(
        &self,
        staged_file: &Path,
        relative_key: &str,
        expected: &ArchiveIntegrity,
        shutdown: &CancellationToken,
    ) -> Result<(), DrainExecutionError> {
        check_cancelled(shutdown)?;
        let path = self.path(relative_key)?;
        fs::create_dir_all(
            path.parent()
                .ok_or_else(|| invalid("drain_path_invalid", "archive has no parent"))?,
        )
        .await
        .map_err(io_error)?;
        install_verified_file(staged_file, &path, &expected.sha256, expected.byte_size).await
    }

    async fn verify(
        &self,
        relative_key: &str,
        expected: &ArchiveIntegrity,
        shutdown: &CancellationToken,
    ) -> Result<(), DrainExecutionError> {
        check_cancelled(shutdown)?;
        verify_hash(
            &self.path(relative_key)?,
            &expected.sha256,
            expected.byte_size,
        )
        .await
    }

    async fn materialize_verified(
        &self,
        relative_key: &str,
        expected: &ArchiveIntegrity,
        _staging_directory: &Path,
        shutdown: &CancellationToken,
    ) -> Result<PathBuf, DrainExecutionError> {
        self.verify(relative_key, expected, shutdown).await?;
        self.path(relative_key)
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::common::hash_file;
    use super::*;

    #[tokio::test]
    async fn filesystem_publication_preserves_integrity_and_rejects_escape() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("archive");
        let staging = directory.path().join("staged");
        fs::write(&staging, b"archive bytes").await.unwrap();
        let (sha256, byte_size) = hash_file(&staging).await.unwrap();
        let expected = ArchiveIntegrity { sha256, byte_size };
        let target = FilesystemDrainTarget::new(root.clone());
        let shutdown = CancellationToken::new();
        target
            .publish(&staging, "dataset/file.parquet", &expected, &shutdown)
            .await
            .unwrap();
        assert!(!staging.exists());
        let local = target
            .materialize_verified(
                "dataset/file.parquet",
                &expected,
                directory.path(),
                &shutdown,
            )
            .await
            .unwrap();
        assert_eq!(local, root.join("dataset/file.parquet"));
        fs::write(&local, b"corrupt").await.unwrap();
        assert!(target
            .verify("dataset/file.parquet", &expected, &shutdown)
            .await
            .is_err());
        for key in ["../escape", "/absolute", ""] {
            assert!(target.path(key).is_err());
        }
        shutdown.cancel();
        assert!(target
            .verify("dataset/file.parquet", &expected, &shutdown)
            .await
            .is_err());
    }
}
