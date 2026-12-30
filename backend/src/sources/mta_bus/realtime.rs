use super::AGENCIES;
use crate::feed::{FeedMessage, TripUpdate, VehiclePosition};
use crate::integrations::provider::Inputs;
use crate::integrations::{gtfs_realtime, http, oba};
use crate::operations::{
    identity::{RunId, RunRef},
    normalize::gtfs_start,
    source::{CollectedObservation, CollectedSnapshot, CollectedTrip, CollectedVisit},
    types::{
        position::{MtaBusPositionData, PositionData},
        trip::{BusStopTimeData, MtaBusData, StopScheduleRelationship, StopTimeData, TripData},
    },
};
use crate::source::Source;
use geo::Point;
use jiff::Timestamp;
use std::collections::HashMap;
use tracing::{debug, error, warn};

pub struct MtaBusRealtime;

const TRIP_UPDATES_URL: &str = "https://gtfsrt.prod.obanyc.com/tripUpdates";
const VEHICLE_POSITIONS_URL: &str = "https://gtfsrt.prod.obanyc.com/vehiclePositions";
const TRIP_UPDATES: &str = "mta_bus-trips";
const VEHICLE_POSITIONS: &str = "mta_bus-positions";

impl MtaBusRealtime {
    /// Fetch OBA data from all MTA agencies concurrently.
    async fn fetch_oba_data(&self, inputs: Inputs<'_>) -> anyhow::Result<Vec<oba::VehicleStatus>> {
        let results = futures::future::join_all(AGENCIES.iter().copied().map(|agency| {
            let url = format!(
                "https://bustime.mta.info/api/where/vehicles-for-agency/{}.json",
                agency
            );
            async move {
                (
                    agency,
                    oba::fetch_vehicles(inputs, agency, |providers| {
                        http::realtime()
                            .get(url)
                            .query(&[("key", providers.mta_oba_api_key.as_str())])
                            .timeout(std::time::Duration::from_secs(5))
                    })
                    .await,
                )
            }
        }))
        .await;

        let mut all_vehicles = vec![];
        for (agency, result) in results {
            match result {
                Ok(vehicles) => {
                    debug!(
                        trainstatus.source = Source::MtaBus.as_str(),
                        agency,
                        vehicle_count = vehicles.len(),
                        "Fetched OBA vehicles"
                    );
                    all_vehicles.extend(vehicles);
                }
                Err(e) => {
                    warn!(
                        trainstatus.source = Source::MtaBus.as_str(),
                        agency,
                        error.message = %format_args!("{e:#}"),
                        "Failed to fetch OBA data"
                    );
                }
            }
        }

        if all_vehicles.is_empty() {
            anyhow::bail!("No vehicles returned from any MTA OBA agency");
        }

        Ok(all_vehicles)
    }
    async fn fetch_feeds(&self, inputs: Inputs<'_>) -> anyhow::Result<Vec<FeedMessage>> {
        gtfs_realtime::fetch_feeds(
            inputs,
            vec![
                (
                    TRIP_UPDATES,
                    gtfs_realtime::get_bytes(inputs, TRIP_UPDATES, TRIP_UPDATES_URL),
                ),
                (
                    VEHICLE_POSITIONS,
                    gtfs_realtime::get_bytes(inputs, VEHICLE_POSITIONS, VEHICLE_POSITIONS_URL),
                ),
            ],
        )
        .await
    }

    pub async fn collect_inputs(&self, inputs: Inputs<'_>) -> anyhow::Result<CollectedSnapshot> {
        let (feeds, oba_result) =
            tokio::join!(self.fetch_feeds(inputs), self.fetch_oba_data(inputs));
        let feeds = feeds?;
        let oba = oba_result.unwrap_or_else(|error| {
            error!(
                trainstatus.source = Source::MtaBus.as_str(),
                error.message = %format_args!("{error:#}"),
                "OBA fetch failed"
            );
            Vec::new()
        });
        Ok(self.build_snapshot(feeds, oba))
    }

