use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use backend::{
    alerts::types::{
        ActivePeriod, AffectedEntity, AlertCollection, AlertDetails, AlertFormat, AlertId,
        AlertSection, AlertTranslation, MtaAlert, MtaAlertData,
    },
    app::LocalApplication,
    config::MapAssetsConfig,
    geometry::Geom,
    network::{
        dataset::NetworkDataset,
        types::{
            route::{MtaBusRouteData, Route, RouteData},
            shape::Shape,
            stop::{CompassDirection, MtaBusStopData, RouteStop, RouteStopData, Stop, StopData},
        },
    },
    operations::{
        cold::ArchiveConfig,
        identity::{RunId, service_date},
        service::RouteSelection,
        source::CollectedSnapshot,
        types::{
            position::{MtaBusPositionData, PositionData, SampleData, VehicleObservation},
            trip::{MtaBusData, StopVisit, TripData, TripRun},
        },
    },
    source::Source,
    storage::{codec::record_digest, store::Storage},
    utils::clock::Clock,
};
use jiff::{SignedDuration, Timestamp};

const GOLDEN_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/golden_store");
const GOLDEN_DAY: &str = "2026-06-01T16:00:00Z";
const GOLDEN_HOT_TIME: &str = "2026-06-10T16:00:00Z";

fn golden_shape_geom() -> Geom {
    Geom::from(geo::LineString::from(vec![
        (-73.99, 40.74),
        (-73.98, 40.75),
    ]))
}

fn golden_dataset() -> NetworkDataset {
    let mut dataset = NetworkDataset::new(Source::MtaBus);
    let shape_geom = golden_shape_geom();
    dataset.routes.push(Route {
        id: "M15".into(),
        long_name: "First Av".into(),
        short_name: "M15".into(),
        color: "0078C6".into(),
        text_color: "FFFFFF".into(),
        data: RouteData::MtaBus(MtaBusRouteData {
            sort_key: 15,
            service_types: vec!["LOCAL".into()],
            borough: None,
            name_prefix: "M".into(),
            name_number: 15,
            name_suffix: None,
            directions: vec![],
            shape_ids: vec!["SHP-M15".into()],
        }),
    });
    let route_stop = RouteStop {
        route_id: "M15".into(),
        stop_id: "S1".into(),
        stop_sequence: 1,
        data: RouteStopData::MtaBus {
            direction_ids: vec![0],
            shape_ids: vec!["SHP-M15".into()],
        },
    };
    dataset.route_stops.push(route_stop.clone());
    dataset.stops.push(Stop {
        id: "S1".into(),
        name: "1 Av / E 14 St".into(),
        geom: Geom::from(geo::Point::new(-73.99, 40.74)),
        nearby_stops: vec![],
        data: StopData::MtaBus(MtaBusStopData {
            bearing: None,
            is_boardable: true,
            direction: CompassDirection::N,
        }),
        routes: vec![route_stop],
    });
    dataset.shapes.push(Shape {
        id: "SHP-M15".into(),
        source: Source::MtaBus,
        geom: shape_geom,
    });
    dataset
}

fn bus_snapshot(
    label: &str,
    at: Timestamp,
    obs_at: Timestamp,
    bearing: Option<f32>,
    lon: f64,
) -> (CollectedSnapshot, RunId) {
    let source = Source::MtaBus;
    let date = service_date(source, at);
    let id = RunId::scheduled_bus(source, label, date);
    let trip = TripRun {
        id,
        original_id: label.into(),
        vehicle_id: format!("bus-{label}"),
        route_id: "M15".into(),
        shape_ids: vec!["SHP-M15".into()],
        direction: 0,
        created_at: at,
        updated_at: obs_at,
        partition_date: date,
        data: TripData::MtaBus(MtaBusData { deviation: Some(0) }),
    };
    let visit = StopVisit {
        trip_id: id,
        stop_sequence: 1,
        stop_id: "S1".into(),
        arrival: at,
        departure: at + SignedDuration::from_mins(10),
        platform_edges: Vec::new(),
    };
    let position = VehicleObservation {
        vehicle_id: format!("bus-{label}"),
        trip_id: Some((&trip).into()),
        stop_id: Some("S1".into()),
        updated_at: obs_at,
        data: PositionData::MtaBus(MtaBusPositionData {
            bearing,
            passengers: Some(12),
            capacity: Some(60),
            status: Some("default".into()),
            phase: Some("in_progress".into()),
        }),
        geom: Some(Geom::from(geo::Point::new(lon, 40.74))),
    };
    (
        CollectedSnapshot {
            source,
            network_revision: None,
            renormalize: None,
            trips: vec![(trip, vec![visit])],
            positions: vec![position],
        },
        id,
    )
}

