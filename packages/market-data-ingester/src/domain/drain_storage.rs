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
    let mut destination: S3DrainDestination =
        serde_json::from_str(settings).map_err(|_| invalid("invalid S3 drain destination"))?;
    if !safe_component(&request.strategy_key) {
        return Err(invalid("invalid drain strategy path component"));
    }
    destination.prefix = if destination.prefix.is_empty() {
        request.strategy_key.clone()
    } else {
        format!(
            "{}/{}",
            destination.prefix.trim_end_matches('/'),
            request.strategy_key
        )
    };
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
        let date = relative
            .rsplit_once('/')
            .and_then(|(partition, _)| partition.rsplit_once("/year="))
            .and_then(|(_, date)| {
                chrono::NaiveDate::parse_from_str(date, "%Y/month=%m/day=%d").ok()
            })
            .ok_or_else(|| invalid("missing or invalid S3 source date partition"))?;
        Ok(format!("{}/date={date}/{sha256}.parquet", self.prefix))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn s3_keys_use_the_product_prefix_and_source_date() {
        let destination = S3DrainDestination {
            bucket: "archive-dev".into(),
            region: "us-west-2".into(),
            prefix: "dataset".into(),
        };
        assert!(destination
            .object_key("../escape", &"a".repeat(64))
            .is_err());
        let sha = "a".repeat(64);
        assert!(destination.object_key("day/file.parquet", &sha).is_err());
        for layout in [
            "verified-chunks-v1",
            "verified-rows-v1",
            "provider=binance_spot/dataset=aggregate_trades/symbol=BTCUSDT",
        ] {
            let path = format!("{layout}/year=2026/month=10/day=28/file.parquet");
            assert_eq!(
                destination.object_key(&path, &sha).unwrap(),
                format!("dataset/date=2026-10-28/{sha}.parquet")
            );
        }
    }

    #[test]
    fn s3_reconcile_requires_a_bounded_range_including_dry_runs() {
        for dry_run in [false, true] {
            let mut request: DrainRequest = serde_json::from_value(serde_json::json!({
                "target":"s3", "mode":"reconcile", "dry_run":dry_run,
                "strategy_key":"dataset", "cutoff":"2026-01-01T00:00:00Z"
            }))
            .unwrap();
            assert_eq!(
                request.validate_target().unwrap_err().code,
                "drain_copy_range_invalid"
            );
            request.start = Some(request.cutoff);
            assert!(request.validate_target().is_err());
            request.start = Some(request.cutoff - chrono::Duration::days(1));
            request.validate_target().unwrap();
            request.mode = super::super::DrainMode::Drain;
            assert!(request.validate_target().is_err());
            request.start = None;
            request.validate_target().unwrap();
            let config = r#"{"bucket":"archive-dev","region":"us-west-2","prefix":"drains"}"#;
            assert_eq!(
                resolve(&request, Some(config)).unwrap().unwrap().prefix,
                "drains/dataset"
            );
            let root = r#"{"bucket":"archive-dev","region":"us-west-2","prefix":""}"#;
            assert_eq!(
                resolve(&request, Some(root)).unwrap().unwrap().prefix,
                "dataset"
            );
            assert!(resolve(&request, Some("{}")).is_err());
            assert!(resolve(&request, None).is_err());
        }
    }
}
