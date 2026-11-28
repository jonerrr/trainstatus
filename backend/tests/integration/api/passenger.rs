use axum_test::TestServer;
use backend::operations::identity::RunId;
use chrono::{DateTime, Duration, TimeZone, Utc};
use http::{
    StatusCode,
    header::{CACHE_CONTROL, ETAG, IF_NONE_MATCH},
};
use serde_json::{Value, json};

use crate::support::{
    TestContext, TestOwners, app_state_from_owners, eastern_service_date, mta_bus_dataset,
    mta_subway_dataset,
};
use backend::{
    operations::{
        source::{CollectedObservation, CollectedSnapshot, CollectedTrip, CollectedVisit},
        types::{
            position::{MtaSubwayPositionData, PositionData},
            trip::{
                MtaSubwayStopTimeData, MtaSubwayTripData, StopTimeData, SubwayStopStatus, TripData,
            },
        },
    },
    source::Source,
};

fn server_with(stores: TestOwners) -> TestServer {
    let (router, _) = backend::api::router(app_state_from_owners(stores)).split_for_parts();
    TestServer::new(router)
}

fn subway_trip(
    at: DateTime<Utc>,
    offsets: &[(&str, Duration)],
) -> (CollectedTrip, Vec<CollectedVisit>) {
    let trip = CollectedTrip {
        id: RunId::arbitrary("service-trip"),
        original_id: "service-trip".into(),
        vehicle_id: "service-vehicle".into(),
        route_id: "A".into(),
        shape_ids: vec![],
        direction: 1,
        created_at: at,
        updated_at: at,
        partition_date: eastern_service_date(at),
        data: TripData::MtaSubway(MtaSubwayTripData {
            consist: None,
            consist_cars: vec![],
        }),
    };
    let stops = offsets
        .iter()
        .enumerate()
        .map(|(i, (stop_id, offset))| CollectedVisit {
            trip_id: trip.id,
            stop_sequence: i as i32,
            stop_id: (*stop_id).into(),
            arrival: at + *offset,
            departure: at + *offset,
            updated_at: at,
            data: StopTimeData::MtaSubway(MtaSubwayStopTimeData {
                status: SubwayStopStatus::EnRoute,
                platform_edges: vec![],
            }),
        })
        .collect();
    (trip, stops)
}

fn subway_position(trip: &CollectedTrip, at: DateTime<Utc>) -> CollectedObservation {
    CollectedObservation {
        vehicle_id: trip.vehicle_id.clone(),
        trip_id: Some(trip.into()),
        stop_id: Some("102".into()),
        updated_at: at,
        data: PositionData::MtaSubway(MtaSubwayPositionData {
            assigned: false,
            status: Some("EN_ROUTE".into()),
        }),
        geom: None,
    }
}

#[tokio::test]
async fn catalog_preserves_static_detail_and_validates_with_etag() {
    let ctx = TestContext::new();
    let stores = ctx.owners();
    for dataset in [mta_subway_dataset(), mta_bus_dataset()] {
        stores.network.persist(dataset).await.unwrap();
    }
    let server = server_with(stores);

    let response = server.get("/catalog/mta_subway").await;
    response.assert_status_ok();
    let etag = response.headers()[ETAG].to_str().unwrap().to_owned();
    let catalog: Value = response.json();
    assert_eq!(catalog["source"], "mta_subway");
    let stops = catalog["stops"].as_array().unwrap();
    let stop = stops.iter().find(|stop| stop["id"] == "101").unwrap();
    assert!(stop["lat"].as_f64().unwrap() > 40.0);
    assert!(stop["lon"].as_f64().unwrap() < -73.0);
    assert!(stop.get("geom").is_none());
    let route_stop = &stop["routes"][0];
    assert!(route_stop.get("stop_id").is_none());
    assert_eq!(route_stop["data"]["source"], "mta_subway");
    assert!(route_stop["data"]["stop_type"].is_string());
    assert!(
        stops.iter().any(|stop| !stop["data"]["platform_edges"]
            .as_array()
            .unwrap()
            .is_empty()),
        "platform edges remain in the catalog"
    );

    for validator in [
        etag.clone(),
        format!("W/{etag}"),
        format!("\"other\", {etag}"),
    ] {
        server
            .get("/catalog/mta_subway")
            .add_header(IF_NONE_MATCH, validator)
            .await
            .assert_status(StatusCode::NOT_MODIFIED);
    }

    let bus: Value = server.get("/catalog/mta_bus").await.json();
    let route = &bus["routes"][0];
    assert_eq!(route["data"]["source"], "mta_bus");
    assert!(route["data"].get("shape_ids").is_none());
    assert!(route["data"]["directions"].is_array());
    let bus_route_stop = bus["stops"]
        .as_array()
        .unwrap()
        .iter()
        .find_map(|stop| stop["routes"].as_array().unwrap().first())
        .unwrap();
    assert!(bus_route_stop["data"].get("shape_ids").is_none());
}

