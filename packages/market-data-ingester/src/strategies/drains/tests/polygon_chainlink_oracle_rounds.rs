use super::PolygonChainlinkOracleRoundsDrain;
use crate::domain::{DrainRequest, DrainWorkerStrategy, ExecutionSelector};
use chrono::{Duration, Utc};
#[test]
fn preserves_five_day_retention() {
    let adapter = PolygonChainlinkOracleRoundsDrain::from_environment().unwrap();
    let request = DrainRequest {
        start: None,
        target: "ssd".into(),
        strategy_key: adapter.descriptor().strategy_key.to_string(),
        cutoff: Utc::now() - Duration::days(4),
        dry_run: true,
        mode: Default::default(),
        execution: ExecutionSelector::default(),
    };
    assert!(adapter.validate_request(&request).is_err());
    assert!(adapter
        .validate_request(&DrainRequest {
            cutoff: Utc::now() - Duration::days(6),
            ..request
        })
        .is_ok());
}
