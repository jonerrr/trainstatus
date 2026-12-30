use super::super::{
    identity::RunId,
    ingestor::IngestionChanges,
    types::{
        position::{MtaBusPositionData, PositionData},
        trip::{
            BusStopTimeData, MtaBusData, MtaSubwayStopTimeData, MtaSubwayTripData,
            StopScheduleRelationship, StopTimeData, SubwayStopStatus, TripData,
        },
    },
};
use super::*;
use crate::network::index::{IndexedRoute, NetworkRevision};
use jiff::Timestamp;
use serde_json::{Value, json};

fn at(seconds: i64) -> Timestamp {
    jiff::Timestamp::from_second(1_780_000_000 + seconds).unwrap()
}

fn trip(route_id: &str, vehicle_id: &str) -> TripRun {
    TripRun {
        id: RunId::arbitrary(&format!("{route_id}-{vehicle_id}")),
        original_id: format!("{route_id}-{vehicle_id}"),
        vehicle_id: vehicle_id.into(),
        route_id: route_id.into(),
        shape_ids: vec![],
        direction: 1,
        created_at: at(0),
        updated_at: at(0),
        partition_date: at(0).to_zoned_datetime(jiff::tz::TimeZone::UTC).date(),
        data: TripData::MtaBus(MtaBusData {
            deviation: Some(90),
        }),
    }
}

fn call(trip: &TripRun, stop_sequence: i32, stop_id: &str, offset: i64) -> StopVisit {
    StopVisit {
        trip_id: trip.id,
        stop_sequence,
        stop_id: stop_id.into(),
        arrival: at(offset),
        departure: at(offset + 30),
        updated_at: at(0),
        data: StopTimeData::MtaBus(BusStopTimeData::default()),
    }
}

fn position(trip_id: Option<RunId>, vehicle_id: &str, stop_id: &str) -> VehicleObservation {
    VehicleObservation {
        vehicle_id: vehicle_id.into(),
        trip_id,
        stop_id: Some(stop_id.into()),
        updated_at: at(-15),
        data: PositionData::MtaBus(MtaBusPositionData {
            bearing: 0.,
            passengers: Some(12),
            capacity: Some(60),
            status: Some("approaching".into()),
            phase: None,
        }),
        geom: None,
    }
}

fn revision(route_ids: &[&str]) -> Arc<NetworkRevision> {
    Arc::new(NetworkRevision {
        source: Source::MtaBus,
        revision_id: uuid::Uuid::nil(),
        imported_at: Timestamp::UNIX_EPOCH,
        catalog: None,
        routes: route_ids
            .iter()
            .map(|id| {
                (
                    (*id).into(),
                    IndexedRoute {
                        color: String::new(),
                        shape_ids: vec![],
                    },
                )
            })
            .collect::<HashMap<_, _>>()
            .into(),
        stops: Arc::new(HashMap::new()),
        shapes: crate::network::shape_index::ShapeIndex::from_prepared(HashMap::new()),
        route_stop_shapes: Arc::new(HashMap::new()),
        trip_patterns: Arc::new(HashMap::new()),
        stop_remap: Arc::new(HashMap::new()),
        gtfs_stop_to_station: Arc::new(HashMap::new()),
        scheduled_trips: Arc::new(HashMap::new()),
    })
}

struct Case {
    snapshot: ServiceSnapshot,
    linked: TripRun,
    vehicle_only: TripRun,
}

