use crate::integrations::{
    http,
    provider::{Input, Inputs},
};
use crate::operations::{
    identity::{RunId, RunRef, service_date},
    source::{CollectedObservation, CollectedSnapshot, CollectedTrip, CollectedVisit},
    types::{
        position::{MtaSubwayPositionData, PositionData},
        trip::{
            Consist, ConsistCar, MtaSubwayStopTimeData, MtaSubwayTripData, StopTimeData,
            SubwayStopStatus, TripData,
        },
    },
};
use crate::source::Source;
use jiff::Timestamp;
use serde::Deserialize;
use tracing::warn;

const SUBWAY_TRIPS_URL: &str = concat!(env!("MTA_API_URL"), "/v1/subway/trips");

// --- Helium trips response structs ---

#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
struct HeliumTripsResponse {
    trips: Vec<HeliumTrip>,
    // not sure what this is for
    // stale_route_ids: Vec<String>,
}

#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
struct HeliumTrip {
    route_id: String,
    direction: String,
    trip_id: String,
    #[serde(default)]
    shape_segment_ids: Vec<String>,
    is_assigned: bool,
    estimated_longitude: Option<f64>,
    estimated_latitude: Option<f64>,
    consist: Option<HeliumConsist>,
    stops: Vec<HeliumTripStop>,
    updated_at: Option<i64>,
    #[serde(default)]
    consist_cars: Vec<HeliumConsistCar>,
}

#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
struct HeliumConsistCar {
    number: String,
    #[serde(rename = "type")]
    car_type: Option<String>,
}

#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
struct HeliumConsist {
    car_count: i32,
    car_length_feet: i32,
}

#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
struct HeliumTripStop {
    station_id: i32,
    // bubble_id: String,
    // section_id: String,
    #[serde(default)]
    platform_edges: Vec<String>,
    est_arrive_at: i64,
    stop_status: String,
    // #[serde(default)]
    // transfers: Vec<String>,
    // #[serde(default)]
    // rail_transfers: Vec<String>,
}

pub async fn collect(
    inputs: Inputs<'_>,
    revision: std::sync::Arc<crate::network::index::NetworkRevision>,
) -> anyhow::Result<CollectedSnapshot> {
    let response = inputs
        .json(Input::new("trips"), |_| {
            http::realtime().get(SUBWAY_TRIPS_URL)
        })
        .await?;
    let mut snapshot = build_realtime_from_response(response);
    snapshot.network_revision = Some(revision);
    Ok(snapshot)
}

pub fn build_realtime_from_fixture(
    payload: serde_json::Value,
) -> anyhow::Result<CollectedSnapshot> {
    let response = serde_json::from_value::<HeliumTripsResponse>(payload)?;
    Ok(build_realtime_from_response(response))
}

fn build_realtime_from_response(response: HeliumTripsResponse) -> CollectedSnapshot {
    let mut trips = Vec::new();
    let mut positions = Vec::new();

    for helium_trip in response.trips {
        let Some(direction) = normalize_subway_direction(&helium_trip.direction) else {
            warn!(
                trainstatus.source = Source::MtaSubway.as_str(),
                direction = %helium_trip.direction,
                trainstatus.trip.id = %helium_trip.trip_id,
                "Unknown direction"
            );
            continue;
        };

        // Date-less Helium IDs are placed relative to the provider observation,
        // rather than the polling clock, so retries do not change run identity.
        let reference = helium_trip
            .updated_at
            .and_then(|ts| Timestamp::from_second(ts).ok())
            .or_else(|| {
                helium_trip
                    .stops
                    .first()
                    .and_then(|stop| Timestamp::from_second(stop.est_arrive_at).ok())
            });
        let Some(reference) = reference else {
            continue;
        };
        let Some(created_at) = parse_created_at_from_trip_id(&helium_trip.trip_id, reference)
        else {
            warn!(
                trainstatus.source = Source::MtaSubway.as_str(),
                trainstatus.trip.id = %helium_trip.trip_id,
                "Invalid subway run identity"
            );
            continue;
        };

        let updated_at = helium_trip
            .updated_at
            .and_then(|ts| Timestamp::from_second(ts).ok())
            .unwrap_or(reference);

        let consist = helium_trip.consist.as_ref().map(|c| Consist {
            car_count: c.car_count,
            car_length_feet: c.car_length_feet,
        });

        let service_date = service_date(Source::MtaSubway, created_at);
        let Some(run_id) = RunId::mta_subway(&helium_trip.trip_id, service_date) else {
            warn!(
                trainstatus.source = Source::MtaSubway.as_str(),
                trainstatus.trip.id = %helium_trip.trip_id,
                "Invalid subway run identity"
            );
            continue;
        };
        let trip = CollectedTrip {
            id: run_id,
            original_id: helium_trip.trip_id.clone(),
            route_id: helium_trip.route_id.clone(),
            shape_ids: helium_trip.shape_segment_ids.clone(),
            direction,
            created_at,
            partition_date: service_date,
            vehicle_id: helium_trip.trip_id.clone(),
            updated_at,
            data: TripData::MtaSubway(MtaSubwayTripData {
                consist,
                consist_cars: helium_trip
                    .consist_cars
                    .into_iter()
                    .map(|c| ConsistCar {
                        number: c.number,
                        car_type: c.car_type,
                    })
                    .collect(),
            }),
        };

        // Helium lists the whole itinerary, departed stops included, so the array
        // position is a stable visit order.
        let stop_times = helium_trip
            .stops
            .iter()
            .enumerate()
            .filter_map(|(index, stop)| {
                let arrival = Timestamp::from_second(stop.est_arrive_at).ok()?;
                Some(CollectedVisit {
                    trip_id: run_id,
                    stop_sequence: i32::try_from(index).ok()?,
                    stop_id: stop.station_id.to_string(),
                    arrival,
                    departure: arrival,
                    updated_at,
                    data: StopTimeData::MtaSubway(MtaSubwayStopTimeData {
                        status: SubwayStopStatus::from_provider(&stop.stop_status),
                        platform_edges: stop.platform_edges.clone(),
                    }),
                })
            })
            .collect::<Vec<_>>();

        let current_stop = helium_trip.stops.iter().find(|s| {
            matches!(
                SubwayStopStatus::from_provider(&s.stop_status),
                SubwayStopStatus::EnRoute
                    | SubwayStopStatus::Arriving
                    | SubwayStopStatus::AtStation
            )
        });

        if let Some(stop) = current_stop {
            let geom = match (
                helium_trip.estimated_longitude,
                helium_trip.estimated_latitude,
            ) {
                (Some(lon), Some(lat)) => Some(geo::Point::new(lon, lat)),
                _ => None,
            };

            positions.push(CollectedObservation {
                vehicle_id: helium_trip.trip_id.clone(),
                trip_id: Some(RunRef {
                    id: run_id,
                    partition_date: service_date,
                }),
                stop_id: Some(stop.station_id.to_string()),
                updated_at,
                geom: geom.map(|g| g.into()),
                data: PositionData::MtaSubway(MtaSubwayPositionData {
                    assigned: helium_trip.is_assigned,
                    status: Some(stop.stop_status.clone()),
                }),
            });
        }

        trips.push((trip, stop_times));
    }

    CollectedSnapshot {
        source: Source::MtaSubway,
        network_revision: None,
        renormalize: None,
        trips,
        positions,
    }
}

