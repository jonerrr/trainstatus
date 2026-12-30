use crate::geometry::Geom;
use crate::network::assets::ShapeAssets;
use crate::network::dataset::NetworkDataset;
use crate::network::index::{NetworkIndex, TripPattern};
use crate::network::schedule::{ScheduledStopTime, ScheduledTrip, TripTemplate};
use crate::network::store::Network;
use crate::network::types::route::{Route, RouteData};
use crate::network::types::stop::{
    CompassDirection, MtaBusStopData, MtaSubwayStopData, NjtBusStopData, RouteStop, RouteStopData,
    Stop, StopData, StopType,
};
use crate::source::Source;
use crate::storage::{blocks::RecordRef, content::ContentId, store::Storage};
use crate::utils::clock::Clock;
use geo::Point;
use std::sync::Arc;

fn sample_dataset() -> NetworkDataset {
    let mut dataset = NetworkDataset::new(Source::MtaBus);
    dataset.routes.push(Route {
        id: "b63".into(),
        long_name: "B63".into(),
        short_name: "B63".into(),
        color: "B933AD".into(),
        text_color: "FFFFFF".into(),
        data: RouteData::MtaBus(crate::network::types::route::MtaBusRouteData {
            sort_key: 0,
            service_types: vec!["local".into()],
            borough: None,
            name_prefix: "B".into(),
            name_number: 63,
            name_suffix: None,
            directions: Vec::new(),
            shape_ids: Vec::new(),
        }),
    });
    dataset.stops.push(Stop {
        id: "1".into(),
        name: "Bay Ridge".into(),
        geom: Geom(Point::new(-74.0, 40.6).into()),
        nearby_stops: Vec::new(),
        data: StopData::MtaBus(MtaBusStopData {
            bearing: None,
            is_boardable: true,
            direction: CompassDirection::Unknown,
        }),
        routes: vec![RouteStop {
            route_id: "B63".into(),
            stop_id: "1".into(),
            stop_sequence: 1,
            data: RouteStopData::MtaBus {
                direction_ids: vec![0],
                shape_ids: vec!["shape-a".into()],
            },
        }],
    });
    dataset.route_stops = dataset.stops[0].routes.clone();
    dataset
}

