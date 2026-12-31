//! Source-specialized records used by the native operations store.

use std::collections::BTreeMap;
use std::fmt::Debug;
use std::sync::Arc;

use anyhow::{Result, bail, ensure};
use jiff::{Timestamp, civil::Date};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use super::identity::{RunId, RunRef};
use super::native_poll::{Delta, DeltaPayload};
use super::samples::{PointE7, SampleSeries, SourceSampleSeries};
use super::source::CollectedObservation;
use super::types::position::{
    MtaBusPositionData, MtaBusSampleData, MtaSubwayPositionData, MtaSubwaySampleData,
    NjtBusPositionData, NjtBusSampleData, PositionData, SampleData, VehicleObservation,
};
use super::types::trip::{
    MtaBusData, MtaSubwayTripData, NjtBusData, StopVisit, SubwayStopStatus, TripData, TripRun,
};
use crate::geometry::Geom;
use crate::source::Source;
use crate::storage::content::ContentId;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShapeBinding {
    pub provider_shape_id: String,
    pub asset_id: ContentId,
}

impl ShapeBinding {
    pub fn alias(&self) -> String {
        format!("{}@{}", self.provider_shape_id, self.asset_id)
    }
}

/// Payloads and edge conversions for one provider source.
pub trait SourceSpec: Clone + Debug + PartialEq {
    const SOURCE: Source;
    type Trip: Clone + Debug + PartialEq + Serialize + DeserializeOwned;
    type Position: Clone + Debug + PartialEq + Serialize + DeserializeOwned;
    type Sample: Clone + Debug + PartialEq + Serialize + DeserializeOwned + super::compact::Compact;

    fn delta_payload(delta: Delta<Self>) -> DeltaPayload;
    fn trip_from_edge(data: TripData) -> Result<Self::Trip>;
    fn trip_into_edge(data: Self::Trip) -> TripData;
    fn position_from_edge(data: PositionData) -> Result<Self::Position>;
    fn position_into_edge(data: Self::Position) -> PositionData;
    fn sample_from_observation(
        observation: &Observation<Self>,
        trip: Option<&Self::Trip>,
    ) -> Self::Sample;
    fn sample_from_edge(data: SampleData) -> Result<Self::Sample>;
    fn sample_into_edge(data: Self::Sample) -> SampleData;
    fn series_from_edge(series: SourceSampleSeries) -> Result<Arc<SampleSeries<Self>>>;
    fn series_into_edge(series: Arc<SampleSeries<Self>>) -> SourceSampleSeries;
    fn run_into_passenger(run: Run<Self>) -> PassengerRecord;
    fn run_from_passenger(record: &PassengerRecord) -> Result<Run<Self>>;
}

#[derive(Clone, Debug, PartialEq)]
pub struct MtaBus;
#[derive(Clone, Debug, PartialEq)]
pub struct MtaSubway;
#[derive(Clone, Debug, PartialEq)]
pub struct NjtBus;

fn mta_bus_sample(
    observation: &Observation<MtaBus>,
    trip: Option<&MtaBusData>,
) -> MtaBusSampleData {
    MtaBusSampleData {
        deviation: trip.and_then(|data| data.deviation),
        bearing: observation.data.bearing,
        passengers: observation.data.passengers,
        capacity: observation.data.capacity,
        status: observation.data.status.clone(),
        phase: observation.data.phase.clone(),
    }
}

fn mta_subway_sample(
    observation: &Observation<MtaSubway>,
    _trip: Option<&MtaSubwayTripData>,
) -> MtaSubwaySampleData {
    MtaSubwaySampleData {
        assigned: observation.data.assigned,
        status: observation
            .data
            .status
            .as_deref()
            .map(SubwayStopStatus::from_provider),
    }
}

fn njt_bus_sample(
    observation: &Observation<NjtBus>,
    trip: Option<&NjtBusData>,
) -> NjtBusSampleData {
    NjtBusSampleData {
        deviation: trip.and_then(|data| data.deviation),
        occupancy_status: observation.data.occupancy_status,
    }
}

