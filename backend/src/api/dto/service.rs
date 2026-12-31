use super::OccupancyStatus;
use crate::operations::{
    history::ObservationSample,
    identity::{RunId, partition_key},
    service::{RouteInputs, ServiceEncoder, ServiceInputs, StatusSource},
    types::{
        position::{PositionData, SampleData, VehicleObservation},
        trip::{self, TripData},
    },
};
use jiff::civil::Date;
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};
use utoipa::ToSchema;

pub const ENCODER: ServiceEncoder = ServiceEncoder {
    route: encode_route,
    service: encode_service,
};

/// Passenger service for complete routes from one committed source snapshot, or from
/// retained history when `at` is present.
#[derive(Serialize, ToSchema)]
pub struct Service {
    pub source: crate::source::Source,
    /// Successful source commit time in Unix seconds. Absent for retained history.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<i64>,
    /// Requested historical time in Unix seconds. Absent for live reads. Historical
    /// routes contain trips with any retained arrival or departure in `[at, at + 4h]`,
    /// with all of their retained calls and the latest retained observation status in `[at - 5 min, at]`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub at: Option<i64>,
    /// Every matching route, keyed by route ID. A known route with no trips is present
    /// with empty `trips`, `stops`, and call columns. Unknown requested route IDs are omitted.
    pub routes: BTreeMap<String, RouteService>,
}

#[derive(Serialize, ToSchema)]
pub struct RouteService {
    /// Trips on this route, ordered by ID.
    pub trips: Vec<ServiceTrip>,
    /// Eastern service partition dates (`YYYY-MM-DD`) dictionary; `trips[].partition_date` indexes into it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub partition_dates: Vec<String>,
    /// Stop-ID dictionary for this route; `calls.stop` values index into it.
    pub stops: Vec<String>,
    /// Platform-edge ID dictionary for this route; `calls.platform_edges` entries index into it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub platform_edges: Vec<String>,
    pub calls: ServiceCalls,
}

/// Stop calls stored as CSR trip slices and parallel columns of equal length.
#[derive(Serialize, ToSchema)]
pub struct ServiceCalls {
    /// CSR offsets into call columns for each trip (`length = trips.len() + 1`, starting at `0`).
    /// Trip `i` owns call indices `[call_offsets[i], call_offsets[i + 1])` in visit order.
    pub call_offsets: Vec<u32>,
    /// Base Unix seconds subtracted from `arrival` (`0` when empty).
    pub base_time: i64,
    /// Index into the route's `stops`.
    pub stop: Vec<u32>,
    /// Visit order within the trip. Distinct per trip; a repeated stop is a separate visit.
    pub sequence: Vec<i32>,
    /// Predicted or retained arrival minus `base_time` in seconds. Never null.
    pub arrival: Vec<i64>,
    /// Dwell time (`departure - arrival`) in seconds per visit. Omitted when every visit has `0` dwell.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dwell: Option<Vec<i64>>,
    /// Platform-edge indices into `RouteService.platform_edges` per visit.
    /// Omitted when no visit on the route has a platform edge assignment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform_edges: Option<Vec<Vec<u32>>>,
}

#[derive(Clone, Serialize, ToSchema)]
pub struct Consist {
    pub car_count: i32,
    pub car_length_feet: i32,
}

impl From<&trip::Consist> for Consist {
    fn from(value: &trip::Consist) -> Self {
        Self {
            car_count: value.car_count,
            car_length_feet: value.car_length_feet,
        }
    }
}

#[derive(Clone, Serialize, ToSchema)]
pub struct ConsistCar {
    pub number: String,
    #[serde(rename = "type")]
    pub car_type: Option<String>,
}

#[derive(Serialize)]
struct ConsistCarWire<'a> {
    number: &'a str,
    #[serde(rename = "type")]
    car_type: Option<&'a str>,
}