    fn process_trip(
        &self,
        update: TripUpdate,
        observed_at: Option<Timestamp>,
    ) -> (Option<CollectedTrip>, Vec<CollectedVisit>) {
        let trip_desc = update.trip;

        // Extract trip ID and route ID
        let mta_id = match trip_desc.trip_id {
            Some(id) => id,
            None => return (None, vec![]),
        };
        let route_id = match trip_desc.route_id {
            Some(id) => parse_prefixed_id(id),
            None => return (None, vec![]),
        };

        // TODO: handle cancelled trips using vehicle.schedule_relationship
        // Extract vehicle/bus ID from the TripUpdate
        let vehicle_id = match gtfs_realtime::vehicle_id(update.vehicle.as_ref()) {
            Some(id) => parse_prefixed_id(id),
            None => return (None, vec![]),
        };

        // Parse direction from trip descriptor
        // For buses, direction is typically 0 or 1
        let direction = match trip_desc.direction_id {
            Some(d) => d as i16,
            None => {
                // TODO: remove warning after confirming that all bus trips have direction_id populated
                warn!(
                    trainstatus.source = Source::MtaBus.as_str(),
                    trainstatus.trip.id = %mta_id,
                    "Missing direction_id in trip descriptor"
                );

                return (None, vec![]);
            }
        };
        // Parse start date and time
        let start_date_str = match trip_desc.start_date {
            Some(d) => d,
            None => return (None, vec![]),
        };
        let start_date = match jiff::civil::Date::strptime("%Y%m%d", &start_date_str) {
            Ok(d) => d,
            Err(_) => return (None, vec![]),
        };

        // Provider origin tokens are elapsed centiminutes, including values beyond 24h.
        // Nonstandard IDs without an origin retain only a service-day anchor;
        // this timestamp is neither run identity nor a claimed physical departure.
        let elapsed = parse_bus_origin_time(&mta_id).unwrap_or_else(|| {
            debug!(
                trainstatus.source = Source::MtaBus.as_str(),
                trainstatus.trip.id = %mta_id,
                "Missing origin token; using service-day anchor",
            );
            0
        });

        let tz = Source::MtaBus.timezone();
        let created_at = match trip_desc
            .start_time
            .as_deref()
            .and_then(|time| gtfs_start(start_date, time, &tz))
            .or_else(|| crate::network::expansion::gtfs_datetime(start_date, elapsed, &tz))
        {
            Some(ca) => ca,
            None => return (None, vec![]),
        };

        let trip = CollectedTrip {
            id: RunId::scheduled_bus(Source::MtaBus, &mta_id, start_date),
            original_id: mta_id,
            route_id,
            shape_ids: vec![],
            direction,
            created_at,
            partition_date: start_date,
            vehicle_id,
            updated_at: update
                .timestamp
                .and_then(|time| i64::try_from(time).ok())
                .and_then(|time| Timestamp::from_second(time).ok())
                .or(observed_at)
                .unwrap_or(created_at),
            data: TripData::MtaBus(MtaBusData {
                deviation: update.delay,
            }),
        };

        // Process stop times for bus
        let stop_times: Vec<CollectedVisit> = update
            .stop_time_update
            .into_iter()
            .filter_map(|st| {
                let stop_sequence = i32::try_from(st.stop_sequence?).ok()?;
                // Bus stops use numeric IDs directly
                let stop_id = st.stop_id?;

                let (arrival, departure) =
                    gtfs_realtime::stop_event_times(st.arrival, st.departure)?;

                Some(CollectedVisit {
                    trip_id: trip.id,
                    stop_sequence,
                    stop_id,
                    arrival,
                    departure,
                    updated_at: trip.updated_at,
                    data: StopTimeData::MtaBus(BusStopTimeData {
                        schedule_relationship: StopScheduleRelationship::from_provider(
                            st.schedule_relationship,
                        ),
                    }),
                })
            })
            .collect();

        (Some(trip), stop_times)
    }

    fn process_vehicle(
        &self,
        vehicle: VehiclePosition,
        observed_at: Option<Timestamp>,
    ) -> Option<CollectedObservation> {
        let vehicle_id = parse_prefixed_id(gtfs_realtime::vehicle_id(vehicle.vehicle.as_ref())?);

        let position = vehicle.position?;
        let stop_id = vehicle.stop_id;

        let updated_at = vehicle
            .timestamp
            .and_then(|t| i64::try_from(t).ok())
            .and_then(|t| Timestamp::from_second(t).ok())
            .or(observed_at)?;

        let point: geo::Geometry =
            Point::new(position.longitude as f64, position.latitude as f64).into();

        Some(CollectedObservation {
            vehicle_id,
            trip_id: None, // Will be set during trip linking
            stop_id,
            updated_at,
            geom: Some(point.into()),
            data: PositionData::MtaBus(MtaBusPositionData {
                bearing: position.bearing.unwrap_or(0.0),
                // These will be populated by OBA data
                passengers: None,
                capacity: None,
                status: None,
                phase: None,
            }),
        })
    }
}

pub async fn collect(
    inputs: Inputs<'_>,
    revision: std::sync::Arc<crate::network::index::NetworkRevision>,
) -> anyhow::Result<CollectedSnapshot> {
    let mut snapshot = MtaBusRealtime.collect_inputs(inputs).await?;
    snapshot.network_revision = Some(revision);
    Ok(snapshot)
}

