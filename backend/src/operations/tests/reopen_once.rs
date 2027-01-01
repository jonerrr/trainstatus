use super::*;
use crate::{
    geometry::Geom,
    network::{
        dataset::NetworkDataset,
        types::{
            route::{Route, RouteData},
            stop::{NjtBusStopData, Stop, StopData},
        },
    },
    operations::{
        archive::{ArchiveBatch, ArchivedRun},
        history::GpsSample,
        identity::RunRef,
        native_poll::DeltaPayload,
        types::{
            position::{NjtBusPositionData, PositionData, VehicleObservation},
            trip::{NjtBusData, StopVisit, TripData},
        },
    },
    utils::clock::Clock,
};

fn poll(at: Timestamp) -> CollectedSnapshot {
    let source = Source::NjtBus;
    let id = RunId::scheduled_bus(
        source,
        "reopen",
        at.to_zoned_datetime(jiff::tz::TimeZone::UTC).date(),
    );
    let mut dataset = NetworkDataset::new(source);
    dataset.routes.push(Route {
        id: "1".into(),
        long_name: "One".into(),
        short_name: "1".into(),
        color: "FFFFFF".into(),
        text_color: "000000".into(),
        data: RouteData::NjtBus,
    });
    for stop in ["STOP1", "STOP2"] {
        dataset.stops.push(Stop {
            id: stop.into(),
            name: stop.into(),
            geom: Geom::from(geo::Point::new(-74.0, 40.7)),
            nearby_stops: vec![],
            routes: vec![],
            data: StopData::NjtBus(NjtBusStopData {
                stop_code: stop.into(),
            }),
        });
    }
    let trip = TripRun {
        id,
        original_id: "reopen".into(),
        vehicle_id: "bus".into(),
        route_id: "1".into(),
        shape_ids: vec![],
        direction: 0,
        created_at: at,
        updated_at: at,
        partition_date: at.to_zoned_datetime(jiff::tz::TimeZone::UTC).date(),
        data: TripData::NjtBus(NjtBusData {
            deviation: None,
            headsign: "Downtown".into(),
        }),
    };
    let visits = ["STOP1", "STOP2"]
        .into_iter()
        .enumerate()
        .map(|(index, stop)| StopVisit {
            trip_id: id,
            stop_id: stop.into(),
            stop_sequence: index as i32 + 1,
            arrival: at,
            departure: at,
            platform_edges: Vec::new(),
        })
        .collect();
    CollectedSnapshot {
        source,
        network_revision: Some(Arc::new(NetworkRevision::from_dataset(&dataset))),
        renormalize: None,
        trips: vec![(trip, visits)],
        positions: vec![],
    }
}

