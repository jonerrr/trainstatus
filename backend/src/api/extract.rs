use axum::extract::{FromRequestParts, Path};
use axum::http::request::Parts;
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use chrono::{DateTime, Utc};
use http::{HeaderMap, StatusCode, header};
use serde::Deserialize;
use utoipa::IntoParams;

use crate::source::Source;

/// Returns `true` if the client's `If-None-Match` header matches the stored ETag hash.
/// Uses weak comparison, so validators weakened by intermediaries still match.
pub fn etag_matches(request_headers: &HeaderMap, etag_hash: &str) -> bool {
    let quoted = format!("\"{}\"", etag_hash);
    request_headers
        .get_all(http::header::IF_NONE_MATCH)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .any(|tag| tag == "*" || tag.trim_start_matches("W/") == quoted)
}

pub fn etag_json_response(
    request_headers: &HeaderMap,
    body: Bytes,
    etag_hash: &str,
    cache_control: &'static str,
) -> Response {
    let quoted_etag = format!("\"{}\"", etag_hash);
    if etag_matches(request_headers, etag_hash) {
        return (
            StatusCode::NOT_MODIFIED,
            [
                (header::ETAG, quoted_etag.as_str()),
                (header::CACHE_CONTROL, cache_control),
            ],
        )
            .into_response();
    }
    (
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::ETAG, quoted_etag.as_str()),
            (header::CACHE_CONTROL, cache_control),
        ],
        body,
    )
        .into_response()
}

pub fn historical_json_response(at: DateTime<Utc>, body: Bytes) -> Response {
    let cache_control = if at <= Utc::now() - chrono::Duration::hours(6) {
        "public, max-age=3600"
    } else {
        "no-store"
    };
    (
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::CACHE_CONTROL, cache_control),
        ],
        body,
    )
        .into_response()
}

pub fn bad_request(message: &'static str) -> Response {
    (StatusCode::BAD_REQUEST, message).into_response()
}

pub fn source_unavailable(message: &'static str) -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        [(header::RETRY_AFTER, "30")],
        message,
    )
        .into_response()
}

/// Validated `{source}` path segment: same extraction and rejection as [`Path<Source>`],
/// and records `trainstatus.source` on the active HTTP server span.
pub struct SourcePath(pub Source);

impl<S> FromRequestParts<S> for SourcePath
where
    S: Send + Sync,
{
    type Rejection = <Path<Source> as FromRequestParts<S>>::Rejection;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let Path(source) = Path::<Source>::from_request_parts(parts, state).await?;
        tracing::Span::current().record("trainstatus.source", source.as_str());
        Ok(Self(source))
    }
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct TimeQuery {
    /// Unix timestamp used for a historical query. If omitted, the latest committed realtime snapshot is returned.
    #[serde(default, deserialize_with = "historical_time")]
    #[param(value_type = Option<i64>)]
    pub at: Option<DateTime<Utc>>,
}

fn historical_time<'de, D>(deserializer: D) -> Result<Option<DateTime<Utc>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let at = chrono::serde::ts_seconds_option::deserialize(deserializer)?;
    if at.is_some_and(|at| {
        at.checked_add_signed(chrono::Duration::hours(4)).is_none()
            || at
                .checked_sub_signed(chrono::Duration::minutes(5))
                .is_none()
    }) {
        return Err(serde::de::Error::custom(
            "at cannot represent the complete historical time window",
        ));
    }
    Ok(at)
}

#[cfg(test)]
#[path = "tests/extract.rs"]
mod tests;
