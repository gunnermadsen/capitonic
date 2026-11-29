use std::collections::{HashMap, HashSet};

use anyhow::{bail, ensure, Context, Result};
use chrono::{TimeZone, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    data_api::{ActivityQuery, DataApiClient, PositionsQuery},
    execution::{live::LiveVenueEvent, LIVE_EXTERNAL_EVENT_CLOCK_SKEW},
    idempotency::event_hash,
    models::{DataApiActivity, DataApiPosition},
    store::{
        AccountLiveFillEvidence, AccountPositionSnapshot, AccountTrade,
        LiveAccountPositionEvidence, LiveRedemptionEvidence, Store,
    },
};

const DATA_API_RECONCILIATION_PAGE_SIZE: usize = 500;
const MAX_DATA_API_RECONCILIATION_ROWS: usize = 4_000;
const MAX_DATA_API_RECONCILIATION_REQUESTS: usize =
    MAX_DATA_API_RECONCILIATION_ROWS / DATA_API_RECONCILIATION_PAGE_SIZE + 1;
const DATA_API_POSITION_PUBLICATION_GRACE_SECONDS: i64 = 60;
fn data_api_position_size_tolerance() -> Decimal {
    Decimal::new(1, 4)
}

fn data_api_trade_price_tolerance() -> Decimal {
    Decimal::new(1, 8)
}