#[tokio::test]
async fn service_rejects_invalid_requests_and_reports_startup_unavailability() {
    let ctx = TestContext::new();
    let stores = ctx.owners();
    stores.network.persist(mta_subway_dataset()).await.unwrap();
    let server = server_with(stores);

    for path in [
        "/service/mta_bus?route_ids=",
        "/service/njt_bus?route_ids=A,,B",
        "/service/mta_subway?at=soon",
        "/service/mta_subway?at=9223372036854775807",
    ] {
        server
            .get(path)
            .await
            .assert_status(StatusCode::BAD_REQUEST);
    }
    server
        .get("/service/mta_subway")
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    server
        .get("/service/mta_bus?route_ids=A")
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    server
        .get("/service/mta_bus")
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn live_subway_service_joins_status_and_lists_every_route() {
    let ctx = TestContext::new();
    let stores = ctx.owners();
    stores.network.persist(mta_subway_dataset()).await.unwrap();
    let now = Utc::now();
    let (trip, stops) = subway_trip(
        now,
        &[
            ("101", Duration::minutes(1)),
            ("102", Duration::minutes(3)),
            ("101", Duration::minutes(9)),
        ],
    );
    let position = subway_position(&trip, now);
    let committed = stores
        .ingestor
        .ingest(CollectedSnapshot {
            source: Source::MtaSubway,
            network_revision: None,
            renormalize: None,
            trips: vec![(trip.clone(), stops)],
            positions: vec![position],
        })
        .await
        .unwrap();
    let server = server_with(stores);

    let response = server.get("/service/mta_subway").await;
    response.assert_status_ok();
    assert_eq!(response.headers()[CACHE_CONTROL], "no-cache");
    let etag = response.headers()[ETAG].to_str().unwrap().to_owned();
    server
        .get("/service/mta_subway")
        .add_header(IF_NONE_MATCH, etag.as_str())
        .await
        .assert_status(StatusCode::NOT_MODIFIED);

    let body: Value = response.json();
    assert!(body.get("at").is_none());
    let routes = body["routes"].as_object().unwrap();
    assert!(routes.len() > 1, "every catalog route is listed");
    assert!(
        routes
            .iter()
            .filter(|(id, _)| *id != "A")
            .all(|(_, route)| route["trips"] == json!([])),
        "routes without trips are explicitly empty"
    );
    let route = &routes["A"];
    assert_eq!(route["trips"][0]["id"], committed.trips[0].id.to_string());
    assert_eq!(
        route["trips"][0]["partition_date"],
        committed.trips[0].partition_date.to_string()
    );
    assert_eq!(
        route["trips"][0]["status"]["data"],
        json!({"source": "mta_subway", "assigned": false, "status": "EN_ROUTE"})
    );
    assert_eq!(route["trips"][0]["status"]["stop_id"], "102");
    assert_eq!(route["stops"], json!(["101", "102"]));
    assert_eq!(route["calls"]["call_offsets"], json!([0, 3]));
    assert_eq!(route["calls"]["stop"], json!([0, 1, 0]));
    assert_eq!(route["calls"]["sequence"], json!([0, 1, 2]));
    assert!(route["calls"].get("dwell").is_none());
    let base_time = route["calls"]["base_time"].as_i64().unwrap();
    assert_eq!(
        base_time + route["calls"]["arrival"][2].as_i64().unwrap(),
        (now + Duration::minutes(9)).timestamp()
    );

    let filtered: Value = server.get("/service/mta_subway?route_ids=A").await.json();
    assert_eq!(
        filtered["routes"]
            .as_object()
            .unwrap()
            .keys()
            .collect::<Vec<_>>(),
        ["A"]
    );
}

#[tokio::test]
async fn historical_service_returns_whole_trips_with_historical_sample_status() {
    let ctx = TestContext::new();
    let stores = ctx.owners();
    stores.network.persist(mta_subway_dataset()).await.unwrap();
    let at = Utc.with_ymd_and_hms(2026, 1, 1, 12, 0, 0).single().unwrap();
    let (inside, inside_stops) = subway_trip(
        at,
        &[("101", Duration::minutes(20)), ("102", Duration::hours(6))],
    );
    let (outside, outside_stops) = subway_trip(at, &[("101", Duration::hours(5))]);
    let outside = CollectedTrip {
        original_id: "outside".into(),
        vehicle_id: "outside-vehicle".into(),
        ..outside
    };
    let position = subway_position(&inside, at - Duration::seconds(25));
    let committed = stores
        .ingestor
        .ingest(CollectedSnapshot {
            source: Source::MtaSubway,
            network_revision: None,
            renormalize: None,
            trips: vec![(inside.clone(), inside_stops), (outside, outside_stops)],
            positions: vec![position],
        })
        .await
        .unwrap();
    let server = server_with(stores);

    let response = server
        .get(&format!("/service/mta_subway?at={}", at.timestamp()))
        .await;
    response.assert_status_ok();
    assert_eq!(response.headers()[CACHE_CONTROL], "public, max-age=3600");
    let body: Value = response.json();
    assert_eq!(body["at"], at.timestamp());
    let route = &body["routes"]["A"];
    assert_eq!(route["trips"].as_array().unwrap().len(), 1);
    assert_eq!(
        route["trips"][0]["id"],
        committed
            .trips
            .iter()
            .find(|trip| trip.original_id == inside.original_id)
            .unwrap()
            .id
            .to_string()
    );
    assert_eq!(
        route["trips"][0]["status"],
        json!({
            "updated_at": (at - Duration::seconds(25)).timestamp(),
            "stop_id": "102",
            "data": {"source": "mta_subway", "assigned": false, "status": "EN_ROUTE"}
        })
    );
    let base_time = route["calls"]["base_time"].as_i64().unwrap();
    assert_eq!(
        route["calls"]["arrival"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| base_time + v.as_i64().unwrap())
            .collect::<Vec<_>>(),
        vec![
            (at + Duration::minutes(20)).timestamp(),
            (at + Duration::hours(6)).timestamp()
        ],
        "calls outside the selection window are included"
    );

    // An observation 6 minutes earlier is outside `[at - 5 min, at]`, so status is null at `at + 6 min`
    let after_window: Value = server
        .get(&format!(
            "/service/mta_subway?at={}",
            (at + Duration::minutes(6)).timestamp()
        ))
        .await
        .json();
    assert_eq!(
        after_window["routes"]["A"]["trips"][0]["status"],
        Value::Null
    );
}

#[tokio::test]
async fn historical_service_selects_by_arrival_or_departure_in_an_inclusive_window() {
    let ctx = TestContext::new();
    let stores = ctx.owners();
    stores.network.persist(mta_subway_dataset()).await.unwrap();
    let at = Utc.with_ymd_and_hms(2026, 1, 1, 12, 0, 0).single().unwrap();
    // Removing departure relevance, either inclusive boundary, or restoring an
    // updated_at predicate must break these retained-data assertions.
    let trips = [
        ("arrival-start", 0, 0),
        ("arrival-end", 240, 241),
        ("departure-only", -1, 0),
        ("before-window", -2, -1),
        ("after-window", 241, 242),
    ]
    .into_iter()
    .map(|(name, arrival, departure)| {
        let (trip, mut stops) = subway_trip(at, &[("101", Duration::minutes(arrival))]);
        stops[0].departure = at + Duration::minutes(departure);
        let trip = CollectedTrip {
            id: RunId::arbitrary(name),
            original_id: name.into(),
            vehicle_id: name.into(),
            created_at: at - Duration::hours(9),
            updated_at: at - Duration::hours(8),
            ..trip
        };
        stops[0].trip_id = trip.id;
        (trip, stops)
    })
    .collect();
    stores
        .ingestor
        .ingest(CollectedSnapshot {
            source: Source::MtaSubway,
            network_revision: None,
            renormalize: None,
            trips,
            positions: vec![],
        })
        .await
        .unwrap();
    let server = server_with(stores);

    let body: Value = server
        .get(&format!("/service/mta_subway?at={}", at.timestamp()))
        .await
        .json();
    let mut names = body["routes"]["A"]["trips"]
        .as_array()
        .unwrap()
        .iter()
        .map(|trip| trip["vehicle_id"].as_str().unwrap())
        .collect::<Vec<_>>();
    names.sort_unstable();
    assert_eq!(names, ["arrival-end", "arrival-start", "departure-only"]);
}

#[tokio::test]
async fn bus_service_returns_exactly_the_requested_known_routes() {
    let ctx = TestContext::new();
    let stores = ctx.owners();
    stores.network.persist(mta_bus_dataset()).await.unwrap();
    stores
        .ingestor
        .ingest(CollectedSnapshot {
            source: Source::MtaBus,
            network_revision: None,
            renormalize: None,
            trips: vec![],
            positions: vec![],
        })
        .await
        .unwrap();
    let server = server_with(stores);
    let catalog: Value = server.get("/catalog/mta_bus").await.json();
    let first = catalog["routes"][0]["id"].as_str().unwrap();
    let second = catalog["routes"][1]["id"].as_str().unwrap();

    let body: Value = server
        .get(&format!(
            "/service/mta_bus?route_ids={second},{first},{second}"
        ))
        .await
        .json();
    let mut expected = vec![first, second];
    expected.sort();
    assert_eq!(
        body["routes"]
            .as_object()
            .unwrap()
            .keys()
            .collect::<Vec<_>>(),
        expected
    );
    assert_eq!(body["routes"][first]["trips"], json!([]));

    let unknown = server
        .get(&format!("/service/mta_bus?route_ids={first},NOT-A-ROUTE"))
        .await;
    unknown.assert_status_ok();
    let unknown_body: Value = unknown.json();
    assert_eq!(
        unknown_body["routes"]
            .as_object()
            .unwrap()
            .keys()
            .collect::<Vec<_>>(),
        [first]
    );

    let all_bus: Value = server.get("/service/mta_bus").await.json();
    assert_eq!(
        all_bus["routes"].as_object().unwrap().len(),
        catalog["routes"].as_array().unwrap().len()
    );
}

#[tokio::test]
async fn trip_samples_endpoint_returns_chronological_and_windowed_samples() {
    let ctx = TestContext::new();
    let stores = ctx.owners();
    stores.network.persist(mta_subway_dataset()).await.unwrap();
    let base = Utc
        .with_ymd_and_hms(2026, 1, 2, 4, 59, 30)
        .single()
        .unwrap();
    let (trip, stops) = subway_trip(base, &[("101", Duration::minutes(5))]);
    for offset in [0_i32, 30, 60] {
        let mut obs = subway_position(&trip, base + Duration::seconds(i64::from(offset)));
        obs.geom = Some(geo::Point::new(-73.98 + f64::from(offset) * 0.0001, 40.75).into());
        stores
            .ingestor
            .ingest(CollectedSnapshot {
                source: Source::MtaSubway,
                network_revision: None,
                renormalize: None,
                trips: vec![(trip.clone(), stops.clone())],
                positions: vec![obs],
            })
            .await
            .unwrap();
    }
    let server = server_with(stores);
    let partition_date = eastern_service_date(base);
    let run_id = trip.id.to_hex();

    let all = server
        .get(&format!(
            "/trips/mta_subway/{run_id}/samples?partition_date={partition_date}"
        ))
        .await;
    all.assert_status_ok();
    assert_eq!(all.headers()[CACHE_CONTROL], "no-store");
    let body: Value = all.json();
    assert_eq!(body["source"], "mta_subway");
    assert_eq!(body["run_id"], run_id);
    assert_eq!(body["partition_date"], partition_date.to_string());
    let samples = body["samples"].as_array().unwrap();
    assert_eq!(samples.len(), 3);
    assert_eq!(
        samples
            .iter()
            .map(|s| s["observed_at"].as_i64().unwrap())
            .collect::<Vec<_>>(),
        vec![
            base.timestamp(),
            base.timestamp() + 30,
            base.timestamp() + 60
        ]
    );
    assert_eq!(samples[0]["data"]["source"], "mta_subway");
    assert!(samples[0]["lat"].as_f64().is_some());
    assert!(samples[0]["lon"].as_f64().is_some());

    let windowed = server
        .get(&format!(
            "/trips/mta_subway/{run_id}/samples?partition_date={partition_date}&start={}&end={}",
            base.timestamp() + 15,
            base.timestamp() + 45
        ))
        .await;
    windowed.assert_status_ok();
    let windowed_body: Value = windowed.json();
    assert_eq!(windowed_body["samples"].as_array().unwrap().len(), 1);
    assert_eq!(
        windowed_body["samples"][0]["observed_at"],
        base.timestamp() + 30
    );

    let wrong_date = partition_date.succ_opt().unwrap();
    let wrong_partition = server
        .get(&format!(
            "/trips/mta_subway/{run_id}/samples?partition_date={wrong_date}"
        ))
        .await;
    wrong_partition.assert_status_ok();
    assert_eq!(wrong_partition.json::<Value>()["samples"], json!([]));
}