macro_rules! source_spec {
    ($marker:ident, $source:ident, $trip:ty, $position:ty, $sample:ty, $sample_fn:ident) => {
        impl SourceSpec for $marker {
            const SOURCE: Source = Source::$source;
            type Trip = $trip;
            type Position = $position;
            type Sample = $sample;

            fn delta_payload(delta: Delta<Self>) -> DeltaPayload {
                DeltaPayload::$source(delta)
            }
            fn trip_from_edge(data: TripData) -> Result<Self::Trip> {
                match data {
                    TripData::$source(value) => Ok(value),
                    other => bail!(
                        "expected {} trip data, got {}",
                        Self::SOURCE,
                        other.source()
                    ),
                }
            }
            fn trip_into_edge(data: Self::Trip) -> TripData {
                TripData::$source(data)
            }
            fn position_from_edge(data: PositionData) -> Result<Self::Position> {
                match data {
                    PositionData::$source(value) => Ok(value),
                    other => bail!(
                        "expected {} position data, got {}",
                        Self::SOURCE,
                        other.source()
                    ),
                }
            }
            fn position_into_edge(data: Self::Position) -> PositionData {
                PositionData::$source(data)
            }
            fn sample_from_observation(
                observation: &Observation<Self>,
                trip: Option<&Self::Trip>,
            ) -> Self::Sample {
                $sample_fn(observation, trip)
            }
            fn sample_from_edge(data: SampleData) -> Result<Self::Sample> {
                match data {
                    SampleData::$source(value) => Ok(value),
                    other => bail!(
                        "expected {} sample data, got {}",
                        Self::SOURCE,
                        other.source()
                    ),
                }
            }
            fn sample_into_edge(data: Self::Sample) -> SampleData {
                SampleData::$source(data)
            }
            fn series_from_edge(series: SourceSampleSeries) -> Result<Arc<SampleSeries<Self>>> {
                match series {
                    SourceSampleSeries::$source(value) => Ok(value),
                    other => bail!(
                        "expected {} sample series, got {}",
                        Self::SOURCE,
                        other.source()
                    ),
                }
            }
            fn series_into_edge(series: Arc<SampleSeries<Self>>) -> SourceSampleSeries {
                SourceSampleSeries::$source(series)
            }
            fn run_into_passenger(run: Run<Self>) -> PassengerRecord {
                PassengerRecord::$source(run)
            }
            fn run_from_passenger(record: &PassengerRecord) -> Result<Run<Self>> {
                match record {
                    PassengerRecord::$source(run) => Ok(run.clone()),
                    other => bail!(
                        "expected {} passenger record, got {}",
                        Self::SOURCE,
                        other.source()
                    ),
                }
            }
        }
    };
}

source_spec!(
    MtaBus,
    MtaBus,
    MtaBusData,
    MtaBusPositionData,
    MtaBusSampleData,
    mta_bus_sample
);
source_spec!(
    MtaSubway,
    MtaSubway,
    MtaSubwayTripData,
    MtaSubwayPositionData,
    MtaSubwaySampleData,
    mta_subway_sample
);
source_spec!(
    NjtBus,
    NjtBus,
    NjtBusData,
    NjtBusPositionData,
    NjtBusSampleData,
    njt_bus_sample
);

/// Mutable passenger metadata; the immutable run key lives on its aggregate.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(bound(
    serialize = "S::Trip: Serialize",
    deserialize = "S::Trip: DeserializeOwned"
))]
pub struct RunMetadata<S: SourceSpec> {
    pub original_id: String,
    pub vehicle_id: String,
    pub route_id: String,
    pub direction: i16,
    #[serde(with = "jiff::fmt::serde::timestamp::microsecond::required")]
    pub created_at: Timestamp,
    #[serde(with = "jiff::fmt::serde::timestamp::microsecond::required")]
    pub updated_at: Timestamp,
    pub partition_date: Date,
    pub data: S::Trip,
}