fn data_api_trade_size_tolerance() -> Decimal {
    Decimal::new(1, 6)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountReconcileRequest {
    pub account_address: Option<String>,
    pub lookback_hours: Option<i64>,
    #[serde(default)]
    pub process_id: Option<Uuid>,
    #[serde(default)]
    pub account_ref: Option<String>,
    #[serde(default)]
    pub credential_account_fingerprint_sha256: Option<String>,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default)]
    pub token_id: Option<String>,
    #[serde(default)]
    pub source: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountPositionMismatch {
    pub token_id: String,
    pub db_open_size: Decimal,
    pub account_size: Decimal,
    pub delta_size: Decimal,
    pub mismatch_type: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AccountPositionTransition {
    pub token_id: String,
    pub expected_size: Decimal,
    pub transition_type: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProcessAccountingProof {
    pub status: String,
    pub position_ownership: String,
    pub realized_pnl: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountReconcileReport {
    pub process_id: Option<Uuid>,
    pub account_ref: Option<String>,
    pub credential_account_fingerprint_sha256: Option<String>,
    pub process_accounting_proven: bool,
    pub process_accounting_entry_safe: bool,
    pub process_accounting_status: String,
    pub process_accounting_proof: ProcessAccountingProof,
    pub account_address: String,
    pub source: String,
    pub dry_run: bool,
    pub token_id: Option<String>,
    pub lookback_hours: i64,
    pub activities_fetched: usize,
    pub account_trades_detected: usize,
    pub account_trades_inserted: u64,
    pub position_snapshots_detected: usize,
    pub position_snapshots_inserted: u64,
    pub exits_detected: u64,
    pub exits_applied: u64,
    pub exit_size_applied: Decimal,
    pub position_adjustments_detected: u64,
    pub position_adjustments_applied: u64,
    pub position_adjustment_size_applied: Decimal,
    pub mismatches: Vec<AccountPositionMismatch>,
    pub transitions: Vec<AccountPositionTransition>,
    pub unmatched_trades: u64,
}

pub async fn reconcile_account_positions(
    store: &Store,
    data_api: &DataApiClient,
    request: AccountReconcileRequest,
) -> Result<AccountReconcileReport> {
    let process_id = request.process_id;
    if process_id.is_some_and(|process_id| process_id.is_nil()) {
        bail!("account reconciliation process_id must not be nil");
    }
    let account_ref = normalize_account_ref(request.account_ref.as_deref())?;
    if process_id.is_some() != account_ref.is_some() {
        bail!("process-scoped account reconciliation requires process_id and account_ref together");
    }
    if process_id.is_some() && request.token_id.is_some() {
        bail!("process-scoped account reconciliation cannot use a token filter");
    }
    let credential_account_fingerprint_sha256 = request
        .credential_account_fingerprint_sha256
        .as_deref()
        .map(str::trim)
        .map(str::to_string);
    if process_id.is_some() != credential_account_fingerprint_sha256.is_some() {
        bail!("process-scoped account reconciliation requires a credential/account fingerprint");
    }
    if credential_account_fingerprint_sha256
        .as_deref()
        .is_some_and(|fingerprint| !is_sha256_hex(fingerprint))
    {
        bail!("account reconciliation credential/account fingerprint must be SHA-256 hex");
    }

    let account_address = request
        .account_address
        .as_deref()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let lookback_hours = request.lookback_hours.unwrap_or(24).clamp(1, 24 * 30);
    let source = request
        .source
        .as_deref()
        .unwrap_or(if request.dry_run { "admin" } else { "poll" })
        .to_string();
    let trade_source = match source.as_str() {
        "manual_backfill" => "manual_backfill",
        "poll" => "poll",
        _ => "data_api",
    };
    // Freeze the activity window and retain its filters across cursor requests.
    let activity_window_end = Utc::now();
    let activity_window_start = activity_window_end - chrono::Duration::hours(lookback_hours);
    let start = activity_window_start.timestamp();
    let mut activity_query = ActivityQuery::for_user(account_address.clone());
    activity_query.limit = Some(DATA_API_RECONCILIATION_PAGE_SIZE);
    activity_query.start = Some(start);
    activity_query.end = Some(activity_window_end.timestamp());
    activity_query.sort_by = Some("TIMESTAMP".to_string());
    activity_query.sort_direction = Some("DESC".to_string());
    activity_query.activity_types = vec!["TRADE".to_string()];
    let activities = fetch_bounded_activity(data_api, activity_query).await?;
    let redemption_activities = if let Some(process_id) = process_id {
        let oldest_unrecognized_fill = store.oldest_unrecognized_live_fill_at(process_id).await?;
        if let Some(oldest_unrecognized_fill) = oldest_unrecognized_fill {
            let maximum_backfill_start = activity_window_end - chrono::Duration::days(30);
            if oldest_unrecognized_fill < maximum_backfill_start {
                bail!(
                    "live redemption discovery exceeds the bounded 30-day process evidence window"
                );
            }
            let redemption_start = (oldest_unrecognized_fill - chrono::Duration::minutes(5))
                .max(maximum_backfill_start)
                .timestamp();
            let mut redemption_query = ActivityQuery::for_user(account_address.clone());
            redemption_query.limit = Some(DATA_API_RECONCILIATION_PAGE_SIZE);
            redemption_query.start = Some(redemption_start);
            redemption_query.end = Some(activity_window_end.timestamp());
            redemption_query.sort_by = Some("TIMESTAMP".to_string());
            redemption_query.sort_direction = Some("DESC".to_string());
            redemption_query.activity_types = vec!["REDEEM".to_string()];
            fetch_bounded_activity(data_api, redemption_query).await?
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };
    let mut trades = activities
        .iter()
        .filter(|activity| is_trade_activity(activity))
        .map(|activity| {
            account_trade_from_activity(&account_address, activity, trade_source)
                .context("Data API trade could not be normalized")
        })
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .filter(|trade| {
            request
                .token_id
                .as_ref()
                .map(|token| token == &trade.token_id)
                .unwrap_or(true)
        })
        .collect::<Vec<_>>();
    trades.sort_by_key(|trade| trade.timestamp_utc);

    if process_id.is_some() {
        let mut venue_order_ids = trades
            .iter()
            .filter_map(|trade| trade.venue_order_id.clone())
            .collect::<Vec<_>>();
        venue_order_ids.sort_unstable();
        venue_order_ids.dedup();
        let owned_orders = account_owned_orders_for_reconciliation(
            store,
            account_ref
                .as_deref()
                .context("process-scoped reconciliation is missing account_ref")?,
            &venue_order_ids,
        )
        .await?;
        let mut transaction_hashes = trades
            .iter()
            .filter(|trade| trade.venue_order_id.is_none())
            .filter_map(|trade| {
                trade
                    .transaction_hash
                    .as_deref()
                    .and_then(normalize_transaction_hash)
            })
            .collect::<Vec<_>>();
        transaction_hashes.sort_unstable();
        transaction_hashes.dedup();
        let owned_fills = account_owned_fills_for_reconciliation(
            store,
            account_ref
                .as_deref()
                .context("process-scoped reconciliation is missing account_ref")?,
            &transaction_hashes,
            activity_window_start - LIVE_EXTERNAL_EVENT_CLOCK_SKEW,
            activity_window_end + LIVE_EXTERNAL_EVENT_CLOCK_SKEW,
        )
        .await?;
        link_process_owned_trades(&mut trades, &owned_orders, &owned_fills);
    }

    let mut positions_query = PositionsQuery::for_user(account_address.clone());
    positions_query.limit = Some(DATA_API_RECONCILIATION_PAGE_SIZE);
    positions_query.size_threshold = Some(Decimal::ZERO);
    positions_query.status = Some("OPEN".to_string());
    positions_query.include_archived = Some(true);
    let positions = fetch_bounded_positions(data_api, positions_query).await?;
    let snapshots = positions
        .iter()
        .map(|position| {
            account_position_snapshot_from_data_api(&account_address, position, trade_source)
                .context("Data API position could not be normalized")
        })
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .filter(|snapshot| {
            request
                .token_id
                .as_ref()
                .map(|token| token == &snapshot.token_id)
                .unwrap_or(true)
        })
        .collect::<Vec<_>>();
    let redemption_evidence = redemption_activities
        .iter()
        .map(|activity| live_redemption_from_activity(&account_address, activity, trade_source))
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
    let mut inserted_trades = 0;
    let mut inserted_snapshots = 0;
    if !request.dry_run {
        for trade in &trades {
            if store.upsert_account_trade(trade).await? {
                inserted_trades += 1;
            }
        }
        for snapshot in &snapshots {
            if store.insert_account_position_snapshot(snapshot).await? {
                inserted_snapshots += 1;
            }
        }
    }

    let mut exits_detected = 0u64;
    let mut exits_applied = 0u64;
    let mut exit_size_applied = Decimal::ZERO;
    // Unowned wallet activity was filtered before persistence and cannot block local orders.
    let unmatched_trades = 0;
    if let Some(process_id) = process_id {
        let account_position_tokens = snapshots
            .iter()
            .filter(|snapshot| snapshot.size > Decimal::ZERO)
            .map(|snapshot| snapshot.token_id.as_str())
            .collect::<HashSet<_>>();
        for redemption in &redemption_evidence {
            if account_position_tokens.contains(redemption.token_id.as_str()) {
                continue;
            }
            let recognition = store
                .recognize_process_live_redemption(
                    process_id,
                    account_ref
                        .as_deref()
                        .context("process-scoped reconciliation is missing account_ref")?,
                    redemption,
                    !request.dry_run,
                )
                .await?;
            if recognition.matched {
                exits_detected = exits_detected
                    .checked_add(1)
                    .ok_or_else(|| anyhow::anyhow!("live redemption count overflow"))?;
            }
            if recognition.applied {
                exits_applied = exits_applied
                    .checked_add(1)
                    .ok_or_else(|| anyhow::anyhow!("applied live redemption count overflow"))?;
                exit_size_applied = exit_size_applied
                    .checked_add(recognition.redeemed_size)
                    .ok_or_else(|| anyhow::anyhow!("applied live redemption size overflow"))?;
            }
        }
    }

    let (process_accounting_proof, mismatches, transitions) = if let Some(process_id) = process_id {
        // Validate local order/fill lineage and custody coverage. A shared wallet may also hold
        // positions belonging to other environments; those are not local accounting liabilities.
        let _process_positions = store.live_process_position_sizes(process_id).await?;
        let unsettled_resolved_positions = store
            .unsettled_resolved_live_position_sizes(process_id)
            .await?;
        let account_positions = store
            .live_account_position_sizes(
                account_ref
                    .as_deref()
                    .context("process-scoped reconciliation is missing account_ref")?,
            )
            .await?;
        process_accounting_proof(
            &account_positions,
            &snapshots,
            unmatched_trades,
            &unsettled_resolved_positions,
            activity_window_end,
        )?
    } else {
        (
            ProcessAccountingProof {
                status: "legacy_unscoped".to_string(),
                position_ownership: "not_applicable".to_string(),
                realized_pnl: "not_applicable".to_string(),
                reason: "legacy_account_wide_admin_reconciliation".to_string(),
            },
            Vec::new(),
            Vec::new(),
        )
    };
    let process_accounting_proven = process_accounting_proof.status == "proven";
    let process_accounting_entry_safe = unmatched_trades == 0 && mismatches.is_empty();
    let process_accounting_status = process_accounting_proof.status.clone();
    let report = AccountReconcileReport {
        process_id,
        account_ref,
        credential_account_fingerprint_sha256,
        process_accounting_proven,
        process_accounting_entry_safe,
        process_accounting_status,
        process_accounting_proof,
        account_address,
        source: source.clone(),
        dry_run: request.dry_run,
        token_id: request.token_id,
        lookback_hours,
        activities_fetched: activities.len().saturating_add(redemption_activities.len()),
        account_trades_detected: trades.len(),
        account_trades_inserted: inserted_trades,
        position_snapshots_detected: snapshots.len(),
        position_snapshots_inserted: inserted_snapshots,
        exits_detected,
        exits_applied,
        exit_size_applied,
        position_adjustments_detected: 0,
        position_adjustments_applied: 0,
        position_adjustment_size_applied: Decimal::ZERO,
        mismatches,
        transitions,
        unmatched_trades,
    };
    store.insert_account_reconciliation_run(&report).await?;
    Ok(report)
}

fn process_accounting_proof(
    expected_account_positions: &HashMap<String, LiveAccountPositionEvidence>,
    account_positions: &[AccountPositionSnapshot],
    unmatched_trades: u64,
    unsettled_resolved_positions: &[(String, Decimal)],
    checked_at: chrono::DateTime<Utc>,
) -> Result<(
    ProcessAccountingProof,
    Vec<AccountPositionMismatch>,
    Vec<AccountPositionTransition>,
)> {
    let mut account_sizes = HashMap::with_capacity(account_positions.len());
    for position in account_positions {
        if !expected_account_positions.contains_key(&position.token_id)
            || position.size <= Decimal::ZERO
            || is_settled_zero_payout_position(position)
        {
            continue;
        }
        if account_sizes
            .insert(position.token_id.clone(), position.size)
            .is_some()
        {
            bail!(
                "account position reconciliation contains duplicate token identity {}",
                position.token_id
            );
        }
    }

    let mut token_ids = expected_account_positions
        .keys()
        .cloned()
        .collect::<Vec<_>>();
    token_ids.sort_unstable();
    token_ids.dedup();
    let mut mismatches = Vec::new();
    let mut transitions = Vec::new();
    for token_id in token_ids {
        let expected_evidence = expected_account_positions.get(&token_id);
        let process_size = expected_evidence
            .map(|evidence| evidence.size)
            .unwrap_or(Decimal::ZERO);
        let raw_account_size = account_sizes
            .get(&token_id)
            .copied()
            .unwrap_or(Decimal::ZERO);
        let credited_zero_payout_size = expected_evidence
            .map(|evidence| evidence.credited_zero_payout_size)
            .unwrap_or(Decimal::ZERO);
        let account_size = raw_account_size
            .checked_sub(credited_zero_payout_size)
            .unwrap_or(Decimal::ZERO)
            .max(Decimal::ZERO);
        if account_size >= process_size
            || decimal_difference(process_size, account_size) <= data_api_position_size_tolerance()
        {
            continue;
        }
        if account_size == Decimal::ZERO {
            if let Some(evidence) = expected_evidence {
                let publication_age = checked_at - evidence.oldest_fill_at;
                let transition_type = if checked_at >= evidence.market_window_end {
                    Some("pending_settlement_credit")
                } else if publication_age >= -LIVE_EXTERNAL_EVENT_CLOCK_SKEW
                    && publication_age
                        <= chrono::Duration::seconds(DATA_API_POSITION_PUBLICATION_GRACE_SECONDS)
                {
                    Some("pending_position_visibility")
                } else {
                    None
                };
                if let Some(transition_type) = transition_type {
                    transitions.push(AccountPositionTransition {
                        token_id,
                        expected_size: process_size,
                        transition_type: transition_type.to_string(),
                    });
                    continue;
                }
            }
        }
        let mismatch_type = if process_size == Decimal::ZERO {
            "foreign_account_position"
        } else if account_size == Decimal::ZERO {
            "missing_account_position"
        } else {
            "position_size_mismatch"
        };
        mismatches.push(AccountPositionMismatch {
            token_id,
            db_open_size: process_size,
            account_size,
            delta_size: account_size - process_size,
            mismatch_type: mismatch_type.to_string(),
        });
    }

    for (token_id, unsettled_size) in unsettled_resolved_positions {
        if !transitions
            .iter()
            .any(|transition| transition.token_id == *token_id)
        {
            transitions.push(AccountPositionTransition {
                token_id: token_id.clone(),
                expected_size: *unsettled_size,
                transition_type: "pending_settlement_credit".to_string(),
            });
        }
    }

    let proof = if unmatched_trades > 0 {
        ProcessAccountingProof {
            status: "unproven".to_string(),
            position_ownership: "unproven".to_string(),
            realized_pnl: "unproven".to_string(),
            reason: "unmatched_account_trades".to_string(),
        }
    } else if !mismatches.is_empty() {
        ProcessAccountingProof {
            status: "unproven".to_string(),
            position_ownership: "mismatch".to_string(),
            realized_pnl: "unproven".to_string(),
            reason: "account_positions_do_not_match_aggregate_sleeve_live_fills".to_string(),
        }
    } else if !transitions.is_empty() {
        ProcessAccountingProof {
            status: "pending".to_string(),
            position_ownership: "account_sleeve_fill_transition".to_string(),
            realized_pnl: "pending_settlement_ledger".to_string(),
            reason: "account_position_publication_or_settlement_pending".to_string(),
        }
    } else {
        ProcessAccountingProof {
            status: "proven".to_string(),
            position_ownership: "account_sleeve_fill_ledger_match".to_string(),
            // Preserve the established report contract. Recognized account exits are persisted
            // as process-owned realization evidence adjacent to the settlement ledger.
            realized_pnl: "process_owned_settlement_ledger".to_string(),
            reason: if expected_account_positions.is_empty() {
                "clean_account_baseline".to_string()
            } else {
                "account_positions_cover_local_live_fills".to_string()
            },
        }
    };
    Ok((proof, mismatches, transitions))
}

fn is_settled_zero_payout_position(position: &AccountPositionSnapshot) -> bool {
    position.current_value == Some(Decimal::ZERO)
        && position
            .raw_payload
            .get("redeemable")
            .and_then(serde_json::Value::as_bool)
            == Some(true)
}

async fn fetch_bounded_activity(
    data_api: &DataApiClient,
    mut query: ActivityQuery,
) -> Result<Vec<DataApiActivity>> {
    let mut rows = Vec::new();
    let mut seen_pages = HashSet::new();
    let mut seen_cursors = HashSet::new();
    if let Some(cursor) = &query.cursor {
        seen_cursors.insert(cursor.clone());
    }
    query.limit = Some(DATA_API_RECONCILIATION_PAGE_SIZE);
    for _ in 0..MAX_DATA_API_RECONCILIATION_REQUESTS {
        let page = data_api.fetch_activity(&query).await?;
        let data = page.data.unwrap_or_default();
        for activity in &data {
            let wallet = activity
                .proxy_wallet
                .as_deref()
                .filter(|wallet| !wallet.trim().is_empty())
                .context("Data API activity is missing its wallet")?;
            let kind = activity
                .activity_type
                .as_deref()
                .context("Data API activity is missing its type")?;
            ensure!(
                query.activity_types.is_empty()
                    || query.activity_types.iter().any(|expected| expected == kind),
                "Data API activity did not match the requested type"
            );
            if !wallet.eq_ignore_ascii_case(&query.user) {
                continue;
            }
            ensure!(
                activity.asset.as_deref().is_some_and(|token| {
                    !token.is_empty() && token.bytes().all(|byte| byte.is_ascii_digit())
                }) && activity
                    .condition_id
                    .as_deref()
                    .is_some_and(|condition| is_prefixed_hex(condition, 32))
                    && activity
                        .transaction_hash
                        .as_deref()
                        .is_some_and(|transaction| is_prefixed_hex(transaction, 32))
                    && activity.size.is_some_and(|size| size >= Decimal::ZERO)
                    && activity.timestamp.is_some_and(|timestamp| {
                        timestamp > 0
                            && Utc.timestamp_opt(timestamp, 0).single().is_some()
                            && query.start.is_none_or(|start| timestamp >= start)
                            && query.end.is_none_or(|end| timestamp <= end)
                    }),
                "Data API activity is missing required accounting evidence"
            );
            if kind == "TRADE" {
                ensure!(
                    activity.size.is_some_and(|size| size > Decimal::ZERO)
                        && activity
                            .price
                            .is_some_and(|price| price >= Decimal::ZERO && price <= Decimal::ONE)
                        && activity.side.as_deref().and_then(normalize_side).is_some(),
                    "Data API trade has invalid economics"
                );
            }
            if kind == "REDEEM" {
                ensure!(
                    activity
                        .usdc_size
                        .is_some_and(|payout| payout >= Decimal::ZERO),
                    "Data API redemption is missing its payout"
                );
            }
        }
        append_bounded_data_api_page(&mut rows, &mut seen_pages, data, "activity")?;
        let Some(cursor) = page.pagination.next_cursor else {
            rows.retain(|activity| {
                activity
                    .proxy_wallet
                    .as_deref()
                    .is_some_and(|wallet| wallet.eq_ignore_ascii_case(&query.user))
            });
            return Ok(rows);
        };
        ensure!(
            seen_cursors.insert(cursor.clone()),
            "Data API repeated an activity cursor"
        );
        query.cursor = Some(cursor);
    }
    bail!(
        "Polymarket Data API activity exceeds the bounded {}-row reconciliation window",
        MAX_DATA_API_RECONCILIATION_ROWS
    )
}

async fn fetch_bounded_positions(
    data_api: &DataApiClient,
    mut query: PositionsQuery,
) -> Result<Vec<DataApiPosition>> {
    let mut rows = Vec::new();
    let mut seen_pages = HashSet::new();
    let mut seen_cursors = HashSet::new();
    if let Some(cursor) = &query.cursor {
        seen_cursors.insert(cursor.clone());
    }
    query.limit = Some(DATA_API_RECONCILIATION_PAGE_SIZE);
    for _ in 0..MAX_DATA_API_RECONCILIATION_REQUESTS {
        let page = data_api.fetch_positions(&query).await?;
        let data = page.data.unwrap_or_default();
        for position in &data {
            ensure!(
                position
                    .proxy_wallet
                    .as_deref()
                    .is_some_and(|wallet| wallet.eq_ignore_ascii_case(&query.user))
                    && position.asset.as_deref().is_some_and(|token| {
                        !token.is_empty() && token.bytes().all(|byte| byte.is_ascii_digit())
                    })
                    && position
                        .condition_id
                        .as_deref()
                        .is_some_and(|condition| is_prefixed_hex(condition, 32))
                    && position.size.is_some_and(|size| size >= Decimal::ZERO)
                    && position.redeemable.is_some(),
                "Data API position is missing required accounting evidence"
            );
            ensure!(
                matches!(
                    position
                        .extra
                        .get("status")
                        .and_then(serde_json::Value::as_str),
                    Some("OPEN" | "REDEEMABLE")
                ),
                "Data API position has an unexpected status"
            );
            if position
                .extra
                .get("status")
                .and_then(serde_json::Value::as_str)
                == Some("REDEEMABLE")
            {
                ensure!(
                    position.redeemable == Some(true),
                    "Data API redeemable position has inconsistent flags"
                );
            }
            if position.redeemable == Some(true) {
                ensure!(
                    position
                        .current_value
                        .is_some_and(|value| value >= Decimal::ZERO),
                    "Data API redeemable position is missing its valuation"
                );
            }
        }
        append_bounded_data_api_page(&mut rows, &mut seen_pages, data, "positions")?;
        let Some(cursor) = page.pagination.next_cursor else {
            return Ok(rows);
        };
        ensure!(
            seen_cursors.insert(cursor.clone()),
            "Data API repeated a positions cursor"
        );
        query.cursor = Some(cursor);
    }
    bail!(
        "Polymarket Data API positions exceed the bounded {}-row reconciliation window",
        MAX_DATA_API_RECONCILIATION_ROWS
    )
}

fn append_bounded_data_api_page<T: Serialize>(
    rows: &mut Vec<T>,
    seen_pages: &mut HashSet<String>,
    page: Vec<T>,
    resource: &str,
) -> Result<bool> {
    if page.len() > DATA_API_RECONCILIATION_PAGE_SIZE {
        bail!(
            "Polymarket Data API {} page exceeded the requested {}-row bound",
            resource,
            DATA_API_RECONCILIATION_PAGE_SIZE
        );
    }
    if page.is_empty() {
        return Ok(false);
    }
    let page_len = page.len();
    let page_sha256 = event_hash(&serde_json::to_value(&page)?);
    if !seen_pages.insert(page_sha256) {
        bail!("Polymarket Data API {resource} repeated a reconciliation page");
    }
    if rows.len().saturating_add(page_len) > MAX_DATA_API_RECONCILIATION_ROWS {
        bail!(
            "Polymarket Data API {} exceeds the bounded {}-row reconciliation window",
            resource,
            MAX_DATA_API_RECONCILIATION_ROWS
        );
    }
    rows.extend(page);
    Ok(page_len == DATA_API_RECONCILIATION_PAGE_SIZE)
}

pub fn account_trade_from_live_event(
    account_address: &str,
    event: &LiveVenueEvent,
) -> Option<AccountTrade> {
    if event.event_type != "trade" {
        return None;
    }
    let token_id = json_str(&event.raw_payload, "asset_id")
        .or_else(|| json_str(&event.raw_payload, "asset"))
        .or_else(|| maker_order_str(&event.raw_payload, "asset_id"))?
        .to_string();
    let side = normalize_side(
        json_str(&event.raw_payload, "side")
            .or_else(|| maker_order_str(&event.raw_payload, "side"))
            .unwrap_or(""),
    )?;
    let price = json_decimal(&event.raw_payload, "price")
        .or_else(|| maker_order_decimal(&event.raw_payload, "price"))?;
    let size = json_decimal(&event.raw_payload, "size")
        .or_else(|| json_decimal(&event.raw_payload, "matched_amount"))
        .or_else(|| maker_order_decimal(&event.raw_payload, "matched_amount"))?;
    let timestamp = json_i64(&event.raw_payload, "match_time")
        .or_else(|| json_i64(&event.raw_payload, "timestamp"))
        .and_then(timestamp_from_raw)
        .unwrap_or_else(Utc::now);
    let venue_trade_id = event
        .venue_trade_id
        .clone()
        .or_else(|| json_str(&event.raw_payload, "trade_id").map(str::to_string));
    Some(AccountTrade::new(
        account_address,
        &token_id,
        json_str(&event.raw_payload, "market").map(str::to_string),
        side,
        price,
        size,
        timestamp,
        json_str(&event.raw_payload, "transaction_hash").map(str::to_string),
        event.venue_order_id.clone(),
        venue_trade_id,
        "user_ws",
        event.raw_payload.clone(),
    ))
}

fn account_trade_from_activity(
    account_address: &str,
    activity: &DataApiActivity,
    source: &str,
) -> Option<AccountTrade> {
    let token_id = activity.asset.clone()?;
    let side = normalize_side(activity.side.as_deref()?)?;
    let price = activity.price?;
    let size = activity.size?;
    let timestamp = timestamp_from_raw(activity.timestamp?)?;
    let mut raw_payload = match &activity.upstream_payload {
        Some(raw) => raw.clone(),
        None => serde_json::to_value(activity).ok()?,
    };
    if let serde_json::Value::Object(object) = &mut raw_payload {
        object.insert("normalizer_source".to_string(), serde_json::json!(source));
    }
    Some(AccountTrade::new(
        account_address,
        &token_id,
        activity.condition_id.clone(),
        side,
        price,
        size,
        timestamp,
        activity.transaction_hash.clone(),
        activity_external_id(
            activity,
            &[
                "venue_order_id",
                "venueOrderId",
                "order_id",
                "orderId",
                "taker_order_id",
                "takerOrderId",
            ],
        ),
        activity_external_id(
            activity,
            &["venue_trade_id", "venueTradeId", "trade_id", "tradeId"],
        ),
        source,
        raw_payload,
    ))
}

fn normalize_account_ref(account_ref: Option<&str>) -> Result<Option<String>> {
    let Some(account_ref) = account_ref else {
        return Ok(None);
    };
    let account_ref = account_ref.trim();
    if account_ref.is_empty() {
        bail!("account reconciliation account_ref must not be blank");
    }
    if account_ref.len() > 128 {
        bail!("account reconciliation account_ref must not exceed 128 bytes");
    }
    Ok(Some(account_ref.to_string()))
}

fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn live_redemption_from_activity(
    account_address: &str,
    activity: &DataApiActivity,
    source: &str,
) -> Result<Option<LiveRedemptionEvidence>> {
    if !activity
        .activity_type
        .as_deref()
        .is_some_and(|activity_type| activity_type.eq_ignore_ascii_case("redeem"))
    {
        return Ok(None);
    }
    let Some(redeemed_size) = activity.size.filter(|size| *size > Decimal::ZERO) else {
        return Ok(None);
    };
    let proxy_wallet = activity
        .proxy_wallet
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| anyhow::anyhow!("positive REDEEM activity is missing proxyWallet"))?;
    if !proxy_wallet.eq_ignore_ascii_case(account_address) {
        bail!("REDEEM activity wallet does not match the reconciled account");
    }
    let condition_id = activity
        .condition_id
        .as_deref()
        .map(str::trim)
        .filter(|value| is_prefixed_hex(value, 32))
        .ok_or_else(|| anyhow::anyhow!("positive REDEEM activity has an invalid conditionId"))?
        .to_ascii_lowercase();
    let token_id = activity
        .asset
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()))
        .ok_or_else(|| anyhow::anyhow!("positive REDEEM activity has an invalid asset"))?
        .to_string();
    let payout_usd = activity
        .usdc_size
        .filter(|payout| *payout == Decimal::ZERO || *payout == redeemed_size)
        .ok_or_else(|| {
            anyhow::anyhow!("positive REDEEM activity payout is neither zero nor its token size")
        })?;
    let redeemed_at = activity
        .timestamp
        .and_then(timestamp_from_raw)
        .ok_or_else(|| anyhow::anyhow!("positive REDEEM activity has an invalid timestamp"))?;
    if redeemed_at > Utc::now() + LIVE_EXTERNAL_EVENT_CLOCK_SKEW {
        bail!("positive REDEEM activity timestamp is in the future");
    }
    let transaction_hash = activity
        .transaction_hash
        .as_deref()
        .map(str::trim)
        .filter(|value| is_prefixed_hex(value, 32))
        .ok_or_else(|| anyhow::anyhow!("positive REDEEM activity has an invalid transactionHash"))?
        .to_ascii_lowercase();
    let mut raw_payload = match &activity.upstream_payload {
        Some(raw) => raw.clone(),
        None => serde_json::to_value(activity)?,
    };
    if let serde_json::Value::Object(object) = &mut raw_payload {
        object.insert("normalizer_source".to_string(), serde_json::json!(source));
    }
    Ok(Some(LiveRedemptionEvidence {
        account_address: account_address.to_ascii_lowercase(),
        condition_id,
        token_id,
        redeemed_size,
        payout_usd,
        redeemed_at,
        transaction_hash,
        raw_payload,
    }))
}

fn is_prefixed_hex(value: &str, bytes: usize) -> bool {
    value.len() == bytes.saturating_mul(2).saturating_add(2)
        && value.starts_with("0x")
        && value[2..].bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn is_trade_activity(activity: &DataApiActivity) -> bool {
    activity
        .activity_type
        .as_deref()
        .map(|activity_type| activity_type.eq_ignore_ascii_case("trade"))
        .unwrap_or_else(|| {
            activity.side.is_some()
                && activity.price.is_some()
                && activity.size.is_some()
                && activity.asset.is_some()
        })
}

fn activity_external_id(activity: &DataApiActivity, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        activity
            .extra
            .get(*key)
            .and_then(|value| value.as_str())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    })
}

