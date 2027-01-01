use super::OccupancyStatus;
use crate::operations::{
    history::ObservationSample,
    identity::{RunId, partition_key},
    types::position::SampleData,
};
use crate::source::Source;
use jiff::civil::Date;
use serde::Serialize;
use std::collections::HashMap;
use utoipa::ToSchema;

/// Columnar retained telemetry and GPS observations for one scheduled run.
#[derive(Serialize, ToSchema)]
pub struct RunSamples {
    pub source: Source,
    pub run_id: RunId,
    pub partition_date: String,
    /// Whole-second Unix timestamp subtracted from `samples.observed_at` (`0` when empty).
    pub base_time: i64,
    /// Vehicle ID dictionary; `samples.vehicle` values index into it.
    pub vehicles: Vec<String>,
    /// Stop ID dictionary; `samples.stop` values index into it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stops: Vec<String>,
    pub samples: SampleColumns,
}

#[derive(Serialize, ToSchema, Default)]
pub struct SampleColumns {
    /// Sample observation times minus `base_time`, in Unix seconds.
    pub observed_at: Vec<i64>,
    /// Index into `vehicles`.
    pub vehicle: Vec<u32>,
    /// Index into `stops`, omitted when no sample has a stop ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop: Option<Vec<Option<u32>>>,
    /// WGS 84 latitude in degrees, omitted when no sample has coordinates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lat: Option<Vec<Option<f64>>>,
    /// WGS 84 longitude in degrees, omitted when no sample has coordinates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lon: Option<Vec<Option<f64>>>,
    /// Schedule deviation in seconds, omitted when absent for every sample.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deviation: Option<Vec<Option<i32>>>,
    /// Vehicle bearing in degrees (rounded to 0.1°), omitted when absent for every sample.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bearing: Option<Vec<Option<f32>>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub passengers: Option<Vec<Option<i32>>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capacity: Option<Vec<Option<i32>>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub occupancy_status: Option<Vec<Option<OccupancyStatus>>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assigned: Option<Vec<Option<bool>>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<Vec<Option<String>>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<Vec<Option<String>>>,
}

fn keep_if_any<T>(column: Vec<Option<T>>) -> Option<Vec<Option<T>>> {
    column.iter().any(Option::is_some).then_some(column)
}

impl RunSamples {
    pub fn new(
        source: Source,
        run_id: RunId,
        partition_date: Date,
        samples: Vec<ObservationSample>,
    ) -> Self {
        let count = samples.len();
        let base_time = samples
            .iter()
            .map(|sample| sample.observed_at.as_second())
            .min()
            .unwrap_or(0);

        let mut vehicles = Vec::new();
        let mut vehicle_indexes: HashMap<String, u32> = HashMap::new();
        let mut stops = Vec::new();
        let mut stop_indexes: HashMap<String, u32> = HashMap::new();

        let mut observed_at = Vec::with_capacity(count);
        let mut vehicle = Vec::with_capacity(count);
        let mut stop = Vec::with_capacity(count);
        let mut lat = Vec::with_capacity(count);
        let mut lon = Vec::with_capacity(count);
        let mut deviation = Vec::with_capacity(count);
        let mut bearing = Vec::with_capacity(count);
        let mut passengers = Vec::with_capacity(count);
        let mut capacity = Vec::with_capacity(count);
        let mut occupancy_status = Vec::with_capacity(count);
        let mut assigned = Vec::with_capacity(count);
        let mut status = Vec::with_capacity(count);
        let mut phase = Vec::with_capacity(count);

        for sample in samples {
            observed_at.push(sample.observed_at.as_second() - base_time);
            let vehicle_idx = *vehicle_indexes
                .entry(sample.vehicle_id)
                .or_insert_with_key(|key| {
                    let idx = vehicles.len() as u32;
                    vehicles.push(key.clone());
                    idx
                });
            vehicle.push(vehicle_idx);
            let stop_idx = sample.stop_id.map(|id| {
                *stop_indexes.entry(id).or_insert_with_key(|key| {
                    let idx = stops.len() as u32;
                    stops.push(key.clone());
                    idx
                })
            });
            stop.push(stop_idx);
            lat.push(sample.point.map(|point| super::round_e7(point.y())));
            lon.push(sample.point.map(|point| super::round_e7(point.x())));

            match sample.data {
                SampleData::MtaBus(data) => {
                    deviation.push(data.deviation);
                    bearing.push(data.bearing.map(super::round_e1_f32));
                    passengers.push(data.passengers);
                    capacity.push(data.capacity);
                    occupancy_status.push(None);
                    assigned.push(None);
                    status.push(data.status);
                    phase.push(data.phase);
                }
                SampleData::NjtBus(data) => {
                    deviation.push(data.deviation);
                    bearing.push(None);
                    passengers.push(None);
                    capacity.push(None);
                    occupancy_status.push(
                        (data.occupancy_status
                            != crate::operations::types::position::OccupancyStatus::NoDataAvailable)
                            .then_some(data.occupancy_status.into()),
                    );
                    assigned.push(None);
                    status.push(None);
                    phase.push(None);
                }
                SampleData::MtaSubway(data) => {
                    deviation.push(None);
                    bearing.push(None);
                    passengers.push(None);
                    capacity.push(None);
                    occupancy_status.push(None);
                    assigned.push(Some(data.assigned));
                    status.push(data.status.map(|s| s.as_str().to_owned()));
                    phase.push(None);
                }
            }
        }

        Self {
            source,
            run_id,
            partition_date: partition_key(partition_date),
            base_time,
            vehicles,
            stops,
            samples: SampleColumns {
                observed_at,
                vehicle,
                stop: keep_if_any(stop),
                lat: keep_if_any(lat),
                lon: keep_if_any(lon),
                deviation: keep_if_any(deviation),
                bearing: keep_if_any(bearing),
                passengers: keep_if_any(passengers),
                capacity: keep_if_any(capacity),
                occupancy_status: keep_if_any(occupancy_status),
                assigned: keep_if_any(assigned),
                status: keep_if_any(status),
                phase: keep_if_any(phase),
            },
        }
    }
}
