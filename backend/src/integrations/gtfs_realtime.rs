use super::{
    http,
    provider::{Input, Inputs},
};
use crate::feed::FeedMessage;
use crate::network::index::NetworkRevision;
use crate::operations::types::position::VehicleObservation;
use crate::operations::types::trip::{StopVisit, TripRun};
use anyhow::Context;
use futures::future::BoxFuture;
use prost::{Message, bytes};
/// A future that fetches a GTFS-RT feed and returns the raw protobuf bytes.
pub type FeedFuture<'a> = BoxFuture<'a, anyhow::Result<bytes::Bytes>>;

/// Returns a [`FeedFuture`] that issues a simple HTTP GET and returns the response body.
pub fn get_bytes<'a>(inputs: Inputs<'a>, name: &'static str, url: &'static str) -> FeedFuture<'a> {
    Box::pin(async move {
        inputs
            .bytes(Input::new(name), |_| http::realtime().get(url))
            .await
    })
}

/// Fetches and decodes GTFS-RT feeds from the provided labeled futures.
/// Each entry is a `(label, future)` pair where the future returns raw protobuf bytes.
/// Every supplied feed is required: a fetch or decode failure rejects the entire collection.
pub async fn fetch_feeds(
    inputs: Inputs<'_>,
    labeled_futures: Vec<(&'static str, FeedFuture<'_>)>,
) -> anyhow::Result<Vec<FeedMessage>> {
    let futures: Vec<_> = labeled_futures
        .into_iter()
        .map(|(name, fut)| async move {
            let bytes = fut
                .await
                .with_context(|| format!("Failed to fetch feed {name}"))?;

            let decoded = FeedMessage::decode(bytes);
            if decoded.is_err() {
                inputs.mark_malformed(Input::new(name));
            }
            let msg = decoded.with_context(|| format!("Failed to decode feed {name}"))?;
            Ok(msg)
        })
        .collect();

    futures::future::join_all(futures)
        .await
        .into_iter()
        .collect()
}

/// A missing event uses the other event; an event without an absolute time is rejected.
pub fn stop_event_times(
    arrival: Option<crate::feed::trip_update::StopTimeEvent>,
    departure: Option<crate::feed::trip_update::StopTimeEvent>,
) -> Option<(jiff::Timestamp, jiff::Timestamp)> {
    let arrival_time = match &arrival {
        Some(event) => event.time?,
        None => departure.as_ref()?.time?,
    };
    let departure_time = match &departure {
        Some(event) => event.time?,
        None => arrival.as_ref()?.time?,
    };
    Some((
        jiff::Timestamp::from_second(arrival_time).ok()?,
        jiff::Timestamp::from_second(departure_time).ok()?,
    ))
}

#[cfg(test)]
#[path = "tests/gtfs_realtime.rs"]
mod tests;

/// Extract a non-empty vehicle identifier from a GTFS-RT descriptor (`id` preferred over `label`).
pub fn vehicle_id(desc: Option<&crate::feed::VehicleDescriptor>) -> Option<String> {
    let desc = desc?;
    desc.id
        .as_deref()
        .filter(|id| !id.is_empty())
        .or_else(|| desc.label.as_deref().filter(|label| !label.is_empty()))
        .map(str::to_owned)
}

/// Rewrite realtime stop ids to their canonical static stop id.
///
/// Sources that collapse parent/child stops (e.g. NJT bus gates) publish a
/// `child_stop_id -> canonical_id` remap during static import; every other
/// source resolves to identity at no cost. This keeps the
/// `stop_id -> static.stop` foreign keys satisfied when child stops have been
/// collapsed away.
pub fn remap_realtime_stop_ids<I, P>(
    revision: &NetworkRevision,
    data: &mut [(TripRun<I>, Vec<StopVisit<I>>)],
    positions: &mut [VehicleObservation<P>],
) {
    for (_trip, stop_times) in data.iter_mut() {
        for st in stop_times.iter_mut() {
            if let Some(canonical) = revision.stop_remap.get(st.stop_id.as_str()) {
                st.stop_id = canonical.clone();
            }
        }
    }
    for position in positions.iter_mut() {
        if let Some(stop_id) = &position.stop_id
            && let Some(canonical) = revision.stop_remap.get(stop_id.as_str())
        {
            position.stop_id = Some(canonical.clone());
        }
    }
}

/// A missing hint allows a unique vehicle match. A contradictory hint rules it out.
pub fn link_scheduled_bus_positions(
    trips: &[(
        crate::operations::source::CollectedTrip,
        Vec<crate::operations::source::CollectedVisit>,
    )],
    positions: &mut [crate::operations::source::CollectedObservation],
    hints: Vec<Option<(String, Option<jiff::civil::Date>)>>,
) {
    use crate::operations::identity::RunRef;
    use std::collections::HashMap;

    let mut by_vehicle = HashMap::new();
    for (trip, _) in trips {
        by_vehicle
            .entry(trip.vehicle_id.as_str())
            .or_insert_with(Vec::new)
            .push(trip);
    }
    for (position, hint) in positions.iter_mut().zip(hints) {
        let mut matches = by_vehicle
            .get(position.vehicle_id.as_str())
            .into_iter()
            .flatten()
            .filter(|trip| {
                hint.as_ref().is_none_or(|(id, date)| {
                    trip.original_id == *id && date.is_none_or(|day| trip.partition_date == day)
                })
            })
            .map(|trip| RunRef::from(*trip));
        position.trip_id = matches
            .next()
            .filter(|first| matches.all(|other| other == *first));
    }
}