fn normalize_transaction_hash(value: &str) -> Option<String> {
    let value = value.trim();
    is_prefixed_hex(value, 32).then(|| value.to_ascii_lowercase())
}

/// Attributes a normalized account trade through either its explicit venue order identity or one
/// unique persisted live fill carrying the same venue transaction identity. Fill economics only
/// disambiguate candidates inside that exact transaction; token or market similarity alone never
/// establishes ownership. Unowned activity is excluded before persistence or accounting.
fn link_process_owned_trades(
    trades: &mut Vec<AccountTrade>,
    owned_orders: &HashMap<String, String>,
    owned_fills: &[AccountLiveFillEvidence],
) -> usize {
    let mut fills_by_transaction = HashMap::<&str, Vec<&AccountLiveFillEvidence>>::new();
    for evidence in owned_fills {
        fills_by_transaction
            .entry(evidence.transaction_hash.as_str())
            .or_default()
            .push(evidence);
    }
    let mut unmatched = 0usize;
    for trade in trades.iter_mut() {
        let order_id = if let Some(venue_order_id) = trade.venue_order_id.as_ref() {
            owned_orders.get(venue_order_id).cloned()
        } else {
            trade
                .transaction_hash
                .as_deref()
                .and_then(normalize_transaction_hash)
                .and_then(|transaction_hash| fills_by_transaction.get(transaction_hash.as_str()))
                .and_then(|candidates| {
                    let identity_candidates = candidates
                        .iter()
                        .filter(|evidence| {
                            evidence.token_id == trade.token_id
                                && evidence.side.eq_ignore_ascii_case(&trade.side)
                        })
                        .copied()
                        .collect::<Vec<_>>();
                    unique_order_id(&identity_candidates).or_else(|| {
                        let economic_candidates = identity_candidates
                            .into_iter()
                            .filter(|evidence| {
                                decimal_difference(evidence.price, trade.price)
                                    <= data_api_trade_price_tolerance()
                                    && decimal_difference(evidence.size, trade.size)
                                        <= data_api_trade_size_tolerance()
                            })
                            .collect::<Vec<_>>();
                        unique_order_id(&economic_candidates)
                    })
                })
        };
        let Some(order_id) = order_id else {
            unmatched = unmatched.saturating_add(1);
            continue;
        };
        trade.linked_order_id = Some(order_id);
    }
    trades.retain(|trade| trade.linked_order_id.is_some());
    unmatched
}

