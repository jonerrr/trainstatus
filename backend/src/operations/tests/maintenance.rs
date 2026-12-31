use super::*;
use crate::network::dataset::NetworkDataset;
use crate::operations::types::position::{
    NjtBusPositionData, OccupancyStatus, PositionData, VehicleObservation,
};
use crate::storage::codec::read;
use crate::utils::clock::Clock;

#[tokio::test]
async fn live_publication_and_acknowledgement_precede_checkpoint_and_shutdown_drains_it() {
    let data = crate::operations::tests::support::TempStore::new();
    let source = Source::NjtBus;
    let live = LiveSnapshots::default();
    let mut published = live.subscribe(source);
    let owner = OperationsOwner::open(
        Storage::open(&data.root).unwrap(),
        NetworkIndex::new(),
        Clock::System,
        Some(live),
        None,
    )
    .unwrap();
    let manifest = owner.with_writer(source, |writer, _| {
        writer.checkpoint_dir.join(checkpoint::MANIFEST_NAME)
    });
    let revision = Arc::new(NetworkRevision::from_dataset(&NetworkDataset::new(source)));
    // A rendezvous reply holds the writer at acknowledgement without timing the filesystem.
    let (reply, result) = mpsc::sync_channel(0);
    owner
        .dispatch(
            source,
            WriterRequest::Commit {
                snapshot: CollectedSnapshot {
                    source,
                    network_revision: Some(revision.clone()),
                    renormalize: None,
                    trips: vec![],
                    positions: vec![],
                },
                revision,
                span: tracing::Span::none(),
                reply: CommitReply::Sync(reply),
            },
        )
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), published.changed())
        .await
        .unwrap()
        .unwrap();
    assert!(!manifest.exists());
    let accepted = result.recv().unwrap().unwrap();
    assert!(Arc::ptr_eq(published.borrow().as_ref().unwrap(), &accepted));
    drop(owner);
    let meta: checkpoint::SourceCheckpointMeta = read(&manifest).unwrap();
    assert_eq!(meta.source, source);
    assert!(meta.checkpointed_at >= accepted.committed_at);
}

