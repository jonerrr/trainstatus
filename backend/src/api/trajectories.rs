use axum::{
    extract::{Query, State},
    http::HeaderMap,
    response::Response,
};

use super::{
    dto::trajectories::{Trajectories, encode_historical_trajectories, encode_live_trajectories},
    error::AppError,
    extract::{
        SourcePath, TimeQuery, etag_json_response, historical_json_response, source_unavailable,
    },
};
use crate::AppState;
use crate::source::Source;

#[utoipa::path(
    get,
    path = "/trajectories/{source}",
    tag = "REALTIME",
    summary = "Get trip trajectories",
    description = "Returns trip-level distance-space motion plans as columnar JSON. Clients fetch immutable shape polylines from `/shapes/{source}` by `shape_key`, expand rail consists using `unit_count` and `length_m`, and evaluate `[t0, t1, a, b, c, d]` cubics relative to `motion.base_time`. Live responses include an `ETag` and return `304 Not Modified` on matching `If-None-Match`.",
    params(
        ("source" = Source, Path, description = "Data source"),
        TimeQuery
    ),
    responses(
        (status = 200, description = "Columnar trip trajectories", body = Trajectories),
        (status = 304, description = "The supplied `If-None-Match` value matches the current trajectory snapshot"),
        (status = 400, description = "Invalid source path or query parameter"),
        (status = 503, description = "The source is not ready or historical reads are saturated"),
        (status = 500, description = "Trajectory calculation, storage, or internal service error")
    )
)]
pub async fn trajectories_handler(
    State(state): State<AppState>,
    SourcePath(source): SourcePath,
    Query(time): Query<TimeQuery>,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    let Some(at) = time.at else {
        let Some(snapshot) = state.trajectories.live_snapshot(source).await else {
            return Ok(source_unavailable("source has no realtime data yet"));
        };
        let (bytes, etag) = encode_live_trajectories(source, &snapshot)?;
        return Ok(etag_json_response(&headers, bytes, &etag, "no-cache"));
    };

    if !state.network.is_initialized(source) {
        return Ok(source_unavailable("source has no realtime data yet"));
    }

    // Serve settled cache hits without consuming historical read admission permits.
    if let Some(snapshot) = state.trajectories.historical_cached(source, at).await {
        let bytes = encode_historical_trajectories(source, at.as_second(), &snapshot)?;
        return Ok(historical_json_response(at, state.clock.now(), bytes));
    }

    state
        .history_work(true, move |state| async move {
            let snapshot = state.trajectories.historical_snapshot(source, at).await?;
            let bytes = encode_historical_trajectories(source, at.as_second(), &snapshot)?;
            Ok(historical_json_response(at, state.clock.now(), bytes))
        })
        .await?
}
