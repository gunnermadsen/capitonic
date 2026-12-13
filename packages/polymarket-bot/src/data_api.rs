use std::{sync::Arc, time::Duration};

use anyhow::{ensure, Context, Result};
use reqwest::{header::RETRY_AFTER, Client, StatusCode, Url};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use tokio::{sync::Mutex, time::Instant};

use crate::models::{DataApiActivity, DataApiPosition};

const MAX_RATE_LIMIT_RETRIES: u32 = 4;
const MAX_RATE_LIMIT_DELAY: Duration = Duration::from_secs(10);
const MIN_REQUEST_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Debug, Deserialize)]
#[serde(bound(deserialize = "T: Deserialize<'de>"))]
pub struct DataApiPage<T> {
    // Explicit null is allowed; a missing field is a malformed response.
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub data: Option<Vec<T>>,
    pub pagination: DataApiPagination,
}

#[derive(Debug, Deserialize)]
pub struct DataApiPagination {
    pub has_more: bool,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone)]
pub struct DataApiClient {
    http: Client,
    base_url: String,
    next_request_at: Arc<Mutex<Instant>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PositionsQuery {
    pub user: String,
    #[serde(default)]
    pub markets: Vec<String>,
    #[serde(default)]
    pub event_ids: Vec<i64>,
    pub size_threshold: Option<Decimal>,
    pub status: Option<String>,
    pub include_archived: Option<bool>,
    pub limit: Option<usize>,
    pub cursor: Option<String>,
    pub sort_by: Option<String>,
    pub sort_direction: Option<String>,
    pub title: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ActivityQuery {
    pub user: String,
    pub limit: Option<usize>,
    pub cursor: Option<String>,
    #[serde(default)]
    pub markets: Vec<String>,
    #[serde(default)]
    pub event_ids: Vec<i64>,
    #[serde(default)]
    pub activity_types: Vec<String>,
    pub start: Option<i64>,
    pub end: Option<i64>,
    pub sort_by: Option<String>,
    pub sort_direction: Option<String>,
    pub side: Option<String>,
}

impl DataApiClient {
    pub fn new(base_url: impl Into<String>) -> Self {
        let http = Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap_or_else(|_| Client::new());
        Self {
            http,
            base_url: base_url.into().trim_end_matches('/').to_string(),
            next_request_at: Arc::new(Mutex::new(Instant::now())),
        }
    }

    pub async fn fetch_positions(
        &self,
        query: &PositionsQuery,
    ) -> Result<DataApiPage<DataApiPosition>> {
        let page = self
            .fetch_endpoint::<serde_json::Value>("v2/positions", positions_params(query))
            .await?;
        let data = page
            .data
            .unwrap_or_default()
            .into_iter()
            .map(|raw| {
                let mut row: DataApiPosition = serde_json::from_value(raw.clone())?;
                row.upstream_payload = Some(raw);
                Ok(row)
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(DataApiPage {
            data: Some(data),
            pagination: page.pagination,
        })
    }

    pub async fn fetch_activity(
        &self,
        query: &ActivityQuery,
    ) -> Result<DataApiPage<DataApiActivity>> {
        let page = self
            .fetch_endpoint::<serde_json::Value>("v2/activity", activity_params(query))
            .await?;
        let data = page
            .data
            .unwrap_or_default()
            .into_iter()
            .map(|raw| {
                let mut row: DataApiActivity = serde_json::from_value(raw.clone())?;
                row.upstream_payload = Some(raw);
                Ok(row)
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(DataApiPage {
            data: Some(data),
            pagination: page.pagination,
        })
    }

    async fn fetch_endpoint<T>(
        &self,
        path: &str,
        params: Vec<(String, String)>,
    ) -> Result<DataApiPage<T>>
    where
        T: serde::de::DeserializeOwned,
    {
        let url = Url::parse(&format!("{}/{}", self.base_url, path))
            .with_context(|| format!("invalid Polymarket Data API {path} URL"))?;
        let mut rate_limit_retries = 0u32;
        loop {
            self.wait_for_request_slot().await;
            let response = self
                .http
                .get(url.clone())
                .query(&params)
                .send()
                .await
                .with_context(|| format!("failed to request Polymarket {path}"))?;
            if response.status() == StatusCode::TOO_MANY_REQUESTS
                && rate_limit_retries < MAX_RATE_LIMIT_RETRIES
            {
                let delay = rate_limit_retry_delay(&response, rate_limit_retries);
                rate_limit_retries = rate_limit_retries.saturating_add(1);
                self.defer_requests(delay).await;
                continue;
            }
            let page = response
                .error_for_status()
                .with_context(|| format!("Polymarket {path} response was not successful"))?
                .json::<DataApiPage<T>>()
                .await
                .with_context(|| format!("failed to decode Polymarket {path}"))?;
            ensure!(
                page.pagination.has_more == page.pagination.next_cursor.is_some()
                    && page
                        .pagination
                        .next_cursor
                        .as_ref()
                        .is_none_or(|cursor| !cursor.trim().is_empty())
                    && (page.data.is_some() || !page.pagination.has_more),
                "Polymarket {path} returned inconsistent pagination"
            );
            return Ok(page);
        }
    }

    async fn wait_for_request_slot(&self) {
        let mut next_request_at = self.next_request_at.lock().await;
        let now = Instant::now();
        if *next_request_at > now {
            tokio::time::sleep_until(*next_request_at).await;
        }
        *next_request_at = Instant::now() + MIN_REQUEST_INTERVAL;
    }

    async fn defer_requests(&self, delay: Duration) {
        let mut next_request_at = self.next_request_at.lock().await;
        let deferred_until = Instant::now() + delay;
        if *next_request_at < deferred_until {
            *next_request_at = deferred_until;
        }
    }
}

fn rate_limit_retry_delay(response: &reqwest::Response, retry_index: u32) -> Duration {
    response
        .headers()
        .get(RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .map(Duration::from_secs)
        .unwrap_or_else(|| Duration::from_secs(1u64 << retry_index.min(3)))
        .min(MAX_RATE_LIMIT_DELAY)
}

impl PositionsQuery {
    pub fn for_user(user: impl Into<String>) -> Self {
        Self {
            user: user.into(),
            ..Self::default()
        }
    }
}

impl ActivityQuery {
    pub fn for_user(user: impl Into<String>) -> Self {
        Self {
            user: user.into(),
            ..Self::default()
        }
    }
}

fn positions_params(query: &PositionsQuery) -> Vec<(String, String)> {
    let mut params = vec![("user".to_string(), query.user.clone())];
    push_csv(&mut params, "condition", &query.markets);
    push_csv(&mut params, "event_id", &query.event_ids);
    if query.size_threshold.is_some() {
        params.push(("filter_type".to_string(), "TOKENS".to_string()));
        push_decimal(&mut params, "filter_amount", query.size_threshold);
    }
    push_string(&mut params, "status", query.status.as_deref());
    push_bool(&mut params, "include_archived", query.include_archived);
    push_usize(&mut params, "limit", query.limit);
    push_string(&mut params, "cursor", query.cursor.as_deref());
    push_string(&mut params, "sortBy", query.sort_by.as_deref());
    push_string(
        &mut params,
        "sortDirection",
        query.sort_direction.as_deref(),
    );
    push_string(&mut params, "title", query.title.as_deref());
    params
}

fn activity_params(query: &ActivityQuery) -> Vec<(String, String)> {
    let mut params = vec![("user".to_string(), query.user.clone())];
    push_usize(&mut params, "limit", query.limit);
    push_string(&mut params, "cursor", query.cursor.as_deref());
    push_csv(&mut params, "condition", &query.markets);
    push_csv(&mut params, "event_id", &query.event_ids);
    push_csv(&mut params, "type", &query.activity_types);
    push_i64(&mut params, "start", query.start);
    push_i64(&mut params, "end", query.end);
    push_string(&mut params, "sortBy", query.sort_by.as_deref());
    push_string(
        &mut params,
        "sortDirection",
        query.sort_direction.as_deref(),
    );
    push_string(&mut params, "side", query.side.as_deref());
    params
}

fn push_string(params: &mut Vec<(String, String)>, key: &str, value: Option<&str>) {
    if let Some(value) = value.filter(|value| !value.trim().is_empty()) {
        params.push((key.to_string(), value.to_string()));
    }
}

fn push_usize(params: &mut Vec<(String, String)>, key: &str, value: Option<usize>) {
    if let Some(value) = value {
        params.push((key.to_string(), value.to_string()));
    }
}

fn push_i64(params: &mut Vec<(String, String)>, key: &str, value: Option<i64>) {
    if let Some(value) = value {
        params.push((key.to_string(), value.to_string()));
    }
}

fn push_bool(params: &mut Vec<(String, String)>, key: &str, value: Option<bool>) {
    if let Some(value) = value {
        params.push((key.to_string(), value.to_string()));
    }
}

fn push_decimal(params: &mut Vec<(String, String)>, key: &str, value: Option<Decimal>) {
    if let Some(value) = value {
        params.push((key.to_string(), value.normalize().to_string()));
    }
}

fn push_csv<T>(params: &mut Vec<(String, String)>, key: &str, values: &[T])
where
    T: ToString,
{
    if values.is_empty() {
        return;
    }
    params.push((
        key.to_string(),
        values
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(","),
    ));
}

#[cfg(test)]
mod tests {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    use axum::{
        extract::State,
        http::{header::RETRY_AFTER, StatusCode},
        response::{IntoResponse, Response},
        routing::get,
        Router,
    };
    use rust_decimal_macros::dec;

    use super::*;

    const EMPTY_PAGE: &str = r#"{"data":[],"pagination":{"has_more":false,"next_cursor":null}}"#;

    #[test]
    fn page_requires_data_and_explicit_pagination() {
        for data in ["[]", "null"] {
            let body = format!(
                r#"{{"data":{data},"pagination":{{"has_more":false,"next_cursor":null}}}}"#
            );
            let page: DataApiPage<serde_json::Value> = serde_json::from_str(&body).unwrap();
            assert!(page.data.unwrap_or_default().is_empty());
        }
        for body in [
            r#"[]"#,
            r#"{"pagination":{"has_more":false,"next_cursor":null}}"#,
            r#"{"data":[]}"#,
            r#"{"data":[],"pagination":{"has_more":false}}"#,
        ] {
            assert!(serde_json::from_str::<DataApiPage<serde_json::Value>>(body).is_err());
        }
    }

    #[test]
    fn positions_params_include_only_set_values_and_csv_lists() {
        let mut query = PositionsQuery::for_user("0xabc");
        query.markets = vec!["0xmarket1".to_string(), "0xmarket2".to_string()];
        query.event_ids = vec![10, 20];
        query.limit = Some(50);
        query.size_threshold = Some(dec!(0.25));

        assert_eq!(
            positions_params(&query),
            vec![
                ("user".to_string(), "0xabc".to_string()),
                ("condition".to_string(), "0xmarket1,0xmarket2".to_string()),
                ("event_id".to_string(), "10,20".to_string()),
                ("filter_type".to_string(), "TOKENS".to_string()),
                ("filter_amount".to_string(), "0.25".to_string()),
                ("limit".to_string(), "50".to_string()),
            ]
        );
    }

    #[test]
    fn position_deserializes_decimal_numbers_strings_and_extra_fields() {
        let position: DataApiPosition = serde_json::from_value(serde_json::json!({
            "proxyWallet": "0xabc",
            "size": "12.50",
            "currentValue": 4.2,
            "unexpectedField": "kept"
        }))
        .unwrap();

        assert_eq!(position.size, Some(dec!(12.50)));
        assert_eq!(position.current_value, Some(dec!(4.2)));
        assert_eq!(
            position.extra.get("unexpectedField"),
            Some(&serde_json::Value::String("kept".to_string()))
        );
    }

    #[tokio::test]
    async fn data_api_retries_a_bounded_rate_limit_response() {
        async fn positions(State(attempts): State<Arc<AtomicUsize>>) -> Response {
            if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                return (StatusCode::TOO_MANY_REQUESTS, [(RETRY_AFTER, "0")], "[]").into_response();
            }
            (StatusCode::OK, EMPTY_PAGE).into_response()
        }

        let attempts = Arc::new(AtomicUsize::new(0));
        let app = Router::new()
            .route("/v2/positions", get(positions))
            .with_state(attempts.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let client = DataApiClient::new(format!("http://{address}"));
        let positions = client
            .fetch_positions(&PositionsQuery::for_user("0xabc"))
            .await
            .unwrap();

        assert!(positions.data.unwrap().is_empty());
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        server.abort();
    }

    #[tokio::test]
    async fn cloned_clients_share_the_rate_limit_cooldown() {
        async fn positions() -> Response {
            (StatusCode::OK, EMPTY_PAGE).into_response()
        }

        let app = Router::new().route("/v2/positions", get(positions));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let client = DataApiClient::new(format!("http://{address}"));
        let cloned = client.clone();
        cloned.defer_requests(Duration::from_millis(100)).await;
        let started_at = Instant::now();

        let positions = client
            .fetch_positions(&PositionsQuery::for_user("0xabc"))
            .await
            .unwrap();

        assert!(positions.data.unwrap().is_empty());
        assert!(started_at.elapsed() >= Duration::from_millis(80));
        server.abort();
    }
}