fn live_case() -> Case {
    let linked = trip("A", "bus-1");
    let vehicle_only = trip("B", "bus-2");
    let stop_times = vec![
        call(&linked, 2, "X", 600),
        call(&vehicle_only, 0, "Y", 60),
        call(&linked, 0, "X", 0),
        call(&linked, 1, "Y", 300),
    ];
    let persisted = Arc::new(SourceSnapshot {
        source: Source::MtaBus,
        committed_at: jiff::Timestamp::now(),
        trips: vec![linked.clone(), vehicle_only.clone()],
        stop_times,
        positions: vec![
            position(Some(linked.id), "bus-1", "Y"),
            position(None, "bus-2", "Y"),
        ],
        changes: IngestionChanges::default(),
        network_revision: revision(&["A", "B", "C"]),
    });
    let route_ids = persisted
        .network_revision
        .routes
        .keys()
        .cloned()
        .collect::<Vec<_>>();
    Case {
        snapshot: ServiceSnapshot::new(
            Source::MtaBus,
            None,
            Inputs::Live(persisted),
            route_ids,
            crate::api::dto::service::ENCODER,
        ),
        linked,
        vehicle_only,
    }
}

fn decode(bytes: &Bytes) -> Value {
    serde_json::from_slice(bytes).unwrap()
}

#[test]
fn requested_routes_contain_ordered_visits_status_and_explicit_empty_routes() {
    let case = live_case();
    let (body, etag) = case
        .snapshot
        .encode(&RouteSelection::parse("C,A,A").unwrap())
        .unwrap();
    assert!(!etag.is_empty());
    let body = decode(&body);
    assert_eq!(body["source"], "mta_bus");
    assert!(body.get("at").is_none());
    assert_eq!(
        body["routes"]
            .as_object()
            .unwrap()
            .keys()
            .collect::<Vec<_>>(),
        ["A", "C"]
    );
    assert_eq!(
        body["routes"]["C"],
        json!({"trips": [], "stops": [], "calls": {
            "call_offsets": [0], "base_time": 0, "stop": [], "sequence": [], "arrival": []
        }})
    );
    let route = &body["routes"]["A"];
    assert_eq!(route["trips"][0]["id"], case.linked.id.to_string());
    assert_eq!(
        route["trips"][0]["partition_date"],
        at(0)
            .to_zoned_datetime(Source::MtaBus.timezone())
            .date()
            .to_string()
    );
    assert_eq!(route["trips"][0]["vehicle_id"], "bus-1");
    assert_eq!(route["trips"][0]["data"]["deviation"], 90);
    assert_eq!(
        route["trips"][0]["status"],
        json!({
            "updated_at": 1_780_000_000 - 15,
            "stop_id": "Y",
            "data": {"source": "mta_bus", "passengers": 12, "capacity": 60, "status": "approaching"}
        })
    );
    assert_eq!(route["stops"], json!(["X", "Y"]));
    assert_eq!(
        route["calls"],
        json!({
            "call_offsets": [0, 3],
            "base_time": 1_780_000_000,
            "stop": [0, 1, 0],
            "sequence": [0, 1, 2],
            "arrival": [0, 300, 600],
            "dwell": [30, 30, 30],
        })
    );
}

#[test]
fn status_falls_back_to_unlinked_vehicle_report() {
    let case = live_case();
    let (bytes, _) = case
        .snapshot
        .encode(&RouteSelection::Routes(vec!["B".into()]))
        .unwrap();
    let body = decode(&bytes);
    let trip = &body["routes"]["B"]["trips"][0];
    assert_eq!(trip["id"], case.vehicle_only.id.to_string());
    assert_eq!(trip["status"]["stop_id"], "Y");
}

#[test]
fn unknown_routes_are_omitted_and_malformed_lists_rejected() {
    let case = live_case();
    let (bytes, _) = case
        .snapshot
        .encode(&RouteSelection::parse("A,Z,Q").unwrap())
        .unwrap();
    let body = decode(&bytes);
    assert_eq!(
        body["routes"]
            .as_object()
            .unwrap()
            .keys()
            .collect::<Vec<_>>(),
        ["A"]
    );
    for raw in ["", "A,", ",A", "A,,B"] {
        assert!(RouteSelection::parse(raw).is_none(), "{raw:?}");
    }
    let too_many = (0..501)
        .map(|i| format!("R{i}"))
        .collect::<Vec<_>>()
        .join(",");
    assert!(RouteSelection::parse(&too_many).is_none());
    let at_limit = (0..500)
        .map(|i| format!("R{i}"))
        .collect::<Vec<_>>()
        .join(",");
    assert!(RouteSelection::parse(&at_limit).is_some());
}

