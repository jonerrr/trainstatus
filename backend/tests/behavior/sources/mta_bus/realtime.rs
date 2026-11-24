use crate::support::fixture_root;
use backend::{
    fixtures::{self, FixtureKind},
    operations::{
        source::CollectedSnapshot,
        types::{
            position::PositionData,
            trip::{StopScheduleRelationship, StopTimeData},
        },
    },
    source::Source,
    sources::mta_bus::realtime::MtaBusRealtime,
};

#[test]
fn realtime_fixture_maps_trips_and_merges_oba_positions() {
    let root = fixture_root();
    let manifest =
        fixtures::load_manifest_for(&root, Source::MtaBus, FixtureKind::Realtime, "basic")
            .expect("MTA bus realtime manifest should load");
    let feeds = ["trip_updates", "vehicle_positions"]
        .into_iter()
        .map(|name| {
            fixtures::read_gtfs_realtime_payload(&root, &manifest, name)
                .expect("feed should decode")
        })
        .collect();
    let oba = serde_json::from_value(
        fixtures::read_json_payload(&root, &manifest, "oba_vehicles")
            .expect("OBA fixture should load"),
    )
    .expect("OBA fixture should decode");
    let snapshot: CollectedSnapshot = MtaBusRealtime.build_snapshot(feeds, oba);

    assert_eq!(snapshot.source, Source::MtaBus);
    let sample = snapshot.trips.iter().take(5).cloned().collect::<Vec<_>>();
    fixtures::assert_expected_json(
        &root,
        &manifest,
        "domain_summary",
        serde_json::json!({
            "processed_trip_count": snapshot.trips.len(),
            "sample": fixtures::realtime_expected_value(&sample, &[]),
        }),
    );

    assert!(
        !snapshot.trips.is_empty(),
        "fixture should include processable bus trips"
    );
    assert!(snapshot.trips.iter().any(|(_, times)| !times.is_empty()));
    for (trip, stop_times) in &snapshot.trips {
        assert!(!trip.original_id.is_empty());
        assert!(!trip.vehicle_id.is_empty());
        assert!(trip.direction == 0 || trip.direction == 1);
        for stop_time in stop_times {
            assert_eq!(stop_time.trip_id, trip.id);
            assert_eq!(stop_time.updated_at, trip.updated_at);
            assert!(!stop_time.stop_id.is_empty());
            assert!(matches!(
                stop_time.data,
                StopTimeData::MtaBus(data)
                    if data.schedule_relationship == StopScheduleRelationship::Scheduled
            ));
        }
    }
    assert!(!snapshot.positions.is_empty());
    assert!(
        snapshot
            .positions
            .iter()
            .any(|position| matches!(&position.data,
        PositionData::MtaBus(data) if data.passengers.is_some() && data.capacity.is_some()
            && data.status.is_some() && data.phase.is_some()))
    );
    assert!(
        snapshot
            .positions
            .iter()
            .any(|position| position.trip_id.is_some()),
        "fixture should link at least one position to a run"
    );
    for position in &snapshot.positions {
        if let Some(trip_id) = position.trip_id {
            assert!(snapshot.trips.iter().any(|(trip, _)| trip.id == trip_id.id
                && trip.partition_date == trip_id.partition_date
                && trip.vehicle_id == position.vehicle_id));
        }
    }
}