#[derive(Serialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum VehicleOccupancy {
    Count { passengers: i32, capacity: i32 },
    Status { status: OccupancyStatus },
}

#[derive(Serialize, ToSchema)]
pub struct ServiceTrip {
    pub id: RunId,
    /// Index into `RouteService.partition_dates` used by `/trips/{source}/{run_id}/samples`.
    pub partition_date: u32,
    #[schema(example = "01 1615+ 242/SFT")]
    pub vehicle_id: String,
    /// Subway: 1 northbound, 3 southbound. Buses: GTFS direction ID matching catalog
    /// route directions and stop routes.
    pub direction: i16,
    /// Schedule deviation in seconds (negative = early, positive = late).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deviation: Option<i32>,
    /// Trip-level destination headsign when reported directly by the feed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub headsign: Option<String>,
    /// Rail consist dimensions when reported by the feed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub consist: Option<Consist>,
    /// Individual rail cars when reported by the feed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub consist_cars: Vec<ConsistCar>,
    /// Vehicle-reported status for the trip (latest live report, or latest sample in `[at - 5 min, at]`
    /// for historical reads). Omitted when no vehicle report is linked in the window.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<VehicleStatus>,
}

#[derive(Serialize, ToSchema)]
pub struct VehicleStatus {
    /// When the vehicle reported this status, Unix seconds.
    pub updated_at: i64,
    /// Stop the vehicle is at or approaching.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_id: Option<String>,
    /// Present and `false` only when a train has not yet been assigned to its trip.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assigned: Option<bool>,
    /// Provider-reported progress/movement status label.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// Occupancy reported as either an exact passenger count or a discrete status band.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub occupancy: Option<VehicleOccupancy>,
}

// Borrowed wire views mirror the `ToSchema` structs above without cloning per-trip
// or per-call strings and vectors on every route encode.
#[derive(Serialize)]
struct RouteServiceWire<'a> {
    trips: Vec<ServiceTripWire<'a>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    partition_dates: Vec<String>,
    stops: Vec<&'a str>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    platform_edges: Vec<&'a str>,
    calls: ServiceCallsWire,
}

#[derive(Serialize)]
struct ServiceCallsWire {
    call_offsets: Vec<u32>,
    base_time: i64,
    stop: Vec<u32>,
    sequence: Vec<i32>,
    arrival: Vec<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    dwell: Option<Vec<i64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    platform_edges: Option<Vec<Vec<u32>>>,
}

#[derive(Serialize)]
struct ServiceTripWire<'a> {
    id: RunId,
    partition_date: u32,
    vehicle_id: &'a str,
    direction: i16,
    #[serde(skip_serializing_if = "Option::is_none")]
    deviation: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    headsign: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    consist: Option<Consist>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    consist_cars: Vec<ConsistCarWire<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<VehicleStatusWire<'a>>,
}

#[derive(Serialize)]
struct VehicleStatusWire<'a> {
    updated_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    stop_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    assigned: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    occupancy: Option<VehicleOccupancy>,
}

fn count_occupancy(passengers: Option<i32>, capacity: Option<i32>) -> Option<VehicleOccupancy> {
    match (passengers, capacity) {
        (Some(passengers), Some(capacity)) if capacity > 0 => Some(VehicleOccupancy::Count {
            passengers,
            capacity,
        }),
        _ => None,
    }
}

fn status_from_observation(position: &VehicleObservation) -> VehicleStatusWire<'_> {
    let (assigned, status, occupancy) = match &position.data {
        PositionData::MtaSubway(data) => (
            (!data.assigned).then_some(false),
            data.status.as_deref().filter(|s| !s.is_empty()),
            None,
        ),
        PositionData::MtaBus(data) => (
            None,
            data.status.as_deref().filter(|s| !s.is_empty()),
            count_occupancy(data.passengers, data.capacity),
        ),
        PositionData::NjtBus(data) => (
            None,
            None,
            (data.occupancy_status
                != crate::operations::types::position::OccupancyStatus::NoDataAvailable)
                .then_some(VehicleOccupancy::Status {
                    status: data.occupancy_status.into(),
                }),
        ),
    };
    VehicleStatusWire {
        updated_at: position.updated_at.as_second(),
        stop_id: position.stop_id.as_deref(),
        assigned,
        status,
        occupancy,
    }
}

