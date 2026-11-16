//! Resolve the single configured S3 destination when admitting a drain job.
use super::{DrainExecutionError, DrainRequest};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct S3DrainDestination {
    pub bucket: String,
    pub region: String,
    pub prefix: String,
}

fn invalid(message: &str) -> DrainExecutionError {
    DrainExecutionError::new("drain_target_unavailable", message, false)
}

pub fn resolve_drain_storage(
    request: &DrainRequest,
) -> Result<Option<S3DrainDestination>, DrainExecutionError> {
    request.validate_target()?;
    if request.target == "ssd" {
        return Ok(None);
    }
    let settings = std::env::var("INGESTER_DRAIN_S3").ok();
    resolve(request, settings.as_deref())
}

fn resolve(
    request: &DrainRequest,
    settings: Option<&str>,
) -> Result<Option<S3DrainDestination>, DrainExecutionError> {
    let settings = settings.ok_or_else(|| invalid("S3 drain destination is not configured"))?;
    if request.mode != super::DrainMode::Drain {
        return Err(DrainExecutionError::new(
            "s3_drain_requires_move",
            "S3 requires mode=drain",
            false,
        ));
    }
    let mut destination: S3DrainDestination =
        serde_json::from_str(settings).map_err(|_| invalid("invalid S3 drain destination"))?;
    if !safe_component(&request.strategy_key) {
        return Err(invalid("invalid drain strategy path component"));
    }
    destination.prefix = format!(
        "{}/{}",
        destination.prefix.trim_end_matches('/'),
        request.strategy_key
    );
    destination.validate()?;
    Ok(Some(destination))
}

fn safe_component(value: &str) -> bool {
    !value.is_empty()
        && value != "."
        && value != ".."
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
}

impl S3DrainDestination {
    pub fn validate(&self) -> Result<(), DrainExecutionError> {
        if self.bucket.len() < 3
            || self.bucket.len() > 63
            || !self
                .bucket
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"-.".contains(&c))
            || !safe_component(&self.region)
            || !self.prefix.split('/').all(safe_component)
        {
            return Err(invalid(
                "S3 destination requires a bucket, region, and safe nonempty prefix",
            ));
        }
        Ok(())
    }

    /// Content-addressed keys are never overwritten, including when a source window changes.
    pub fn object_key(&self, relative: &str, sha256: &str) -> Result<String, DrainExecutionError> {
        self.validate()?;
        if !relative
            .split('/')
            .all(|v| !v.is_empty() && v != "." && v != ".." && !v.contains(['\\', '\0']))
            || sha256.len() != 64
            || !sha256
                .bytes()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        {
            return Err(invalid("invalid S3 archive key or checksum"));
        }
        Ok(format!("{}/{relative}.{sha256}.parquet", self.prefix))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn s3_destination_rejects_unsafe_keys() {
        let destination = S3DrainDestination {
            bucket: "archive-dev".into(),
            region: "us-west-2".into(),
            prefix: "verified-drains/dataset".into(),
        };
        assert!(destination
            .object_key("../escape", &"a".repeat(64))
            .is_err());
        assert!(destination
            .object_key("day/file.parquet", &"a".repeat(64))
            .is_ok());
    }

    #[test]
    fn s3_requires_move_including_dry_runs() {
        for dry_run in [false, true] {
            let mut request: DrainRequest = serde_json::from_value(serde_json::json!({
                "target":"s3", "mode":"reconcile", "dry_run":dry_run,
                "strategy_key":"dataset", "cutoff":"2026-01-01T00:00:00Z"
            }))
            .unwrap();
            assert_eq!(
                resolve(&request, Some("{} data")).unwrap_err().code,
                "s3_drain_requires_move"
            );
            request.mode = super::super::DrainMode::Drain;
            let config = r#"{"bucket":"archive-dev","region":"us-west-2","prefix":"drains"}"#;
            assert!(resolve(&request, Some(config)).unwrap().is_some());
            assert!(resolve(&request, Some("{}")).is_err());
            assert!(resolve(&request, None).is_err());
        }
    }
}