impl<S: SourceSpec> RunMetadata<S> {
    pub fn into_trip(self, id: RunId, shape_ids: Vec<String>) -> TripRun {
        TripRun {
            id,
            original_id: self.original_id,
            vehicle_id: self.vehicle_id,
            route_id: self.route_id,
            shape_ids,
            direction: self.direction,
            created_at: self.created_at,
            updated_at: self.updated_at,
            partition_date: self.partition_date,
            data: S::trip_into_edge(self.data),
        }
    }
}

/// A provider reference is unresolved until the entire ordered shape set is accepted.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RunGeometry {
    Unresolved(Vec<String>),
    Accepted(Vec<ShapeBinding>),
}

impl RunGeometry {
    pub fn provider_ids(&self) -> impl Iterator<Item = &str> {
        let unresolved = match self {
            Self::Unresolved(ids) => Some(ids),
            _ => None,
        };
        let accepted = match self {
            Self::Accepted(bindings) => Some(bindings),
            _ => None,
        };
        unresolved.into_iter().flatten().map(String::as_str).chain(
            accepted
                .into_iter()
                .flatten()
                .map(|binding| binding.provider_shape_id.as_str()),
        )
    }

    pub fn bindings(&self) -> &[ShapeBinding] {
        match self {
            Self::Accepted(bindings) => bindings,
            Self::Unresolved(_) => &[],
        }
    }

    pub fn is_empty(&self) -> bool {
        self.provider_ids().next().is_none()
    }

    pub fn from_bindings(ids: Vec<String>, bindings: Vec<ShapeBinding>) -> Result<Self> {
        if bindings.is_empty() {
            return Ok(Self::Unresolved(ids));
        }
        ensure!(
            bindings.len() == ids.len()
                && bindings
                    .iter()
                    .zip(ids)
                    .all(|(binding, id)| binding.provider_shape_id == id),
            "shape bindings do not match run"
        );
        Ok(Self::Accepted(bindings))
    }
}

#[derive(Clone, Copy, Debug)]
pub struct RunBounds {
    pub min_call: Timestamp,
    pub max_call: Timestamp,
    pub max_departure: Timestamp,
}

/// One typed aggregate owns its calls and accepted geometry, not relational rows.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(bound(
    serialize = "S::Trip: Serialize",
    deserialize = "S::Trip: DeserializeOwned"
))]
pub struct Run<S: SourceSpec> {
    pub id: RunId,
    pub metadata: RunMetadata<S>,
    pub visits: BTreeMap<i32, Visit>,
    pub geometry: RunGeometry,
    #[serde(skip)]
    pub bounds: Option<RunBounds>,
}

impl<S: SourceSpec> Run<S> {
    pub fn from_trip(trip: TripRun) -> Result<Self> {
        Ok(Self {
            id: trip.id,
            metadata: RunMetadata {
                original_id: trip.original_id,
                vehicle_id: trip.vehicle_id,
                route_id: trip.route_id,
                direction: trip.direction,
                created_at: trip.created_at,
                updated_at: trip.updated_at,
                partition_date: trip.partition_date,
                data: S::trip_from_edge(trip.data)?,
            },
            visits: BTreeMap::new(),
            geometry: RunGeometry::Unresolved(trip.shape_ids),
            bounds: None,
        })
    }

    pub fn refresh_bounds(&mut self) {
        self.bounds = self.visits.values().fold(None, |bounds, visit| {
            let min_call = visit.arrival.min(visit.departure);
            let max_call = visit.arrival.max(visit.departure);
            Some(match bounds {
                Some(RunBounds {
                    min_call: min,
                    max_call: max,
                    max_departure,
                }) => RunBounds {
                    min_call: min.min(min_call),
                    max_call: max.max(max_call),
                    max_departure: max_departure.max(visit.departure),
                },
                None => RunBounds {
                    min_call,
                    max_call,
                    max_departure: visit.departure,
                },
            })
        });
    }

