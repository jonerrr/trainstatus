use crate::network::{assets::ShapeAssets, dataset::NetworkDataset, index::NetworkRevision};
use crate::operations::identity::{RunId, RunRef};
use crate::operations::samples::SourceSampleSeries;
use crate::operations::types::position::{NjtBusPositionData, PositionData, VehicleObservation};
use crate::operations::types::trip::{
    BusStopTimeData, NjtBusData, StopTimeData, StopVisit, TripData, TripRun,
};
use crate::operations::{
    archive::ArchivedRun,
    native_poll::{PreparedPoll, apply_prepared, prepare_poll},
};
use crate::source::Source;
use jiff::Timestamp;
use std::collections::HashMap;

fn archived_run(provider: &str, at: Timestamp) -> ArchivedRun {
    let id = RunId::scheduled_bus(
        Source::NjtBus,
        provider,
        at.to_zoned_datetime(jiff::tz::TimeZone::UTC).date(),
    );
    ArchivedRun {
        trip: TripRun {
            id,
            original_id: provider.into(),
            vehicle_id: format!("{provider}-bus"),
            route_id: "1".into(),
            shape_ids: vec![],
            direction: 0,
            created_at: at,
            updated_at: at,
            partition_date: at.to_zoned_datetime(jiff::tz::TimeZone::UTC).date(),
            data: TripData::NjtBus(NjtBusData {
                deviation: None,
                headsign: "A".into(),
            }),
        },
        visits: vec![StopVisit {
            trip_id: id,
            stop_sequence: 0,
            stop_id: "STOP".into(),
            arrival: at,
            departure: at,
            updated_at: at,
            data: StopTimeData::NjtBus(BusStopTimeData::default()),
        }],
        samples: SourceSampleSeries::empty(Source::NjtBus),
        shapes: vec![],
        min_call: at,
        max_call: at,
    }
}

#[test]
fn retired_run_can_be_reopened_from_archive_without_stale_selection() {
    let t = jiff::tz::TimeZone::UTC
        .to_timestamp(jiff::civil::date(2026, 6, 1).at(10, 0, 0, 0))
        .unwrap();
    let archived = archived_run("retire", t);
    let run_id = archived.trip.id;
    let context = super::support::TempStore::new();
    let mut state = context.active(Source::NjtBus);
    state.seed_run(&archived);
    assert_eq!(state.window(t, None).trips.len(), 1);

    state.retire(&[run_id], t);
    assert!(state.get_trip(&run_id).is_none());
    assert!(state.window(t, None).trips.is_empty());

    state.seed_run(&archived);
    assert!(state.get_trip(&run_id).is_some());
    assert_eq!(
        state
            .window(t, None)
            .trips
            .iter()
            .map(|trip| trip.id)
            .collect::<Vec<_>>(),
        [run_id]
    );
}

#[test]
fn prune_stale_positions_keeps_recent_unlinked_but_drops_archived_vehicle() {
    let t = jiff::tz::TimeZone::UTC
        .to_timestamp(jiff::civil::date(2026, 6, 1).at(10, 0, 0, 0))
        .unwrap();
    let now = t + jiff::SignedDuration::from_hours(3);
    let live = archived_run("live", t);
    let live_id = live.trip.id;
    let stale = archived_run("stale", t);
    let stale_id = stale.trip.id;
    let context = super::support::TempStore::new();
    let mut state = context.active(Source::NjtBus);
    state.seed_run(&live);
    state.seed_run(&stale);

    let obs = |vehicle: &str, trip_id: Option<RunId>, at: Timestamp| VehicleObservation {
        vehicle_id: vehicle.into(),
        trip_id: trip_id.map(|id| RunRef {
            id,
            partition_date: t.to_zoned_datetime(jiff::tz::TimeZone::UTC).date(),
        }),
        stop_id: None,
        updated_at: at,
        data: PositionData::NjtBus(NjtBusPositionData {
            occupancy_status: Default::default(),
        }),
        geom: None,
    };
    let assets = ShapeAssets::open_root(&context.root, Source::NjtBus).unwrap();
    let revision = NetworkRevision::from_dataset(&NetworkDataset::new(Source::NjtBus));
    let PreparedPoll { frame, .. } = prepare_poll(
        &state,
        &[(live.trip, live.visits), (stale.trip, stale.visits)],
        vec![
            obs(
                "recent-unlinked",
                None,
                now - jiff::SignedDuration::from_mins(30),
            ),
            obs(
                "live-bus",
                Some(live_id),
                t - jiff::SignedDuration::from_hours(5),
            ),
            obs(
                "stale-bus",
                Some(stale_id),
                t - jiff::SignedDuration::from_hours(5),
            ),
        ],
        &revision,
        &HashMap::new(),
        &assets,
        &crate::utils::clock::Clock::System,
    )
    .unwrap();
    apply_prepared(&mut state, frame);
    state.retire(&[stale_id], now);
    let positions = state.positions();
    assert!(
        positions
            .iter()
            .any(|obs| obs.vehicle_id == "recent-unlinked")
    );
    assert!(positions.iter().any(|obs| obs.vehicle_id == "live-bus"));
    assert!(!positions.iter().any(|obs| obs.vehicle_id == "stale-bus"));
}
