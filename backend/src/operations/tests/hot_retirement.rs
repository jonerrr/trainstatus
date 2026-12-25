use crate::network::{assets::ShapeAssets, dataset::NetworkDataset, index::NetworkRevision};
use crate::operations::active::{
    ArchivedRun, PreparedPoll, apply_archived_shadow, apply_prepared, drop_run, prepare_poll,
    prune_stale_positions, runs_for_window,
};
use crate::operations::identity::{RunId, RunRef};
use crate::operations::samples::SourceSampleSeries;
use crate::operations::types::position::{NjtBusPositionData, PositionData, VehicleObservation};
use crate::operations::types::trip::{
    BusStopTimeData, NjtBusData, StopTimeData, StopVisit, TripData, TripRun,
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
    let shadows = HashMap::from([(run_id, archived)]);
    apply_archived_shadow(&mut state, &shadows).unwrap();
    assert_eq!(runs_for_window(&state, t, None).len(), 1);

    drop_run(&mut state, run_id);
    assert!(state.get_trip(&run_id).is_none());
    assert!(runs_for_window(&state, t, None).is_empty());

    apply_archived_shadow(&mut state, &shadows).unwrap();
    assert!(state.get_trip(&run_id).is_some());
    assert_eq!(
        runs_for_window(&state, t, None)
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
    apply_archived_shadow(
        &mut state,
        &HashMap::from([(live_id, live.clone()), (stale_id, stale.clone())]),
    )
    .unwrap();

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
        &HashMap::new(),
    )
    .unwrap();
    apply_prepared(&mut state, frame);
    drop_run(&mut state, stale_id);
    prune_stale_positions(&mut state, now);
    let positions = state.positions();
    assert!(
        positions
            .iter()
            .any(|obs| obs.vehicle_id == "recent-unlinked")
    );
    assert!(positions.iter().any(|obs| obs.vehicle_id == "live-bus"));
    assert!(!positions.iter().any(|obs| obs.vehicle_id == "stale-bus"));
}
