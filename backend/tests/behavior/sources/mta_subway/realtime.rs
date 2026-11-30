use crate::support::fixture_root;
use backend::{
    fixtures::{self, FixtureKind},
    operations::{
        source::CollectedSnapshot,
        types::trip::{StopTimeData, SubwayStopStatus},
    },
    source::Source,
    sources::mta_subway::realtime::build_realtime_from_fixture,
};

#[test]
fn realtime_fixture_maps_trips_and_positions() {
    let root = fixture_root();
    let manifest =
        fixtures::load_manifest_for(&root, Source::MtaSubway, FixtureKind::Realtime, "basic")
            .expect("MTA subway realtime manifest should load");
    let payload = fixtures::read_json_payload(&root, &manifest, "trips")
        .expect("MTA subway realtime payload should load");
    let snapshot: CollectedSnapshot =
        build_realtime_from_fixture(payload).expect("subway realtime fixture should build");

    assert_eq!(snapshot.source, Source::MtaSubway);
    let mut statuses = std::collections::HashSet::new();
    for (trip, times) in &snapshot.trips {
        for time in times {
            assert_eq!(time.trip_id, trip.id);
            assert_eq!(time.updated_at, trip.updated_at);
            let StopTimeData::MtaSubway(data) = &time.data else {
                panic!("expected subway stop time data");
            };
            statuses.insert(data.status.clone());
        }
    }
    for expected in [
        SubwayStopStatus::Departed,
        SubwayStopStatus::AtStation,
        SubwayStopStatus::EnRoute,
        SubwayStopStatus::Arriving,
        SubwayStopStatus::PresumedDeparted,
    ] {
        assert!(
            statuses.contains(&expected),
            "expected fixture to contain subway stop status {expected:?}"
        );
    }
    assert!(
        !snapshot.trips.is_empty(),
        "fixture should include subway trips"
    );
    let (trip, stop_times) = snapshot
        .trips
        .iter()
        .find(|(trip, _)| {
            snapshot.positions.iter().any(|position| {
                position.trip_id == Some(backend::operations::identity::RunRef::from(trip))
                    && position.vehicle_id == trip.vehicle_id
            })
        })
        .expect("fixture should link a trip to a position");
    assert!(!trip.route_id.is_empty());
    assert!(!trip.vehicle_id.is_empty());
    assert!(!stop_times.is_empty());
    assert!(!trip.original_id.is_empty());

    let position = snapshot
        .positions
        .iter()
        .find(|position| {
            position.trip_id == Some(backend::operations::identity::RunRef::from(trip))
        })
        .expect("fixture train has a position");
    assert_eq!(
        position.trip_id,
        Some(backend::operations::identity::RunRef::from(trip))
    );
    assert!(position.stop_id.is_some());
    assert!(position.geom.is_some());
    assert!(!position.vehicle_id.is_empty());
    assert!(snapshot.trips.iter().any(|(trip, _)| Some(
        backend::operations::identity::RunRef::from(trip)
    ) == position.trip_id
        && trip.vehicle_id == position.vehicle_id));
}
