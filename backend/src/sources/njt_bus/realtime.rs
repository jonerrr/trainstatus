use geo::Point;
use jiff::Timestamp;
use tracing::{debug, warn};

use super::{NJT_TRIP_UPDATES_URL, NJT_VEHICLE_POSITIONS_URL, njt_post_future};
use crate::feed::{FeedMessage, TripUpdate, VehiclePosition};
use crate::integrations::gtfs_realtime;
use crate::integrations::provider::Inputs;
use crate::network::index::NetworkRevision;
use crate::operations::{
    identity::{RunId, RunRef},
    normalize::{gtfs_start, visit_sequence},
    source::{CollectedObservation, CollectedSnapshot, CollectedTrip, CollectedVisit},
    types::{
        position::{NjtBusPositionData, OccupancyStatus, PositionData},
        trip::{BusStopTimeData, NjtBusData, StopScheduleRelationship, StopTimeData, TripData},
    },
};
use crate::source::Source;

pub struct NjtBusRealtime;

const TRIP_UPDATES: &str = "njt_bus_getTripUpdates";
const VEHICLE_POSITIONS: &str = "njt_bus_getVehiclePositions";

impl NjtBusRealtime {
    pub async fn fetch_feeds(&self, inputs: Inputs<'_>) -> anyhow::Result<Vec<FeedMessage>> {
        gtfs_realtime::fetch_feeds(
            inputs,
            vec![
                (
                    TRIP_UPDATES,
                    njt_post_future(inputs, TRIP_UPDATES, NJT_TRIP_UPDATES_URL),
                ),
                (
                    VEHICLE_POSITIONS,
                    njt_post_future(inputs, VEHICLE_POSITIONS, NJT_VEHICLE_POSITIONS_URL),
                ),
            ],
        )
        .await
    }

    pub async fn collect_inputs(
        &self,
        inputs: Inputs<'_>,
        revision: std::sync::Arc<NetworkRevision>,
    ) -> anyhow::Result<CollectedSnapshot> {
        Self::build_snapshot(self.fetch_feeds(inputs).await?, revision)
    }

    pub fn build_snapshot(
        feeds: Vec<FeedMessage>,
        revision: std::sync::Arc<NetworkRevision>,
    ) -> anyhow::Result<CollectedSnapshot> {
        Self::build_snapshot_on(std::sync::Arc::new(feeds), revision)
    }
    fn build_snapshot_on(
        feeds: std::sync::Arc<Vec<FeedMessage>>,
        revision: std::sync::Arc<NetworkRevision>,
    ) -> anyhow::Result<CollectedSnapshot> {
        let raw = feeds.clone();
        let mut trips = Vec::new();
        let mut positions = Vec::new();
        let mut position_trip_hints = Vec::new();
        for feed in feeds.iter() {
            let observed_at = feed
                .header
                .timestamp
                .and_then(|value| i64::try_from(value).ok())
                .and_then(|value| Timestamp::from_second(value).ok());
            for entity in &feed.entity {
                if let Some(update) = entity.trip_update.clone() {
                    let (trip, times) = Self::process_trip(update, &revision, observed_at);
                    if let Some(trip) = trip {
                        trips.push((trip, times));
                    }
                }
                if let Some(vehicle) = entity.vehicle.clone() {
                    let hint = vehicle.trip.as_ref().and_then(|t| {
                        let trip_id = t.trip_id.as_deref()?;
                        let date = t
                            .start_date
                            .as_deref()
                            .and_then(|d| jiff::civil::Date::strptime("%Y%m%d", d).ok());
                        Some((trip_id.to_owned(), date))
                    });
                    if let Some(position) = Self::process_vehicle(vehicle, observed_at) {
                        position_trip_hints.push(hint);
                        positions.push(position);
                    }
                }
            }
        }
        gtfs_realtime::remap_realtime_stop_ids(&revision, &mut trips, &mut positions);
        let run_by_id: std::collections::HashMap<_, _> = trips
            .iter()
            .map(|(trip, _)| (trip.id, (RunRef::from(trip), trip.vehicle_id.as_str())))
            .collect();
        let mut by_original_id: std::collections::HashMap<&str, Vec<(RunRef, &str)>> =
            std::collections::HashMap::new();
        let vehicle_to_trip: std::collections::HashMap<_, _> = trips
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
                        .get(&RunId::scheduled_bus(Source::NjtBus, &trip_id, date))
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
        Ok(CollectedSnapshot {
            source: Source::NjtBus,
            network_revision: Some(revision),
            renormalize: Some(std::sync::Arc::new(move |revision| {
                Self::build_snapshot_on(raw.clone(), revision)
            })),
            trips,
            positions,
        })
    }

