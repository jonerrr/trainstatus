use crate::operations::{
    history::ObservationSample,
    identity::{RunId, partition_key},
    types::position::SampleData,
};
use crate::source::Source;
use chrono::NaiveDate;
use serde::Serialize;
use utoipa::ToSchema;

#[derive(Serialize, ToSchema)]
pub struct RunSamples {
    pub source: Source,
    pub run_id: RunId,
    pub partition_date: String,
    pub samples: Vec<ApiObservationSample>,
}

impl RunSamples {
    pub fn new(
        source: Source,
        run_id: RunId,
        partition_date: NaiveDate,
        samples: Vec<ObservationSample>,
    ) -> Self {
        Self {
            source,
            run_id,
            partition_date: partition_key(partition_date),
            samples: samples
                .into_iter()
                .map(ApiObservationSample::from)
                .collect(),
        }
    }
}

#[derive(Serialize, ToSchema)]
pub struct ApiObservationSample {
    /// Sample observation time in Unix seconds.
    pub observed_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lat: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lon: Option<f64>,
    pub vehicle_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_id: Option<String>,
    pub data: SampleData,
}

impl From<ObservationSample> for ApiObservationSample {
    fn from(sample: ObservationSample) -> Self {
        Self {
            observed_at: sample.observed_at.timestamp(),
            lat: sample.point.map(|point| super::round_e7(point.y())),
            lon: sample.point.map(|point| super::round_e7(point.x())),
            vehicle_id: sample.vehicle_id,
            stop_id: sample.stop_id,
            data: sample.data,
        }
    }
}
