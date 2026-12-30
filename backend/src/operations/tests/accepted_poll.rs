use crate::geometry::Geom;
use crate::network::assets::ShapeAssets;
use crate::network::dataset::NetworkDataset;
use crate::network::index::NetworkRevision;
use crate::network::types::shape::Shape;
use crate::operations::identity::{RunId, RunRef};
use crate::operations::native_poll::{
    AcceptedPoll, DeltaPayload, PreparedPoll, apply_accepted, apply_prepared, prepare_poll,
};
use crate::operations::native_state::ActiveState;
use crate::operations::samples::SampleStore;
use crate::operations::types::position::{NjtBusPositionData, PositionData, VehicleObservation};
use crate::operations::types::trip::{
    BusStopTimeData, NjtBusData, StopTimeData, StopVisit, TripData, TripRun,
};
use crate::source::Source;

#[test]
fn apply_accepted_replays_retained_run() {
    let run_id = RunId::scheduled_bus(Source::NjtBus, "trip-replay", jiff::civil::date(2026, 2, 1));
    let t = jiff::tz::TimeZone::UTC
        .to_timestamp(jiff::civil::date(2026, 2, 1).at(12, 0, 0, 0))
        .unwrap();
    let trip = TripRun {
        id: run_id,
        original_id: "trip-replay".into(),
        vehicle_id: "bus-9".into(),
        route_id: "1".into(),
        shape_ids: vec!["shape".into()],
        direction: 0,
        created_at: t,
        updated_at: t,
        partition_date: t.to_zoned_datetime(jiff::tz::TimeZone::UTC).date(),
        data: TripData::NjtBus(NjtBusData {
            deviation: None,
            headsign: "Replay".into(),
        }),
    };
    let visit = StopVisit {
        trip_id: run_id,
        stop_id: "STOP1".into(),
        stop_sequence: 1,
        arrival: t,
        departure: t,
        updated_at: t,
        data: StopTimeData::NjtBus(BusStopTimeData::default()),
    };
    let root = std::env::temp_dir().join(format!("ops-replay-{}", uuid::Uuid::new_v4()));
    let assets = ShapeAssets::open_root(&root, Source::NjtBus).unwrap();
    let mut dataset = NetworkDataset::new(Source::NjtBus);
    dataset.shapes.push(Shape {
        id: "shape".into(),
        source: Source::NjtBus,
        geom: Geom::from(geo::LineString::from(vec![(-74.0, 40.7), (-73.9, 40.8)])),
    });
    let revision = NetworkRevision::from_dataset(&dataset);
    let sample_store = SampleStore::open(root.join("blocks")).unwrap();
    let mut accepted = ActiveState::new(Source::NjtBus, sample_store.clone());
    let mut recovered = ActiveState::new(Source::NjtBus, sample_store);
    let PreparedPoll { frame, .. } = prepare_poll(
        &accepted,
        &[(trip.clone(), vec![visit.clone()])],
        vec![],
        &revision,
        &Default::default(),
        &assets,
        &crate::utils::clock::Clock::System,
    )
    .unwrap();
    apply_prepared(&mut accepted, frame.clone());
    let mut bytes = Vec::new();
    ciborium::ser::into_writer(&frame, &mut bytes).unwrap();
    let frame: AcceptedPoll = ciborium::de::from_reader(bytes.as_slice()).unwrap();
    let mut invalid = frame.clone();
    let DeltaPayload::NjtBus(delta) = &mut invalid.payload else {
        panic!("wrong source")
    };
    delta.runs.push(delta.runs[0].clone());
    assert!(apply_accepted(&mut recovered, invalid, &[]).is_err());
    assert!(recovered.get_trip(&run_id).is_none());
    apply_accepted(&mut recovered, frame, &[]).unwrap();

    assert_eq!(recovered.get_trip(&run_id).unwrap().id, run_id);
    assert_eq!(recovered.max_departure(&run_id), Some(t));
    assert_eq!(recovered.shapes_for(&run_id).unwrap().len(), 1);
    let PreparedPoll { frame: repeat, .. } = prepare_poll(
        &recovered,
        &[(trip, vec![visit])],
        vec![],
        &revision,
        &Default::default(),
        &assets,
        &crate::utils::clock::Clock::System,
    )
    .unwrap();
    let DeltaPayload::NjtBus(delta) = &repeat.payload else {
        panic!("wrong source")
    };
    assert!(repeat.baselines.is_empty());
    assert!(delta.runs.is_empty());
    assert!(delta.positions.is_empty());
    assert!(delta.samples.is_empty());
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn accepted_poll_replay_preserves_gps_history_and_equal_time_enrichment() {
    let at = jiff::tz::TimeZone::UTC
        .to_timestamp(jiff::civil::date(2026, 4, 1).at(12, 0, 0, 0))
        .unwrap();
    let run_id = RunId::scheduled_bus(
        Source::NjtBus,
        "gps-repeat",
        at.to_zoned_datetime(jiff::tz::TimeZone::UTC).date(),
    );
    let revision = NetworkRevision::from_dataset(&NetworkDataset::new(Source::NjtBus));
    let trip = TripRun {
        id: run_id,
        original_id: "gps-repeat".into(),
        vehicle_id: "bus-1".into(),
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
    };
    let first = geo::Point::new(-74.0, 40.7);
    let newest = geo::Point::new(-73.9, 40.8);
    let observations = [
        (at, first, false),
        (at, geo::Point::new(-75.0, 41.0), true),
        (at + jiff::SignedDuration::from_secs(1), newest, false),
        (
            at - jiff::SignedDuration::from_secs(1),
            geo::Point::new(-76.0, 42.0),
            false,
        ),
    ];
    let root = std::env::temp_dir().join(format!("ops-gps-replay-{}", uuid::Uuid::new_v4()));
    let assets = ShapeAssets::open_root(&root, Source::NjtBus).unwrap();
    let sample_store = SampleStore::open(root.join("blocks")).unwrap();
    let mut accepted = ActiveState::new(Source::NjtBus, sample_store.clone());
    let mut recovered = ActiveState::new(Source::NjtBus, sample_store);
    for (index, (updated_at, point, full)) in observations.into_iter().enumerate() {
        let position = VehicleObservation {
            vehicle_id: "bus-1".into(),
            trip_id: Some(RunRef::from(&trip)),
            stop_id: None,
            updated_at,
            data: PositionData::NjtBus(NjtBusPositionData {
                occupancy_status: if full {
                    crate::operations::types::position::OccupancyStatus::Full
                } else {
                    Default::default()
                },
            }),
            geom: Some(Geom::from(point)),
        };
        let PreparedPoll { frame, .. } = prepare_poll(
            &accepted,
            &[(trip.clone(), vec![])],
            vec![position],
            &revision,
            &Default::default(),
            &assets,
            &crate::utils::clock::Clock::System,
        )
        .unwrap();
        apply_prepared(&mut accepted, frame.clone());
        let mut bytes = Vec::new();
        ciborium::ser::into_writer(&frame, &mut bytes).unwrap();
        let frame: AcceptedPoll = ciborium::de::from_reader(bytes.as_slice()).unwrap();
        apply_accepted(&mut recovered, frame, &[]).unwrap();
        if index == 1 {
            let vehicle = recovered
                .positions()
                .into_iter()
                .find(|p| p.vehicle_id == "bus-1")
                .unwrap();
            assert_eq!(vehicle.geom, Some(Geom::from(first)));
            assert_eq!(
                vehicle.data,
                PositionData::NjtBus(NjtBusPositionData {
                    occupancy_status: crate::operations::types::position::OccupancyStatus::Full,
                })
            );
        }
    }
    let ActiveState::NjtBus(state) = &recovered else {
        panic!("expected NJT bus state");
    };
    let samples: Vec<_> = recovered
        .sample_store()
        .all(&state.samples[&run_id])
        .unwrap()
        .into_iter()
        .map(|sample| (sample.observed_at, sample.point.unwrap()))
        .collect();
    assert_eq!(
        samples,
        [
            (at, first),
            (at + jiff::SignedDuration::from_secs(1), newest)
        ]
    );
    assert_eq!(
        recovered
            .positions()
            .into_iter()
            .find(|p| p.vehicle_id == "bus-1")
            .unwrap()
            .geom,
        Some(Geom::from(newest))
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn unresolved_shape_aliases_survive_wal_without_stale_geometry() {
    let at = jiff::tz::TimeZone::UTC
        .to_timestamp(jiff::civil::date(2026, 4, 1).at(12, 0, 0, 0))
        .unwrap();
    let run_id = RunId::scheduled_bus(
        Source::NjtBus,
        "unresolved-shape",
        at.to_zoned_datetime(jiff::tz::TimeZone::UTC).date(),
    );
    let geometry = Geom::from(geo::LineString::from(vec![(-74.0, 40.7), (-73.9, 40.8)]));
    let mut dataset = NetworkDataset::new(Source::NjtBus);
    dataset.shapes.push(Shape {
        id: "known".into(),
        source: Source::NjtBus,
        geom: geometry.clone(),
    });
    let revision = NetworkRevision::from_dataset(&dataset);
    let mut trip = TripRun {
        id: run_id,
        original_id: "unresolved-shape".into(),
        vehicle_id: "bus-1".into(),
        route_id: "1".into(),
        shape_ids: vec!["known".into()],
        direction: 0,
        created_at: at,
        updated_at: at,
        partition_date: at.to_zoned_datetime(jiff::tz::TimeZone::UTC).date(),
        data: TripData::NjtBus(NjtBusData {
            deviation: None,
            headsign: "A".into(),
        }),
    };
    let root = std::env::temp_dir().join(format!("ops-shape-replay-{}", uuid::Uuid::new_v4()));
    let assets = ShapeAssets::open_root(&root, Source::NjtBus).unwrap();
    let sample_store = SampleStore::open(root.join("blocks")).unwrap();
    let mut accepted = ActiveState::new(Source::NjtBus, sample_store.clone());
    let mut recovered = ActiveState::new(Source::NjtBus, sample_store);
    for alias in ["known", "unknown"] {
        trip.shape_ids = vec![alias.into()];
        let PreparedPoll {
            frame,
            trips,
            network_revision,
            ..
        } = prepare_poll(
            &accepted,
            &[(trip.clone(), vec![])],
            vec![],
            &revision,
            &Default::default(),
            &assets,
            &crate::utils::clock::Clock::System,
        )
        .unwrap();
        apply_prepared(&mut accepted, frame.clone());
        let mut bytes = Vec::new();
        ciborium::ser::into_writer(&frame, &mut bytes).unwrap();
        let frame: AcceptedPoll = ciborium::de::from_reader(bytes.as_slice()).unwrap();
        apply_accepted(&mut recovered, frame, &[]).unwrap();
        assert_eq!(recovered.get_trip(&run_id).unwrap().shape_ids, [alias]);
        if alias == "unknown" {
            assert!(trips[0].shape_ids.is_empty());
        } else {
            let selected = network_revision
                .shape(&trips[0].shape_ids[0])
                .unwrap()
                .unwrap();
            assert_eq!(selected.as_ref(), &geometry);
        }
        assert_eq!(
            recovered.shapes_for(&run_id).unwrap().is_empty(),
            alias == "unknown"
        );
    }

    // A partly available connected chain must not masquerade as complete geometry.
    trip.shape_ids = vec!["known".into(), "unknown".into()];
    let PreparedPoll { frame, trips, .. } = prepare_poll(
        &accepted,
        &[(trip, vec![])],
        vec![],
        &revision,
        &Default::default(),
        &assets,
        &crate::utils::clock::Clock::System,
    )
    .unwrap();
    apply_accepted(&mut recovered, frame, &[]).unwrap();
    assert!(trips[0].shape_ids.is_empty());
    assert_eq!(
        recovered.get_trip(&run_id).unwrap().shape_ids,
        ["known", "unknown"]
    );
    assert!(recovered.shapes_for(&run_id).unwrap().is_empty());
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn omitted_visit_freezes_updated_at_without_rewriting_present_visits() {
    let t1 = jiff::tz::TimeZone::UTC
        .to_timestamp(jiff::civil::date(2026, 5, 1).at(10, 0, 0, 0))
        .unwrap();
    let t2 = jiff::tz::TimeZone::UTC
        .to_timestamp(jiff::civil::date(2026, 5, 1).at(10, 1, 0, 0))
        .unwrap();
    let t3 = jiff::tz::TimeZone::UTC
        .to_timestamp(jiff::civil::date(2026, 5, 1).at(10, 2, 0, 0))
        .unwrap();
    let t4 = jiff::tz::TimeZone::UTC
        .to_timestamp(jiff::civil::date(2026, 5, 1).at(10, 3, 0, 0))
        .unwrap();
    let run_id = RunId::scheduled_bus(
        Source::NjtBus,
        "omission-freeze",
        t1.to_zoned_datetime(jiff::tz::TimeZone::UTC).date(),
    );
    let mut trip = TripRun {
        id: run_id,
        original_id: "omission-freeze".into(),
        vehicle_id: "bus-1".into(),
        route_id: "1".into(),
        shape_ids: vec![],
        direction: 0,
        created_at: t1,
        updated_at: t1,
        partition_date: t1.to_zoned_datetime(jiff::tz::TimeZone::UTC).date(),
        data: TripData::NjtBus(NjtBusData {
            deviation: None,
            headsign: "A".into(),
        }),
    };
    let make_visit = |seq, stop_id: &str, updated_at| StopVisit {
        trip_id: run_id,
        stop_sequence: seq,
        stop_id: stop_id.into(),
        arrival: t1 + jiff::SignedDuration::from_mins(i64::from(seq) * 5),
        departure: t1 + jiff::SignedDuration::from_mins(i64::from(seq) * 5),
        updated_at,
        data: StopTimeData::NjtBus(BusStopTimeData::default()),
    };
    let root = std::env::temp_dir().join(format!("ops-freeze-{}", uuid::Uuid::new_v4()));
    let assets = ShapeAssets::open_root(&root, Source::NjtBus).unwrap();
    let revision = NetworkRevision::from_dataset(&NetworkDataset::new(Source::NjtBus));
    let sample_store = SampleStore::open(root.join("blocks")).unwrap();
    let mut accepted = ActiveState::new(Source::NjtBus, sample_store.clone());
    let mut recovered = ActiveState::new(Source::NjtBus, sample_store);

    let step = |accepted: &mut ActiveState,
                recovered: &mut ActiveState,
                trip: &TripRun,
                visits: Vec<StopVisit>| {
        let PreparedPoll { frame, changes, .. } = prepare_poll(
            accepted,
            &[(trip.clone(), visits)],
            vec![],
            &revision,
            &Default::default(),
            &assets,
            &crate::utils::clock::Clock::System,
        )
        .unwrap();
        let mut bytes = Vec::new();
        ciborium::ser::into_writer(&frame, &mut bytes).unwrap();
        let decoded: AcceptedPoll = ciborium::de::from_reader(bytes.as_slice()).unwrap();
        apply_prepared(accepted, frame);
        apply_accepted(recovered, decoded.clone(), &[]).unwrap();
        (decoded, changes)
    };

    // Poll 1 (t1): both visits 1 and 2 present.
    step(
        &mut accepted,
        &mut recovered,
        &trip,
        vec![make_visit(1, "S1", t1), make_visit(2, "S2", t1)],
    );

    // Poll 2 (t2): trip.updated_at advances, both visits unchanged except timestamp -> 0 visit deltas!
    trip.updated_at = t2;
    let (frame2, changes2) = step(
        &mut accepted,
        &mut recovered,
        &trip,
        vec![make_visit(1, "S1", t2), make_visit(2, "S2", t2)],
    );
    assert_eq!(changes2.stop_times, 0);
    let DeltaPayload::NjtBus(delta2) = &frame2.payload else {
        panic!("expected NJT delta");
    };
    assert!(delta2.runs[0].visits.is_empty());
    assert!(delta2.runs[0].frozen_visits.is_empty());
    let visits2 = recovered.visits(&trip.id);
    assert_eq!(visits2[0].updated_at, t2);
    assert_eq!(visits2[1].updated_at, t2);

    // Poll 3 (t3): visit 1 is omitted! Visit 1 freezes at t2; visit 2 advances to t3; stop_times change count is 0.
    trip.updated_at = t3;
    let (frame3, changes3) = step(
        &mut accepted,
        &mut recovered,
        &trip,
        vec![make_visit(2, "S2", t3)],
    );
    assert_eq!(changes3.stop_times, 0);
    let DeltaPayload::NjtBus(delta3) = &frame3.payload else {
        panic!("expected NJT delta");
    };
    assert!(delta3.runs[0].visits.is_empty());
    assert_eq!(delta3.runs[0].frozen_visits.len(), 1);
    assert_eq!(delta3.runs[0].frozen_visits[0].stop_sequence, 1);
    assert_eq!(delta3.runs[0].frozen_visits[0].last_seen_at, t2);
    let visits3 = recovered.visits(&trip.id);
    assert_eq!(visits3[0].stop_sequence, 1);
    assert_eq!(visits3[0].updated_at, t2);
    assert_eq!(visits3[1].stop_sequence, 2);
    assert_eq!(visits3[1].updated_at, t3);

    // Poll 4 (t4): visit 1 reappears -> unfreezes to t4!
    trip.updated_at = t4;
    let (frame4, changes4) = step(
        &mut accepted,
        &mut recovered,
        &trip,
        vec![make_visit(1, "S1", t4), make_visit(2, "S2", t4)],
    );
    assert_eq!(changes4.stop_times, 1);
    let DeltaPayload::NjtBus(delta4) = &frame4.payload else {
        panic!("expected NJT delta");
    };
    assert_eq!(delta4.runs[0].visits.len(), 1);
    assert_eq!(delta4.runs[0].visits[0].stop_sequence, 1);
    assert_eq!(delta4.runs[0].visits[0].last_seen_at, None);
    let visits4 = recovered.visits(&trip.id);
    assert_eq!(visits4[0].updated_at, t4);
    assert_eq!(visits4[1].updated_at, t4);

    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn invalid_points_are_dropped_without_rejecting_observations() {
    let at = jiff::tz::TimeZone::UTC
        .to_timestamp(jiff::civil::date(2026, 4, 1).at(12, 0, 0, 0))
        .unwrap();
    let run_id = RunId::scheduled_bus(
        Source::NjtBus,
        "invalid-points",
        at.to_zoned_datetime(jiff::tz::TimeZone::UTC).date(),
    );
    let revision = NetworkRevision::from_dataset(&NetworkDataset::new(Source::NjtBus));
    let trip = TripRun {
        id: run_id,
        original_id: "invalid-points".into(),
        vehicle_id: "linked".into(),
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
    };
    let root = std::env::temp_dir().join(format!("ops-invalid-points-{}", uuid::Uuid::new_v4()));
    let assets = ShapeAssets::open_root(&root, Source::NjtBus).unwrap();
    let store = SampleStore::open(root.join("blocks")).unwrap();
    let mut active = ActiveState::new(Source::NjtBus, store.clone());
    let mut replay = ActiveState::new(Source::NjtBus, store);
    let observation =
        |vehicle: &str, time, point: geo::Point<f64>, linked: bool| VehicleObservation {
            vehicle_id: vehicle.into(),
            trip_id: linked.then(|| RunRef::from(&trip)),
            stop_id: None,
            updated_at: time,
            data: PositionData::NjtBus(NjtBusPositionData {
                occupancy_status: Default::default(),
            }),
            geom: Some(Geom::from(point)),
        };
    let first = geo::Point::new(-74.0, 40.7);
    for (index, positions) in [
        vec![observation("linked", at, first, true)],
        vec![
            observation("linked", at, geo::Point::new(f64::NAN, 0.0), true),
            observation("unlinked", at, geo::Point::new(0.0, f64::INFINITY), false),
        ],
        vec![
            observation(
                "linked",
                at + jiff::SignedDuration::from_secs(1),
                geo::Point::new(181.0, 0.0),
                true,
            ),
            observation("valid", at, geo::Point::new(180.0, 90.0), false),
        ],
    ]
    .into_iter()
    .enumerate()
    {
        let PreparedPoll { frame, .. } = prepare_poll(
            &active,
            &[(trip.clone(), vec![])],
            positions,
            &revision,
            &Default::default(),
            &assets,
            &crate::utils::clock::Clock::System,
        )
        .unwrap();
        apply_prepared(&mut active, frame.clone());
        let mut bytes = Vec::new();
        ciborium::ser::into_writer(&frame, &mut bytes).unwrap();
        let frame: AcceptedPoll = ciborium::de::from_reader(bytes.as_slice()).unwrap();
        apply_accepted(&mut replay, frame, &[]).unwrap();
        if index == 1 {
            let position = replay
                .positions()
                .into_iter()
                .find(|p| p.vehicle_id == "unlinked")
                .unwrap();
            assert!(position.geom.is_none());
            assert_eq!(
                replay
                    .positions()
                    .iter()
                    .find(|p| p.vehicle_id == "linked")
                    .unwrap()
                    .geom,
                Some(Geom::from(first))
            );
        }
    }
    let positions = replay.positions();
    assert!(
        positions
            .iter()
            .find(|p| p.vehicle_id == "linked")
            .unwrap()
            .geom
            .is_none()
    );
    assert_eq!(
        positions
            .iter()
            .find(|p| p.vehicle_id == "valid")
            .unwrap()
            .geom,
        Some(Geom::from(geo::Point::new(180.0, 90.0)))
    );
    let ActiveState::NjtBus(state) = &replay else {
        panic!("expected NJT state")
    };
    let samples = replay.sample_store().all(&state.samples[&run_id]).unwrap();
    assert_eq!(samples.len(), 2);
    assert_eq!(samples[0].point, Some(first));
    assert_eq!(samples[1].point, None);
    std::fs::remove_dir_all(root).unwrap();
}
