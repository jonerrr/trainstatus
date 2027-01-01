use std::sync::{Arc, Mutex};

use jiff::{SignedDuration, Timestamp, tz::TimeZone};

use crate::geometry::Geom;
use crate::network::{
    assets::ShapeAssets,
    dataset::NetworkDataset,
    index::NetworkIndex,
    types::{
        route::{Route, RouteData},
        shape::Shape,
        stop::{NjtBusStopData, Stop, StopData},
    },
};
use crate::operations::{
    cold::{ArchiveConfig, native_day_dir},
    identity::{RunId, RunRef, service_date},
    owner::OperationsOwner,
    source::CollectedSnapshot,
    types::{
        position::{NjtBusPositionData, PositionData, VehicleObservation},
        trip::{NjtBusData, StopVisit, TripData, TripRun},
    },
};
use crate::source::Source;
use crate::storage::{content::ContentId, store::Storage};
use crate::utils::clock::Clock;

fn make_snapshot(
    label: &str,
    at: Timestamp,
    updated_at: Timestamp,
    lon: f64,
    with_shape: bool,
) -> (CollectedSnapshot, RunId, Option<ContentId>) {
    let source = Source::NjtBus;
    let date = service_date(source, at);
    let id = RunId::scheduled_bus(source, label, date);
    let mut dataset = NetworkDataset::new(source);
    dataset.routes.push(Route {
        id: "1".into(),
        long_name: "One".into(),
        short_name: "1".into(),
        color: "FFFFFF".into(),
        text_color: "000000".into(),
        data: RouteData::NjtBus,
    });
    dataset.stops.push(Stop {
        id: "S1".into(),
        name: "Stop 1".into(),
        geom: Geom::from(geo::Point::new(-74.0, 40.7)),
        nearby_stops: vec![],
        routes: vec![],
        data: StopData::NjtBus(NjtBusStopData {
            stop_code: "1".into(),
        }),
    });
    let mut shape_id = None;
    let mut shape_ids = Vec::new();
    if with_shape {
        let geom = Geom::from(geo::LineString::from(vec![(-74.0, 40.7), (-73.99, 40.71)]));
        let asset_id = crate::storage::codec::record_digest(&geom).unwrap();
        dataset.shapes.push(Shape {
            id: "SHP1".into(),
            source,
            geom,
        });
        shape_id = Some(asset_id);
        shape_ids.push("SHP1".into());
    }
    let trip = TripRun {
        id,
        original_id: label.into(),
        vehicle_id: format!("bus-{label}"),
        route_id: "1".into(),
        shape_ids,
        direction: 0,
        created_at: at,
        updated_at,
        partition_date: date,
        data: TripData::NjtBus(NjtBusData {
            deviation: None,
            headsign: "Downtown".into(),
        }),
    };
    let visit = StopVisit {
        trip_id: id,
        stop_sequence: 1,
        stop_id: "S1".into(),
        arrival: at,
        departure: at + SignedDuration::from_mins(10),
        platform_edges: Vec::new(),
    };
    let obs = VehicleObservation {
        vehicle_id: format!("bus-{label}"),
        trip_id: Some(RunRef {
            id,
            partition_date: date,
        }),
        stop_id: Some("S1".into()),
        updated_at,
        data: PositionData::NjtBus(NjtBusPositionData {
            occupancy_status: Default::default(),
        }),
        geom: Some(Geom::from(geo::Point::new(lon, 40.7))),
    };
    let snapshot = CollectedSnapshot {
        source,
        network_revision: Some(Arc::new(
            crate::network::index::NetworkRevision::from_dataset(&dataset),
        )),
        renormalize: None,
        trips: vec![(trip, vec![visit])],
        positions: vec![obs],
    };
    (snapshot, id, shape_id)
}

fn empty_snapshot(source: Source) -> CollectedSnapshot {
    CollectedSnapshot {
        source,
        network_revision: Some(Arc::new(
            crate::network::index::NetworkRevision::from_dataset(&NetworkDataset::new(source)),
        )),
        renormalize: None,
        trips: vec![],
        positions: vec![],
    }
}

fn archive_config(root: std::path::PathBuf, hot_retention_days: u32) -> ArchiveConfig {
    ArchiveConfig {
        root,
        hot_retention_days,
        max_open_days: 8,
    }
}