#[test]
fn blocked_source_resumes_only_after_checkpoint_storage_is_repaired() {
    let root =
        std::env::temp_dir().join(format!("trainstatus-maintenance-{}", uuid::Uuid::new_v4()));
    let owner = OperationsOwner::open(
        Storage::open(&root).unwrap(),
        NetworkIndex::new(),
        Clock::System,
        None,
        None,
    )
    .unwrap();
    let source = Source::NjtBus;
    let revision = Arc::new(NetworkRevision::from_dataset(&NetworkDataset::new(source)));
    let observed_at = crate::utils::clock::trunc_micros(Timestamp::now());
    let poll = |occupancy_status| CollectedSnapshot {
        source,
        network_revision: Some(revision.clone()),
        renormalize: None,
        trips: vec![],
        positions: vec![VehicleObservation {
            vehicle_id: "bus".into(),
            trip_id: None,
            stop_id: None,
            updated_at: observed_at,
            geom: None,
            data: PositionData::NjtBus(NjtBusPositionData { occupancy_status }),
        }],
    };
    owner.commit(poll(OccupancyStatus::Empty)).unwrap();
    let (checkpoint_dir, prev_mode, before) = owner.with_writer(source, |writer, _hot| {
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt;
        let prev_mode = std::fs::metadata(&writer.checkpoint_dir)
            .unwrap()
            .permissions()
            .mode();
        std::fs::set_permissions(
            &writer.checkpoint_dir,
            std::fs::Permissions::from_mode(0o555),
        )
        .unwrap();
        writer.maintenance_blocked = true;
        (
            writer.checkpoint_dir.clone(),
            prev_mode,
            writer.journal.next_record_id(),
        )
    });
    struct RestoreMode(std::path::PathBuf, u32);
    impl Drop for RestoreMode {
        fn drop(&mut self) {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(self.1));
            }
        }
    }
    let restore = RestoreMode(checkpoint_dir, prev_mode);
    let failure = owner
        .commit(poll(OccupancyStatus::Full))
        .err()
        .expect("blocked admission must fail while checkpoint storage is unavailable");
    assert!(
        failure
            .downcast_ref::<OperationsMaintenancePending>()
            .is_some()
    );
    assert!(owner.unhealthy_flags()[source.index()].load(Ordering::Acquire));
    assert!(!owner.fenced_flags()[source.index()].load(Ordering::Acquire));
    owner.with_writer(source, move |writer, hot| {
        assert_eq!(writer.journal.next_record_id(), before);
        assert_eq!(
            hot.read()
                .unwrap()
                .active
                .positions()
                .into_iter()
                .find(|p| p.vehicle_id == "bus")
                .unwrap()
                .data,
            PositionData::NjtBus(NjtBusPositionData {
                occupancy_status: OccupancyStatus::Empty
            })
        );
    });
    drop(restore);
    let accepted = owner.commit(poll(OccupancyStatus::Full)).unwrap();
    assert_eq!(
        accepted.positions[0].data,
        PositionData::NjtBus(NjtBusPositionData {
            occupancy_status: OccupancyStatus::Full
        })
    );
    drop(owner);
    let reopened = OperationsOwner::open(
        Storage::open(&root).unwrap(),
        NetworkIndex::new(),
        Clock::System,
        None,
        None,
    )
    .unwrap();
    reopened.with_writer(source, |_writer, hot| {
        assert_eq!(
            hot.read()
                .unwrap()
                .active
                .positions()
                .into_iter()
                .find(|p| p.vehicle_id == "bus")
                .unwrap()
                .data,
            PositionData::NjtBus(NjtBusPositionData {
                occupancy_status: OccupancyStatus::Full
            })
        );
    });
    drop(reopened);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn panicked_writer_fences_only_its_source() {
    let data = crate::operations::tests::support::TempStore::new();
    let owner = OperationsOwner::open(
        Storage::open(&data.root).unwrap(),
        NetworkIndex::new(),
        Clock::System,
        None,
        None,
    )
    .unwrap();
    let source = Source::NjtBus;
    owner
        .dispatch(
            source,
            WriterRequest::Inspect(Box::new(|_, _| panic!("writer panicked"))),
        )
        .unwrap();
    let worker = owner.sources[source.index()]
        .worker
        .lock()
        .unwrap()
        .take()
        .unwrap();
    assert!(worker.join().is_err());
    for other in Source::ALL {
        let expected = other == source;
        assert_eq!(
            owner.fenced_flags()[other.index()].load(Ordering::Acquire),
            expected
        );
        assert_eq!(
            owner.unhealthy_flags()[other.index()].load(Ordering::Acquire),
            expected
        );
    }
}

