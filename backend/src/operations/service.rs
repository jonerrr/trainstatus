//! Route-keyed passenger service read model.
//!
//! Field audit (frontend consumers as of the transit API rewrite):
//! - Trips: `id` (links, pins, joins), `vehicle_id` (bus number), `direction` (stop
//!   grouping, bus destination, transfers, charts) and source `data`: subway consist and
//!   cars, bus deviation and NJT headsign. Destinations that depend on catalog names or
//!   route directions are resolved by the client. `original_id`, `shape_ids`,
//!   `created_at` and `updated_at` are not rendered and are omitted.
//! - Status (from the trip's vehicle position): `stop_id` (current/next stop), subway
//!   assignment and status text, MTA bus passengers/capacity/status, NJT occupancy, and
//!   the observation time. Coordinates and bearing belong to the map transport.
//! - Calls: CSR `call_offsets`, `base_time`-relative `arrival`, optional `dwell`,
//!   frozen-visit `last_seen_at`, subway `stop_status` and `platform_edges`, and optional
//!   bus `schedule_relationship`.
use super::history::{History, ObservationSample};
use super::identity::RunId;
use super::{
    ingestor::SourceSnapshot,
    live::LiveSnapshots,
    types::{
        position::{
            MtaBusPositionData, MtaSubwayPositionData, NjtBusPositionData, PositionData,
            SampleData, VehicleObservation,
        },
        trip::{StopVisit, TripRun},
    },
};
use crate::network::index::NetworkIndex;
use crate::source::Source;
use bytes::Bytes;
use jiff::{Timestamp, civil::Date};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    ops::Range,
    sync::{Arc, Mutex, OnceLock},
};

const MAX_ROUTE_IDS: usize = 500;

/// Which routes a service request covers.
pub enum RouteSelection {
    All,
    /// Deduplicated and sorted.
    Routes(Vec<String>),
}

impl RouteSelection {
    /// Parse a comma-separated route list. `None` for an empty list, empty item, or >500 items.
    pub fn parse(raw: &str) -> Option<Self> {
        if raw.is_empty() {
            return None;
        }
        let mut routes = Vec::new();
        for item in raw.split(',') {
            if item.is_empty() || routes.len() >= MAX_ROUTE_IDS {
                return None;
            }
            routes.push(item.to_owned());
        }
        routes.sort();
        routes.dedup();
        Some(Self::Routes(routes))
    }
}

#[derive(Debug)]
pub enum ServiceError {
    /// The source has no committed realtime snapshot yet.
    Unavailable,
    Internal(anyhow::Error),
}

impl<E: Into<anyhow::Error>> From<E> for ServiceError {
    fn from(error: E) -> Self {
        Self::Internal(error.into())
    }
}

enum Inputs {
    Live(Arc<SourceSnapshot>),
    Historical {
        trips: Vec<TripRun>,
        stop_times: Vec<StopVisit>,
        positions: Vec<VehicleObservation>,
    },
}

impl Inputs {
    fn trips(&self) -> &[TripRun] {
        match self {
            Self::Live(snapshot) => &snapshot.trips,
            Self::Historical { trips, .. } => trips,
        }
    }
    fn stop_times(&self) -> &[StopVisit] {
        match self {
            Self::Live(snapshot) => &snapshot.stop_times,
            Self::Historical { stop_times, .. } => stop_times,
        }
    }
    fn positions(&self) -> &[VehicleObservation] {
        match self {
            Self::Live(snapshot) => &snapshot.positions,
            Self::Historical { positions, .. } => positions,
        }
    }
}

struct RouteEntry {
    trips: Vec<usize>,
    block: OnceLock<Bytes>,
}

/// Immutable indexes over one input generation. Route blocks are encoded on first use
/// and shared by later requests against the same generation.
pub struct RouteInputs<'a> {
    pub source: Source,
    pub trips: &'a [TripRun],
    pub visits: &'a [StopVisit],
    pub positions: &'a [VehicleObservation],
    pub trip_indexes: &'a [usize],
    pub call_ranges: &'a HashMap<RunId, Range<usize>>,
    pub ordered_calls: &'a [usize],
    pub statuses: &'a HashMap<RunId, usize>,
    pub vehicle_statuses: &'a HashMap<String, usize>,
}
pub struct ServiceInputs<'a> {
    pub source: Source,
    pub updated_at: Option<i64>,
    pub at: Option<i64>,
    pub routes: Vec<(&'a str, Bytes)>,
}