impl MtaBusRealtime {
    pub fn build_snapshot(
        &self,
        feeds: Vec<FeedMessage>,
        oba_vehicles: Vec<oba::VehicleStatus>,
    ) -> CollectedSnapshot {
        let oba_map: HashMap<_, _> = oba_vehicles
            .into_iter()
            .map(|v| (parse_prefixed_id(v.vehicle_id.clone()), v))
            .collect();
        let mut trips = Vec::new();
        let mut positions = Vec::new();
        let mut position_trip_hints = Vec::new();
        for feed in feeds {
            let observed_at = feed
                .header
                .timestamp
                .and_then(|time| i64::try_from(time).ok())
                .and_then(|time| Timestamp::from_second(time).ok());
            for entity in feed.entity {
                if let Some(update) = entity.trip_update {
                    let (trip, times) = self.process_trip(update, observed_at);
                    if let Some(trip) = trip {
                        trips.push((trip, times));
                    }
                }
                if let Some(vehicle) = entity.vehicle {
                    let hint = vehicle.trip.as_ref().and_then(|t| {
                        let trip_id = t.trip_id.as_deref()?;
                        let date = t
                            .start_date
                            .as_deref()
                            .and_then(|d| jiff::civil::Date::strptime("%Y%m%d", d).ok());
                        Some((trip_id.to_owned(), date))
                    });
                    if let Some(mut position) = self.process_vehicle(vehicle, observed_at) {
                        if let Some(oba) = oba_map.get(&position.vehicle_id)
                            && let PositionData::MtaBus(data) = &mut position.data
                        {
                            data.passengers = oba.occupancy_count;
                            data.capacity = oba.occupancy_capacity;
                            data.status = Some(oba.status.clone());
                            data.phase = Some(oba.phase.clone());
                        }
                        position_trip_hints.push(hint);
                        positions.push(position);
                    }
                }
            }
        }
        let run_by_id: HashMap<_, _> = trips
            .iter()
            .map(|(trip, _)| (trip.id, (RunRef::from(trip), trip.vehicle_id.as_str())))
            .collect();
        let mut by_original_id: HashMap<&str, Vec<(RunRef, &str)>> = HashMap::new();
        let vehicle_to_trip: HashMap<_, _> = trips
            .iter()
            .map(|(trip, _)| {
                let run_ref = RunRef::from(trip);
                by_original_id
                    .entry(trip.original_id.as_str())
                    .or_default()
                    .push((run_ref, trip.vehicle_id.as_str()));
                (trip.vehicle_id.as_str(), run_ref)
            })
            .collect();
        for (position, hint) in positions.iter_mut().zip(position_trip_hints) {
            let from_trip = hint.and_then(|(trip_id, start_date)| {
                if let Some(date) = start_date {
                    run_by_id
                        .get(&RunId::scheduled_bus(Source::MtaBus, &trip_id, date))
                        .filter(|(_, vehicle_id)| *vehicle_id == position.vehicle_id.as_str())
                        .map(|(run_ref, _)| *run_ref)
                } else {
                    let mut matching = by_original_id
                        .get(trip_id.as_str())?
                        .iter()
                        .filter(|(_, vehicle_id)| *vehicle_id == position.vehicle_id.as_str());
                    let (only, _) = matching.next()?;
                    matching.next().is_none().then_some(*only)
                }
            });
            position.trip_id =
                from_trip.or_else(|| vehicle_to_trip.get(position.vehicle_id.as_str()).copied());
        }
        CollectedSnapshot {
            source: Source::MtaBus,
            network_revision: None,
            renormalize: None,
            trips,
            positions,
        }
    }
}

// --- Helpers ---

/// Strip agency prefix from IDs (e.g., "MTA NYCT_M1" -> "M1", "MTA NYCT_1234" -> "1234")
fn parse_prefixed_id(id: String) -> String {
    id.split_once('_')
        .map(|(_, suffix)| suffix.to_string())
        .unwrap_or(id)
}
/// Parse elapsed seconds from the provider's centiminute origin token.
/// Example: QV_A6-Weekday-SDon-070500_Q45_552 -> 705 minutes -> 11:45:00.
/// Nonstandard MTA Bus Co IDs may not contain an origin token.
fn parse_bus_origin_time(trip_id: &str) -> Option<u32> {
    let schedule = trip_id.split('_').nth(1)?;
    let centiminutes = schedule.rsplit('-').next()?.parse::<u32>().ok()?;
    // Divide first to preserve the full u32 seconds range without intermediate overflow.
    (centiminutes / 100)
        .checked_mul(60)?
        .checked_add((centiminutes % 100) * 60 / 100)
}

#[cfg(test)]
#[path = "tests/realtime.rs"]
mod tests;