// --- Helpers ---

fn normalize_subway_direction(direction: &str) -> Option<i16> {
    match direction {
        "NORTH" | "EAST" => Some(1),
        "SOUTH" | "WEST" => Some(3),
        _ => None,
    }
}

/// Try to parse a created_at timestamp from the Helium trip_id.
///
/// TripRun ID format: `<prefix><route> <HHMM>[+] <origin>/<dest>`
/// Examples: `"1W 2009 WHL/DIT"`, `"01 1845+ 242/SFT"`, `"0L 1941+RPY/8AV"`
///
/// The 4-digit number is the scheduled origin departure time in Eastern Time (HHMM).
/// The `+` suffix means add 30 seconds (e.g., `1845+` = 18:45:30).
///
/// Since the trip ID has no date component, we infer the service date from `now`:
/// - Get today's date in Eastern Time
/// - If the resulting datetime is >6 hours in the future, use yesterday (trip from previous day still in feed)
/// - If the resulting datetime is >18 hours in the past, use tomorrow (trip just past midnight)
fn parse_created_at_from_trip_id(trip_id: &str, now: Timestamp) -> Option<Timestamp> {
    let parts: Vec<&str> = trip_id.split_whitespace().collect();
    if parts.len() < 2 {
        return None;
    }

    // The time token may have a + suffix (possibly concatenated with the next field, e.g. "1941+RPY/8AV")
    let time_token = parts[1];
    let digits: String = time_token
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();

    if digits.len() != 4 {
        return None;
    }

    let hh: u32 = digits[..2].parse().ok()?;
    let mm: u32 = digits[2..].parse().ok()?;
    // '+' immediately after the digits means add 30 seconds
    let has_plus = time_token.chars().nth(digits.len()) == Some('+');
    let ss: u32 = if has_plus { 30 } else { 0 };

    // Helium HHMM is provider wall time, not elapsed GTFS service time.
    let origin_time = jiff::civil::Time::new(hh as i8, mm as i8, ss as i8, 0).ok()?;

    // Determine the service date in the agency-local timezone. Evaluate yesterday,
    // today, and tomorrow independently so a DST spring-forward gap on one date
    // does not abort selection of a valid adjacent date.
    let tz = Source::MtaSubway.timezone();
    let today_et = now.to_zoned_datetime(tz.clone()).date();
    let min_diff = jiff::SignedDuration::from_hours(-18);
    let max_diff = jiff::SignedDuration::from_hours(6);
    let mut best: Option<(jiff::SignedDuration, Timestamp)> = None;
    for date in [
        today_et.yesterday().ok(),
        Some(today_et),
        today_et.tomorrow().ok(),
    ]
    .into_iter()
    .flatten()
    {
        let Some(candidate) = CollectedTrip::created_at(date, origin_time, &tz) else {
            continue;
        };
        let diff = candidate.duration_since(now);
        if diff >= min_diff && diff <= max_diff {
            let abs = diff.abs();
            if best.is_none_or(|(best_abs, _)| abs < best_abs) {
                best = Some((abs, candidate));
            }
        }
    }
    best.map(|(_, ts)| ts)
}

#[cfg(test)]
#[path = "tests/realtime.rs"]
mod tests;
