use super::super::{
    history::ObservationSample,
    identity::RunId,
    ingestor::IngestionChanges,
    types::{
        position::{MtaBusPositionData, MtaSubwaySampleData, PositionData, SampleData},
        trip::{
            BusStopTimeData, MtaBusData, StopScheduleRelationship, StopTimeData, SubwayStopStatus,
            TripData,
        },
    },
};
use super::*;
use crate::network::index::{IndexedRoute, NetworkRevision};
use chrono::TimeZone;
use serde_json::{Value, json};

fn at(seconds: i64) -> DateTime<Utc> {
    Utc.timestamp_opt(1_780_000_000 + seconds, 0).unwrap()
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
        partition_date: at(0).date_naive(),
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
        committed_at: chrono::Utc::now(),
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
    assert_eq!(etag, blake3::hash(&body).to_hex().to_string());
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
            .with_timezone(&chrono_tz::America::New_York)
            .date_naive()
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
}

#[test]
fn whole_source_encoding_is_shared_within_a_generation() {
    let case = live_case();
    let (first, first_etag) = case.snapshot.encode(&RouteSelection::All).unwrap();
    let (second, second_etag) = case.snapshot.encode(&RouteSelection::All).unwrap();
    assert_eq!(first.as_ptr(), second.as_ptr());
    assert_eq!(first_etag, second_etag);
    let body = decode(&first);
    assert_eq!(
        body["routes"]
            .as_object()
            .unwrap()
            .keys()
            .collect::<Vec<_>>(),
        ["A", "B", "C"]
    );
}

#[test]
fn historical_snapshot_echoes_at_and_projects_historical_status() {
    let retained = trip("A", "bus-1");
    let stop_times = vec![call(&retained, 0, "X", 0), call(&retained, 1, "Y", 300)];
    let sample = observation_from_sample(
        retained.id,
        ObservationSample {
            observed_at: at(-20),
            point: None,
            vehicle_id: "bus-1".into(),
            stop_id: Some("X".into()),
            data: SampleData::MtaSubway(MtaSubwaySampleData {
                assigned: true,
                status: Some(SubwayStopStatus::Arriving),
            }),
        },
    );
    let snapshot = ServiceSnapshot::new(
        Source::MtaBus,
        Some(1_780_000_000),
        Inputs::Historical {
            trips: vec![retained],
            stop_times,
            positions: vec![sample],
        },
        ["A".to_owned()],
        crate::api::dto::service::ENCODER,
    );
    let (bytes, _) = snapshot.encode(&RouteSelection::All).unwrap();
    let body = decode(&bytes);
    assert_eq!(body["at"], 1_780_000_000);
    assert!(body.get("updated_at").is_none());
    assert_eq!(
        body["routes"]["A"]["trips"][0]["status"],
        json!({
            "updated_at": 1_780_000_000 - 20,
            "stop_id": "X",
            "data": {"source": "mta_subway", "assigned": true, "status": "ARRIVING"}
        })
    );
    assert_eq!(body["routes"]["A"]["calls"]["sequence"], json!([0, 1]));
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
    use crate::operations::types::trip::{MtaSubwayStopTimeData, MtaSubwayTripData};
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