#[test]
fn poisoned_journal_fails_fast_without_writing_new_blocks() {
    let data = crate::operations::tests::support::TempStore::new();
    let source = Source::NjtBus;
    let clock_time = Arc::new(Mutex::new(
        "2026-10-06T12:00:00Z".parse::<Timestamp>().unwrap(),
    ));
    let owner = OperationsOwner::open(
        Storage::open(&data.root).unwrap(),
        NetworkIndex::new(),
        Clock::Recorded(clock_time.clone()),
        None,
        None,
    )
    .unwrap();
    let mut dataset = NetworkDataset::new(source);
    dataset.routes.push(crate::network::types::route::Route {
        id: "1".into(),
        long_name: "One".into(),
        short_name: "1".into(),
        color: "FFFFFF".into(),
        text_color: "000000".into(),
        data: crate::network::types::route::RouteData::NjtBus,
    });
    let revision = Arc::new(NetworkRevision::from_dataset(&dataset));
    let now = *clock_time.lock().unwrap();
    let id = RunId::scheduled_bus(
        source,
        "poison-run",
        now.to_zoned_datetime(source.timezone()).date(),
    );
    owner
        .commit(CollectedSnapshot {
            source,
            network_revision: Some(revision.clone()),
            renormalize: None,
            trips: vec![],
            positions: vec![],
        })
        .unwrap();
    let blocks_dir = data.root.join("operations/njt_bus/blocks");
    // Poison the journal by replacing its path with a directory before a reset or append.
    // Snapshot blocks inside the writer after any post-ack checkpoint has finished.
    let journal_path = data.root.join("operations/njt_bus/journal");
    let blocks_snapshot_dir = blocks_dir.clone();
    let before_blocks: HashSet<_> = owner.with_writer(source, move |writer, _| {
        std::fs::remove_file(&journal_path).unwrap();
        std::fs::create_dir(&journal_path).unwrap();
        assert!(writer.journal.reset().is_err());
        assert!(writer.journal.is_poisoned());
        std::fs::read_dir(&blocks_snapshot_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect()
    });
    let positions: Vec<_> = (0..crate::operations::samples::PAGE_SAMPLES)
        .map(|i| VehicleObservation {
            vehicle_id: format!("bus-{i}"),
            trip_id: Some(crate::operations::identity::RunRef {
                id,
                partition_date: now.to_zoned_datetime(source.timezone()).date(),
            }),
            stop_id: None,
            updated_at: now + jiff::SignedDuration::from_secs(i as i64),
            geom: None,
            data: PositionData::NjtBus(NjtBusPositionData {
                occupancy_status: OccupancyStatus::Empty,
            }),
        })
        .collect();
    let err = owner
        .commit(CollectedSnapshot {
            source,
            network_revision: Some(revision),
            renormalize: None,
            trips: vec![],
            positions,
        })
        .err()
        .expect("poisoned journal must reject commit");
    assert!(err.is::<crate::storage::journal::JournalPoisoned>());
    assert!(owner.fenced_flags()[source.index()].load(Ordering::Acquire));
    let after_blocks: HashSet<_> = std::fs::read_dir(&blocks_dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(after_blocks, before_blocks);
}

#[tokio::test]
async fn reopen_recovers_after_archive_retirement_and_failed_checkpoint_with_overfull_tail() {
    let data = crate::operations::tests::support::TempStore::new();
    let source = Source::NjtBus;
    let t0: Timestamp = "2026-10-06T12:00:00Z".parse().unwrap();
    let clock_time = Arc::new(Mutex::new(t0));
    let owner = OperationsOwner::open(
        Storage::open(&data.root).unwrap(),
        NetworkIndex::new(),
        Clock::Recorded(clock_time.clone()),
        None,
        None,
    )
    .unwrap();
    let mut dataset = NetworkDataset::new(source);
    dataset.routes.push(crate::network::types::route::Route {
        id: "1".into(),
        long_name: "One".into(),
        short_name: "1".into(),
        color: "FFFFFF".into(),
        text_color: "000000".into(),
        data: crate::network::types::route::RouteData::NjtBus,
    });
    let revision = Arc::new(NetworkRevision::from_dataset(&dataset));
    let date = service_date(source, t0);
    let run_id = RunId::scheduled_bus(source, "reopen-overfull", date);
    let run_ref = crate::operations::identity::RunRef {
        id: run_id,
        partition_date: date,
    };
    let make_trip = |updated_at: Timestamp| crate::operations::types::trip::TripRun {
        id: run_id,
        original_id: "reopen-overfull".into(),
        vehicle_id: "bus-0".into(),
        route_id: "1".into(),
        shape_ids: vec![],
        direction: 0,
        created_at: t0,
        updated_at,
        partition_date: date,
        data: crate::operations::types::trip::TripData::NjtBus(
            crate::operations::types::trip::NjtBusData {
                deviation: None,
                headsign: "Downtown".into(),
            },
        ),
    };
    let make_positions = |start: usize, count: usize, base: Timestamp| {
        (start..start + count)
            .map(|i| VehicleObservation {
                vehicle_id: format!("bus-{i}"),
                trip_id: Some(run_ref),
                stop_id: None,
                updated_at: base + jiff::SignedDuration::from_secs(i as i64),
                geom: None,
                data: PositionData::NjtBus(NjtBusPositionData {
                    occupancy_status: OccupancyStatus::Empty,
                }),
            })
            .collect()
    };

    // Poll 1 establishes checkpoint 0 (empty).
    owner
        .commit(CollectedSnapshot {
            source,
            network_revision: Some(revision.clone()),
            renormalize: None,
            trips: vec![],
            positions: vec![],
        })
        .unwrap();

    // Poll 2 adds run + 200 samples into the WAL tail (no checkpoint).
    owner
        .commit(CollectedSnapshot {
            source,
            network_revision: Some(revision.clone()),
            renormalize: None,
            trips: vec![(make_trip(t0), vec![])],
            positions: make_positions(0, 200, t0),
        })
        .unwrap();

    // Advance past retirement cutoff; obstruct next checkpoint so maybe_archive succeeds
    // while write_checkpoint fails.
    let t_retire = t0 + jiff::SignedDuration::from_hours(3);
    *clock_time.lock().unwrap() = t_retire;
    let (checkpoint_dir, prev_mode) = owner.with_writer(source, |writer, _| {
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt;
        let prev_mode = std::fs::metadata(&writer.checkpoint_dir)
            .unwrap()
            .permissions()
            .mode();
        std::fs::set_permissions(
            &writer.checkpoint_dir,
            std::fs::Permissions::from_mode(0o555),
        )
        .unwrap();
        (writer.checkpoint_dir.clone(), prev_mode)
    });
    struct RestoreMode(std::path::PathBuf, u32);
    impl Drop for RestoreMode {
        fn drop(&mut self) {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(self.1));
            }
        }
    }
    let restore = RestoreMode(checkpoint_dir, prev_mode);
    owner
        .commit(CollectedSnapshot {
            source,
            network_revision: Some(revision.clone()),
            renormalize: None,
            trips: vec![],
            positions: vec![],
        })
        .unwrap();
    // Run must have been retired into archive and cleared from hot state.
    owner.with_writer(source, move |writer, hot| {
        assert!(hot.read().unwrap().active.partition_date(&run_id).is_none());
        // Suppress automatic checkpoint on the next poll so the 60 reopened samples stay in WAL.
        writer.last_checkpoint_at = Some(t_retire);
    });
    drop(restore);

    // Poll 3 reopens the run from archive (empty hot tail) and appends 60 more samples (< 256).
    owner
        .commit(CollectedSnapshot {
            source,
            network_revision: Some(revision),
            renormalize: None,
            trips: vec![(make_trip(t_retire), vec![])],
            positions: make_positions(200, 60, t_retire),
        })
        .unwrap();
    drop(owner);

    // Replaying WAL frames 1 (200) and 2 (60) yields 260 samples in the recovered tail.
    let reopened = OperationsOwner::open(
        Storage::open(&data.root).unwrap(),
        NetworkIndex::new(),
        Clock::Recorded(clock_time),
        None,
        None,
    )
    .unwrap();
    let samples = reopened
        .load_all_run_samples(source, run_id, date)
        .await
        .unwrap();
    assert_eq!(samples.len(), 260);
}