fn archive_config(root: PathBuf) -> ArchiveConfig {
    ArchiveConfig {
        root,
        hot_retention_days: 7,
        max_open_days: 8,
    }
}

async fn build_golden_store(data_root: &Path, archive_root: &Path) {
    let cold_at: Timestamp = GOLDEN_DAY.parse().unwrap();
    let hot_at: Timestamp = GOLDEN_HOT_TIME.parse().unwrap();
    let clock_state = Arc::new(Mutex::new(cold_at));
    let clock = Clock::Recorded(Arc::clone(&clock_state));

    let local = LocalApplication::open(
        Storage::open(data_root).unwrap(),
        clock.clone(),
        MapAssetsConfig::default(),
        Some(archive_config(archive_root.to_path_buf())),
    )
    .unwrap();
    local.network.persist(golden_dataset()).await.unwrap();

    // Cold run with two samples: bearing Some(90.0) and None.
    let (cold_first, _) = bus_snapshot("cold-run", cold_at, cold_at, Some(90.0), -73.99);
    local.ingestor.ingest(cold_first).await.unwrap();
    let cold_second_at = cold_at + SignedDuration::from_mins(2);
    *clock_state.lock().unwrap() = cold_second_at;
    let (cold_second, _) = bus_snapshot("cold-run", cold_at, cold_second_at, None, -73.985);
    local.ingestor.ingest(cold_second).await.unwrap();

    // Advance past hot retention so the cold run retires and seals into a cold day-pack,
    // then commit a hot run and flush it via checkpoint.
    *clock_state.lock().unwrap() = hot_at;
    let (hot_snap, _) = bus_snapshot("hot-run", hot_at, hot_at, Some(180.0), -73.98);
    local.ingestor.ingest(hot_snap).await.unwrap();
    let moved = local.ingestor.run_archive_maintenance().unwrap();
    assert_eq!(moved, 1);

    let alert_id = AlertId::new(Source::MtaBus, "golden-alert", Some(cold_at));
    let collection = AlertCollection::MtaBus(vec![MtaAlert {
        details: AlertDetails {
            id: alert_id,
            original_id: "golden-alert".into(),
            created_at: Some(cold_at),
            updated_at: hot_at,
            recorded_at: hot_at,
            translations: vec![AlertTranslation {
                section: AlertSection::Header,
                format: AlertFormat::Plain,
                language: "en".into(),
                text: "M15 golden alert".into(),
            }],
            active_periods: vec![ActivePeriod {
                start_time: Some(cold_at),
                end_time: Some(hot_at + SignedDuration::from_hours(1)),
            }],
            entities: vec![AffectedEntity {
                route_id: Some("M15".into()),
                stop_id: Some("S1".into()),
                sort_order: 0,
            }],
        },
        data: MtaAlertData {
            display_before_active: 0,
            alert_type: "Delays".into(),
            clone_id: None,
        },
    }]);
    local.state.alerts.save_all(collection).await.unwrap();
    drop(local);

    for root in [data_root, archive_root] {
        let lock = root.join(backend::storage::format::LOCK_FILE_NAME);
        if lock.exists() {
            fs::remove_file(lock).unwrap();
        }
    }
}

fn copy_dir_recursive(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).unwrap();
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let ty = entry.file_type().unwrap();
        let dest = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_recursive(&entry.path(), &dest);
        } else {
            fs::copy(entry.path(), dest).unwrap();
        }
    }
}