#[derive(Clone, Copy)]
pub struct ServiceEncoder {
    pub route: fn(RouteInputs<'_>) -> anyhow::Result<Bytes>,
    pub service: fn(ServiceInputs<'_>) -> anyhow::Result<Bytes>,
}

pub struct ServiceSnapshot {
    encoder: ServiceEncoder,
    source: Source,
    at: Option<i64>,
    inputs: Inputs,
    // Stable route order keeps cached whole-source response bytes deterministic.
    routes: BTreeMap<String, RouteEntry>,
    /// Ranges into `ordered_calls` by trip ID.
    call_ranges: HashMap<RunId, Range<usize>>,
    /// Stop-time indexes ordered by trip ID then sequence.
    ordered_calls: Vec<usize>,
    statuses: HashMap<RunId, usize>,
    vehicle_statuses: HashMap<String, usize>,
    // Assemble and cache the whole-source response bytes + BLAKE3 ETag once per generation.
    whole: OnceLock<(Bytes, String)>,
}

impl ServiceSnapshot {
    fn new(
        source: Source,
        at: Option<i64>,
        inputs: Inputs,
        route_ids: impl IntoIterator<Item = String>,
        encoder: ServiceEncoder,
    ) -> Self {
        let mut routes: BTreeMap<String, RouteEntry> = route_ids
            .into_iter()
            .map(|id| {
                (
                    id,
                    RouteEntry {
                        trips: vec![],
                        block: OnceLock::new(),
                    },
                )
            })
            .collect();
        let trips = inputs.trips();
        for (index, trip) in trips.iter().enumerate() {
            routes
                .entry(trip.route_id.clone())
                .or_insert_with(|| RouteEntry {
                    trips: vec![],
                    block: OnceLock::new(),
                })
                .trips
                .push(index);
        }
        for entry in routes.values_mut() {
            entry.trips.sort_by_key(|&index| trips[index].id);
        }

        let stop_times = inputs.stop_times();
        let mut ordered_calls: Vec<usize> = (0..stop_times.len()).collect();
        ordered_calls.sort_by_key(|&index| {
            let call = &stop_times[index];
            (call.trip_id, call.stop_sequence)
        });
        let mut call_ranges = HashMap::new();
        let mut start = 0;
        for end in 1..=ordered_calls.len() {
            let trip_id = stop_times[ordered_calls[start]].trip_id;
            if end == ordered_calls.len() || stop_times[ordered_calls[end]].trip_id != trip_id {
                call_ranges.insert(trip_id, start..end);
                start = end;
            }
        }

        let mut statuses = HashMap::new();
        let mut vehicle_statuses = HashMap::new();
        for (index, position) in inputs.positions().iter().enumerate() {
            match position.trip_id {
                Some(trip_id) => {
                    statuses.insert(trip_id, index);
                }
                None => {
                    vehicle_statuses.insert(position.vehicle_id.clone(), index);
                }
            }
        }

        Self {
            encoder,
            source,
            at,
            inputs,
            routes,
            call_ranges,
            ordered_calls,
            statuses,
            vehicle_statuses,
            whole: OnceLock::new(),
        }
    }

    fn block(&self, entry: &RouteEntry) -> anyhow::Result<Bytes> {
        if let Some(block) = entry.block.get() {
            return Ok(block.clone());
        }
        let block = (self.encoder.route)(RouteInputs {
            source: self.source,
            trips: self.inputs.trips(),
            visits: self.inputs.stop_times(),
            positions: self.inputs.positions(),
            trip_indexes: &entry.trips,
            call_ranges: &self.call_ranges,
            ordered_calls: &self.ordered_calls,
            statuses: &self.statuses,
            vehicle_statuses: &self.vehicle_statuses,
        })?;
        Ok(entry.block.get_or_init(|| block).clone())
    }

    fn assemble<'a>(
        &self,
        routes: impl IntoIterator<Item = (&'a String, &'a RouteEntry)>,
    ) -> anyhow::Result<Bytes> {
        (self.encoder.service)(ServiceInputs {
            source: self.source,
            updated_at: match &self.inputs {
                Inputs::Live(snapshot) => Some(snapshot.committed_at.as_second()),
                Inputs::Historical { .. } => None,
            },
            at: self.at,
            routes: routes
                .into_iter()
                .map(|(id, entry)| Ok((id.as_str(), self.block(entry)?)))
                .collect::<anyhow::Result<_>>()?,
        })
    }

    /// Encoded JSON response and BLAKE3 ETag for the selection, omitting unknown route IDs.
    pub fn encode(&self, selection: &RouteSelection) -> Result<(Bytes, String), ServiceError> {
        match selection {
            RouteSelection::All => {
                if let Some(whole) = self.whole.get() {
                    return Ok(whole.clone());
                }
                let body = self.assemble(&self.routes)?;
                let etag = blake3::hash(&body).to_hex().to_string();
                Ok(self.whole.get_or_init(|| (body, etag)).clone())
            }
            RouteSelection::Routes(ids) => {
                let body =
                    self.assemble(ids.iter().filter_map(|id| self.routes.get_key_value(id)))?;
                let etag = blake3::hash(&body).to_hex().to_string();
                Ok((body, etag))
            }
        }
    }
}

fn observation_from_sample(run_id: RunId, sample: ObservationSample) -> VehicleObservation {
    VehicleObservation {
        vehicle_id: sample.vehicle_id,
        trip_id: Some(run_id),
        stop_id: sample.stop_id,
        updated_at: sample.observed_at,
        data: match sample.data {
            SampleData::MtaSubway(data) => PositionData::MtaSubway(MtaSubwayPositionData {
                assigned: data.assigned,
                status: data.status.map(|status| status.as_str().to_owned()),
            }),
            SampleData::MtaBus(data) => PositionData::MtaBus(MtaBusPositionData {
                bearing: data.bearing,
                passengers: data.passengers,
                capacity: data.capacity,
                status: data.status,
                phase: data.phase,
            }),
            SampleData::NjtBus(data) => PositionData::NjtBus(NjtBusPositionData {
                occupancy_status: data.occupancy_status,
            }),
        },
        geom: None,
    }
}

/// Serves passenger service from the committed live snapshot or retained history.
#[derive(Clone)]
pub struct Operations {
    encoder: ServiceEncoder,
    history: History,
    live_snapshots: LiveSnapshots,
    network: NetworkIndex,
    current: Arc<[Mutex<Option<Arc<ServiceSnapshot>>>; Source::ALL.len()]>,
}

impl Operations {
    pub fn new(
        history: History,
        live_snapshots: LiveSnapshots,
        network: NetworkIndex,
        encoder: ServiceEncoder,
    ) -> Self {
        Self {
            encoder,
            history,
            live_snapshots,
            network,
            current: Arc::new(std::array::from_fn(|_| Mutex::new(None))),
        }
    }

