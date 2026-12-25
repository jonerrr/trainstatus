use super::{
    dto::service::Service,
    error::AppError,
    extract::{
        SourcePath, TimeQuery, bad_request, etag_json_response, historical_json_response,
        source_unavailable,
    },
};
use crate::AppState;
use crate::operations::service::{RouteSelection, ServiceError};
use crate::source::Source;
use axum::{
    extract::{Query, State},
    response::{IntoResponse, Response},
};
use http::HeaderMap;
use serde::Deserialize;
use utoipa::IntoParams;

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ServiceQuery {
    /// Optional comma-separated route IDs for any source; duplicates are ignored and
    /// unknown route IDs are omitted. Omit to return every route.
    route_ids: Option<String>,
}

#[utoipa::path(
    get,
    path = "/service/{source}",
    tag = "REALTIME",
    summary = "Get passenger service",
    description = "Returns complete passenger service for routes: trips with vehicle status and every stop call. All routes come from one committed source snapshot. When `route_ids` is omitted every route is returned; otherwise known requested routes are returned and unknown IDs are omitted. Live responses include an `ETag` and return `304 Not Modified` on matching `If-None-Match`. With `at`, returns retained trips with any arrival or departure in `[at, at + 4h]`, all of their calls, and the latest vehicle sample status in `[at - 5 min, at]`.",
    params(("source" = Source, Path, description = "Data source"), ServiceQuery, TimeQuery),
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
    Query(params): Query<ServiceQuery>,
    Query(time): Query<TimeQuery>,
    headers: HeaderMap,
) -> Response {
    let selection = match params.route_ids.as_deref() {
        None => RouteSelection::All,
        Some(raw) => match RouteSelection::parse(raw) {
            Some(selection) => selection,
            None => return bad_request("route_ids must be a nonempty comma-separated list"),
        },
    };
    state
        .history_work(time.at.is_some(), move |state| async move {
            let result = match time.at {
                None => state
                    .operations
                    .live(source)
                    .and_then(|snapshot| snapshot.encode(&selection))
                    .map(|(body, etag)| etag_json_response(&headers, body, &etag, "no-cache")),
                Some(at) => state
                    .operations
                    .historical(source, at, &selection)
                    .await
                    .map(|body| historical_json_response(at, body)),
            };
            match result {
                Ok(response) => response,
                Err(ServiceError::Unavailable) => {
                    source_unavailable("source has no realtime data yet")
                }
                Err(ServiceError::Internal(error)) => AppError::from(error).into_response(),
            }
        })
        .await
        .unwrap_or_else(|error| AppError::from(error).into_response())
}
