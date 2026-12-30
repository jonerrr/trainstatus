use crate::support::fixture_root;
use backend::{
    integrations::provider::{CapturedResponse, Inputs, ResponseOutcome},
    operations::{
        source::CollectedSnapshot,
        types::{
            position::PositionData,
            trip::{MtaBusData, StopScheduleRelationship, StopTimeData, TripData},
        },
    },
    source::Source,
    sources::mta_bus::realtime::MtaBusRealtime,
};
use fixtures::FixtureKind;

#[tokio::test]
async fn realtime_fixture_maps_trips_and_merges_oba_positions() {
    let root = fixture_root();
    let manifest =
        fixtures::load_manifest_for(&root, Source::MtaBus, FixtureKind::Realtime, "basic")
            .expect("MTA bus realtime manifest should load");
    let mut responses = [
        ("mta_bus-trips", "trip_updates"),
        ("mta_bus-positions", "vehicle_positions"),
    ]
    .into_iter()
    .map(|(name, payload)| CapturedResponse {
        name: name.to_owned(),
        key: None,
        outcome: ResponseOutcome::Body(
            fixtures::read_payload(&root, &manifest, payload)
                .expect("feed should load")
                .into(),
        ),
    })
    .collect::<Vec<_>>();
    let vehicles = fixtures::read_json_payload(&root, &manifest, "oba_vehicles")
        .expect("OBA fixture should load");
    // The committed snapshot flattens OBA's agency responses into one vehicle list.
    responses.extend([
        CapturedResponse {
            name: "oba_vehicles".into(),
            key: Some("MTA NYCT".into()),
            outcome: ResponseOutcome::Body(
                serde_json::to_vec(&serde_json::json!({
                    "code": 200,
                    "data": {"list": vehicles, "limitExceeded": false, "outOfRange": false}
                }))
                .unwrap()
                .into(),
            ),
        },
        CapturedResponse {
            name: "oba_vehicles".into(),
            key: Some("MTABC".into()),
            outcome: ResponseOutcome::Http(503),
        },
    ]);
    let snapshot: CollectedSnapshot = MtaBusRealtime
        .collect_inputs(Inputs::Replay(&responses))
        .await
        .unwrap();

    assert_eq!(snapshot.source, Source::MtaBus);
    for (trip_id, route_id, vehicle_id, deviation, stop_id) in [
        (
            "EN_D6-Weekday-SDon-133500_B65_863",
            "B65",
            "7113",
            317,
            "301110",
        ),
        (
            "JA_D6-Weekday-SDon-136000_Q3_11",
            "Q3",
            "8443",
            -181,
            "500145",
        ),
    ] {
        let (trip, visits) = snapshot
            .trips
            .iter()
            .find(|(trip, _)| trip.original_id == trip_id)
            .expect("captured trip with schedule deviation");
        assert_eq!(trip.route_id, route_id);
        assert_eq!(trip.vehicle_id, vehicle_id);
        assert!(
            visits.iter().any(|visit| visit.stop_id == stop_id),
            "{trip_id} should visit {stop_id}"
        );
        assert_eq!(
            trip.data,
            TripData::MtaBus(MtaBusData {
                deviation: Some(deviation)
            })
        );
    }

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