#[tokio::test]
#[ignore]
async fn generate_golden_store() {
    let base = PathBuf::from(GOLDEN_DIR);
    if base.exists() {
        fs::remove_dir_all(&base).unwrap();
    }
    build_golden_store(&base.join("data"), &base.join("archive")).await;
}

#[tokio::test]
async fn golden_store_opens_and_reads_all_owners() {
    let temp = std::env::temp_dir().join(format!("trainstatus-golden-{}", uuid::Uuid::new_v4()));
    let fixture = PathBuf::from(GOLDEN_DIR);
    copy_dir_recursive(&fixture, &temp);
    let data_root = temp.join("data");
    let archive_root = temp.join("archive");
    let cold_at: Timestamp = GOLDEN_DAY.parse().unwrap();
    let cold_date = service_date(Source::MtaBus, cold_at);
    let cold_id = RunId::scheduled_bus(Source::MtaBus, "cold-run", cold_date);
    let hot_at: Timestamp = GOLDEN_HOT_TIME.parse().unwrap();
    let hot_date = service_date(Source::MtaBus, hot_at);
    let hot_id = RunId::scheduled_bus(Source::MtaBus, "hot-run", hot_date);

    let local = LocalApplication::open(
        Storage::open(&data_root).unwrap(),
        Clock::Recorded(Arc::new(Mutex::new(hot_at))),
        MapAssetsConfig::default(),
        Some(archive_config(archive_root)),
    )
    .unwrap();

    let catalog_response = local.state.network.response(Source::MtaBus).await.unwrap();
    let catalog: serde_json::Value = serde_json::from_slice(&catalog_response.body).unwrap();
    assert_eq!(catalog["routes"][0]["id"], "M15");
    assert_eq!(catalog["stops"][0]["id"], "S1");

    let expected_shape = golden_shape_geom();
    let shape_id = record_digest(&expected_shape).unwrap();
    let revision = local.network.network_index().get(Source::MtaBus).unwrap();
    assert_eq!(revision.shapes.asset_id("SHP-M15"), Some(shape_id));
    assert_eq!(
        revision.shape("SHP-M15").unwrap().as_deref(),
        Some(&expected_shape)
    );

    let cold_service_bytes = local
        .state
        .operations
        .historical(Source::MtaBus, cold_at, &RouteSelection::All)
        .await
        .unwrap();
    let cold_service: serde_json::Value = serde_json::from_slice(&cold_service_bytes).unwrap();
    assert_eq!(
        cold_service["routes"]["M15"]["trips"][0]["id"],
        cold_id.to_hex()
    );

    let cold_samples = local
        .state
        .operations
        .run_samples(Source::MtaBus, cold_id, cold_date, None)
        .await
        .unwrap();
    assert_eq!(cold_samples.len(), 2);
    let bearings: Vec<Option<f32>> = cold_samples
        .into_iter()
        .map(|s| match s.data {
            SampleData::MtaBus(data) => data.bearing,
            other => panic!("unexpected sample data: {other:?}"),
        })
        .collect();
    assert_eq!(bearings, [Some(90.0), None]);

    let cold_traj = local
        .state
        .trajectories
        .snapshot(Source::MtaBus, Some(cold_at))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(cold_traj.trips.len(), 1);

    let hot_service_bytes = local
        .state
        .operations
        .historical(Source::MtaBus, hot_at, &RouteSelection::All)
        .await
        .unwrap();
    let hot_service: serde_json::Value = serde_json::from_slice(&hot_service_bytes).unwrap();
    assert_eq!(
        hot_service["routes"]["M15"]["trips"][0]["id"],
        hot_id.to_hex()
    );

    let alerts = local
        .state
        .alerts
        .get_all(Source::MtaBus, Some(hot_at))
        .await
        .unwrap();
    assert_eq!(alerts.len(), 1);
    assert_eq!(alerts[0].original_id, "golden-alert");

    drop(local);
    fs::remove_dir_all(temp).unwrap();
}
