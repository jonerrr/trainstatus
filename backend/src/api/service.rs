use super::{
    dto::service::Service,
    error::AppError,
    extract::{
        SourcePath, bad_request, etag_json_response, historical_json_response, historical_time,
        source_unavailable,
    },
};
use crate::AppState;
use crate::operations::service::{RouteSelection, ServiceError};
use crate::source::Source;
use axum::{
    extract::{Query, State},
    response::Response,
};
use http::HeaderMap;
use jiff::Timestamp;
use serde::Deserialize;
use utoipa::IntoParams;

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ServiceQuery {
    /// Optional comma-separated route IDs for any source; duplicates are ignored and
    /// unknown route IDs are omitted. Omit to return every route.
    route_ids: Option<String>,
    /// Unix timestamp used for a historical query. If omitted, the latest committed realtime snapshot is returned.
    #[serde(default, deserialize_with = "historical_time")]
    #[param(value_type = Option<i64>)]
    pub at: Option<Timestamp>,
}

#[utoipa::path(
    get,
    path = "/service/{source}",
    tag = "REALTIME",
    summary = "Get passenger service",
    description = "Returns complete passenger service for routes: trips with vehicle status and every stop call. All routes come from one committed source snapshot. When `route_ids` is omitted every route is returned; otherwise known requested routes are returned and unknown IDs are omitted. Live responses include an `ETag` and return `304 Not Modified` on matching `If-None-Match`. With `at`, returns retained trips with any arrival or departure in `[at, at + 4h]`, all of their calls, and the latest vehicle sample status in `[at - 5 min, at]`.",
    params(("source" = Source, Path, description = "Data source"), ServiceQuery),
    responses(
        (status = 200, description = "Service for the requested routes", body = Service),
        (status = 304, description = "The supplied `If-None-Match` value matches the current live service snapshot"),
        (status = 400, description = "Empty or malformed `route_ids`, or an invalid `at`"),
        (status = 503, description = "The source is not ready or historical reads are saturated"),
        (status = 500, description = "Storage or internal service error")
    )
)]
pub async fn service_handler(
    State(state): State<AppState>,
    SourcePath(source): SourcePath,
    Query(query): Query<ServiceQuery>,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    let selection = match query.route_ids.as_deref() {
        None => RouteSelection::All,
        Some(raw) => match RouteSelection::parse(raw) {
            Some(selection) => selection,
            None => {
                return Ok(bad_request(
                    "route_ids must be a nonempty comma-separated list",
                ));
            }
        },
    };
    let at = query.at;
    state
        .history_work(at.is_some(), move |state| async move {
            let result = match at {
                None => state
                    .operations
                    .live(source)
                    .and_then(|snapshot| snapshot.encode(&selection))
                    .map(|(body, etag)| etag_json_response(&headers, body, &etag, "no-cache")),
                Some(at) => state
                    .operations
                    .historical(source, at, &selection)
                    .await
                    .map(|body| historical_json_response(at, state.clock.now(), body)),
            };
            match result {
                Ok(response) => Ok(response),
                Err(ServiceError::Unavailable) => {
                    Ok(source_unavailable("source has no realtime data yet"))
                }
                Err(ServiceError::Internal(error)) => Err(AppError::from(error)),
            }
        })
        .await?
}