#[test]
fn maintenance_prunes_stale_unlinked_positions_without_run_retirements() {
    let data = crate::operations::tests::support::TempStore::new();
    let source = Source::NjtBus;
    let t0: Timestamp = "2026-10-06T12:00:00Z".parse().unwrap();
    let clock_time = Arc::new(Mutex::new(t0));
    let owner = OperationsOwner::open(
        Storage::open(&data.root).unwrap(),
        NetworkIndex::new(),
        Clock::Recorded(clock_time.clone()),
        None,
        None,
    )
    .unwrap();
    let revision = Arc::new(NetworkRevision::from_dataset(&NetworkDataset::new(source)));
    owner
        .commit(CollectedSnapshot {
            source,
            network_revision: Some(revision.clone()),
            renormalize: None,
            trips: vec![],
            positions: vec![VehicleObservation {
                vehicle_id: "stale-bus".into(),
                trip_id: None,
                stop_id: None,
                updated_at: t0,
                geom: None,
                data: PositionData::NjtBus(NjtBusPositionData {
                    occupancy_status: OccupancyStatus::Empty,
                }),
            }],
        })
        .unwrap();
    *clock_time.lock().unwrap() = t0 + jiff::SignedDuration::from_hours(3);
    owner
        .commit(CollectedSnapshot {
            source,
            network_revision: Some(revision),
            renormalize: None,
            trips: vec![],
            positions: vec![],
        })
        .unwrap();
    owner.with_writer(source, |_writer, hot| {
        assert!(hot.read().unwrap().active.positions().is_empty());
    });
}
