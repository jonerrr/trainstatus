use super::{
    dto::shapes::{ShapesResponse, encode_shape, encode_shapes_response},
    error::AppError,
    extract::{SourcePath, bad_request},
};
use crate::AppState;
use crate::source::Source;
use axum::{
    extract::{Query, State},
    response::{IntoResponse, Response},
};
use http::header;
use serde::Deserialize;
use utoipa::IntoParams;

const MAX_SHAPE_KEYS: usize = 500;

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ShapesQuery {
    /// Comma-separated shape content-hash keys (1 to 500 unique keys).
    pub keys: String,
}

#[utoipa::path(
    get,
    path = "/shapes/{source}",
    tag = "STATIC",
    summary = "Get immutable trajectory shapes",
    description = "Returns delta-encoded WGS84 polylines (`coords_e7`) and cumulative EPSG:6538 distances (`distances_mm`) for the requested shape keys. Unavailable keys are omitted; complete responses are immutable for one year.",
    params(("source" = Source, Path, description = "Data source"), ShapesQuery),
    responses(
        (status = 200, description = "Shapes keyed by content hash; missing keys are omitted", body = ShapesResponse),
        (status = 400, description = "Missing, empty, malformed, or oversized keys parameter"),
        (status = 500, description = "Internal error")
    )
)]
pub async fn shapes_handler(
    State(state): State<AppState>,
    SourcePath(source): SourcePath,
    Query(query): Query<ShapesQuery>,
) -> Result<Response, AppError> {
    let Some(keys) = parse_keys(&query.keys) else {
        return Ok(bad_request(
            "keys must be 1 to 500 nonempty comma-separated shape hashes",
        ));
    };
    let found = state
        .trajectories
        .encoded_shapes(source, &keys, encode_shape)
        .await?;
    let complete = found.len() == keys.len();
    let body = encode_shapes_response(source, &found)?;
    let cache_control = if complete {
        "public, max-age=31536000, immutable"
    } else {
        "no-store"
    };
    Ok((
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::CACHE_CONTROL, cache_control),
        ],
        body,
    )
        .into_response())
}

fn parse_keys(raw: &str) -> Option<Vec<String>> {
    if raw.is_empty() {
        return None;
    }
    let mut keys = std::collections::BTreeSet::new();
    for key in raw.split(',') {
        crate::storage::content::ContentId::parse_hex(key).ok()?;
        keys.insert(key);
        if keys.len() > MAX_SHAPE_KEYS {
            return None;
        }
    }
    Some(keys.into_iter().map(str::to_owned).collect())
}
