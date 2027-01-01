use super::{
    dto::catalog::Catalog,
    error::AppError,
    extract::{SourcePath, etag_json_response, source_unavailable},
};
use crate::AppState;
use crate::source::Source;
use axum::{extract::State, response::Response};
use http::HeaderMap;

#[utoipa::path(
    get,
    path = "/catalog/{source}",
    tag = "STATIC",
    summary = "Get a source catalog",
    description = "Returns every route and stop for the source, including route membership and order, directions, nearby boarding stops with distances and subway platform edges. Responses include an ETag; send it in `If-None-Match` to receive `304 Not Modified` while the catalog is unchanged.",
    params(("source" = Source, Path, description = "Data source")),
    responses(
        (status = 200, description = "Source catalog", body = Catalog),
        (status = 304, description = "The supplied `If-None-Match` value matches the current catalog ETag"),
        (status = 400, description = "Invalid source path"),
        (status = 503, description = "The source catalog is not initialized yet"),
        (status = 500, description = "Storage or internal service error")
    )
)]
pub async fn catalog_handler(
    State(state): State<AppState>,
    SourcePath(source): SourcePath,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    let Some(response) = state.network.response(source).await else {
        return Ok(source_unavailable("source catalog is not initialized yet"));
    };
    Ok(etag_json_response(
        &headers,
        response.body.clone(),
        &response.etag,
        "public, max-age=3600, stale-while-revalidate=86400",
    ))
}