#[test]
fn sealing_repacks_day_and_pruning_reclaims_ssd_while_cold_serves_history_and_samples() {
    let data = crate::operations::tests::support::TempStore::new();
    let cold = crate::operations::tests::support::TempStore::new();
    let source = Source::NjtBus;
    let d0 = TimeZone::UTC
        .to_timestamp(jiff::civil::date(2026, 6, 1).at(12, 0, 0, 0))
        .unwrap();
    let d0_date = service_date(source, d0);
    let clock_state = Arc::new(Mutex::new(d0));
    let clock = Clock::Recorded(Arc::clone(&clock_state));
    let config = archive_config(cold.root.join("archive"), 4);

    let storage = Storage::open(&data.root).unwrap();
    let owner = OperationsOwner::open(
        storage.clone(),
        NetworkIndex::new(),
        clock.clone(),
        None,
        Some(config.clone()),
    )
    .unwrap();

    // Commit run on D0 with two located GPS samples and a shape binding.
    let (snap1, run_id, shape_asset_id) = make_snapshot("cold-run", d0, d0, -74.0, true);
    let shape_id = shape_asset_id.unwrap();
    owner.commit(snap1).unwrap();
    let t2 = d0 + SignedDuration::from_mins(2);
    *clock_state.lock().unwrap() = t2;
    let (snap2, _, _) = make_snapshot("cold-run", d0, t2, -73.99, true);
    owner.commit(snap2).unwrap();

    *clock_state.lock().unwrap() = d0 + SignedDuration::from_hours(72);
    owner.commit(empty_snapshot(source)).unwrap();
    assert_eq!(owner.run_archive_maintenance().unwrap(), 0);
    assert!(!native_day_dir(&cold.root.join("archive"), source, d0_date).exists());

    *clock_state.lock().unwrap() = d0 + SignedDuration::from_hours(96);
    assert_eq!(owner.run_archive_maintenance().unwrap(), 1);
    owner.with_writer(source, move |writer, _| {
        assert!(!writer.archive.partition_dates().contains(&d0_date));
        assert!(writer.archive.is_cold(d0_date));
    });
    assert!(
        native_day_dir(&cold.root.join("archive"), source, d0_date)
            .join("manifest.trst")
            .is_file()
    );

    assert_eq!(owner.run_archive_maintenance().unwrap(), 0);
    owner.commit(empty_snapshot(source)).unwrap();

    let expected = ShapeAssets::open(&storage, source)
        .unwrap()
        .get(shape_id)
        .unwrap();
    assert_eq!(
        ShapeAssets::open(&storage, source)
            .unwrap()
            .get(shape_id)
            .unwrap(),
        expected
    );

    drop(owner);
    drop(storage);

    // Reopen fresh owner against SSD + cold dir and verify transparent reads.
    let reopened = OperationsOwner::open(
        Storage::open(&data.root).unwrap(),
        NetworkIndex::new(),
        clock,
        None,
        Some(config),
    )
    .unwrap();
    let service = tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(reopened.load_service(source, t2, None))
        .unwrap();
    assert_eq!(service.trips.len(), 1);
    assert_eq!(service.trips[0].id, run_id);
    assert_eq!(service.stop_times.len(), 1);
    assert_eq!(service.anchors[&run_id].observed_at, t2);

    let all_samples = tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(reopened.load_all_run_samples(source, run_id, d0_date))
        .unwrap();
    assert_eq!(all_samples.len(), 2);
    assert_eq!(all_samples[0].observed_at, d0);
    assert_eq!(all_samples[1].observed_at, t2);

    let window_samples = tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(reopened.load_run_samples(source, run_id, d0_date, t2, t2))
        .unwrap();
    assert_eq!(window_samples.len(), 1);
    assert_eq!(window_samples[0].observed_at, t2);

    let trajectories = tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(reopened.load_trajectories(source, t2))
        .unwrap();
    assert_eq!(trajectories.service.trips.len(), 1);
    assert_eq!(trajectories.anchors[&run_id].observed_at, t2);
    assert_eq!(
        trajectories
            .network
            .as_ref()
            .unwrap()
            .shapes
            .get(&trajectories.service.trips[0].shape_ids[0])
            .unwrap()
            .as_deref(),
        Some(&expected)
    );
}