#[tokio::test]
async fn historical_route_filter_includes_retired_routes() {
    let data = crate::operations::tests::support::TempStore::new();
    let source = Source::NjtBus;
    let t0: Timestamp = "2026-10-06T12:00:00Z".parse().unwrap();
    let clock = crate::utils::clock::Clock::Recorded(Arc::new(Mutex::new(t0)));
    let index = NetworkIndex::new();
    let live = LiveSnapshots::default();
    let owner = crate::operations::owner::OperationsOwner::open(
        crate::storage::store::Storage::open(&data.root).unwrap(),
        index.clone(),
        clock.clone(),
        Some(live.clone()),
        None,
    )
    .unwrap();
    let mut initial = crate::network::dataset::NetworkDataset::new(source);
    initial.routes.push(crate::network::types::route::Route {
        id: "OLD".into(),
        long_name: "Old".into(),
        short_name: "OLD".into(),
        color: "112233".into(),
        text_color: "FFFFFF".into(),
        data: crate::network::types::route::RouteData::NjtBus,
    });
    let id = RunId::arbitrary("retired-route-run");
    let visit = StopVisit {
        trip_id: id,
        stop_sequence: 0,
        stop_id: "S1".into(),
        arrival: t0,
        departure: t0,
        updated_at: t0,
        data: StopTimeData::NjtBus(BusStopTimeData::default()),
    };
    initial.stops.push(crate::network::types::stop::Stop {
        id: "S1".into(),
        name: "Stop".into(),
        geom: crate::geometry::Geom::from(geo::Point::new(-74.0, 40.7)),
        nearby_stops: vec![],
        routes: vec![],
        data: crate::network::types::stop::StopData::NjtBus(
            crate::network::types::stop::NjtBusStopData {
                stop_code: "S1".into(),
            },
        ),
    });
    let initial_rev = Arc::new(NetworkRevision::from_dataset(&initial));
    let trip = TripRun {
        id,
        original_id: "old-trip".into(),
        vehicle_id: "bus".into(),
        route_id: "OLD".into(),
        shape_ids: vec![],
        direction: 0,
        created_at: t0,
        updated_at: t0,
        partition_date: crate::operations::identity::service_date(source, t0),
        data: TripData::NjtBus(crate::operations::types::trip::NjtBusData {
            deviation: None,
            headsign: "Downtown".into(),
        }),
    };
    owner
        .commit(crate::operations::source::CollectedSnapshot {
            source,
            network_revision: Some(initial_rev),
            renormalize: None,
            trips: vec![(trip, vec![visit])],
            positions: vec![],
        })
        .unwrap();
    // Publish a newer revision where OLD is retired and only NEW is current.
    let mut next = crate::network::dataset::NetworkDataset::new(source);
    next.routes.push(crate::network::types::route::Route {
        id: "NEW".into(),
        long_name: "New".into(),
        short_name: "NEW".into(),
        color: "445566".into(),
        text_color: "FFFFFF".into(),
        data: crate::network::types::route::RouteData::NjtBus,
    });
    let next_rev = NetworkRevision::from_dataset(&next);
    let mut retired = crate::network::retired::RetiredNetworkIndex::default();
    retired.routes.entry(source).or_default().insert(
        "OLD".into(),
        crate::network::retired::RetiredRoute {
            color: "#112233".into(),
        },
    );
    let pub_meta = crate::network::publication::NetworkPublication {
        id: "pub".into(),
        published_at: t0,
        sources: HashMap::new(),
        retired_routes: retired.routes.clone(),
        retired_stop_chunks: vec![],
    };
    index.publish_publication(&pub_meta, vec![next_rev], retired);

    let ops = Operations::new(
        History::from_owner(owner),
        live,
        index,
        crate::api::dto::service::ENCODER,
    );
    let bytes = ops
        .historical(source, t0, &RouteSelection::parse("old").unwrap())
        .await
        .unwrap();
    let body = decode(&bytes);
    assert_eq!(body["routes"]["OLD"]["trips"][0]["id"], id.to_string());
    let unknown = ops
        .historical(source, t0, &RouteSelection::parse("missing").unwrap())
        .await
        .unwrap();
    assert_eq!(decode(&unknown)["routes"], json!({}));
}