fn unique_order_id(candidates: &[&AccountLiveFillEvidence]) -> Option<String> {
    let order_ids = candidates
        .iter()
        .map(|evidence| evidence.order_id.as_str())
        .collect::<HashSet<_>>();
    (order_ids.len() == 1).then(|| {
        order_ids
            .into_iter()
            .next()
            .expect("one fill order identity must exist")
            .to_string()
    })
}

fn decimal_difference(left: Decimal, right: Decimal) -> Decimal {
    if left >= right {
        left - right
    } else {
        right - left
    }
}

async fn account_owned_fills_for_reconciliation(
    store: &Store,
    account_ref: &str,
    transaction_hashes: &[String],
    window_start: chrono::DateTime<Utc>,
    window_end: chrono::DateTime<Utc>,
) -> Result<Vec<AccountLiveFillEvidence>> {
    if transaction_hashes.len() > MAX_DATA_API_RECONCILIATION_ROWS {
        bail!(
            "account reconciliation exceeds the bounded {}-transaction ownership window",
            MAX_DATA_API_RECONCILIATION_ROWS
        );
    }
    let mut owned_fills = Vec::new();
    for chunk in transaction_hashes.chunks(DATA_API_RECONCILIATION_PAGE_SIZE) {
        owned_fills.extend(
            store
                .account_live_fill_evidence_by_transaction_hashes(
                    account_ref,
                    chunk,
                    window_start,
                    window_end,
                )
                .await?,
        );
        if owned_fills.len() > MAX_DATA_API_RECONCILIATION_ROWS {
            bail!(
                "account reconciliation exceeds the bounded {}-fill ownership window",
                MAX_DATA_API_RECONCILIATION_ROWS
            );
        }
    }
    Ok(owned_fills)
}

async fn account_owned_orders_for_reconciliation(
    store: &Store,
    account_ref: &str,
    venue_order_ids: &[String],
) -> Result<HashMap<String, String>> {
    if venue_order_ids.len() > MAX_DATA_API_RECONCILIATION_ROWS {
        bail!(
            "account reconciliation exceeds the bounded {}-order ownership window",
            MAX_DATA_API_RECONCILIATION_ROWS
        );
    }
    let mut owned_orders = HashMap::new();
    for chunk in venue_order_ids.chunks(DATA_API_RECONCILIATION_PAGE_SIZE) {
        let chunk_owned = store
            .account_order_ids_by_venue_order_ids(account_ref, chunk)
            .await?;
        merge_owned_order_evidence(&mut owned_orders, chunk_owned)?;
    }
    Ok(owned_orders)
}

fn merge_owned_order_evidence(
    owned_orders: &mut HashMap<String, String>,
    chunk_owned: HashMap<String, String>,
) -> Result<()> {
    for (venue_order_id, local_order_id) in chunk_owned {
        if owned_orders
            .insert(venue_order_id.clone(), local_order_id.clone())
            .is_some_and(|existing| existing != local_order_id)
        {
            bail!(
                "venue order {} maps to conflicting local order identities during account reconciliation",
                venue_order_id
            );
        }
    }
    Ok(())
}

