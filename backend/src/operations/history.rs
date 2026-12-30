use super::{
    archive::RetainedDictionary,
    identity::RunId,
    owner::OperationsOwner,
    types::{
        position::SampleData,
        trip::{StopVisit, TripRun},
    },
};
use crate::network::index::IndexedStop;
use crate::network::shape_index::ShapeIndex;
use crate::source::Source;
use jiff::{Timestamp, civil::Date};
use std::collections::HashMap;
use std::sync::Arc;

/// Recorded coordinates have no vehicle status or provider payload.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct GpsSample {
    #[serde(with = "jiff::fmt::serde::timestamp::microsecond::required")]
    pub observed_at: Timestamp,
    pub point: geo::Point<f64>,
}

/// Full historical vehicle observation sample retained per run.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ObservationSample {
    #[serde(with = "jiff::fmt::serde::timestamp::microsecond::required")]
    pub observed_at: Timestamp,
    pub point: Option<geo::Point<f64>>,
    pub vehicle_id: String,
    pub stop_id: Option<String>,
    pub data: SampleData,
}

/// Latest retained stop descriptions plus immutable shape assets for selected runs.
/// This is not an archived network revision.
pub struct RetainedGeometry {
    pub source: Source,
    pub routes: HashMap<String, String>,
    pub stops: HashMap<String, IndexedStop>,
    pub shapes: ShapeIndex,
}

/// All visits and observation anchors for eligible runs, materialized from one consistent owner read.
#[derive(Default)]
pub struct RetainedService {
    pub trips: Vec<TripRun>,
    pub stop_times: Vec<StopVisit>,
    pub anchors: HashMap<RunId, ObservationSample>,
}

#[derive(Clone, Copy)]
pub enum HistoryProjection {
    Passenger,
    Trajectory,
}

/// Unsorted inputs accumulated across the hot snapshot, SSD archive and cold days.
#[derive(Default)]
pub struct HistoryWindow {
    pub service: RetainedService,
    pub gps: HashMap<RunId, GpsSample>,
    pub dictionary: RetainedDictionary,
}

impl HistoryWindow {
    pub fn extend_cold(&mut self, day: Self) {
        self.service.trips.extend(day.service.trips);
        self.service.stop_times.extend(day.service.stop_times);
        self.service.anchors.extend(day.service.anchors);
        self.gps.extend(day.gps);
        // Prefer SSD descriptions, then the first cold day that supplied the ID.
        for (id, color) in day.dictionary.routes {
            self.dictionary.routes.entry(id).or_insert(color);
        }
        for (id, stop) in day.dictionary.stops {
            self.dictionary.stops.entry(id).or_insert(stop);
        }
    }
}

/// Passenger inputs plus the geometry needed to render their trajectories.
pub struct RetainedTrajectories {
    pub service: RetainedService,
    pub network: Option<RetainedGeometry>,
    pub anchors: HashMap<RunId, GpsSample>,
}

/// Historical reads exceeded the configured concurrency limit.
#[derive(Debug)]
pub struct HistoryOverloaded;

impl std::fmt::Display for HistoryOverloaded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("historical reads are overloaded")
    }
}

impl std::error::Error for HistoryOverloaded {}

#[derive(Clone)]
pub struct History {
    owner: Arc<OperationsOwner>,
}

impl History {
    pub fn from_owner(owner: Arc<OperationsOwner>) -> Self {
        Self { owner }
    }

    pub async fn load(
        &self,
        source: Source,
        at: Timestamp,
        route_ids: Option<&[String]>,
    ) -> anyhow::Result<RetainedService> {
        self.owner.load_service(source, at, route_ids).await
    }

    pub async fn load_trajectories(
        &self,
        source: Source,
        at: Timestamp,
    ) -> anyhow::Result<RetainedTrajectories> {
        self.owner.load_trajectories(source, at).await
    }

    /// Loads retained observation samples for one run within inclusive `[start, end]`.
    pub async fn load_run_samples(
        &self,
        source: Source,
        run_id: RunId,
        partition_date: Date,
        start: Timestamp,
        end: Timestamp,
    ) -> anyhow::Result<Vec<ObservationSample>> {
        self.owner
            .load_run_samples(source, run_id, partition_date, start, end)
            .await
    }

    /// Loads all retained observation samples for one run.
    pub async fn load_all_run_samples(
        &self,
        source: Source,
        run_id: RunId,
        partition_date: Date,
    ) -> anyhow::Result<Vec<ObservationSample>> {
        self.owner
            .load_all_run_samples(source, run_id, partition_date)
            .await
    }
}

#[cfg(test)]
#[path = "tests/history.rs"]
mod tests;