#[tokio::test]
async fn uncertain_pointer_install_fences_clones_until_reopen() {
    let dir =
        std::env::temp_dir().join(format!("network-uncertain-pointer-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let storage = Storage::open(&dir).unwrap();
    let network = Network::new(
        storage.clone(),
        NetworkIndex::new(),
        Clock::System,
        crate::api::dto::catalog::encode,
    )
    .unwrap();
    network.persist(sample_dataset()).await.unwrap();
    let old = network.network_index().get(Source::MtaBus).unwrap();
    let old_updated = network.network_index().source_updated_at(Source::MtaBus);
    let old_pointer = crate::network::publication::load_current_publication(storage.root())
        .unwrap()
        .unwrap()
        .id;

    let mut changed = sample_dataset();
    changed.routes[0].id = "b64".into();
    changed.routes[0].long_name = "B64".into();
    changed.routes[0].short_name = "B64".into();
    changed.route_stops[0].route_id = "B64".into();
    changed.stops[0].routes[0].route_id = "B64".into();
    let pointer_path = storage
        .root()
        .join(crate::network::publication::CURRENT_POINTER_FILE);
    let saved_pointer = storage.root().join("network/saved-current.trst");
    std::fs::rename(&pointer_path, &saved_pointer).unwrap();
    std::fs::create_dir(&pointer_path).unwrap();
    let persist_err = network.persist(changed.clone()).await.unwrap_err();
    std::fs::remove_dir(&pointer_path).unwrap();
    std::fs::rename(&saved_pointer, &pointer_path).unwrap();
    assert!(!persist_err.to_string().is_empty());
    let current = crate::network::publication::load_current_publication(storage.root())
        .unwrap()
        .unwrap();
    assert_eq!(current.id, old_pointer);
    assert!(
        network
            .network_index()
            .get(Source::MtaBus)
            .unwrap()
            .routes
            .contains_key("B63")
    );
    assert_eq!(
        network.network_index().source_updated_at(Source::MtaBus),
        old_updated
    );

    let mut other = sample_dataset();
    other.source = Source::NjtBus;
    other.routes[0].data = RouteData::NjtBus;
    other.stops[0].data = StopData::NjtBus(crate::network::types::stop::NjtBusStopData {
        stop_code: "10001".into(),
    });
    other.route_stops[0].data = RouteStopData::NjtBus { directions: vec![] };
    other.stops[0].routes[0].data = RouteStopData::NjtBus { directions: vec![] };
    other.trip_patterns.insert(
        "trip".into(),
        crate::network::index::TripPattern {
            route_id: "B63".into(),
            direction: 0,
            shape_id: None,
        },
    );
    let clone = network.clone();
    let error = clone.persist(other.clone()).await.unwrap_err();
    assert!(error.to_string().contains("publication is uncertain"));
    let needs_import_err = clone
        .needs_import(Source::MtaBus, std::time::Duration::from_secs(60))
        .await
        .unwrap_err();
    assert!(
        needs_import_err
            .to_string()
            .contains("publication is uncertain")
    );
    assert!(
        clone
            .network_index()
            .source_updated_at(Source::NjtBus)
            .is_none()
    );

    let reopened = Network::new(
        storage.clone(),
        NetworkIndex::new(),
        Clock::System,
        crate::api::dto::catalog::encode,
    )
    .unwrap();
    let restored = reopened.network_index().get(Source::MtaBus).unwrap();
    assert!(restored.routes.contains_key("B63"));
    reopened.persist(changed).await.unwrap();
    reopened.persist(other).await.unwrap();
    let bus = reopened.network_index().get(Source::MtaBus).unwrap();
    assert!(bus.routes.contains_key("B64"));
    assert!(!bus.routes.contains_key("B63"));
    assert_ne!(
        bus.catalog.as_ref().unwrap().etag,
        old.catalog.as_ref().unwrap().etag
    );
    assert!(reopened.network_index().get(Source::NjtBus).is_some());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn shared_shape_assets_are_source_scoped_and_validate_identity() {
    let dir = std::env::temp_dir().join(format!("network-shape-assets-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let storage = Storage::open(&dir).unwrap();
    let bus = crate::network::assets::ShapeAssets::open(&storage, Source::MtaBus).unwrap();
    let subway = crate::network::assets::ShapeAssets::open(&storage, Source::MtaSubway).unwrap();
    let geom = Geom(Point::new(-74.0, 40.6).into());
    let id = bus.put(&geom).unwrap();
    assert_eq!(bus.put(&geom).unwrap(), id);
    assert_eq!(bus.get(id).unwrap(), geom);
    assert!(subway.get(id).is_err());
    let path = shape_block(&dir, id);
    std::fs::write(path, b"corrupt").unwrap();
    assert!(bus.get(id).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn persisted_schedule_occurrences_share_template_and_keep_expiry() {
    let dir =
        std::env::temp_dir().join(format!("network-schedule-template-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let storage = Storage::open(&dir).unwrap();
    let imported_at: jiff::Timestamp = "2026-03-08T12:00:00Z".parse().unwrap();
    let clock = Clock::Recorded(Arc::new(std::sync::Mutex::new(imported_at)));
    let network = Network::new(
        storage.clone(),
        NetworkIndex::new(),
        clock,
        crate::api::dto::catalog::encode,
    )
    .unwrap();
    let template = Arc::new(TripTemplate {
        trip_id: "t".into(),
        route_id: "b63".into(),
        headsign: "Bay Ridge".into(),
        direction_id: 0,
        start_seconds: 90_000,
        stop_times: vec![ScheduledStopTime {
            stop_id: "1".into(),
            arrival: 90_000,
            departure: 90_120,
            stop_sequence: 1,
        }],
    });
    let mut dataset = sample_dataset();
    dataset.scheduled_trips = vec![
        ScheduledTrip {
            template: template.clone(),
            start_date: jiff::civil::date(2026, 3, 8),
        },
        ScheduledTrip {
            template,
            start_date: jiff::civil::date(2026, 3, 9),
        },
    ];
    network.persist(dataset).await.unwrap();
    let records =
        crate::network::artifact::NetworkBundle::load_schedules(&storage, Source::MtaBus).unwrap();
    assert_eq!(records.len(), 2);
    assert!(Arc::ptr_eq(
        &records[0].trip.template,
        &records[1].trip.template
    ));
    assert_eq!(records[0].expires_at, records[1].expires_at);
    {
        let expires_at = imported_at + jiff::SignedDuration::from_hours(48);
        assert_eq!(records[0].expires_at, expires_at);
        let revision = network.network_index().get(Source::MtaBus).unwrap();
        assert!(
            revision
                .scheduled_trip(
                    "t",
                    "20260308",
                    expires_at - jiff::SignedDuration::from_secs(1)
                )
                .is_some()
        );
        assert!(
            revision
                .scheduled_trip("t", "20260308", expires_at)
                .is_none()
        );
    }
    assert_eq!(records[0].trip.template.stop_times[0].departure, 90_120);
    assert_eq!(records[0].trip.start_date, jiff::civil::date(2026, 3, 8));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn static_and_retired_shapes_share_the_accepted_asset() {
    let dir = std::env::temp_dir().join(format!("network-shape-retirement-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let storage = Storage::open(&dir).unwrap();
    let network = Network::new(
        storage.clone(),
        NetworkIndex::new(),
        Clock::System,
        crate::api::dto::catalog::encode,
    )
    .unwrap();
    let mut dataset = sample_dataset();
    let geom = Geom(geo::LineString::from(vec![(-74.0, 40.6), (-73.9, 40.7)]).into());
    dataset.shapes.push(crate::network::types::shape::Shape {
        id: "shape-a".into(),
        source: Source::MtaBus,
        geom: geom.clone(),
    });
    network.persist(dataset.clone()).await.unwrap();
    let assets = crate::network::assets::ShapeAssets::open(&storage, Source::MtaBus).unwrap();
    let id = assets.put(&geom).unwrap();
    dataset.shapes.clear();
    network.persist(dataset).await.unwrap();
    let restored = Network::new(
        storage.clone(),
        NetworkIndex::new(),
        Clock::System,
        crate::api::dto::catalog::encode,
    )
    .unwrap();
    assert_eq!(
        restored
            .network_index()
            .get(Source::MtaBus)
            .unwrap()
            .shapes
            .get_asset(id)
            .unwrap()
            .as_ref(),
        &geom
    );
    assert_eq!(assets.get(id).unwrap(), geom);
    std::fs::remove_file(shape_block(&dir, id)).unwrap();
    let lazy = Network::new(
        storage.clone(),
        NetworkIndex::new(),
        Clock::System,
        crate::api::dto::catalog::encode,
    )
    .unwrap();
    assert!(
        lazy.network_index()
            .get(Source::MtaBus)
            .unwrap()
            .shapes
            .get_asset(id)
            .is_err()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn accepted_binding_view_shares_the_durable_shape_cache() {
    let dir = std::env::temp_dir().join(format!("network-binding-cache-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let storage = Storage::open(&dir).unwrap();
    let assets = crate::network::assets::ShapeAssets::open(&storage, Source::MtaBus).unwrap();
    let first = assets.put(&Geom(Point::new(-74.0, 40.6).into())).unwrap();
    let second = assets.put(&Geom(Point::new(-73.9, 40.7).into())).unwrap();
    let index = crate::network::shape_index::ShapeIndex::from_assets(
        assets.clone(),
        std::collections::HashMap::from([("alias".into(), second)]),
    );
    let accepted = index.with_bindings(
        std::collections::HashMap::from([("accepted".into(), first)]),
        assets.clone(),
    );
    assert_eq!(index.asset_id("alias"), Some(second));
    let geometry = accepted.get("accepted").unwrap().unwrap();
    let other_view = index.with_bindings(
        std::collections::HashMap::from([("old".into(), first)]),
        assets.clone(),
    );
    assert!(std::sync::Arc::ptr_eq(
        &geometry,
        &other_view.get("old").unwrap().unwrap()
    ));
    assert_ne!(geometry, index.get("alias").unwrap().unwrap());
    let prepared =
        crate::network::shape_index::ShapeIndex::from_prepared(std::collections::HashMap::new());
    let prepared_view = prepared.with_bindings(
        std::collections::HashMap::from([("accepted".into(), first)]),
        assets,
    );
    assert_eq!(prepared_view.get("accepted").unwrap().unwrap(), geometry);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn importing_another_source_reuses_unrelated_sections_without_decoding_them() {
    let dir = std::env::temp_dir().join(format!("network-selective-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let storage = Storage::open(&dir).unwrap();
    let network = Network::new(
        storage.clone(),
        NetworkIndex::new(),
        Clock::System,
        crate::api::dto::catalog::encode,
    )
    .unwrap();
    let mut bus = sample_dataset();
    bus.shapes.push(crate::network::types::shape::Shape {
        id: "shape-a".into(),
        source: Source::MtaBus,
        geom: Geom(geo::LineString::from(vec![(-74.0, 40.6), (-73.9, 40.7)]).into()),
    });
    bus.scheduled_trips.push(ScheduledTrip {
        template: Arc::new(TripTemplate {
            trip_id: "trip".into(),
            route_id: "b63".into(),
            headsign: "Bay Ridge".into(),
            direction_id: 0,
            start_seconds: 0,
            stop_times: vec![],
        }),
        start_date: jiff::civil::date(2026, 3, 8),
    });
    network.persist(bus).await.unwrap();
    let before = crate::network::publication::load_current_publication(storage.root())
        .unwrap()
        .unwrap();
    let manifest =
        crate::network::publication::publication_manifest(storage.root(), &before, Source::MtaBus)
            .unwrap()
            .unwrap();
    let shape_id = network
        .network_index()
        .get(Source::MtaBus)
        .unwrap()
        .shapes
        .asset_id("shape-a")
        .unwrap();
    std::fs::remove_file(shape_block(&dir, shape_id)).unwrap();
    for id in &manifest.schedule_templates {
        std::fs::write(
            crate::network::chunks::blob_path(storage.root(), id),
            b"corrupt",
        )
        .unwrap();
    }
    let mut subway = NetworkDataset::new(Source::MtaSubway);
    let mut route = sample_dataset().routes.remove(0);
    route.data = RouteData::MtaSubway;
    subway.routes.push(route);
    let mut stop = sample_dataset().stops.remove(0);
    stop.data = StopData::MtaSubway(MtaSubwayStopData {
        gtfs_stop_id: "1".into(),
        station_group_id: "1".into(),
        bubble_id: "1".into(),
        platform_edges: vec![],
        line: String::new(),
        is_major: false,
        north_headsign: String::new(),
        south_headsign: String::new(),
    });
    stop.routes[0].data = RouteStopData::MtaSubway {
        stop_type: StopType::FullTime,
    };
    subway.route_stops = stop.routes.clone();
    subway.stops.push(stop);
    network.persist(subway).await.unwrap();
    let after = crate::network::publication::load_current_publication(storage.root())
        .unwrap()
        .unwrap();
    let reused =
        crate::network::publication::publication_manifest(storage.root(), &after, Source::MtaBus)
            .unwrap()
            .unwrap();
    assert_eq!(manifest.schedule_templates, reused.schedule_templates);
    assert_eq!(manifest.schedules, reused.schedules);
    assert_eq!(manifest.shape_bindings, reused.shape_bindings);
    assert_eq!(manifest.trip_patterns, reused.trip_patterns);
    assert_eq!(manifest.stop_remap, reused.stop_remap);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn njt_sections_and_retired_stops_round_trip_source_payloads() {
    let dir = std::env::temp_dir().join(format!("network-njt-wire-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let storage = Storage::open(&dir).unwrap();
    let network = Network::new(
        storage.clone(),
        NetworkIndex::new(),
        Clock::System,
        crate::api::dto::catalog::encode,
    )
    .unwrap();
    let mut dataset = sample_dataset();
    dataset.source = Source::NjtBus;
    dataset.routes[0].data = RouteData::NjtBus;
    dataset.stops[0].data = StopData::NjtBus(NjtBusStopData {
        stop_code: "10001".into(),
    });
    dataset.route_stops[0].data = RouteStopData::NjtBus { directions: vec![] };
    dataset.trip_patterns.insert(
        "trip".into(),
        TripPattern {
            route_id: "B63".into(),
            direction: 0,
            shape_id: None,
        },
    );
    network.persist(dataset.clone()).await.unwrap();
    let publication = crate::network::publication::load_current_publication(storage.root())
        .unwrap()
        .unwrap();
    let manifest = crate::network::publication::publication_manifest(
        storage.root(),
        &publication,
        Source::NjtBus,
    )
    .unwrap()
    .unwrap();
    let routes = crate::network::artifact::read_routes(storage.root(), &manifest).unwrap();
    let stops = crate::network::artifact::read_stops(storage.root(), &manifest).unwrap();
    let memberships =
        crate::network::artifact::read_route_stops(storage.root(), &manifest).unwrap();
    assert!(matches!(&routes[0].data, RouteData::NjtBus));
    assert!(matches!(&stops[0].data, StopData::NjtBus(data) if data.stop_code == "10001"));
    assert!(matches!(&memberships[0].data, RouteStopData::NjtBus { .. }));
    dataset.stops[0].id = "2".into();
    dataset.route_stops[0].stop_id = "2".into();
    network.persist(dataset).await.unwrap();
    let restored = Network::new(
        storage.clone(),
        NetworkIndex::new(),
        Clock::System,
        crate::api::dto::catalog::encode,
    )
    .unwrap();
    assert!(
        matches!(restored.network_index().stop(Source::NjtBus, "1").unwrap().data,
        StopData::NjtBus(data) if data.stop_code == "10001")
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn same_timestamp_and_catalog_persist_publishes_new_revision_and_schedules() {
    let dir = std::env::temp_dir().join(format!("network-pub-collision-{}", uuid::Uuid::now_v7()));
    let storage = Storage::open(&dir).unwrap();
    let network = Network::new(
        storage.clone(),
        NetworkIndex::new(),
        Clock::System,
        crate::api::dto::catalog::encode,
    )
    .unwrap();
    let imported_at = jiff::Timestamp::from_second(1_780_000_000).unwrap();
    let date = jiff::civil::date(2026, 5, 28);

    let mut first = sample_dataset();
    first.scheduled_trips.push(ScheduledTrip {
        template: Arc::new(TripTemplate {
            trip_id: "trip-v1".into(),
            route_id: "B63".into(),
            headsign: "First".into(),
            direction_id: 0,
            start_seconds: 3600,
            stop_times: vec![ScheduledStopTime {
                stop_id: "1".into(),
                arrival: 3600,
                departure: 3600,
                stop_sequence: 1,
            }],
        }),
        start_date: date,
    });
    let rev1 = uuid::Uuid::now_v7();
    let reported1 = Arc::new(std::sync::Mutex::new(None));
    let cb1 = reported1.clone();
    network
        .persist_revision(first, rev1, Some(imported_at), move |res| {
            *cb1.lock().unwrap() = Some(res.is_ok());
        })
        .await
        .unwrap();
    assert_eq!(*reported1.lock().unwrap(), Some(true));
    assert_eq!(
        network
            .network_index()
            .get(Source::MtaBus)
            .unwrap()
            .revision_id,
        rev1
    );

    let mut second = sample_dataset();
    second.scheduled_trips.push(ScheduledTrip {
        template: Arc::new(TripTemplate {
            trip_id: "trip-v2".into(),
            route_id: "B63".into(),
            headsign: "Second".into(),
            direction_id: 0,
            start_seconds: 7200,
            stop_times: vec![ScheduledStopTime {
                stop_id: "1".into(),
                arrival: 7200,
                departure: 7200,
                stop_sequence: 1,
            }],
        }),
        start_date: date,
    });
    let rev2 = uuid::Uuid::now_v7();
    assert_ne!(rev1, rev2);
    let reported2 = Arc::new(std::sync::Mutex::new(None));
    let cb2 = reported2.clone();
    network
        .persist_revision(second, rev2, Some(imported_at), move |res| {
            *cb2.lock().unwrap() = Some(res.is_ok());
        })
        .await
        .unwrap();
    assert_eq!(*reported2.lock().unwrap(), Some(true));

    let live = network.network_index().get(Source::MtaBus).unwrap();
    assert_eq!(live.revision_id, rev2);
    assert!(
        live.scheduled_trip("trip-v2", "20260528", imported_at)
            .is_some()
    );
    assert!(
        live.scheduled_trip("trip-v1", "20260528", imported_at)
            .is_none()
    );

    drop(network);
    let reopened = Network::new(
        storage,
        NetworkIndex::new(),
        Clock::System,
        crate::api::dto::catalog::encode,
    )
    .unwrap();
    let restored = reopened.network_index().get(Source::MtaBus).unwrap();
    assert_eq!(restored.revision_id, rev2);
    assert!(
        restored
            .scheduled_trip("trip-v2", "20260528", imported_at)
            .is_some()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn consecutive_static_imports_share_per_source_geometry_cache() {
    let dir = std::env::temp_dir().join(format!("network-shared-cache-{}", uuid::Uuid::now_v7()));
    let _ = std::fs::remove_dir_all(&dir);
    let storage = Storage::open(&dir).unwrap();
    let index = NetworkIndex::new();
    let network = Network::new(
        storage,
        index.clone(),
        Clock::System,
        crate::api::dto::catalog::encode,
    )
    .unwrap();
    let mut dataset = sample_dataset();
    dataset.shapes.push(crate::network::types::shape::Shape {
        id: "shared-shape".into(),
        source: Source::MtaBus,
        geom: Geom(geo::LineString::from(vec![(-74.0, 40.6), (-73.9, 40.7)]).into()),
    });
    network.persist(dataset.clone()).await.unwrap();
    let first = index
        .get(Source::MtaBus)
        .unwrap()
        .shape("shared-shape")
        .unwrap()
        .unwrap();

    network.persist(dataset).await.unwrap();
    let second = index
        .get(Source::MtaBus)
        .unwrap()
        .shape("shared-shape")
        .unwrap()
        .unwrap();

    assert!(std::sync::Arc::ptr_eq(&first, &second));
    let _ = std::fs::remove_dir_all(&dir);
}

fn shape_block(root: &std::path::Path, id: ContentId) -> std::path::PathBuf {
    let dir = root.join("network/shapes/mta_bus");
    let index: std::collections::BTreeMap<ContentId, RecordRef> =
        crate::storage::codec::read(&dir.join("index.trst")).unwrap();
    dir.join(format!("{}.trsb", index[&id].block))
}

#[test]
fn packed_shapes_deduplicate_reclaim_orphans_and_reject_missing_index() {
    let dir = std::env::temp_dir().join(format!("packed-shapes-{}", uuid::Uuid::new_v4()));
    let storage = Storage::open(&dir).unwrap();
    let index = NetworkIndex::new();
    let first = index.shape_assets(&dir, Source::MtaBus).unwrap();
    let second = index.shape_assets(&dir, Source::MtaBus).unwrap();
    let a = Geom(Point::new(-74., 40.).into());
    let b = Geom(Point::new(-73., 41.).into());
    let c = Geom(Point::new(-72., 42.).into());
    let ids = first.put_all([&a, &b, &a]).unwrap();
    assert_eq!(ids[0], ids[2]);
    let block = shape_block(&dir, ids[0]);
    assert_eq!(block, shape_block(&dir, ids[1]));
    let next = second.put_all([&b, &c]).unwrap();
    assert_eq!(shape_block(&dir, next[0]), block);
    assert_eq!(first.get(next[1]).unwrap(), c);
    assert_eq!(second.get(ids[0]).unwrap(), a);

    // An orphan .trsb left by an interrupted append is reclaimed on reopen.
    let orphan = dir
        .join("network/shapes/mta_bus")
        .join(format!("{}.trsb", "f".repeat(64)));
    std::fs::write(&orphan, b"orphan").unwrap();
    drop(first);
    drop(second);
    drop(index);
    let reopened = ShapeAssets::open(&storage, Source::MtaBus).unwrap();
    assert!(!orphan.exists());
    assert_eq!(reopened.get(ids[1]).unwrap(), b);

    // Missing index.trst fails closed when packed .trsb files exist.
    std::fs::remove_file(dir.join("network/shapes/mta_bus/index.trst")).unwrap();
    assert!(ShapeAssets::open(&storage, Source::MtaBus).is_err());

    // Missing index.trst also fails closed when legacy loose .trst files exist.
    let legacy_dir = std::env::temp_dir().join(format!("legacy-shapes-{}", uuid::Uuid::new_v4()));
    let legacy_shapes = legacy_dir.join("network/shapes/mta_bus");
    std::fs::create_dir_all(&legacy_shapes).unwrap();
    std::fs::write(legacy_shapes.join(format!("{}.trst", ids[0])), b"legacy").unwrap();
    let legacy_storage = Storage::open(&legacy_dir).unwrap();
    assert!(ShapeAssets::open(&legacy_storage, Source::MtaBus).is_err());

    let _ = std::fs::remove_dir_all(dir);
    let _ = std::fs::remove_dir_all(legacy_dir);
}

#[test]
fn shape_assets_recover_index_from_disk_after_failed_append() {
    let dir = std::env::temp_dir().join(format!("shape-append-recover-{}", uuid::Uuid::new_v4()));
    let storage = Storage::open(&dir).unwrap();
    let assets = ShapeAssets::open(&storage, Source::MtaBus).unwrap();
    let first = Geom(Point::new(-74.0, 40.6).into());
    let second = Geom(Point::new(-73.9, 40.7).into());
    let first_id = assets.put(&first).unwrap();

    let index_path = dir.join("network/shapes/mta_bus/index.trst");
    let saved = dir.join("network/shapes/mta_bus/saved-index.trst");
    std::fs::rename(&index_path, &saved).unwrap();
    std::fs::create_dir(&index_path).unwrap();
    assert!(assets.put(&second).is_err());

    std::fs::remove_dir(&index_path).unwrap();
    std::fs::rename(&saved, &index_path).unwrap();
    let second_id = assets.put(&second).unwrap();
    assert_eq!(assets.get(first_id).unwrap(), first);
    assert_eq!(assets.get(second_id).unwrap(), second);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn restore_all_cleans_stale_publications_and_orphan_blobs_when_no_current_pointer() {
    let dir = std::env::temp_dir().join(format!("network-empty-gc-{}", uuid::Uuid::new_v4()));
    let storage = Storage::open(&dir).unwrap();
    let stale_pub = dir.join("network/publications/stale-pub");
    let orphan_blob_dir = dir.join("network/blobs");
    std::fs::create_dir_all(&stale_pub).unwrap();
    std::fs::create_dir_all(&orphan_blob_dir).unwrap();
    let orphan_blob = orphan_blob_dir.join(format!("{}.trst", "a".repeat(64)));
    std::fs::write(&orphan_blob, b"orphan").unwrap();

    let _network = Network::new(
        storage,
        NetworkIndex::new(),
        Clock::System,
        crate::api::dto::catalog::encode,
    )
    .unwrap();
    assert!(!stale_pub.exists());
    assert!(!orphan_blob.exists());
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn importing_distant_source_skips_rewriting_unchanged_cross_source_stops() {
    let dir = std::env::temp_dir().join(format!("network-skip-nearby-{}", uuid::Uuid::new_v4()));
    let storage = Storage::open(&dir).unwrap();
    let network = Network::new(
        storage.clone(),
        NetworkIndex::new(),
        Clock::System,
        crate::api::dto::catalog::encode,
    )
    .unwrap();
    network.persist(sample_dataset()).await.unwrap();
    let before = crate::network::publication::load_current_publication(storage.root())
        .unwrap()
        .unwrap();
    let bus_before =
        crate::network::publication::publication_manifest(storage.root(), &before, Source::MtaBus)
            .unwrap()
            .unwrap();
    let bus_etag_before = network
        .network_index()
        .get(Source::MtaBus)
        .unwrap()
        .catalog
        .as_ref()
        .unwrap()
        .etag
        .clone();

    // NJT stop far away does not change MTA Bus nearby_stops.
    let mut njt = NetworkDataset::new(Source::NjtBus);
    njt.routes.push(Route {
        id: "N1".into(),
        long_name: "N1".into(),
        short_name: "N1".into(),
        color: "112233".into(),
        text_color: "FFFFFF".into(),
        data: RouteData::NjtBus,
    });
    let stop = Stop {
        id: "NJT_FAR".into(),
        name: "Far".into(),
        geom: Geom(Point::new(-75.0, 41.5).into()),
        nearby_stops: Vec::new(),
        data: StopData::NjtBus(NjtBusStopData {
            stop_code: "99999".into(),
        }),
        routes: vec![RouteStop {
            route_id: "N1".into(),
            stop_id: "NJT_FAR".into(),
            stop_sequence: 1,
            data: RouteStopData::NjtBus { directions: vec![] },
        }],
    };
    njt.route_stops = stop.routes.clone();
    njt.stops.push(stop);
    njt.trip_patterns.insert(
        "t1".into(),
        TripPattern {
            route_id: "N1".into(),
            direction: 0,
            shape_id: None,
        },
    );
    network.persist(njt).await.unwrap();

    let after = crate::network::publication::load_current_publication(storage.root())
        .unwrap()
        .unwrap();
    let bus_after =
        crate::network::publication::publication_manifest(storage.root(), &after, Source::MtaBus)
            .unwrap()
            .unwrap();
    assert_eq!(bus_before.stops, bus_after.stops);
    assert_eq!(
        network
            .network_index()
            .get(Source::MtaBus)
            .unwrap()
            .catalog
            .as_ref()
            .unwrap()
            .etag,
        bus_etag_before
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn shape_id_validation_is_case_sensitive() {
    let mut dataset = sample_dataset();
    if let RouteData::MtaBus(data) = &mut dataset.routes[0].data {
        data.shape_ids.push("shape-a".into());
    }
    let geom = Geom(geo::LineString::from(vec![(-74.0, 40.6), (-73.9, 40.7)]).into());
    dataset.shapes.push(crate::network::types::shape::Shape {
        id: "SHAPE-A".into(),
        source: Source::MtaBus,
        geom: geom.clone(),
    });
    let report = dataset.validate().unwrap();
    assert_eq!(
        report.missing_shape_references,
        vec!["route:b63 shape:shape-a"]
    );

    dataset.shapes.push(crate::network::types::shape::Shape {
        id: "shape-a".into(),
        source: Source::MtaBus,
        geom,
    });
    let report = dataset.validate().unwrap();
    assert!(report.duplicate_shape_ids.is_empty());
    assert!(report.missing_shape_references.is_empty());
}
