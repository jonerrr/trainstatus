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
    cold::{ArchiveConfig, native_day_dir, native_shapes_dir},
    identity::{RunId, RunRef, service_date},
    owner::OperationsOwner,
    source::CollectedSnapshot,
    types::{
        position::{NjtBusPositionData, PositionData, VehicleObservation},
        trip::{BusStopTimeData, NjtBusData, StopTimeData, StopVisit, TripData, TripRun},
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
        let asset_id =
            ContentId::hash(&crate::storage::codec::encode_to_file_bytes(&geom).unwrap());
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
        updated_at,
        data: StopTimeData::NjtBus(BusStopTimeData::default()),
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
    let config = archive_config(cold.root.clone(), 4);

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
    assert!(!native_day_dir(&cold.root, source, d0_date).exists());

    *clock_state.lock().unwrap() = d0 + SignedDuration::from_hours(96);
    assert_eq!(owner.run_archive_maintenance().unwrap(), 1);
    owner.with_writer(source, move |writer, _| {
        assert!(!writer.archive.partition_dates().contains(&d0_date));
        assert!(writer.archive.is_cold(d0_date));
    });
    assert!(
        native_day_dir(&cold.root, source, d0_date)
            .join("manifest.trst")
            .is_file()
    );

    assert_eq!(owner.run_archive_maintenance().unwrap(), 0);
    owner.commit(empty_snapshot(source)).unwrap();

    let expected = ShapeAssets::open(&storage, source)
        .unwrap()
        .get(shape_id)
        .unwrap();
    std::fs::remove_dir_all(data.root.join("network/shapes").join(source.as_str())).unwrap();
    let assets = ShapeAssets::open(&storage, source)
        .unwrap()
        .with_fallback(ShapeAssets::open_dir(&native_shapes_dir(&cold.root, source)).unwrap());
    assert_eq!(assets.get(shape_id).unwrap(), expected);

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
        Some(archive_config(cold.root.clone(), 4)),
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
    let day_dir = native_day_dir(&cold.root, source, d0_date);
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
        Some(archive_config(cold.root.clone(), 4)),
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
        Some(archive_config(cold.root.clone(), 4)),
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
        Some(archive_config(cold.root.clone(), 4)),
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
        Some(archive_config(cold.root.clone(), 4)),
    )
    .unwrap();
    let (first, id, _) = make_snapshot("run", at, at, -74.0, false);
    owner.commit(first).unwrap();
    *clock.lock().unwrap() = at + SignedDuration::from_hours(120);
    owner.commit(empty_snapshot(source)).unwrap();
    let handle = &owner.sources[source.index()];
    let archive = owner.with_writer(source, |writer, _| writer.archive.clone());
    let copied = owner
        .cold
        .as_ref()
        .unwrap()
        .seal_day(&archive, source, date, &handle.assets)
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