#[test]
fn pruning_refuses_unsealed_or_active_hot_partition() {
    let data = crate::operations::tests::support::TempStore::new();
    let cold = crate::operations::tests::support::TempStore::new();
    let source = Source::NjtBus;
    let d0 = TimeZone::UTC
        .to_timestamp(jiff::civil::date(2026, 6, 1).at(12, 0, 0, 0))
        .unwrap();
    let d0_date = service_date(source, d0);
    let clock_state = Arc::new(Mutex::new(d0));
    let clock = Clock::Recorded(Arc::clone(&clock_state));
    let storage = Storage::open(&data.root).unwrap();
    let owner = OperationsOwner::open(
        storage.clone(),
        NetworkIndex::new(),
        clock,
        None,
        Some(archive_config(cold.root.join("archive"), 4)),
    )
    .unwrap();

    // Commit run on D0 and advance past prune cutoff, keeping it hot first.
    let (snap, run_id, _) = make_snapshot("active-hot", d0, d0, -74.0, false);
    owner.commit(snap).unwrap();
    *clock_state.lock().unwrap() = d0 + SignedDuration::from_hours(144);
    assert_eq!(owner.run_archive_maintenance().unwrap(), 0);
    owner.with_writer(source, move |_writer, hot| {
        assert!(hot.read().unwrap().active.get_trip(&run_id).is_some());
    });

    // Archive it into SSD, then corrupt the cold manifest to confirm pruning fails closed.
    owner.commit(empty_snapshot(source)).unwrap();
    let day_dir = native_day_dir(&cold.root.join("archive"), source, d0_date);
    std::fs::create_dir_all(&day_dir).unwrap();
    std::fs::write(day_dir.join("manifest.trst"), b"corrupt").unwrap();
    assert!(owner.run_archive_maintenance().is_err());
    owner.with_writer(source, move |_writer, hot| {
        assert!(
            hot.read()
                .unwrap()
                .archive
                .partition_dates()
                .contains(&d0_date)
        );
    });
}

#[test]
fn sealed_dates_reject_late_updates_but_accept_current_trips_after_restart() {
    let data = crate::operations::tests::support::TempStore::new();
    let cold = crate::operations::tests::support::TempStore::new();
    let source = Source::NjtBus;
    let d0 = TimeZone::UTC
        .to_timestamp(jiff::civil::date(2026, 6, 1).at(12, 0, 0, 0))
        .unwrap();
    let clock_state = Arc::new(Mutex::new(d0));
    let clock = Clock::Recorded(Arc::clone(&clock_state));
    let storage = Storage::open(&data.root).unwrap();
    let owner = OperationsOwner::open(
        storage.clone(),
        NetworkIndex::new(),
        clock,
        None,
        Some(archive_config(cold.root.join("archive"), 4)),
    )
    .unwrap();

    let (snap, id, _) = make_snapshot("old", d0, d0, -74.0, false);
    owner.commit(snap).unwrap();
    let now = d0 + SignedDuration::from_hours(144);
    *clock_state.lock().unwrap() = now;
    owner.commit(empty_snapshot(source)).unwrap();
    assert_eq!(owner.run_archive_maintenance().unwrap(), 1);
    drop(owner);
    let owner = OperationsOwner::open(
        storage.clone(),
        NetworkIndex::new(),
        Clock::Recorded(clock_state),
        None,
        Some(archive_config(cold.root.join("archive"), 4)),
    )
    .unwrap();
    let (mut mixed, _, _) = make_snapshot("old", d0, now, -73.95, false);
    let (current, current_id, _) = make_snapshot("current", now, now, -73.90, false);
    mixed.trips[0].0.route_id = "retired".into();
    mixed.trips.extend(current.trips);
    mixed.positions.extend(current.positions);
    let live = owner.commit(mixed).unwrap();
    assert_eq!(live.trips.len(), 1);
    assert_eq!(live.trips[0].id, current_id);
    assert_eq!(live.positions.len(), 1);
    let rt = tokio::runtime::Runtime::new().unwrap();
    let service = rt.block_on(owner.load_service(source, d0, None)).unwrap();
    assert_eq!(service.trips[0].updated_at, d0);
    let samples = rt
        .block_on(owner.load_all_run_samples(source, id, service_date(source, d0)))
        .unwrap();
    assert_eq!(samples.len(), 1);
    assert_eq!(samples[0].observed_at, d0);
    assert_eq!(owner.run_archive_maintenance().unwrap(), 0);
}