#[test]
fn archived_baseline_is_journalled_once_and_omitted_visits_remain_historical() {
    let root = std::env::temp_dir().join(format!("ops-reopen-once-{}", uuid::Uuid::new_v4()));
    let source = Source::NjtBus;
    let at = crate::utils::clock::trunc_micros(Timestamp::now());
    let mut input = poll(at);
    let id = input.trips[0].0.id;
    let owner = OperationsOwner::open(
        Storage::open(&root).unwrap(),
        NetworkIndex::new(),
        Clock::System,
        None,
        None,
    )
    .unwrap();
    owner
        .commit(CollectedSnapshot {
            trips: vec![],
            ..input.clone()
        })
        .unwrap();
    {
        let trip = input.trips[0].0.clone();
        let visits = input.trips[0].1.clone();
        owner.with_writer(source, move |writer, hot| {
            let samples = crate::operations::tests::support::njt_series(
                hot.read().unwrap().active.sample_store(),
                [GpsSample {
                    observed_at: at,
                    point: geo::Point::new(-74.0, 40.7),
                }],
            );
            writer
                .archive
                .append_batch(ArchiveBatch {
                    source,
                    runs: vec![ArchivedRun::for_test(trip, visits, vec![], samples)],
                })
                .unwrap();
        });
    }
    input.trips[0].1.pop();
    let first = owner.commit(input.clone()).unwrap();
    let second = owner.commit(input).unwrap();
    assert_eq!(
        first
            .stop_times
            .iter()
            .map(|visit| visit.stop_sequence)
            .collect::<Vec<_>>(),
        [1]
    );
    assert_eq!(
        second
            .stop_times
            .iter()
            .map(|visit| visit.stop_sequence)
            .collect::<Vec<_>>(),
        [1]
    );
    assert!(second.positions.is_empty());
    let history = owner.load_service_blocking(source, at, None).unwrap();
    assert_eq!(
        history
            .stop_times
            .iter()
            .map(|visit| visit.stop_sequence)
            .collect::<Vec<_>>(),
        [1, 2]
    );
    let mut frames = Vec::new();
    Journal::<AcceptedPoll>::replay_records(
        &root
            .join("operations")
            .join(source.as_str())
            .join("journal"),
        |_, reader| {
            frames.push(ciborium::de::from_reader::<AcceptedPoll, _>(reader)?);
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(frames[0].baselines.len(), 1);
    assert!(frames[1].baselines.is_empty());
    let DeltaPayload::NjtBus(delta) = &frames[1].payload else {
        panic!("wrong source")
    };
    assert!(
        delta.runs.is_empty()
            && delta.positions.is_empty()
            && delta.samples.is_empty()
            && delta.seals.is_empty()
    );
    drop(owner);
    let recovered = OperationsOwner::open(
        Storage::open(&root).unwrap(),
        NetworkIndex::new(),
        Clock::System,
        None,
        None,
    )
    .unwrap();
    assert_eq!(
        recovered
            .load_service_blocking(source, at, None)
            .unwrap()
            .stop_times
            .iter()
            .map(|visit| visit.stop_sequence)
            .collect::<Vec<_>>(),
        [1, 2]
    );
    assert_eq!(
        recovered
            .load_trajectories_blocking(source, at)
            .unwrap()
            .anchors[&id]
            .point,
        geo::Point::new(-74.0, 40.7)
    );
    drop(recovered);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn gps_only_link_reopens_archived_run_by_partition_date() {
    let root = std::env::temp_dir().join(format!("ops-gps-reopen-{}", uuid::Uuid::new_v4()));
    let source = Source::NjtBus;
    let at = Timestamp::from_second(1_700_000_000).unwrap();
    let observed_at = at + jiff::SignedDuration::from_secs(1);
    let mut input = poll(at);
    for visit in &mut input.trips[0].1 {
        visit.departure = observed_at;
    }
    let id = input.trips[0].0.id;
    let owner = OperationsOwner::open(
        Storage::open(&root).unwrap(),
        NetworkIndex::new(),
        Clock::System,
        None,
        None,
    )
    .unwrap();
    owner
        .commit(CollectedSnapshot {
            trips: vec![],
            ..input.clone()
        })
        .unwrap();
    {
        let trip = input.trips[0].0.clone();
        let visits = input.trips[0].1.clone();
        owner.with_writer(source, move |writer, hot| {
            let samples = crate::operations::tests::support::njt_series(
                hot.read().unwrap().active.sample_store(),
                [GpsSample {
                    observed_at: at,
                    point: geo::Point::new(-74.0, 40.7),
                }],
            );
            writer
                .archive
                .append_batch(ArchiveBatch {
                    source,
                    runs: vec![ArchivedRun::for_test(trip, visits, vec![], samples)],
                })
                .unwrap();
        });
    }
    let point = geo::Point::new(-73.999, 40.7);
    let snapshot = owner
        .commit(CollectedSnapshot {
            trips: vec![],
            positions: vec![VehicleObservation {
                vehicle_id: "bus".into(),
                trip_id: Some(RunRef {
                    id,
                    partition_date: at.to_zoned_datetime(jiff::tz::TimeZone::UTC).date(),
                }),
                stop_id: None,
                updated_at: observed_at,
                data: PositionData::NjtBus(NjtBusPositionData {
                    occupancy_status: Default::default(),
                }),
                geom: Some(Geom::from(point)),
            }],
            ..input
        })
        .unwrap();
    assert!(snapshot.trips.is_empty());
    assert_eq!(snapshot.positions[0].trip_id, Some(id));
    assert_eq!(
        owner
            .load_service_blocking(source, at, None)
            .unwrap()
            .stop_times
            .len(),
        2
    );
    assert_eq!(
        owner
            .load_trajectories_blocking(source, observed_at)
            .unwrap()
            .anchors[&id]
            .point,
        point
    );
    drop(owner);
    let recovered = OperationsOwner::open(
        Storage::open(&root).unwrap(),
        NetworkIndex::new(),
        Clock::System,
        None,
        None,
    )
    .unwrap();
    assert_eq!(
        recovered
            .load_service_blocking(source, at, None)
            .unwrap()
            .stop_times
            .len(),
        2
    );
    assert_eq!(
        recovered
            .load_trajectories_blocking(source, observed_at)
            .unwrap()
            .anchors[&id]
            .point,
        point
    );
    drop(recovered);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn recovery_replays_reopens_when_hot_evictions_were_not_checkpointed() {
    let root = std::env::temp_dir().join(format!("ops-reopen-recovery-{}", uuid::Uuid::new_v4()));
    let source = Source::NjtBus;
    let at = Timestamp::from_second(1_600_000_000).unwrap();
    let mut input = poll(at);
    let _revision = input.network_revision.clone().unwrap();
    let id = input.trips[0].0.id;
    let owner = OperationsOwner::open(
        Storage::open(&root).unwrap(),
        NetworkIndex::new(),
        Clock::System,
        None,
        None,
    )
    .unwrap();
    owner
        .commit(CollectedSnapshot {
            trips: vec![],
            ..input.clone()
        })
        .unwrap();
    for step in 0..3 {
        let time = at + jiff::SignedDuration::from_secs(step * 15);
        input.trips[0].0.updated_at = time;
        input.trips[0].1[0].arrival = time;
        input.trips[0].1[0].departure = time;
        if step == 1 {
            input.trips[0].1.pop();
        }
        input.positions = vec![VehicleObservation {
            vehicle_id: "bus".into(),
            trip_id: Some(RunRef::from(&input.trips[0].0)),
            stop_id: None,
            updated_at: time,
            data: PositionData::NjtBus(NjtBusPositionData {
                occupancy_status: Default::default(),
            }),
            geom: Some(Geom::from(geo::Point::new(
                -74.0 + step as f64 / 1000.0,
                40.7,
            ))),
        }];
        owner.commit(input.clone()).unwrap();
        owner
            .with_writer(source, move |writer, hot| {
                let now = writer.clock.now();
                maybe_archive(writer, hot, now)
            })
            .unwrap();
    }
    // Every old provider run retires after its poll; the journal still contains all three acceptances.
    owner.with_writer(source, move |_writer, hot| {
        assert!(hot.read().unwrap().active.get_trip(&id).is_none());
    });
    drop(owner);
    let recovered = OperationsOwner::open(
        Storage::open(&root).unwrap(),
        NetworkIndex::new(),
        Clock::System,
        None,
        None,
    )
    .unwrap();
    let service = recovered.load_service_blocking(source, at, None).unwrap();
    assert_eq!(
        service
            .stop_times
            .iter()
            .map(|visit| (visit.stop_sequence, visit.arrival))
            .collect::<Vec<_>>(),
        [(1, at + jiff::SignedDuration::from_secs(30)), (2, at)]
    );
    let final_state = recovered
        .load_trajectories_blocking(source, at + jiff::SignedDuration::from_secs(30))
        .unwrap();
    assert_eq!(
        final_state.anchors[&id].observed_at,
        at + jiff::SignedDuration::from_secs(30)
    );
    assert_eq!(
        final_state.anchors[&id].point,
        geo::Point::new(-73.998, 40.7)
    );
    let original = recovered.load_trajectories_blocking(source, at).unwrap();
    assert_eq!(original.anchors[&id].point, geo::Point::new(-74.0, 40.7));
    drop(recovered);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn missing_checkpoint_after_wal_reset_cannot_publish_an_empty_recovery() {
    let context = crate::operations::tests::support::TempStore::new();
    let source = Source::NjtBus;
    let owner = OperationsOwner::open(
        Storage::open(&context.root).unwrap(),
        NetworkIndex::new(),
        Clock::System,
        None,
        None,
    )
    .unwrap();
    let input = poll(crate::utils::clock::trunc_micros(Timestamp::now()));
    owner
        .commit(CollectedSnapshot {
            trips: vec![],
            ..input
        })
        .unwrap();
    drop(owner);
    let source_dir = context.root.join("operations").join(source.as_str());
    let manifest = source_dir
        .join("checkpoint")
        .join(checkpoint::MANIFEST_NAME);
    let journal = source_dir.join("journal");
    let before = std::fs::read(&journal).unwrap();
    std::fs::remove_file(&manifest).unwrap();
    assert!(
        OperationsOwner::open(
            Storage::open(&context.root).unwrap(),
            NetworkIndex::new(),
            Clock::System,
            None,
            None,
        )
        .is_err()
    );
    assert!(!manifest.exists());
    assert_eq!(std::fs::read(journal).unwrap(), before);
}

#[test]
fn checkpoint_archive_watermark_rejects_a_missing_cold_root_without_resetting_wal() {
    let context = crate::operations::tests::support::TempStore::new();
    let source = Source::NjtBus;
    let owner = OperationsOwner::open(
        Storage::open(&context.root).unwrap(),
        NetworkIndex::new(),
        Clock::System,
        None,
        None,
    )
    .unwrap();
    owner
        .commit(poll(Timestamp::from_second(1_700_000_000).unwrap()))
        .unwrap();
    drop(owner);
    let operations = context.root.join("operations");
    let source_dir = operations.join(source.as_str());
    let checkpoint = source_dir
        .join("checkpoint")
        .join(checkpoint::MANIFEST_NAME);
    let journal = source_dir.join("journal");
    let checkpoint_before = std::fs::read(&checkpoint).unwrap();
    let journal_before = std::fs::read(&journal).unwrap();
    std::fs::remove_file(archived_path(&operations, source).join("manifest.trst")).unwrap();
    assert!(
        OperationsOwner::open(
            Storage::open(&context.root).unwrap(),
            NetworkIndex::new(),
            Clock::System,
            None,
            None,
        )
        .is_err()
    );
    assert_eq!(std::fs::read(checkpoint).unwrap(), checkpoint_before);
    assert_eq!(std::fs::read(journal).unwrap(), journal_before);
}

#[test]
fn non_checkpoint_poll_defers_archival_until_next_checkpoint() {
    let context = crate::operations::tests::support::TempStore::new();
    let source = Source::NjtBus;
    let now = jiff::Timestamp::from_second(1_780_315_200).unwrap();
    let clock_state = Arc::new(Mutex::new(now));
    let clock = Clock::Recorded(Arc::clone(&clock_state));
    let owner = OperationsOwner::open(
        Storage::open(&context.root).unwrap(),
        NetworkIndex::new(),
        clock,
        None,
        None,
    )
    .unwrap();
    let at = now - jiff::SignedDuration::from_hours(4);
    let input = poll(at);
    let id = input.trips[0].0.id;

    // Initial empty poll establishes last_checkpoint_at = Some(now).
    owner
        .commit(CollectedSnapshot {
            trips: vec![],
            positions: vec![],
            ..input.clone()
        })
        .unwrap();

    // Non-checkpoint poll with an aged run must keep it hot and defer cold archive writes.
    owner.commit(input.clone()).unwrap();
    owner.with_writer(source, move |_writer, hot| {
        assert!(hot.read().unwrap().active.get_trip(&id).is_some());
    });
    let operations = context.root.join("operations");
    assert!(
        !archived_path(&operations, source)
            .join("manifest.trst")
            .exists()
    );

    // Advancing past CHECKPOINT_MAX_AGE triggers archival and eviction before checkpointing.
    *clock_state.lock().unwrap() = now + jiff::SignedDuration::from_hours(2);
    owner
        .commit(CollectedSnapshot {
            trips: vec![],
            positions: vec![],
            ..input
        })
        .unwrap();
    owner.with_writer(source, move |_writer, hot| {
        assert!(hot.read().unwrap().active.get_trip(&id).is_none());
    });
    let service = owner.load_service_blocking(source, at, None).unwrap();
    assert_eq!(service.trips.len(), 1);
    assert_eq!(service.trips[0].id, id);
}

#[test]
fn only_the_assigned_bus_writes_samples_and_unknown_runs_stay_unlinked() {
    let dir = crate::operations::tests::support::TempStore::new();
    let at = Timestamp::from_second(1_700_000_000).unwrap();
    let source = Source::NjtBus;
    let open = || {
        OperationsOwner::open(
            Storage::open(&dir.root).unwrap(),
            NetworkIndex::new(),
            Clock::Recorded(Arc::new(std::sync::Mutex::new(at))),
            None,
            None,
        )
        .unwrap()
    };
    let owner = open();
    let mut input = poll(at);
    let run = RunRef::from(&input.trips[0].0);
    let tomorrow = run.partition_date.tomorrow().unwrap();
    let report = |vehicle: &str| VehicleObservation {
        vehicle_id: vehicle.into(),
        trip_id: Some(run),
        stop_id: None,
        updated_at: at,
        geom: None,
        data: PositionData::NjtBus(NjtBusPositionData {
            occupancy_status: Default::default(),
        }),
    };
    let mut unknown = input.clone();
    unknown.trips.clear();
    unknown.positions.push(report("unknown"));
    assert_eq!(owner.commit(unknown).unwrap().positions[0].trip_id, None);
    for date in [run.partition_date, tomorrow] {
        assert!(
            owner
                .load_run_samples_blocking(source, run.id, date, None)
                .unwrap()
                .is_empty()
        );
    }
    let mut loser = input.trips[0].clone();
    loser.0.vehicle_id = "aaa".into();
    loser.0.updated_at -= jiff::SignedDuration::from_secs(1);
    input.trips.push(loser);
    input.positions = vec![report("aaa"), report("bus")];
    for _ in 0..2 {
        let accepted = owner.commit(input.clone()).unwrap();
        assert_eq!(accepted.trips[0].vehicle_id, "bus");
        for position in &accepted.positions {
            assert_eq!(
                position.trip_id,
                (position.vehicle_id == "bus").then_some(run.id)
            );
        }
        input.trips.reverse();
        input.positions.reverse();
    }
    drop(owner);
    let reopened = open();
    for window in [None, Some((at, at))] {
        let samples = reopened
            .load_run_samples_blocking(source, run.id, run.partition_date, window)
            .unwrap();
        assert_eq!(samples.len(), 1);
        assert_eq!(samples[0].vehicle_id, "bus");
        assert!(
            reopened
                .load_run_samples_blocking(source, run.id, tomorrow, window)
                .unwrap()
                .is_empty()
        );
    }
}