fn account_position_snapshot_from_data_api(
    account_address: &str,
    position: &DataApiPosition,
    source: &str,
) -> Option<AccountPositionSnapshot> {
    let token_id = position.asset.clone()?;
    let raw_payload = match &position.upstream_payload {
        Some(raw) => raw.clone(),
        None => serde_json::to_value(position).ok()?,
    };
    Some(AccountPositionSnapshot {
        snapshot_id: Uuid::new_v4(),
        account_address: account_address.to_ascii_lowercase(),
        token_id,
        market_id: position.condition_id.clone(),
        size: position.size.unwrap_or(Decimal::ZERO).max(Decimal::ZERO),
        avg_price: position.avg_price,
        current_price: position.cur_price,
        current_value: position.current_value,
        cash_pnl: position.cash_pnl,
        percent_pnl: position.percent_pnl,
        snapshot_at: Utc::now(),
        source: source.to_string(),
        raw_payload,
    })
}

fn normalize_side(value: &str) -> Option<&'static str> {
    match value.trim().to_ascii_lowercase().as_str() {
        "buy" | "bought" => Some("buy"),
        "sell" | "sold" => Some("sell"),
        _ => None,
    }
}

fn timestamp_from_raw(raw: i64) -> Option<chrono::DateTime<Utc>> {
    let seconds = if raw > 10_000_000_000 {
        raw / 1000
    } else {
        raw
    };
    Utc.timestamp_opt(seconds, 0).single()
}

fn json_str<'a>(value: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(|value| value.as_str())
}

fn json_i64(value: &serde_json::Value, key: &str) -> Option<i64> {
    match value.get(key)? {
        serde_json::Value::Number(number) => number.as_i64(),
        serde_json::Value::String(raw) => raw.parse().ok(),
        _ => None,
    }
}

fn json_decimal(value: &serde_json::Value, key: &str) -> Option<Decimal> {
    decimal_from_json(value.get(key)?)
}

fn maker_order_str<'a>(value: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    value
        .get("maker_orders")
        .and_then(|orders| orders.as_array())
        .and_then(|orders| orders.first())
        .and_then(|order| order.get(key))
        .and_then(|value| value.as_str())
}

fn maker_order_decimal(value: &serde_json::Value, key: &str) -> Option<Decimal> {
    value
        .get("maker_orders")
        .and_then(|orders| orders.as_array())
        .and_then(|orders| orders.first())
        .and_then(|order| order.get(key))
        .and_then(decimal_from_json)
}

