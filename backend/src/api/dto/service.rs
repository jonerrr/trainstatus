use crate::operations::identity::{RunId, partition_key};
use crate::operations::types::{
    position::{PositionData, VehicleObservation},
    trip::{StopScheduleRelationship, StopTimeData},
};
use crate::source::Source;
use serde::Serialize;
use std::collections::BTreeMap;
use utoipa::ToSchema;

pub const ENCODER: crate::operations::service::ServiceEncoder =
    crate::operations::service::ServiceEncoder {
        route: encode_route,
        service: encode_service,
    };

/// Passenger service for complete routes from one committed source snapshot, or from
/// retained history when `at` is present.
#[derive(Serialize, ToSchema)]
pub struct Service {
    pub source: Source,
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
    /// Stop-ID dictionary for this route; `calls.stop` values index into it.
    pub stops: Vec<String>,
    pub calls: ServiceCalls,
}

/// Stop calls stored as CSR trip slices and parallel columns of equal length.
#[derive(Serialize, ToSchema)]
pub struct ServiceCalls {
    /// CSR offsets into call columns for each trip (`length = trips.len() + 1`, starting at `0`).
    /// Trip `i` owns call indices `[call_offsets[i], call_offsets[i + 1])` in visit order.
    pub call_offsets: Vec<u32>,
    /// Base Unix seconds subtracted from `arrival` and `last_seen_at` (`0` when empty).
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
    /// Feed timestamp when each visit was last seen (`updated_at - base_time` seconds).
    /// Omitted when empty or every visit equals its trip's `updated_at`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen_at: Option<Vec<i64>>,
    /// Subway stop status per visit (`EN_ROUTE`, `ARRIVING`, `AT_STATION`, `DEPARTED`, `PRESUMED_DEPARTED`).
    /// Absent for bus sources.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_status: Option<Vec<String>>,
    /// GTFS-Realtime schedule relationship per visit for bus sources. Omitted when all visits are `Scheduled`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule_relationship: Option<Vec<StopScheduleRelationship>>,
    /// Subway platform-edge IDs per visit, aligned with the other call columns.
    /// Absent for sources without platform assignments; an empty entry means unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform_edges: Option<Vec<Vec<String>>>,
}

#[derive(Serialize, ToSchema)]
pub struct ServiceTrip {
    pub id: RunId,
    /// Eastern service partition date (`YYYY-MM-DD`) used by `/trips/{source}/{run_id}/samples`.
    pub partition_date: String,
    #[schema(example = "01 1615+ 242/SFT")]
    pub vehicle_id: String,
    /// Subway: 1 northbound, 3 southbound. Buses: GTFS direction ID matching catalog
    /// route directions and stop routes.
    pub direction: i16,
    pub data: crate::operations::types::trip::TripData,
    /// Vehicle-reported status for the trip (latest live report, or latest sample in `[at - 5 min, at]`
    /// for historical reads). Null when no vehicle report is linked in the window.
    pub status: Option<VehicleStatus>,
}

#[derive(Serialize, ToSchema)]
pub struct VehicleStatus {
    /// When the vehicle reported this status, Unix seconds.
    pub updated_at: i64,
    /// Stop the vehicle is at or approaching.
    pub stop_id: Option<String>,
    pub data: VehicleStatusData,
}

#[derive(Serialize, ToSchema)]
#[serde(tag = "source", rename_all = "snake_case")]
pub enum VehicleStatusData {
    MtaSubway {
        /// False when the train has not yet been assigned to its trip.
        assigned: bool,
        status: Option<String>,
    },
    MtaBus {
        passengers: Option<i32>,
        capacity: Option<i32>,
        status: Option<String>,
    },
    NjtBus {
        occupancy_status: crate::operations::types::position::OccupancyStatus,
    },
}

// VehicleObservation also carries geometry, vehicle/run IDs and provider fields.
// Passenger status omits those and encodes the report time as Unix seconds.
impl From<&VehicleObservation> for VehicleStatus {
    fn from(position: &VehicleObservation) -> Self {
        Self {
            updated_at: position.updated_at.as_second(),
            stop_id: position.stop_id.clone(),
            data: match &position.data {
                PositionData::MtaSubway(data) => VehicleStatusData::MtaSubway {
                    assigned: data.assigned,
                    status: data.status.clone(),
                },
                PositionData::MtaBus(data) => VehicleStatusData::MtaBus {
                    passengers: data.passengers,
                    capacity: data.capacity,
                    status: data.status.clone(),
                },
                PositionData::NjtBus(data) => VehicleStatusData::NjtBus {
                    occupancy_status: data.occupancy_status,
                },
            },
        }
    }
}