    fn process_trip(
        update: TripUpdate,
        revision: &NetworkRevision,
        observed_at: Option<Timestamp>,
    ) -> (Option<CollectedTrip>, Vec<CollectedVisit>) {
        let trip_desc = update.trip;

        let trip_id = match trip_desc.trip_id {
            Some(id) => id,
            None => return (None, vec![]),
        };

        let pattern = revision.trip_patterns.get(&trip_id);

        // NJT includes inactive trips with an empty vehicle descriptor. They
        // have no run to identify or predictions to publish.
        let Some(vehicle_id) = gtfs_realtime::vehicle_id(update.vehicle.as_ref()) else {
            return (None, vec![]);
        };

        // Identity requires a provider service date; a polling date can split an overnight run.
        let observed = observed_at.or_else(|| {
            update
                .timestamp
                .and_then(|value| i64::try_from(value).ok())
                .and_then(|value| Timestamp::from_second(value).ok())
        });
        let inferred_date = observed.and_then(|at| infer_service_date(revision, &trip_id, at));
        let Some(start_date_str) = trip_desc.start_date.clone().or(inferred_date) else {
            warn!(
                trainstatus.source = Source::NjtBus.as_str(),
                trainstatus.trip.id = %trip_id,
                "Missing NJT service date; isolating ambiguous run"
            );
            return (None, vec![]);
        };

        let cached_trip =
            observed.and_then(|at| revision.scheduled_trip(&trip_id, &start_date_str, at));

        let route_id = trip_desc
            .route_id
            .or_else(|| cached_trip.as_ref().map(|ct| ct.template.route_id.clone()))
            .or_else(|| pattern.as_ref().map(|p| p.route_id.clone()))
            .unwrap_or_else(|| {
                debug!(
                    trainstatus.source = Source::NjtBus.as_str(),
                    trainstatus.trip.id = %trip_id,
                    "Missing route_id for NJT trip and not found in cache"
                );
                "".to_string() // Fallback to empty if really not found
            });

        if route_id.is_empty() {
            return (None, vec![]);
        }

        let direction = trip_desc
            .direction_id
            .map(|d| d as i16)
            .or_else(|| cached_trip.as_ref().map(|ct| ct.template.direction_id))
            .or_else(|| pattern.as_ref().map(|p| p.direction))
            .unwrap_or(0);

        let start_date = match jiff::civil::Date::strptime("%Y%m%d", &start_date_str) {
            Ok(d) => d,
            Err(_) => return (None, vec![]),
        };

        let tz = Source::NjtBus.timezone();
        let created_at = trip_desc
            .start_time
            .as_deref()
            .and_then(|time| gtfs_start(start_date, time, &tz))
            .or_else(|| cached_trip.as_ref().and_then(|trip| trip.start_time(&tz)));
        let Some(created_at) = created_at else {
            return (None, vec![]);
        };

        let headsign = cached_trip
            .as_ref()
            .map(|ct| ct.template.headsign.clone())
            .unwrap_or_default();

        let shape_ids = pattern
            .filter(|p| p.route_id.eq_ignore_ascii_case(&route_id) && p.direction == direction)
            .and_then(|p| p.shape_id.clone())
            .map(|id| vec![id])
            .unwrap_or_default();

        let trip = CollectedTrip {
            id: RunId::scheduled_bus(Source::NjtBus, &trip_id, start_date),
            original_id: trip_id,
            route_id,
            shape_ids,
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
            data: TripData::NjtBus(NjtBusData {
                deviation: update.delay,
                headsign,
            }),
        };

        let stop_times: Vec<CollectedVisit> = update
            .stop_time_update
            .into_iter()
            .filter_map(|st| {
                let raw_stop_id = st.stop_id?;
                let stop_id = revision
                    .stop_remap
                    .get(raw_stop_id.as_str())
                    .cloned()
                    .unwrap_or(raw_stop_id);
                let stop_sequence = visit_sequence(
                    st.stop_sequence,
                    &stop_id,
                    cached_trip
                        .as_ref()
                        .map_or(&[], |trip| trip.template.stop_times.as_slice()),
                )?;

                let (arrival, departure) =
                    gtfs_realtime::stop_event_times(st.arrival, st.departure)?;

                Some(CollectedVisit {
                    trip_id: trip.id,
                    stop_sequence,
                    stop_id,
                    arrival,
                    departure,
                    updated_at: trip.updated_at,
                    data: StopTimeData::NjtBus(BusStopTimeData {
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
        vehicle: VehiclePosition,
        observed_at: Option<Timestamp>,
    ) -> Option<CollectedObservation> {
        let vehicle_id = gtfs_realtime::vehicle_id(vehicle.vehicle.as_ref())?;

        let position = vehicle.position?;
        let stop_id = vehicle.stop_id.clone();
        let occupancy_status =
            OccupancyStatus::from_provider(vehicle.occupancy_status.unwrap_or(7));

        let updated_at = vehicle
            .timestamp
            .and_then(|t| i64::try_from(t).ok())
            .and_then(|t| Timestamp::from_second(t).ok())
            .or(observed_at)?;

        let geom: geo::Geometry =
            Point::new(position.longitude as f64, position.latitude as f64).into();

        Some(CollectedObservation {
            vehicle_id,
            trip_id: None,
            stop_id,
            updated_at,
            geom: Some(geom.into()),
            data: PositionData::NjtBus(NjtBusPositionData { occupancy_status }),
        })
    }
}

pub async fn collect(
    inputs: Inputs<'_>,
    revision: std::sync::Arc<NetworkRevision>,
) -> anyhow::Result<CollectedSnapshot> {
    NjtBusRealtime.collect_inputs(inputs, revision).await
}

// TODO: Capture an unmodified overnight NJT feed with its matching schedule to validate
// the inference windows against provider delays; current capture is a morning run.
/// A missing date is recoverable only when one pinned schedule covers the provider time.
fn infer_service_date(
    revision: &NetworkRevision,
    trip_id: &str,
    observed: Timestamp,
) -> Option<String> {
    let dates = revision.scheduled_trips.get(trip_id)?;
    let tz = Source::NjtBus.timezone();
    let mut candidates = dates.values().filter(|entry| {
        if entry.expires_at <= observed {
            return false;
        }
        let trip = entry.trip.occurrence();
        let Some(start) = trip.start_time(&tz) else {
            return false;
        };
        let end = trip
            .template
            .stop_times
            .iter()
            .filter_map(|visit| trip.departure(visit, &tz))
            .max()
            .unwrap_or(start);
        observed >= start - jiff::SignedDuration::from_hours(1)
            && observed <= end + jiff::SignedDuration::from_hours(6)
    });
    let candidate = candidates.next()?;
    if candidates.next().is_some() {
        return None;
    }
    Some(candidate.trip.start_date.strftime("%Y%m%d").to_string())
}

#[cfg(test)]
#[path = "tests/realtime.rs"]
mod tests;
