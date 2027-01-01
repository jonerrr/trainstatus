use super::{
    dto::alerts::{AlertsResponse, ApiAlert},
    error::AppError,
    extract::{SourcePath, TimeQuery, etag_json_response, historical_json_response},
};
use crate::AppState;
use crate::alerts::types::Alert;
use crate::source::Source;
use axum::{
    extract::{Query, State},
    response::Response,
};
use bytes::Bytes;
use http::HeaderMap;

fn encode_alerts_response(
    source: Source,
    at: Option<i64>,
    alerts: &[Alert],
) -> anyhow::Result<Bytes> {
    let payload = AlertsResponse {
        source,
        at,
        alerts: alerts.iter().map(ApiAlert::from).collect(),
    };
    Ok(Bytes::from(serde_json::to_vec(&payload)?))
}

fn encode_live_alerts(source: Source, alerts: &[Alert]) -> anyhow::Result<Bytes> {
    encode_alerts_response(source, None, alerts)
}

#[utoipa::path(
    get,
    path = "/alerts/{source}",
    tag = "REALTIME",
    summary = "List service alerts",
    params(
        ("source" = Source, Path, description = "Data source"),
        TimeQuery
    ),
    description = "Returns current alerts for the specified source inside a source-scoped envelope. Current results are cached briefly in the backend with pre-encoded bytes and an `ETag`; send `If-None-Match` to receive `304 Not Modified` while unchanged. When `at` is provided, the cache is bypassed and alerts active at that timestamp are returned.",
    responses(
        (status = 200, description = "Alerts for the specified source", body = AlertsResponse),
        (status = 304, description = "The supplied `If-None-Match` value matches the current live alerts"),
        (status = 400, description = "Invalid source path or query parameter"),
        (status = 503, description = "Historical reads are saturated"),
        (status = 500, description = "Storage or internal service error")
    )
)]
pub async fn alerts_handler(
    State(state): State<AppState>,
    SourcePath(source): SourcePath,
    Query(time): Query<TimeQuery>,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    state
        .history_work(time.at.is_some(), move |state| async move {
            let Some(at) = time.at else {
                let (bytes, etag) = state
                    .alerts
                    .get_live_encoded(source, encode_live_alerts)
                    .await?;
                return Ok(etag_json_response(&headers, bytes, &etag, "no-cache"));
            };
            let alerts = state.alerts.get_all(source, Some(at)).await?;
            let bytes = encode_alerts_response(source, Some(at.as_second()), &alerts)?;
            Ok(historical_json_response(at, state.clock.now(), bytes))
        })
        .await?
}