    pub fn stop_times(&self) -> impl Iterator<Item = StopVisit> + '_ {
        self.visits
            .values()
            .cloned()
            .map(|visit| visit.into_edge(self.id))
    }

    pub fn to_trip(&self) -> TripRun {
        self.metadata.clone().into_trip(
            self.id,
            self.geometry.provider_ids().map(str::to_owned).collect(),
        )
    }

    pub fn passenger_trip(&self) -> TripRun {
        self.metadata.clone().into_trip(
            self.id,
            self.geometry
                .bindings()
                .iter()
                .map(ShapeBinding::alias)
                .collect(),
        )
    }

    pub fn into_trip(self) -> TripRun {
        let ids = self.geometry.provider_ids().map(str::to_owned).collect();
        self.metadata.into_trip(self.id, ids)
    }
}

/// One source-homogeneous passenger record, without GPS samples.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum PassengerRecord {
    MtaBus(Run<MtaBus>),
    MtaSubway(Run<MtaSubway>),
    NjtBus(Run<NjtBus>),
}

impl PassengerRecord {
    pub fn id(&self) -> RunId {
        with_source!(Self, self, |run| run.id)
    }

    pub fn source(&self) -> Source {
        match self {
            Self::MtaBus(_) => Source::MtaBus,
            Self::MtaSubway(_) => Source::MtaSubway,
            Self::NjtBus(_) => Source::NjtBus,
        }
    }

    pub fn route_id(&self) -> &str {
        with_source!(Self, self, |run| run.metadata.route_id.as_str())
    }

    pub fn partition_date(&self) -> Date {
        with_source!(Self, self, |run| run.metadata.partition_date)
    }

    pub fn call_bounds(&mut self) -> (Timestamp, Timestamp) {
        with_source!(Self, self, |run| {
            run.refresh_bounds();
            run.bounds
                .map_or((Timestamp::MIN, Timestamp::MIN), |bounds| {
                    (bounds.min_call, bounds.max_call)
                })
        })
    }

    pub fn has_call_in(&self, start: Timestamp, end: Timestamp) -> bool {
        with_source!(Self, self, |run| run.visits.values().any(|visit| {
            (start..=end).contains(&visit.arrival) || (start..=end).contains(&visit.departure)
        }))
    }

    pub fn passenger_trip(&self) -> TripRun {
        with_source!(Self, self, |run| run.passenger_trip())
    }

    pub fn stop_times(&self) -> Vec<StopVisit> {
        with_source!(Self, self, |run| run.stop_times().collect())
    }

    #[cfg(test)]
    pub fn from_test_parts(
        trip: TripRun,
        visits: Vec<StopVisit>,
        shapes: Vec<ShapeBinding>,
    ) -> Result<Self> {
        fn build<S: SourceSpec>(
            trip: TripRun,
            visits: Vec<StopVisit>,
            shapes: Vec<ShapeBinding>,
        ) -> Result<PassengerRecord> {
            let shape_ids = trip.shape_ids.clone();
            let mut run = Run::<S>::from_trip(trip)?;
            for visit in visits {
                let visit = Visit::from_edge(visit, run.id)?;
                ensure!(
                    run.visits.insert(visit.stop_sequence, visit).is_none(),
                    "duplicate visit sequence"
                );
            }
            run.geometry = RunGeometry::from_bindings(shape_ids, shapes)?;
            run.refresh_bounds();
            Ok(S::run_into_passenger(run))
        }
        match trip.data.source() {
            Source::MtaBus => build::<MtaBus>(trip, visits, shapes),
            Source::MtaSubway => build::<MtaSubway>(trip, visits, shapes),
            Source::NjtBus => build::<NjtBus>(trip, visits, shapes),
        }
    }

    #[cfg(test)]
    pub fn shapes(&self) -> &[ShapeBinding] {
        with_source!(Self, self, |run| run.geometry.bindings())
    }

    #[cfg(test)]
    pub fn original_id(&self) -> &str {
        with_source!(Self, self, |run| run.metadata.original_id.as_str())
    }