    /// Passenger indexes for the latest committed generation, built once per generation.
    /// Only the latest generation is retained; earlier ones live while requests hold them.
    pub fn live(&self, source: Source) -> Result<Arc<ServiceSnapshot>, ServiceError> {
        let persisted = self
            .live_snapshots
            .get(source)
            .ok_or(ServiceError::Unavailable)?;
        {
            let current = self.current[source.index()].lock().unwrap();
            if let Some(snapshot) = current.as_ref()
                && let Inputs::Live(pinned) = &snapshot.inputs
                && Arc::ptr_eq(pinned, &persisted)
            {
                return Ok(snapshot.clone());
            }
        }
        let route_ids: Vec<String> = persisted.network_revision.routes.keys().cloned().collect();
        let built = Arc::new(ServiceSnapshot::new(
            source,
            None,
            Inputs::Live(persisted.clone()),
            route_ids,
            self.encoder,
        ));
        let mut current = self.current[source.index()].lock().unwrap();
        if let Some(existing) = current.as_ref()
            && let Inputs::Live(pinned) = &existing.inputs
            && Arc::ptr_eq(pinned, &persisted)
        {
            return Ok(existing.clone());
        }
        *current = Some(built.clone());
        Ok(built)
    }

    pub async fn historical(
        &self,
        source: Source,
        at: Timestamp,
        selection: &RouteSelection,
    ) -> Result<Bytes, ServiceError> {
        let known: HashSet<String> = self
            .network
            .get(source)
            .ok_or(ServiceError::Unavailable)?
            .routes
            .keys()
            .cloned()
            .collect();
        let route_ids: Vec<String> = match selection {
            RouteSelection::All => known.into_iter().collect(),
            RouteSelection::Routes(ids) => {
                let mut matched: Vec<String> = ids
                    .iter()
                    .filter(|id| self.network.route(source, id).is_some())
                    .map(|id| id.to_uppercase())
                    .collect();
                matched.sort();
                matched.dedup();
                matched
            }
        };
        if matches!(selection, RouteSelection::Routes(_)) && route_ids.is_empty() {
            let empty = ServiceSnapshot::new(
                source,
                Some(at.as_second()),
                Inputs::Historical {
                    trips: vec![],
                    stop_times: vec![],
                    positions: vec![],
                },
                vec![],
                self.encoder,
            );
            return empty.assemble(&empty.routes).map_err(ServiceError::from);
        }
        let retained = self
            .history
            .load(
                source,
                at,
                matches!(selection, RouteSelection::Routes(_)).then_some(route_ids.as_slice()),
            )
            .await?;
        let positions = retained
            .anchors
            .into_iter()
            .map(|(run_id, sample)| observation_from_sample(run_id, sample))
            .collect();
        let snapshot = ServiceSnapshot::new(
            source,
            Some(at.as_second()),
            Inputs::Historical {
                trips: retained.trips,
                stop_times: retained.stop_times,
                positions,
            },
            route_ids,
            self.encoder,
        );
        // Unknown IDs were already filtered out, so the snapshot's routes match the selection.
        snapshot
            .assemble(&snapshot.routes)
            .map_err(ServiceError::from)
    }

    /// Loads retained observation samples for one run, optionally bounded to `[start, end]`.
    pub async fn run_samples(
        &self,
        source: Source,
        run_id: RunId,
        partition_date: Date,
        window: Option<(Timestamp, Timestamp)>,
    ) -> anyhow::Result<Vec<ObservationSample>> {
        match window {
            Some((start, end)) => {
                self.history
                    .load_run_samples(source, run_id, partition_date, start, end)
                    .await
            }
            None => {
                self.history
                    .load_all_run_samples(source, run_id, partition_date)
                    .await
            }
        }
    }
}

#[cfg(test)]
#[path = "tests/service.rs"]
mod tests;