fn status_from_sample(sample: &ObservationSample) -> VehicleStatusWire<'_> {
    let (assigned, status, occupancy) = match &sample.data {
        SampleData::MtaSubway(data) => (
            (!data.assigned).then_some(false),
            data.status
                .as_ref()
                .map(|s| s.as_str())
                .filter(|s| !s.is_empty()),
            None,
        ),
        SampleData::MtaBus(data) => (
            None,
            data.status.as_deref().filter(|s| !s.is_empty()),
            count_occupancy(data.passengers, data.capacity),
        ),
        SampleData::NjtBus(data) => (
            None,
            None,
            (data.occupancy_status
                != crate::operations::types::position::OccupancyStatus::NoDataAvailable)
                .then_some(VehicleOccupancy::Status {
                    status: data.occupancy_status.into(),
                }),
        ),
    };
    VehicleStatusWire {
        updated_at: sample.observed_at.as_second(),
        stop_id: sample.stop_id.as_deref(),
        assigned,
        status,
        occupancy,
    }
}

/// Encode one route on demand. Operations caches these bytes per committed
/// snapshot so overlapping bus selections can reuse the same route blocks.
pub fn encode_route(input: RouteInputs<'_>) -> anyhow::Result<bytes::Bytes> {
    let trips = input.trips;
    let stop_times = input.visits;
    let base_time = input
        .trip_indexes
        .iter()
        .flat_map(|&index| {
            let range = input
                .call_ranges
                .get(&trips[index].id)
                .cloned()
                .unwrap_or_default();
            input.ordered_calls[range]
                .iter()
                .map(|&call_index| stop_times[call_index].arrival.as_second())
        })
        .min()
        .unwrap_or(0);

    let total_calls: usize = input
        .trip_indexes
        .iter()
        .map(|&index| {
            input
                .call_ranges
                .get(&trips[index].id)
                .map_or(0, |range| range.len())
        })
        .sum();
    let mut partition_dates = Vec::new();
    let mut date_indexes: HashMap<Date, u32> = HashMap::new();
    let mut stops = Vec::new();
    let mut stop_indexes: HashMap<&str, u32> = HashMap::new();
    let mut edge_dict = Vec::new();
    let mut edge_indexes: HashMap<&str, u32> = HashMap::new();

    let mut call_offsets = Vec::with_capacity(input.trip_indexes.len() + 1);
    call_offsets.push(0);
    let mut call_stop = Vec::with_capacity(total_calls);
    let mut call_sequence = Vec::with_capacity(total_calls);
    let mut call_arrival = Vec::with_capacity(total_calls);
    let mut dwells = Vec::with_capacity(total_calls);
    let mut any_dwell = false;
    let mut call_edges = Vec::with_capacity(total_calls);
    let mut any_edges = false;

    let mut service_trips = Vec::with_capacity(input.trip_indexes.len());
    for &index in input.trip_indexes {
        let trip = &trips[index];
        let date_index = *date_indexes.entry(trip.partition_date).or_insert_with(|| {
            let idx = partition_dates.len() as u32;
            partition_dates.push(partition_key(trip.partition_date));
            idx
        });
        let status = match input.statuses_source {
            StatusSource::Live(positions) => input
                .statuses
                .get(&trip.id)
                .or_else(|| input.vehicle_statuses.get(&trip.vehicle_id))
                .map(|&pos| status_from_observation(&positions[pos])),
            StatusSource::Historical(anchors) => anchors.get(&trip.id).map(status_from_sample),
        };
        let (deviation, headsign, consist, consist_cars) = match &trip.data {
            TripData::MtaSubway(data) => (
                None,
                None,
                data.consist.as_ref().map(Consist::from),
                data.consist_cars
                    .iter()
                    .map(|car| ConsistCarWire {
                        number: car.number.as_str(),
                        car_type: car.car_type.as_deref(),
                    })
                    .collect(),
            ),
            TripData::MtaBus(data) => (data.deviation, None, None, Vec::new()),
            TripData::NjtBus(data) => (
                data.deviation,
                (!data.headsign.is_empty()).then_some(data.headsign.as_str()),
                None,
                Vec::new(),
            ),
        };
        service_trips.push(ServiceTripWire {
            id: trip.id,
            partition_date: date_index,
            vehicle_id: trip.vehicle_id.as_str(),
            direction: trip.direction,
            deviation,
            headsign,
            consist,
            consist_cars,
            status,
        });
        let range = input.call_ranges.get(&trip.id).cloned().unwrap_or_default();
        for &call_index in &input.ordered_calls[range] {
            let call = &stop_times[call_index];
            let stop = *stop_indexes
                .entry(call.stop_id.as_str())
                .or_insert_with(|| {
                    let idx = stops.len() as u32;
                    stops.push(call.stop_id.as_str());
                    idx
                });
            let arrival = call.arrival.as_second();
            let dwell = call.departure.as_second() - arrival;
            if dwell != 0 {
                any_dwell = true;
            }
            call_stop.push(stop);
            call_sequence.push(call.stop_sequence);
            call_arrival.push(arrival - base_time);
            dwells.push(dwell);
            if !call.platform_edges.is_empty() {
                any_edges = true;
                let mut indices = Vec::with_capacity(call.platform_edges.len());
                for edge in &call.platform_edges {
                    let idx = *edge_indexes.entry(edge.as_str()).or_insert_with(|| {
                        let next = edge_dict.len() as u32;
                        edge_dict.push(edge.as_str());
                        next
                    });
                    indices.push(idx);
                }
                call_edges.push(indices);
            } else {
                call_edges.push(Vec::new());
            }
        }
        call_offsets.push(call_stop.len() as u32);
    }
    let route = RouteServiceWire {
        trips: service_trips,
        partition_dates,
        stops,
        platform_edges: edge_dict,
        calls: ServiceCallsWire {
            call_offsets,
            base_time,
            stop: call_stop,
            sequence: call_sequence,
            arrival: call_arrival,
            dwell: any_dwell.then_some(dwells),
            platform_edges: any_edges.then_some(call_edges),
        },
    };
    Ok(bytes::Bytes::from(serde_json::to_vec(&route)?))
}

/// Assemble cached route blocks without decoding or re-encoding their payloads.
fn encode_service(input: ServiceInputs<'_>) -> anyhow::Result<bytes::Bytes> {
    let estimated = 96
        + input
            .routes
            .iter()
            .map(|(id, block)| id.len() + block.len() + 4)
            .sum::<usize>();
    let mut body = Vec::with_capacity(estimated);
    body.extend_from_slice(b"{\"source\":");
    serde_json::to_writer(&mut body, &input.source)?;
    if let Some(updated_at) = input.updated_at {
        body.extend_from_slice(b",\"updated_at\":");
        serde_json::to_writer(&mut body, &updated_at)?;
    }
    if let Some(at) = input.at {
        body.extend_from_slice(b",\"at\":");
        serde_json::to_writer(&mut body, &at)?;
    }
    body.extend_from_slice(b",\"routes\":{");
    for (position, (id, block)) in input.routes.into_iter().enumerate() {
        if position > 0 {
            body.push(b',');
        }
        serde_json::to_writer(&mut body, id)?;
        body.push(b':');
        body.extend_from_slice(&block);
    }
    body.extend_from_slice(b"}}");
    Ok(bytes::Bytes::from(body))
}