#[test]
fn calls_omit_zero_dwell_and_emit_frozen_freshness_or_non_scheduled_bus_flags() {
    let retained = trip("A", "bus-1");
    let mut c0 = call(&retained, 0, "X", 10);
    c0.departure = c0.arrival;
    let mut c1 = call(&retained, 1, "Y", 70);
    c1.departure = c1.arrival;
    c1.updated_at = at(-30);
    c1.data = StopTimeData::MtaBus(BusStopTimeData {
        schedule_relationship: StopScheduleRelationship::Skipped,
    });
    let snapshot = ServiceSnapshot::new(
        Source::MtaBus,
        Some(1_780_000_000),
        Inputs::Historical {
            trips: vec![retained],
            stop_times: vec![c0, c1],
            positions: vec![],
        },
        ["A".to_owned()],
        crate::api::dto::service::ENCODER,
    );
    let (bytes, _) = snapshot.encode(&RouteSelection::All).unwrap();
    let calls = &decode(&bytes)["routes"]["A"]["calls"];
    assert_eq!(calls["base_time"], 1_780_000_010);
    assert_eq!(calls["arrival"], json!([0, 60]));
    assert!(calls.get("dwell").is_none());
    assert_eq!(calls["last_seen_at"], json!([-10, -40]));
    assert_eq!(
        calls["schedule_relationship"],
        json!(["Scheduled", "Skipped"])
    );
    assert!(calls.get("stop_status").is_none());
}

#[test]
fn subway_platform_assignments_follow_each_ordered_visit_including_repeated_stops() {
    let mut train = trip("A", "train-1");
    train.data = TripData::MtaSubway(MtaSubwayTripData {
        consist: None,
        consist_cars: vec![],
    });
    let visit = |sequence, status: SubwayStopStatus, edges: Vec<&str>| {
        let mut visit = call(&train, sequence, "X", i64::from(sequence) * 60);
        visit.data = StopTimeData::MtaSubway(MtaSubwayStopTimeData {
            status,
            platform_edges: edges.into_iter().map(String::from).collect(),
        });
        visit
    };
    let visits = vec![
        visit(2, SubwayStopStatus::Departed, vec!["south"]),
        visit(0, SubwayStopStatus::AtStation, vec!["north", "other"]),
        visit(1, SubwayStopStatus::EnRoute, vec![]),
    ];
    let snapshot = ServiceSnapshot::new(
        Source::MtaSubway,
        Some(1_780_000_000),
        Inputs::Historical {
            trips: vec![train],
            stop_times: visits,
            positions: vec![],
        },
        ["A".to_owned(), "empty".to_owned()],
        crate::api::dto::service::ENCODER,
    );
    let (bytes, _) = snapshot.encode(&RouteSelection::All).unwrap();
    let body = decode(&bytes);
    assert_eq!(body["routes"]["A"]["calls"]["sequence"], json!([0, 1, 2]));
    assert_eq!(
        body["routes"]["A"]["calls"]["platform_edges"],
        json!([["north", "other"], [], ["south"]])
    );
    assert_eq!(
        body["routes"]["A"]["calls"]["stop_status"],
        json!(["AT_STATION", "EN_ROUTE", "DEPARTED"])
    );
    assert_eq!(
        body["routes"]["empty"]["calls"]["platform_edges"],
        json!([])
    );
    assert_eq!(body["routes"]["empty"]["calls"]["stop_status"], json!([]));
}
