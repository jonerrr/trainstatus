use axum::{
    Json,
    extract::{Path, Query, State},
    response::{IntoResponse, Response},
};
use http::header;
use jiff::{Timestamp, civil::Date};
use serde::Deserialize;
use utoipa::IntoParams;

use super::{dto::samples::RunSamples, error::AppError, extract::bad_request};
use crate::AppState;
use crate::operations::identity::RunId;
use crate::source::Source;

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct TripSamplesQuery {
    /// Agency-local service partition date (`YYYY-MM-DD`) returned by `ServiceTrip.partition_date`.
    #[param(value_type = String, format = Date)]
    pub partition_date: Date,
    /// Optional inclusive window start in Unix seconds. Must be paired with `end`.
    #[serde(
        default,
        deserialize_with = "jiff::fmt::serde::timestamp::second::optional::deserialize"
    )]
    #[param(value_type = Option<i64>)]
    pub start: Option<Timestamp>,
    /// Optional inclusive window end in Unix seconds. Must be paired with `start`.
    #[serde(
        default,
        deserialize_with = "jiff::fmt::serde::timestamp::second::optional::deserialize"
    )]
    #[param(value_type = Option<i64>)]
    pub end: Option<Timestamp>,
}

#[utoipa::path(
    get,
    path = "/trips/{source}/{run_id}/samples",
    tag = "REALTIME",
    summary = "Get retained vehicle samples for a run",
    description = "Returns full-resolution retained vehicle telemetry and GPS observations for a single scheduled run on its agency-local `partition_date`, ordered chronologically. Supply both `start` and `end` Unix timestamps to bound the sample window, or omit both to load every retained sample for the run.",
    params(
        ("source" = Source, Path, description = "Data source"),
        ("run_id" = RunId, Path, description = "64-character hex RunId"),
        TripSamplesQuery
    ),
    responses(
        (status = 200, description = "Retained vehicle samples for the run", body = RunSamples),
        (status = 400, description = "Invalid source, run ID, partition date, or start/end window"),
        (status = 503, description = "Historical reads are saturated"),
        (status = 500, description = "Storage or internal service error")
    )
)]
pub async fn trip_samples_handler(
    State(state): State<AppState>,
    Path((source, run_id)): Path<(Source, RunId)>,
    Query(params): Query<TripSamplesQuery>,
) -> Result<Response, AppError> {
    tracing::Span::current().record("trainstatus.source", source.as_str());
    let window = match (params.start, params.end) {
        (Some(start), Some(end)) if start <= end => Some((start, end)),
        (Some(_), Some(_)) => {
            return Ok(bad_request("start must not exceed end"));
        }
        (None, None) => None,
        _ => {
            return Ok(bad_request(
                "start and end must both be provided or omitted",
            ));
        }
    };
    state
        .history_work(true, move |state| async move {
            let samples = state
                .operations
                .run_samples(source, run_id, params.partition_date, window)
                .await?;
            let payload = RunSamples::new(source, run_id, params.partition_date, samples);
            // An archived run can reopen and receive more samples.
            Ok(([(header::CACHE_CONTROL, "no-store")], Json(payload)).into_response())
        })
        .await?
}