/// Encode one route on demand. Operations caches these bytes per committed
/// snapshot so overlapping bus selections can reuse the same route blocks.
pub fn encode_route(
    input: crate::operations::service::RouteInputs<'_>,
) -> anyhow::Result<bytes::Bytes> {
    let trips = input.trips;
    let stop_times = input.visits;
    let positions = input.positions;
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
    let mut stops = vec![];
    let mut stop_indexes: std::collections::HashMap<&str, u32> = std::collections::HashMap::new();
    let mut call_offsets = Vec::with_capacity(input.trip_indexes.len() + 1);
    call_offsets.push(0);
    let mut call_stop = Vec::with_capacity(total_calls);
    let mut call_sequence = Vec::with_capacity(total_calls);
    let mut call_arrival = Vec::with_capacity(total_calls);
    let mut dwells = Vec::with_capacity(total_calls);
    let mut any_dwell = false;
    let mut last_seen = Vec::with_capacity(total_calls);
    let mut any_frozen = false;
    let mut stop_statuses =
        (input.source == Source::MtaSubway).then(|| Vec::with_capacity(total_calls));
    let mut schedule_rels =
        (input.source != Source::MtaSubway).then(|| Vec::with_capacity(total_calls));
    let mut any_non_scheduled = false;
    let mut platform_edges =
        (input.source == Source::MtaSubway).then(|| Vec::with_capacity(total_calls));

    let mut service_trips = Vec::with_capacity(input.trip_indexes.len());
    for &index in input.trip_indexes {
        let trip = &trips[index];
        let status = input
            .statuses
            .get(&trip.id)
            .or_else(|| input.vehicle_statuses.get(&trip.vehicle_id))
            .map(|&position| VehicleStatus::from(&positions[position]));
        service_trips.push(ServiceTrip {
            id: trip.id,
            partition_date: partition_key(trip.partition_date),
            vehicle_id: trip.vehicle_id.clone(),
            direction: trip.direction,
            data: trip.data.clone(),
            status,
        });
        let trip_updated_at = trip.updated_at.as_second();
        let range = input.call_ranges.get(&trip.id).cloned().unwrap_or_default();
        for &call_index in &input.ordered_calls[range] {
            let call = &stop_times[call_index];
            let stop = *stop_indexes.entry(&call.stop_id).or_insert_with(|| {
                stops.push(call.stop_id.clone());
                stops.len() as u32 - 1
            });
            let arrival = call.arrival.as_second();
            let dwell = call.departure.as_second() - arrival;
            if dwell != 0 {
                any_dwell = true;
            }
            let seen_at = call.updated_at.as_second();
            if seen_at != trip_updated_at {
                any_frozen = true;
            }
            call_stop.push(stop);
            call_sequence.push(call.stop_sequence);
            call_arrival.push(arrival - base_time);
            dwells.push(dwell);
            last_seen.push(seen_at - base_time);
            match &call.data {
                StopTimeData::MtaSubway(data) => {
                    if let Some(statuses) = &mut stop_statuses {
                        statuses.push(data.status.as_str().to_owned());
                    }
                    if let Some(edges) = &mut platform_edges {
                        edges.push(data.platform_edges.clone());
                    }
                }
                StopTimeData::MtaBus(data) | StopTimeData::NjtBus(data) => {
                    if data.schedule_relationship != StopScheduleRelationship::Scheduled {
                        any_non_scheduled = true;
                    }
                    if let Some(rels) = &mut schedule_rels {
                        rels.push(data.schedule_relationship);
                    }
                }
            }
        }
        call_offsets.push(call_stop.len() as u32);
    }
    let route = RouteService {
        trips: service_trips,
        stops,
        calls: ServiceCalls {
            call_offsets,
            base_time,
            stop: call_stop,
            sequence: call_sequence,
            arrival: call_arrival,
            dwell: any_dwell.then_some(dwells),
            last_seen_at: any_frozen.then_some(last_seen),
            stop_status: stop_statuses,
            schedule_relationship: schedule_rels.filter(|_| any_non_scheduled),
            platform_edges,
        },
    };
    Ok(bytes::Bytes::from(serde_json::to_vec(&route)?))
}

/// Assemble cached route blocks without decoding or re-encoding their payloads.
/// Catalogs are encoded once per import; service requests combine different
/// selections of cached routes, so serializing an owned `Service` would repeat
/// route decoding and encoding on every request.
fn encode_service(
    input: crate::operations::service::ServiceInputs<'_>,
) -> anyhow::Result<bytes::Bytes> {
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
