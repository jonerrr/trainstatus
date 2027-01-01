use axum::extract::{FromRequestParts, Path};
use axum::http::request::Parts;
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use http::{HeaderMap, StatusCode, header};
use jiff::{SignedDuration, Timestamp};
use serde::Deserialize;
use utoipa::IntoParams;

use crate::operations::identity::RunId;
use crate::source::Source;

/// Returns `true` if the client's `If-None-Match` header matches the stored ETag hash.
/// Uses weak comparison, so validators weakened by intermediaries still match.
pub fn etag_matches(request_headers: &HeaderMap, etag_hash: &str) -> bool {
    let quoted = format!("\"{etag_hash}\"");
    request_headers
        .get_all(http::header::IF_NONE_MATCH)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .any(|tag| tag == "*" || tag.strip_prefix("W/").unwrap_or(tag) == quoted)
}

pub fn etag_json_response(
    request_headers: &HeaderMap,
    body: Bytes,
    etag_hash: &str,
    cache_control: &'static str,
) -> Response {
    // Emit weak validators because responses pass through CompressionLayer (RFC 9110).
    let weak_etag = format!("W/\"{etag_hash}\"");
    if etag_matches(request_headers, etag_hash) {
        return (
            StatusCode::NOT_MODIFIED,
            [
                (header::ETAG, weak_etag.as_str()),
                (header::CACHE_CONTROL, cache_control),
                (header::VARY, "Accept-Encoding"),
            ],
        )
            .into_response();
    }
    (
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::ETAG, weak_etag.as_str()),
            (header::CACHE_CONTROL, cache_control),
        ],
        body,
    )
        .into_response()
}

pub fn historical_json_response(at: Timestamp, now: Timestamp, body: Bytes) -> Response {
    let cache_control = if at <= now - SignedDuration::from_hours(6) {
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

/// Validated `{source}/{run_id}` path segments: records `trainstatus.source` before validating `run_id`.
pub struct SourceRunPath(pub Source, pub RunId);

impl<S> FromRequestParts<S> for SourceRunPath
where
    S: Send + Sync,
{
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let Path((source, raw_run_id)) = Path::<(Source, String)>::from_request_parts(parts, state)
            .await
            .map_err(IntoResponse::into_response)?;
        tracing::Span::current().record("trainstatus.source", source.as_str());
        let run_id = raw_run_id
            .parse::<RunId>()
            .map_err(|_| bad_request("run_id must be a 64-character hex RunId"))?;
        Ok(Self(source, run_id))
    }
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct TimeQuery {
    /// Unix timestamp used for a historical query. If omitted, the latest committed realtime snapshot is returned.
    #[serde(default, deserialize_with = "historical_time")]
    #[param(value_type = Option<i64>)]
    pub at: Option<Timestamp>,
}

pub fn historical_time<'de, D>(deserializer: D) -> Result<Option<Timestamp>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let at = jiff::fmt::serde::timestamp::second::optional::deserialize(deserializer)?;
    if at.is_some_and(|at| {
        at.checked_add(SignedDuration::from_hours(4)).is_err()
            || at.checked_sub(SignedDuration::from_mins(5)).is_err()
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