#[test]
fn midnight_window_reads_both_sides_of_handoff() {
    let data = crate::operations::tests::support::TempStore::new();
    let cold = crate::operations::tests::support::TempStore::new();
    let source = Source::NjtBus;
    let before = "2026-06-01T23:30:00-04:00".parse::<Timestamp>().unwrap();
    let after = before + SignedDuration::from_hours(1);
    let clock = Arc::new(Mutex::new(before));
    let storage = Storage::open(&data.root).unwrap();
    let owner = OperationsOwner::open(
        storage.clone(),
        NetworkIndex::new(),
        Clock::Recorded(clock.clone()),
        None,
        Some(archive_config(cold.root.join("archive"), 4)),
    )
    .unwrap();
    let (first, a, _) = make_snapshot("first", before, before, -74.0, false);
    owner.commit(first).unwrap();
    *clock.lock().unwrap() = after;
    let (second, b, _) = make_snapshot("second", after, after, -73.9, false);
    owner.commit(second).unwrap();
    *clock.lock().unwrap() = before + SignedDuration::from_hours(96);
    owner.commit(empty_snapshot(source)).unwrap();
    assert_eq!(owner.run_archive_maintenance().unwrap(), 1);
    let rt = tokio::runtime::Runtime::new().unwrap();
    let service = rt
        .block_on(owner.load_service(source, before, None))
        .unwrap();
    let trajectories = rt
        .block_on(owner.load_trajectories(source, before))
        .unwrap();
    assert_eq!(service.trips, trajectories.service.trips);
    assert_eq!(service.stop_times, trajectories.service.stop_times);
    assert_eq!(service.anchors.len(), 1);
    assert_eq!(service.anchors[&a].observed_at, before);
    assert!(trajectories.service.anchors.is_empty());
    assert_eq!(trajectories.anchors.len(), 1);
    assert_eq!(trajectories.anchors[&a].observed_at, before);
    assert_eq!(
        Some(trajectories.anchors[&a].point),
        service.anchors[&a].point
    );
    for result in [service, trajectories.service] {
        let mut ids = [a, b];
        ids.sort();
        assert_eq!(
            result.trips.iter().map(|trip| trip.id).collect::<Vec<_>>(),
            ids
        );
        assert_eq!(result.stop_times.len(), 2);
    }
}