    #[cfg(test)]
    pub fn updated_at(&self) -> Timestamp {
        with_source!(Self, self, |run| run.metadata.updated_at)
    }

    #[cfg(test)]
    pub fn set_original_id(&mut self, value: impl Into<String>) {
        let value = value.into();
        with_source!(Self, self, |run| run.metadata.original_id = value);
    }

    #[cfg(test)]
    pub fn set_route_id(&mut self, value: impl Into<String>) {
        let value = value.into();
        with_source!(Self, self, |run| run.metadata.route_id = value);
    }

    #[cfg(test)]
    pub fn set_updated_at(&mut self, value: Timestamp) {
        with_source!(Self, self, |run| run.metadata.updated_at = value);
    }

    #[cfg(test)]
    pub fn set_visit_times(
        &mut self,
        stop_sequence: i32,
        arrival: Timestamp,
        departure: Timestamp,
    ) {
        with_source!(Self, self, |run| {
            let visit = run.visits.get_mut(&stop_sequence).expect("visit exists");
            visit.arrival = arrival;
            visit.departure = departure;
            run.refresh_bounds();
        });
    }

    #[cfg(test)]
    pub fn to_trip(&self) -> TripRun {
        with_source!(Self, self, |run| run.to_trip())
    }
}

/// Historical vehicle telemetry and GPS sample linked to one run.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(bound(
    serialize = "S::Sample: Serialize",
    deserialize = "S::Sample: DeserializeOwned"
))]
pub struct RunSample<S: SourceSpec> {
    #[serde(with = "jiff::fmt::serde::timestamp::microsecond::required")]
    pub observed_at: Timestamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub point: Option<PointE7>,
    pub vehicle_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_id: Option<String>,
    #[serde(with = "super::compact")]
    pub data: S::Sample,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Visit {
    pub stop_sequence: i32,
    pub stop_id: String,
    #[serde(with = "jiff::fmt::serde::timestamp::microsecond::required")]
    pub arrival: Timestamp,
    #[serde(with = "jiff::fmt::serde::timestamp::microsecond::required")]
    pub departure: Timestamp,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub platform_edges: Vec<String>,
}

impl Visit {
    pub fn from_edge(visit: StopVisit, parent: RunId) -> Result<Self> {
        if visit.trip_id != parent {
            bail!("visit belongs to a different run");
        }
        Ok(Self {
            stop_sequence: visit.stop_sequence,
            stop_id: visit.stop_id,
            arrival: visit.arrival,
            departure: visit.departure,
            platform_edges: visit.platform_edges,
        })
    }

    pub fn into_edge(self, parent: RunId) -> StopVisit {
        StopVisit {
            trip_id: parent,
            stop_sequence: self.stop_sequence,
            stop_id: self.stop_id,
            arrival: self.arrival,
            departure: self.departure,
            platform_edges: self.platform_edges,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(bound(
    serialize = "S::Position: Serialize",
    deserialize = "S::Position: DeserializeOwned"
))]
pub struct Observation<S: SourceSpec> {
    pub vehicle_id: String,
    pub run: Option<RunRef>,
    pub stop_id: Option<String>,
    #[serde(with = "jiff::fmt::serde::timestamp::microsecond::required")]
    pub updated_at: Timestamp,
    pub data: S::Position,
    pub geom: Option<Geom>,
}

impl<S: SourceSpec> Observation<S> {
    pub fn from_collected(observation: CollectedObservation) -> Result<Self> {
        Ok(Self {
            vehicle_id: observation.vehicle_id,
            run: observation.trip_id,
            stop_id: observation.stop_id,
            updated_at: observation.updated_at,
            data: S::position_from_edge(observation.data)?,
            geom: observation.geom,
        })
    }

    pub fn into_edge(self) -> VehicleObservation {
        VehicleObservation {
            vehicle_id: self.vehicle_id,
            trip_id: self.run.map(|run| run.id),
            stop_id: self.stop_id,
            updated_at: self.updated_at,
            data: S::position_into_edge(self.data),
            geom: self.geom,
        }
    }
}