fn decimal_from_json(value: &serde_json::Value) -> Option<Decimal> {
    match value {
        serde_json::Value::String(raw) => raw.parse().ok(),
        serde_json::Value::Number(number) => number.to_string().parse().ok(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use rust_decimal_macros::dec;

    use super::*;

    const V2_WALLET: &str = "0x1111111111111111111111111111111111111111";
    type V2Requests = std::sync::Arc<std::sync::Mutex<Vec<HashMap<String, String>>>>;

    fn v2_record(positions: bool, token: &str) -> serde_json::Value {
        if positions {
            serde_json::json!({
                "proxy_wallet": V2_WALLET,
                "condition_id": format!("0x{}", "1".repeat(64)),
                "token_id": token, "status": "OPEN", "redeemable": false,
                "current_size": "2.5", "avg_price": "0.4", "current_price": "0.42",
                "current_value": null, "total_pnl": "9.25"
            })
        } else {
            serde_json::json!({
                "proxy_wallet": V2_WALLET,
                "condition_id": format!("0x{}", "1".repeat(64)),
                "token_id": token, "type": "TRADE", "timestamp": 1700000000,
                "transaction_hash": format!("0x{}", "2".repeat(64)),
                "side": "BUY", "price": "0.42", "size": "2.5"
            })
        }
    }

    fn v2_page(rows: Vec<serde_json::Value>, cursor: Option<&str>) -> serde_json::Value {
        serde_json::json!({"data": rows, "pagination": {
            "has_more": cursor.is_some(), "next_cursor": cursor
        }})
    }

    async fn v2_mock(
        positions: bool,
        pages: Vec<serde_json::Value>,
    ) -> (DataApiClient, V2Requests, tokio::task::JoinHandle<()>) {
        use axum::{extract::Query, routing::get, Json, Router};
        use std::{
            collections::VecDeque,
            sync::{Arc, Mutex},
        };
        let pending = Arc::new(Mutex::new(VecDeque::from(pages)));
        let requests: V2Requests = Arc::new(Mutex::new(Vec::new()));
        let captured = requests.clone();
        let app = Router::new().route(
            if positions {
                "/v2/positions"
            } else {
                "/v2/activity"
            },
            get(move |Query(query): Query<HashMap<String, String>>| {
                let pending = pending.clone();
                let captured = captured.clone();
                async move {
                    captured.lock().unwrap().push(query);
                    Json(
                        pending
                            .lock()
                            .unwrap()
                            .pop_front()
                            .expect("unexpected request"),
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (
            DataApiClient::new(format!("http://{address}")),
            requests,
            server,
        )
    }

    #[tokio::test]
    async fn cursor_cycles_are_rejected_independently_of_duplicate_pages() {
        for positions in [false, true] {
            let first = v2_record(positions, "1");
            let second = v2_record(positions, "2");
            assert_ne!(first, second);
            let (client, requests, server) = v2_mock(
                positions,
                vec![
                    v2_page(vec![first], Some("again")),
                    v2_page(vec![second], Some("again")),
                ],
            )
            .await;
            let error = if positions {
                fetch_bounded_positions(&client, PositionsQuery::for_user(V2_WALLET))
                    .await
                    .unwrap_err()
            } else {
                let mut query = ActivityQuery::for_user(V2_WALLET);
                query.activity_types = vec!["TRADE".to_string()];
                fetch_bounded_activity(&client, query).await.unwrap_err()
            };
            server.abort();
            assert_eq!(
                error.to_string(),
                if positions {
                    "Data API repeated a positions cursor"
                } else {
                    "Data API repeated an activity cursor"
                }
            );
            assert_eq!(requests.lock().unwrap().len(), 2);
        }
    }

    #[tokio::test]
    async fn positions_preserve_coverage_filters_and_original_payloads() {
        let mut open = v2_record(true, "1");
        open["current_size"] = serde_json::json!("0");
        open["archived"] = serde_json::json!(true);
        let mut redeemable = v2_record(true, "2");
        redeemable["status"] = serde_json::json!("REDEEMABLE");
        redeemable["redeemable"] = serde_json::json!(true);
        redeemable["current_value"] = serde_json::json!(0);
        let (client, requests, server) = v2_mock(
            true,
            vec![
                v2_page(vec![open.clone()], Some("second")),
                v2_page(Vec::new(), Some("third")),
                v2_page(vec![redeemable.clone()], None),
            ],
        )
        .await;
        let mut query = PositionsQuery::for_user(V2_WALLET);
        query.status = Some("OPEN".to_string());
        query.include_archived = Some(true);
        query.size_threshold = Some(Decimal::ZERO);
        let positions = fetch_bounded_positions(&client, query).await.unwrap();
        server.abort();
        assert_eq!(positions.len(), 2);
        let snapshot =
            account_position_snapshot_from_data_api(V2_WALLET, &positions[0], "poll").unwrap();
        assert_eq!(snapshot.size, Decimal::ZERO);
        assert_eq!(snapshot.current_value, None);
        assert_eq!(snapshot.cash_pnl, None);
        assert_eq!(snapshot.raw_payload, open);
        let losing =
            account_position_snapshot_from_data_api(V2_WALLET, &positions[1], "poll").unwrap();
        assert!(is_settled_zero_payout_position(&losing));
        assert_eq!(losing.raw_payload, redeemable);
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        for request in requests.iter() {
            let mut filters = request.clone();
            filters.remove("cursor");
            assert_eq!(filters, requests[0]);
            assert_eq!(request["status"], "OPEN");
            assert_eq!(request["include_archived"], "true");
            assert_eq!(request["filter_type"], "TOKENS");
            assert_eq!(request["filter_amount"], "0");
            assert!(!request.contains_key("offset"));
        }
    }

    #[tokio::test]
    async fn incomplete_position_evidence_cannot_become_a_valid_snapshot() {
        let mut invalid = Vec::new();
        for field in [
            "proxy_wallet",
            "condition_id",
            "token_id",
            "current_size",
            "redeemable",
            "status",
        ] {
            let mut row = v2_record(true, "1");
            row.as_object_mut().unwrap().remove(field);
            invalid.push(row);
        }
        for status in ["CLOSED", "UNKNOWN"] {
            let mut row = v2_record(true, "1");
            row["status"] = serde_json::json!(status);
            invalid.push(row);
        }
        let mut unvalued = v2_record(true, "1");
        unvalued["status"] = serde_json::json!("REDEEMABLE");
        unvalued["redeemable"] = serde_json::json!(true);
        invalid.push(unvalued);
        for row in invalid {
            let (client, _, server) = v2_mock(true, vec![v2_page(vec![row], None)]).await;
            let result =
                fetch_bounded_positions(&client, PositionsQuery::for_user(V2_WALLET)).await;
            server.abort();
            assert!(result.is_err());
        }
    }

    #[tokio::test]
    async fn incomplete_owned_activity_is_rejected_before_accounting() {
        for field in [
            "proxy_wallet",
            "condition_id",
            "token_id",
            "type",
            "timestamp",
            "transaction_hash",
            "size",
            "price",
            "side",
        ] {
            let mut row = v2_record(false, "1");
            row.as_object_mut().unwrap().remove(field);
            let (client, _, server) = v2_mock(false, vec![v2_page(vec![row], None)]).await;
            let mut query = ActivityQuery::for_user(V2_WALLET);
            query.activity_types = vec!["TRADE".to_string()];
            let result = fetch_bounded_activity(&client, query).await;
            server.abort();
            assert!(result.is_err(), "{field}");
        }
        let mut redemption = v2_record(false, "1");
        redemption["type"] = serde_json::json!("REDEEM");
        let (client, _, server) = v2_mock(false, vec![v2_page(vec![redemption], None)]).await;
        let mut query = ActivityQuery::for_user(V2_WALLET);
        query.activity_types = vec!["REDEEM".to_string()];
        let result = fetch_bounded_activity(&client, query).await;
        server.abort();
        assert_eq!(
            result.unwrap_err().to_string(),
            "Data API redemption is missing its payout"
        );
    }

    #[tokio::test]
    async fn activity_walk_preserves_filters_wallet_scope_and_trade_identity() {
        let mut foreign = v2_record(false, "2");
        foreign["proxy_wallet"] = serde_json::json!("0x2222222222222222222222222222222222222222");
        let raw = v2_record(false, "1");
        let (client, requests, server) = v2_mock(
            false,
            vec![
                v2_page(vec![foreign], Some("second")),
                v2_page(Vec::new(), Some("third")),
                v2_page(vec![raw.clone()], None),
            ],
        )
        .await;
        let mut query = ActivityQuery::for_user(V2_WALLET);
        query.activity_types = vec!["TRADE".to_string()];
        query.start = Some(1699999999);
        query.end = Some(1700000001);
        query.sort_by = Some("TIMESTAMP".to_string());
        query.sort_direction = Some("DESC".to_string());
        let activities = fetch_bounded_activity(&client, query).await.unwrap();
        server.abort();
        assert_eq!(activities.len(), 1);
        let legacy: DataApiActivity = serde_json::from_value(serde_json::json!({
            "proxyWallet": V2_WALLET, "conditionId": format!("0x{}", "1".repeat(64)),
            "asset": "1", "type": "TRADE", "timestamp": 1700000000,
            "transactionHash": format!("0x{}", "2".repeat(64)),
            "side": "BUY", "price": "0.4200", "size": "2.500"
        }))
        .unwrap();
        let before = account_trade_from_activity(V2_WALLET, &legacy, "poll").unwrap();
        let after = account_trade_from_activity(V2_WALLET, &activities[0], "poll").unwrap();
        assert_eq!(before.account_trade_id, after.account_trade_id);
        assert_eq!(before.notional, after.notional);
        let mut expected = raw;
        expected["normalizer_source"] = serde_json::json!("poll");
        assert_eq!(after.raw_payload, expected);
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        for request in requests.iter() {
            let mut filters = request.clone();
            filters.remove("cursor");
            assert_eq!(filters, requests[0]);
            assert_eq!(request["start"], "1699999999");
            assert_eq!(request["end"], "1700000001");
            assert_eq!(request["type"], "TRADE");
            assert!(!request.contains_key("offset"));
        }
    }

    #[test]
    fn websocket_trade_normalizes_to_account_trade() {
        let event = LiveVenueEvent {
            source: "user_ws".to_string(),
            event_type: "trade".to_string(),
            venue_event_id: Some("evt-1".to_string()),
            venue_order_id: Some("order-1".to_string()),
            venue_trade_id: Some("trade-1".to_string()),
            event_status: Some("MATCHED".to_string()),
            raw_payload: serde_json::json!({
                "asset_id": "token-1",
                "side": "SELL",
                "price": "0.42",
                "size": "3.5",
                "match_time": 1710000000,
                "transaction_hash": "0xabc"
            }),
        };

        let trade = account_trade_from_live_event("0xABC", &event).unwrap();

        assert_eq!(trade.account_address, "0xabc");
        assert_eq!(trade.token_id, "token-1");
        assert_eq!(trade.side, "sell");
        assert_eq!(trade.price, dec!(0.42));
        assert_eq!(trade.size, dec!(3.5));
        assert_eq!(trade.notional, dec!(1.470));
        assert_eq!(trade.source, "user_ws");
    }

    #[test]
    fn websocket_maker_order_fields_are_supported() {
        let event = LiveVenueEvent {
            source: "user_ws".to_string(),
            event_type: "trade".to_string(),
            venue_event_id: None,
            venue_order_id: None,
            venue_trade_id: Some("trade-2".to_string()),
            event_status: Some("MATCHED".to_string()),
            raw_payload: serde_json::json!({
                "maker_orders": [{
                    "asset_id": "token-2",
                    "side": "BUY",
                    "price": "0.55",
                    "matched_amount": "2"
                }],
                "timestamp": 1710000000000i64
            }),
        };

        let trade = account_trade_from_live_event("0xabc", &event).unwrap();

        assert_eq!(trade.token_id, "token-2");
        assert_eq!(trade.side, "buy");
        assert_eq!(trade.price, dec!(0.55));
        assert_eq!(trade.size, dec!(2));
    }

    #[test]
    fn positive_redeem_activity_normalizes_to_exact_live_redemption_evidence() {
        let activity: DataApiActivity = serde_json::from_value(serde_json::json!({
            "proxyWallet": "0x74d0da822ba46c7325bb78e74c915976e76159af",
            "type": "REDEEM",
            "size": "5",
            "usdcSize": "5",
            "timestamp": 1786677774,
            "transactionHash": "0x072aa67fafa8381f5bd25c3092f2146b3e6e1c6717ce71599bee3352a93e3da4",
            "asset": "64891112840096581114786599417318199598343837807127888883355968643722878718210",
            "conditionId": "0x21582805dbfc8aea9dc1cbbe7171f6a60c477726681588c98a97410d4f194fec"
        }))
        .unwrap();

        let evidence = live_redemption_from_activity(
            "0x74D0dA822ba46c7325bB78E74C915976e76159af",
            &activity,
            "poll",
        )
        .unwrap()
        .unwrap();

        assert_eq!(evidence.redeemed_size, dec!(5));
        assert_eq!(evidence.payout_usd, dec!(5));
        assert_eq!(
            evidence.transaction_hash,
            "0x072aa67fafa8381f5bd25c3092f2146b3e6e1c6717ce71599bee3352a93e3da4"
        );
        assert_eq!(evidence.raw_payload["normalizer_source"], "poll");
    }

    #[test]
    fn zero_redeem_is_ignored_and_positive_redeem_requires_exact_wallet_and_payout() {
        let zero: DataApiActivity = serde_json::from_value(serde_json::json!({
            "proxyWallet": "0xabc",
            "type": "REDEEM",
            "size": 0,
            "usdcSize": 0,
            "timestamp": 1786677975,
            "transactionHash": "0x05d2c9eda77f7e4aa2f395b7577c6745d705af9f374951a74f0b699692e3ac2d"
        }))
        .unwrap();
        assert!(live_redemption_from_activity("0xabc", &zero, "poll")
            .unwrap()
            .is_none());

        let mismatched: DataApiActivity = serde_json::from_value(serde_json::json!({
            "proxyWallet": "0x0000000000000000000000000000000000000000",
            "type": "REDEEM",
            "size": "5",
            "usdcSize": "4.99",
            "timestamp": 1786677774,
            "transactionHash": "0x072aa67fafa8381f5bd25c3092f2146b3e6e1c6717ce71599bee3352a93e3da4",
            "asset": "1",
            "conditionId": "0x21582805dbfc8aea9dc1cbbe7171f6a60c477726681588c98a97410d4f194fec"
        }))
        .unwrap();
        assert!(live_redemption_from_activity(
            "0x74d0da822ba46c7325bb78e74c915976e76159af",
            &mismatched,
            "poll"
        )
        .is_err());
    }

    #[test]
    fn legacy_account_reconcile_request_deserializes_without_scope() {
        let request: AccountReconcileRequest = serde_json::from_value(serde_json::json!({
            "account_address": "0xabc",
            "lookback_hours": 1,
            "dry_run": true
        }))
        .unwrap();

        assert_eq!(request.process_id, None);
        assert_eq!(request.account_ref, None);
        assert_eq!(request.credential_account_fingerprint_sha256, None);
    }

    #[test]
    fn process_trade_linkage_requires_explicit_owned_venue_order_identity() {
        let activity: DataApiActivity = serde_json::from_value(serde_json::json!({
            "type": "TRADE",
            "timestamp": 1710000000,
            "conditionId": "market-1",
            "asset": "token-1",
            "side": "BUY",
            "price": "0.40",
            "size": "2",
            "transactionHash": "0xtrade",
            "orderId": "venue-owned"
        }))
        .unwrap();
        let owned_trade = account_trade_from_activity("0xabc", &activity, "poll").unwrap();
        assert_eq!(owned_trade.venue_order_id.as_deref(), Some("venue-owned"));

        let mut same_token_without_order_identity = owned_trade.clone();
        same_token_without_order_identity.account_trade_id = Uuid::new_v4();
        same_token_without_order_identity.venue_order_id = None;
        let mut trades = vec![owned_trade, same_token_without_order_identity];
        let owned_orders =
            HashMap::from([("venue-owned".to_string(), "persisted-order".to_string())]);

        let unmatched = link_process_owned_trades(&mut trades, &owned_orders, &[]);

        assert_eq!(unmatched, 1);
        assert_eq!(
            trades[0].linked_order_id.as_deref(),
            Some("persisted-order")
        );
        assert_eq!(trades.len(), 1);
    }

    #[test]
    fn unowned_buy_and_sell_are_excluded_even_when_token_and_size_match() {
        for side in ["BUY", "SELL"] {
            let activity: DataApiActivity = serde_json::from_value(serde_json::json!({
                "type": "TRADE", "timestamp": 1710000000, "asset": "token-1",
                "side": side, "price": "0.40", "size": "2", "orderId": "foreign-order"
            }))
            .unwrap();
            let mut trades = vec![account_trade_from_activity("0xabc", &activity, "poll").unwrap()];
            let owned =
                HashMap::from([("local-venue-order".to_string(), "local-order".to_string())]);
            assert_eq!(link_process_owned_trades(&mut trades, &owned, &[]), 1);
            assert!(trades.is_empty());
        }
    }

    #[test]
    fn process_trade_linkage_uses_unique_exact_account_fill_transaction_evidence() {
        let transaction_hash = format!("0x{}", "a".repeat(64));
        let activity: DataApiActivity = serde_json::from_value(serde_json::json!({
            "type": "TRADE",
            "timestamp": 1710000000,
            "conditionId": "market-1",
            "asset": "token-1",
            "side": "BUY",
            "price": "0.40",
            "size": "2",
            "transactionHash": transaction_hash
        }))
        .unwrap();
        let trade = account_trade_from_activity("0xabc", &activity, "poll").unwrap();
        assert_eq!(trade.venue_order_id, None);
        let exact = AccountLiveFillEvidence {
            transaction_hash: transaction_hash.clone(),
            order_id: "persisted-order".to_string(),
            token_id: "token-1".to_string(),
            side: "buy".to_string(),
            price: Decimal::new(40, 2),
            size: Decimal::new(2, 0),
        };

        let mut uniquely_owned = vec![trade.clone()];
        assert_eq!(
            link_process_owned_trades(
                &mut uniquely_owned,
                &HashMap::new(),
                std::slice::from_ref(&exact),
            ),
            0
        );
        assert_eq!(
            uniquely_owned[0].linked_order_id.as_deref(),
            Some("persisted-order")
        );

        let mut conflicting = exact;
        conflicting.order_id = "different-order".to_string();
        let mut ambiguous = vec![trade];
        assert_eq!(
            link_process_owned_trades(
                &mut ambiguous,
                &HashMap::new(),
                &[
                    AccountLiveFillEvidence {
                        order_id: "persisted-order".to_string(),
                        ..conflicting.clone()
                    },
                    conflicting,
                ],
            ),
            1
        );
        assert!(ambiguous.is_empty());
    }

    #[test]
    fn process_trade_linkage_tolerates_data_api_precision_when_disambiguating() {
        let transaction_hash = format!("0x{}", "b".repeat(64));
        let activity: DataApiActivity = serde_json::from_value(serde_json::json!({
            "type": "TRADE",
            "timestamp": 1710000000,
            "conditionId": "market-1",
            "asset": "token-1",
            "side": "BUY",
            "price": "0.40000000",
            "size": "2.000000",
            "transactionHash": transaction_hash
        }))
        .unwrap();
        let mut trades = vec![account_trade_from_activity("0xabc", &activity, "poll").unwrap()];
        let candidates = vec![
            AccountLiveFillEvidence {
                transaction_hash: transaction_hash.clone(),
                order_id: "owned-near".to_string(),
                token_id: "token-1".to_string(),
                side: "buy".to_string(),
                price: dec!(0.400000009),
                size: dec!(2.0000009),
            },
            AccountLiveFillEvidence {
                transaction_hash,
                order_id: "owned-far".to_string(),
                token_id: "token-1".to_string(),
                side: "buy".to_string(),
                price: dec!(0.41),
                size: dec!(2.1),
            },
        ];

        assert_eq!(
            link_process_owned_trades(&mut trades, &HashMap::new(), &candidates),
            0
        );
        assert_eq!(trades[0].linked_order_id.as_deref(), Some("owned-near"));
    }

    #[test]
    fn zero_payout_losing_redemption_is_valid_normalized_evidence() {
        let account = "0x1111111111111111111111111111111111111111";
        let activity: DataApiActivity = serde_json::from_value(serde_json::json!({
            "type": "REDEEM",
            "timestamp": 1710000000,
            "conditionId": format!("0x{}", "c".repeat(64)),
            "asset": "12345",
            "size": "2.5",
            "usdcSize": "0",
            "proxyWallet": account,
            "transactionHash": format!("0x{}", "d".repeat(64))
        }))
        .unwrap();

        let evidence = live_redemption_from_activity(account, &activity, "poll")
            .unwrap()
            .unwrap();
        assert_eq!(evidence.redeemed_size, dec!(2.5));
        assert_eq!(evidence.payout_usd, Decimal::ZERO);
    }

    #[test]
    fn process_order_ownership_chunks_are_store_bounded_and_conflicts_fail_closed() {
        let venue_order_ids = (0..1_201)
            .map(|index| format!("venue-{index}"))
            .collect::<Vec<_>>();
        assert_eq!(
            venue_order_ids
                .chunks(DATA_API_RECONCILIATION_PAGE_SIZE)
                .map(|chunk| chunk.len())
                .collect::<Vec<_>>(),
            vec![500, 500, 201]
        );

        let mut merged = HashMap::new();
        merge_owned_order_evidence(
            &mut merged,
            HashMap::from([("venue-1".to_string(), "local-1".to_string())]),
        )
        .unwrap();
        merge_owned_order_evidence(
            &mut merged,
            HashMap::from([("venue-1".to_string(), "local-1".to_string())]),
        )
        .unwrap();
        assert!(merge_owned_order_evidence(
            &mut merged,
            HashMap::from([("venue-1".to_string(), "local-other".to_string())]),
        )
        .is_err());
    }

    #[test]
    fn account_reference_is_trimmed_bounded_and_nonblank() {
        assert_eq!(
            normalize_account_ref(Some("  polymarket-primary  ")).unwrap(),
            Some("polymarket-primary".to_string())
        );
        assert!(normalize_account_ref(Some("   ")).is_err());
        assert!(normalize_account_ref(Some(&"x".repeat(129))).is_err());
        assert!(is_sha256_hex(&"a".repeat(64)));
        assert!(!is_sha256_hex(&"z".repeat(64)));
    }

    fn account_position(token_id: &str, size: Decimal) -> AccountPositionSnapshot {
        AccountPositionSnapshot {
            snapshot_id: Uuid::new_v4(),
            account_address: "0xabc".to_string(),
            token_id: token_id.to_string(),
            market_id: Some("market-1".to_string()),
            size,
            avg_price: None,
            current_price: None,
            current_value: None,
            cash_pnl: None,
            percent_pnl: None,
            snapshot_at: Utc::now(),
            source: "poll".to_string(),
            raw_payload: serde_json::json!({}),
        }
    }

    fn accounting_proof(
        expected_sizes: &HashMap<String, Decimal>,
        positions: &[AccountPositionSnapshot],
        unmatched_trades: u64,
        unsettled: &[(String, Decimal)],
    ) -> (
        ProcessAccountingProof,
        Vec<AccountPositionMismatch>,
        Vec<AccountPositionTransition>,
    ) {
        let checked_at = Utc::now();
        let expected = expected_sizes
            .iter()
            .map(|(token_id, size)| {
                (
                    token_id.clone(),
                    LiveAccountPositionEvidence {
                        size: *size,
                        credited_zero_payout_size: Decimal::ZERO,
                        oldest_fill_at: checked_at - chrono::Duration::minutes(2),
                        market_window_end: checked_at + chrono::Duration::minutes(3),
                    },
                )
            })
            .collect();
        process_accounting_proof(
            &expected,
            positions,
            unmatched_trades,
            unsettled,
            checked_at,
        )
        .unwrap()
    }

    #[test]
    fn clean_account_baseline_proves_process_accounting() {
        let (proof, mismatches, transitions) = accounting_proof(&HashMap::new(), &[], 0, &[]);

        assert_eq!(proof.status, "proven");
        assert_eq!(proof.reason, "clean_account_baseline");
        assert!(mismatches.is_empty());
        assert!(transitions.is_empty());
    }

    #[test]
    fn exact_process_fill_position_proves_process_accounting() {
        let process_positions = HashMap::from([("token-1".to_string(), dec!(2.5))]);
        let positions = vec![account_position("token-1", dec!(2.5))];

        let (proof, mismatches, _) = accounting_proof(&process_positions, &positions, 0, &[]);

        assert_eq!(proof.status, "proven");
        assert_eq!(proof.reason, "account_positions_cover_local_live_fills");
        assert!(mismatches.is_empty());
    }

    #[test]
    fn rounded_data_api_position_within_resolution_proves_accounting() {
        let process_positions = HashMap::from([("token-1".to_string(), dec!(5.287355))]);
        let positions = vec![account_position("token-1", dec!(5.2873))];

        let (proof, mismatches, _) = accounting_proof(&process_positions, &positions, 0, &[]);

        assert_eq!(proof.status, "proven");
        assert!(mismatches.is_empty());
    }

    #[test]
    fn data_api_position_difference_above_resolution_fails_closed() {
        let process_positions = HashMap::from([("token-1".to_string(), dec!(5.287401))]);
        let positions = vec![account_position("token-1", dec!(5.2873))];

        let (proof, mismatches, _) = accounting_proof(&process_positions, &positions, 0, &[]);

        assert_eq!(proof.status, "unproven");
        assert_eq!(mismatches[0].mismatch_type, "position_size_mismatch");
        assert_eq!(mismatches[0].delta_size, dec!(-0.000101));
    }

    #[test]
    fn recent_owned_fill_waiting_for_position_publication_is_entry_safe() {
        let checked_at = Utc::now();
        let expected = HashMap::from([(
            "token-1".to_string(),
            LiveAccountPositionEvidence {
                size: dec!(5.182922),
                credited_zero_payout_size: Decimal::ZERO,
                oldest_fill_at: checked_at - chrono::Duration::seconds(30),
                market_window_end: checked_at + chrono::Duration::minutes(4),
            },
        )]);

        let (proof, mismatches, transitions) =
            process_accounting_proof(&expected, &[], 0, &[], checked_at).unwrap();

        assert_eq!(proof.status, "pending");
        assert!(mismatches.is_empty());
        assert_eq!(
            transitions[0].transition_type,
            "pending_position_visibility"
        );
    }

    #[test]
    fn unpublished_position_after_grace_fails_closed() {
        let checked_at = Utc::now();
        let expected = HashMap::from([(
            "token-1".to_string(),
            LiveAccountPositionEvidence {
                size: dec!(5),
                credited_zero_payout_size: Decimal::ZERO,
                oldest_fill_at: checked_at - chrono::Duration::seconds(61),
                market_window_end: checked_at + chrono::Duration::minutes(3),
            },
        )]);

        let (proof, mismatches, transitions) =
            process_accounting_proof(&expected, &[], 0, &[], checked_at).unwrap();

        assert_eq!(proof.status, "unproven");
        assert_eq!(mismatches[0].mismatch_type, "missing_account_position");
        assert!(transitions.is_empty());
    }

    #[test]
    fn implausibly_future_fill_cannot_open_publication_grace() {
        let checked_at = Utc::now();
        let expected = HashMap::from([(
            "token-1".to_string(),
            LiveAccountPositionEvidence {
                size: dec!(5),
                credited_zero_payout_size: Decimal::ZERO,
                oldest_fill_at: checked_at
                    + LIVE_EXTERNAL_EVENT_CLOCK_SKEW
                    + chrono::Duration::microseconds(1),
                market_window_end: checked_at + chrono::Duration::minutes(4),
            },
        )]);

        let (proof, mismatches, transitions) =
            process_accounting_proof(&expected, &[], 0, &[], checked_at).unwrap();

        assert_eq!(proof.status, "unproven");
        assert_eq!(mismatches[0].mismatch_type, "missing_account_position");
        assert!(transitions.is_empty());
    }

    #[test]
    fn ended_market_waiting_for_settlement_credit_is_entry_safe_but_pending() {
        let checked_at = Utc::now();
        let expected = HashMap::from([(
            "token-1".to_string(),
            LiveAccountPositionEvidence {
                size: dec!(5),
                credited_zero_payout_size: Decimal::ZERO,
                oldest_fill_at: checked_at - chrono::Duration::minutes(8),
                market_window_end: checked_at - chrono::Duration::seconds(1),
            },
        )]);

        let (proof, mismatches, transitions) =
            process_accounting_proof(&expected, &[], 0, &[], checked_at).unwrap();

        assert_eq!(proof.status, "pending");
        assert_eq!(proof.realized_pnl, "pending_settlement_ledger");
        assert!(mismatches.is_empty());
        assert_eq!(transitions[0].transition_type, "pending_settlement_credit");
    }

    #[test]
    fn nonzero_size_conflict_stays_blocking_during_publication_grace() {
        let checked_at = Utc::now();
        let expected = HashMap::from([(
            "token-1".to_string(),
            LiveAccountPositionEvidence {
                size: dec!(5),
                credited_zero_payout_size: Decimal::ZERO,
                oldest_fill_at: checked_at - chrono::Duration::seconds(10),
                market_window_end: checked_at + chrono::Duration::minutes(4),
            },
        )]);
        let positions = vec![account_position("token-1", dec!(4.5))];

        let (proof, mismatches, transitions) =
            process_accounting_proof(&expected, &positions, 0, &[], checked_at).unwrap();

        assert_eq!(proof.status, "unproven");
        assert_eq!(mismatches[0].mismatch_type, "position_size_mismatch");
        assert!(transitions.is_empty());
    }

    #[test]
    fn redeemable_zero_value_losing_token_is_not_open_wallet_custody() {
        let mut losing_position = account_position("losing-token", dec!(5));
        losing_position.current_value = Some(Decimal::ZERO);
        losing_position.raw_payload = serde_json::json!({
            "size": "5",
            "currentValue": "0",
            "redeemable": true
        });

        let (proof, mismatches, _) = accounting_proof(&HashMap::new(), &[losing_position], 0, &[]);

        assert_eq!(proof.status, "proven");
        assert!(mismatches.is_empty());
    }

    #[test]
    fn credited_zero_payout_residual_with_venue_dust_is_not_foreign() {
        let checked_at = Utc::now();
        let expected = HashMap::from([(
            "losing-token".to_string(),
            LiveAccountPositionEvidence {
                size: Decimal::ZERO,
                credited_zero_payout_size: dec!(5),
                oldest_fill_at: checked_at - chrono::Duration::minutes(10),
                market_window_end: checked_at - chrono::Duration::minutes(5),
            },
        )]);
        let mut losing_position = account_position("losing-token", dec!(5));
        losing_position.current_value = Some(dec!(0.0025));
        losing_position.raw_payload = serde_json::json!({
            "size": "5",
            "currentValue": "0.0025",
            "redeemable": true
        });

        let (proof, mismatches, transitions) =
            process_accounting_proof(&expected, &[losing_position], 0, &[], checked_at).unwrap();

        assert_eq!(proof.status, "proven");
        assert!(mismatches.is_empty());
        assert!(transitions.is_empty());
    }

    #[test]
    fn balance_above_local_zero_payout_residual_does_not_block() {
        let checked_at = Utc::now();
        let expected = HashMap::from([(
            "losing-token".to_string(),
            LiveAccountPositionEvidence {
                size: Decimal::ZERO,
                credited_zero_payout_size: dec!(5),
                oldest_fill_at: checked_at - chrono::Duration::minutes(10),
                market_window_end: checked_at - chrono::Duration::minutes(5),
            },
        )]);
        let position = account_position("losing-token", dec!(6));

        let (proof, mismatches, _) =
            process_accounting_proof(&expected, &[position], 0, &[], checked_at).unwrap();

        assert_eq!(proof.status, "proven");
        assert!(mismatches.is_empty());
    }

    #[test]
    fn unresolved_fill_settlement_coverage_prevents_realized_pnl_proof() {
        let (proof, mismatches, transitions) = accounting_proof(
            &HashMap::new(),
            &[],
            0,
            &[("losing-token".to_string(), dec!(2.5))],
        );

        assert_eq!(proof.status, "pending");
        assert_eq!(proof.realized_pnl, "pending_settlement_ledger");
        assert!(mismatches.is_empty());
        assert_eq!(transitions[0].transition_type, "pending_settlement_credit");
    }

    #[test]
    fn foreign_positions_do_not_block_local_accounting() {
        let foreign = vec![account_position("foreign-token", dec!(1))];
        let (foreign_proof, mismatches, _) = accounting_proof(&HashMap::new(), &foreign, 0, &[]);
        assert_eq!(foreign_proof.status, "proven");
        assert!(mismatches.is_empty());

        let (trade_proof, _, _) = accounting_proof(&HashMap::new(), &[], 1, &[]);
        assert_eq!(trade_proof.status, "unproven");
        assert_eq!(trade_proof.reason, "unmatched_account_trades");
    }

    #[test]
    fn shared_token_surplus_covers_local_fills_without_claiming_foreign_fills() {
        let local = HashMap::from([("token-1".to_string(), dec!(2.5))]);
        let positions = vec![
            account_position("token-1", dec!(12.5)),
            account_position("foreign-token", dec!(8)),
        ];
        let (proof, mismatches, transitions) = accounting_proof(&local, &positions, 0, &[]);
        assert_eq!(proof.status, "proven");
        assert!(mismatches.is_empty());
        assert!(transitions.is_empty());
        assert_eq!(local["token-1"], dec!(2.5));
    }

    #[test]
    fn process_position_size_mismatch_fails_closed() {
        let process_positions = HashMap::from([("token-1".to_string(), dec!(2.5))]);
        let positions = vec![account_position("token-1", dec!(2))];

        let (proof, mismatches, _) = accounting_proof(&process_positions, &positions, 0, &[]);

        assert_eq!(proof.status, "unproven");
        assert_eq!(mismatches[0].mismatch_type, "position_size_mismatch");
        assert_eq!(mismatches[0].delta_size, dec!(-0.5));
    }

    #[test]
    fn bounded_data_api_pages_stop_on_partial_and_reject_repetition_or_overflow() {
        let mut rows = Vec::new();
        let mut seen = HashSet::new();
        let full_page = (0..DATA_API_RECONCILIATION_PAGE_SIZE)
            .map(|index| serde_json::json!({"row": index}))
            .collect::<Vec<_>>();
        assert!(
            append_bounded_data_api_page(&mut rows, &mut seen, full_page.clone(), "test").unwrap()
        );
        assert_eq!(rows.len(), DATA_API_RECONCILIATION_PAGE_SIZE);

        let mut repeated_rows = Vec::new();
        let mut repeated_seen = HashSet::new();
        append_bounded_data_api_page(
            &mut repeated_rows,
            &mut repeated_seen,
            full_page.clone(),
            "test",
        )
        .unwrap();
        assert!(append_bounded_data_api_page(
            &mut repeated_rows,
            &mut repeated_seen,
            full_page,
            "test"
        )
        .is_err());

        let mut partial_rows = Vec::new();
        let mut partial_seen = HashSet::new();
        assert!(!append_bounded_data_api_page(
            &mut partial_rows,
            &mut partial_seen,
            vec![serde_json::json!({"row": 1})],
            "test"
        )
        .unwrap());

        let mut full_rows = (0..MAX_DATA_API_RECONCILIATION_ROWS)
            .map(|index| serde_json::json!({"existing": index}))
            .collect::<Vec<_>>();
        let mut overflow_seen = HashSet::new();
        assert!(append_bounded_data_api_page(
            &mut full_rows,
            &mut overflow_seen,
            vec![serde_json::json!({"overflow": true})],
            "test"
        )
        .is_err());
    }
}