#[test]
fn reopen_refuses_an_archive_root_without_the_sealed_history() {
    let data = crate::operations::tests::support::TempStore::new();
    let cold = crate::operations::tests::support::TempStore::new();
    let unmounted = crate::operations::tests::support::TempStore::new();
    let source = Source::NjtBus;
    let d0 = "2026-06-01T16:00:00Z".parse::<Timestamp>().unwrap();
    let clock = Arc::new(Mutex::new(d0));
    let open = |root: &std::path::Path| {
        OperationsOwner::open(
            Storage::open(&data.root).unwrap(),
            NetworkIndex::new(),
            Clock::Recorded(clock.clone()),
            None,
            Some(archive_config(root.to_path_buf(), 4)),
        )
    };
    let owner = open(&cold.root.join("archive")).unwrap();
    let (snap, id, _) = make_snapshot("sealed", d0, d0, -74.0, false);
    owner.commit(snap).unwrap();
    *clock.lock().unwrap() = d0 + SignedDuration::from_hours(120);
    owner.commit(empty_snapshot(source)).unwrap();
    assert_eq!(owner.run_archive_maintenance().unwrap(), 1);
    drop(owner);

    let entries = |dir: &std::path::Path| {
        let mut names: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        names.sort();
        names
    };
    let other = crate::operations::tests::support::TempStore::new();
    let archive = cold.root.join("archive");
    let day = native_day_dir(&archive, source, service_date(source, d0));
    let files = || {
        let mut paths: Vec<_> = std::fs::read_dir(day.join("blocks"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        paths.sort();
        paths.push(day.join("manifest.trst"));
        paths
            .into_iter()
            .map(|p| (p.clone(), std::fs::read(p).unwrap()))
            .collect::<Vec<_>>()
    };
    let original = files();
    let foreign = Storage::open(&other.root).unwrap();
    assert!(foreign.open_archive(&archive).is_err());
    assert_eq!(files(), original);

    let before = entries(&unmounted.root);
    let error = open(&unmounted.root)
        .err()
        .expect("an empty archive root must not be accepted");
    assert!(format!("{error:#}").contains("missing cold archive for njt_bus 2026-06-01"));
    assert_eq!(entries(&unmounted.root), before);

    let reopened = open(&cold.root.join("archive")).unwrap();
    let service = tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(reopened.load_service(source, d0, None))
        .unwrap();
    assert_eq!(service.trips[0].id, id);
}

#[test]
fn failed_garbage_collection_blocks_neither_startup_nor_ingestion() {
    let data = crate::operations::tests::support::TempStore::new();
    let source = Source::NjtBus;
    let d0 = "2026-06-01T16:00:00Z".parse::<Timestamp>().unwrap();
    let clock = Arc::new(Mutex::new(d0));
    let open = || {
        OperationsOwner::open(
            Storage::open(&data.root).unwrap(),
            NetworkIndex::new(),
            Clock::Recorded(clock.clone()),
            None,
            None,
        )
        .unwrap()
    };
    let owner = open();
    let (snap, _, _) = make_snapshot("old", d0, d0, -74.0, false);
    owner.commit(snap).unwrap();
    let later = d0 + SignedDuration::from_hours(48);
    *clock.lock().unwrap() = later;
    owner.commit(empty_snapshot(source)).unwrap();
    // Leaves a frame to replay, so reopening checkpoints and collects.
    owner.commit(empty_snapshot(source)).unwrap();
    let replayed = owner.with_writer(source, |writer, _| {
        assert_eq!(writer.frames_since_checkpoint, 1);
        writer.journal.next_record_id().generation
    });
    drop(owner);

    let meta: crate::operations::checkpoint::SourceCheckpointMeta = crate::storage::codec::read(
        &data
            .root
            .join("operations/njt_bus/checkpoint/manifest.trst"),
    )
    .unwrap();
    let keep: std::collections::HashSet<_> = std::iter::once(meta.positions.block)
        .chain(meta.runs.iter().map(|run| run.passenger.location.block))
        .collect();
    let blocks = data.root.join("operations/njt_bus/blocks");
    let mut damaged = Vec::new();
    for entry in std::fs::read_dir(&blocks).unwrap() {
        let path = entry.unwrap().path();
        if let Some(stem) = path.file_stem().and_then(|s| s.to_str())
            && let Ok(id) = ContentId::parse_hex(stem)
            && keep.contains(&id)
        {
            continue;
        }
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[12..].iter_mut().for_each(|byte| *byte ^= 0xff);
        std::fs::write(&path, bytes).unwrap();
        damaged.push(path);
    }
    assert!(!damaged.is_empty());

    let owner = open();
    let before = owner.with_writer(source, |writer, _| {
        assert!(
            writer
                .archive
                .collect_garbage(&writer.checkpoint_dir)
                .is_err()
        );
        writer.journal.next_record_id().generation
    });
    assert!(before > replayed);

    let (live, id, _) = make_snapshot("live", later, later, -74.0, false);
    *clock.lock().unwrap() = later + SignedDuration::from_hours(2);
    let accepted = owner.commit(live).unwrap();
    assert_eq!(accepted.trips[0].id, id);
    owner.with_writer(source, move |writer, _| {
        assert!(writer.journal.next_record_id().generation > before);
        assert_eq!(writer.maintenance_failures, 0);
    });
    assert!(damaged.iter().all(|path| path.exists()));
}

#[test]
fn changed_ssd_root_invalidates_an_in_progress_copy() {
    let data = crate::operations::tests::support::TempStore::new();
    let cold = crate::operations::tests::support::TempStore::new();
    let source = Source::NjtBus;
    let at = "2026-06-01T12:00:00Z".parse::<Timestamp>().unwrap();
    let date = service_date(source, at);
    let clock = Arc::new(Mutex::new(at));
    let storage = Storage::open(&data.root).unwrap();
    let owner = OperationsOwner::open(
        storage.clone(),
        NetworkIndex::new(),
        Clock::Recorded(clock.clone()),
        None,
        Some(archive_config(cold.root.join("archive"), 4)),
    )
    .unwrap();
    let (first, id, _) = make_snapshot("run", at, at, -74.0, false);
    owner.commit(first).unwrap();
    *clock.lock().unwrap() = at + SignedDuration::from_hours(120);
    owner.commit(empty_snapshot(source)).unwrap();
    let archive = owner.with_writer(source, |writer, _| writer.archive.clone());
    let copied = owner
        .cold
        .as_ref()
        .unwrap()
        .seal_day(&archive, source, date)
        .unwrap();
    let expected = archive.partition(date).unwrap().clone();

    let later = at + SignedDuration::from_mins(2);
    let (update, _, _) = make_snapshot("run", at, later, -73.95, false);
    owner.commit(update).unwrap();
    *clock.lock().unwrap() = at + SignedDuration::from_hours(122);
    owner.commit(empty_snapshot(source)).unwrap();
    let moved = owner.with_writer(source, move |writer, _| {
        writer.archive.handoff(date, &expected, copied).unwrap()
    });
    assert!(!moved);
    assert_eq!(owner.run_archive_maintenance().unwrap(), 1);
    let rt = tokio::runtime::Runtime::new().unwrap();
    let samples = rt
        .block_on(owner.load_all_run_samples(source, id, date))
        .unwrap();
    assert_eq!(samples.len(), 2);
    assert_eq!(samples[1].observed_at, later);
}

#[test]
fn archive_maintenance_continues_past_corrupt_day_and_honors_stop_predicate() {
    let data = crate::operations::tests::support::TempStore::new();
    let cold = crate::operations::tests::support::TempStore::new();
    let source = Source::NjtBus;
    let d1 = "2026-06-01T12:00:00Z".parse::<Timestamp>().unwrap();
    let d2 = "2026-06-02T12:00:00Z".parse::<Timestamp>().unwrap();
    let now = "2026-06-15T12:00:00Z".parse::<Timestamp>().unwrap();
    let clock = Arc::new(Mutex::new(d1));
    let owner = OperationsOwner::open(
        Storage::open(&data.root).unwrap(),
        NetworkIndex::new(),
        Clock::Recorded(clock.clone()),
        None,
        Some(archive_config(cold.root.join("archive"), 4)),
    )
    .unwrap();
    let (snap1, _, _) = make_snapshot("day1", d1, d1, -74.0, false);
    owner.commit(snap1).unwrap();
    *clock.lock().unwrap() = d2;
    let (snap2, _, _) = make_snapshot("day2", d2, d2, -74.0, false);
    owner.commit(snap2).unwrap();
    *clock.lock().unwrap() = now;
    owner.commit(empty_snapshot(source)).unwrap();

    // Verify stop predicate stops between days once the first day is archived.
    let first_manifest = cold
        .root
        .join("archive")
        .join("native/njt_bus/2026-06-01/manifest.trst");
    let moved = owner
        .run_archive_maintenance_until(|| first_manifest.is_file())
        .unwrap();
    assert_eq!(moved, 1);
    assert!(
        !cold
            .root
            .join("archive/native/njt_bus/2026-06-02/manifest.trst")
            .exists()
    );

    // Prepare a second run with two eligible days and corrupt the first day's hot block.
    let data2 = crate::operations::tests::support::TempStore::new();
    let cold2 = crate::operations::tests::support::TempStore::new();
    let clock2 = Arc::new(Mutex::new(d1));
    let owner2 = OperationsOwner::open(
        Storage::open(&data2.root).unwrap(),
        NetworkIndex::new(),
        Clock::Recorded(clock2.clone()),
        None,
        Some(archive_config(cold2.root.join("archive"), 4)),
    )
    .unwrap();
    let (snap1, _, _) = make_snapshot("day1", d1, d1, -74.0, false);
    owner2.commit(snap1).unwrap();
    *clock2.lock().unwrap() = d2;
    let (snap2, id2, _) = make_snapshot("day2", d2, d2, -74.0, false);
    owner2.commit(snap2).unwrap();
    *clock2.lock().unwrap() = now;
    owner2.commit(empty_snapshot(source)).unwrap();

    // Block sealing day 1 by placing a regular file where its cold directory belongs.
    let blocked_day1 = cold2.root.join("archive").join("native/njt_bus/2026-06-01");
    std::fs::create_dir_all(blocked_day1.parent().unwrap()).unwrap();
    std::fs::write(&blocked_day1, b"not-a-directory").unwrap();

    assert!(owner2.run_archive_maintenance().is_err());
    let rt = tokio::runtime::Runtime::new().unwrap();
    let service = rt.block_on(owner2.load_service(source, d2, None)).unwrap();
    assert_eq!(service.trips[0].id, id2);
    assert!(
        cold2
            .root
            .join("archive/native/njt_bus/2026-06-02/manifest.trst")
            .is_file()
    );
}
