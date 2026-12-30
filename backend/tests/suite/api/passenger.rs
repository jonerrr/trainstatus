use axum_test::TestServer;
use backend::operations::identity::RunId;
use http::{
    StatusCode,
    header::{CACHE_CONTROL, ETAG, IF_NONE_MATCH},
};
use jiff::{SignedDuration, Timestamp};
use serde_json::{Value, json};

use crate::support::{
    TestContext, TestOwners, app_state_from_owners, mta_bus_dataset, mta_subway_dataset,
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
    at: Timestamp,
    offsets: &[(&str, SignedDuration)],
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
        partition_date: backend::operations::identity::service_date(Source::MtaSubway, at),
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

fn subway_position(trip: &CollectedTrip, at: Timestamp) -> CollectedObservation {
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
    assert!(route_stop.get("data").is_none());
    assert_eq!(route_stop["ext"]["source"], "mta_subway");
    assert!(route_stop["ext"]["stop_type"].is_string());
    assert!(stop.get("data").is_none());
    assert_eq!(stop["ext"]["source"], "mta_subway");
    assert!(
        stops.iter().any(|stop| stop
            .get("platform_edges")
            .and_then(Value::as_array)
            .is_some_and(|edges| !edges.is_empty())),
        "platform edges remain in the catalog"
    );

    assert!(
        etag.starts_with("W/\""),
        "compressed JSON responses must emit weak ETags, got {etag}"
    );
    let strong_etag = etag.strip_prefix("W/").unwrap().to_owned();
    for validator in [etag.clone(), strong_etag, format!("\"other\", {etag}")] {
        server
            .get("/catalog/mta_subway")
            .add_header(IF_NONE_MATCH, validator)
            .await
            .assert_status(StatusCode::NOT_MODIFIED);
    }

    let bus: Value = server.get("/catalog/mta_bus").await.json();
    let route = &bus["routes"][0];
    assert!(route.get("data").is_none());
    assert!(route.get("sort_key").is_none());
    assert!(route.get("shape_ids").is_none());
    assert!(route["directions"].is_array());
    let bus_route_stop = bus["stops"]
        .as_array()
        .unwrap()
        .iter()
        .find_map(|stop| stop["routes"].as_array().unwrap().first())
        .unwrap();
    assert!(bus_route_stop.get("data").is_none());
    assert!(bus_route_stop.get("ext").is_none());
}

#[tokio::test]
async fn live_subway_service_joins_status_and_lists_every_route() {
    let ctx = TestContext::new();
    let stores = ctx.owners();
    stores.network.persist(mta_subway_dataset()).await.unwrap();
    let now = Timestamp::now();
    let (trip, stops) = subway_trip(
        now,
        &[
            ("101", SignedDuration::from_mins(1)),
            ("102", SignedDuration::from_mins(3)),
            ("101", SignedDuration::from_mins(9)),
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
    let date_idx = route["trips"][0]["partition_date"].as_u64().unwrap() as usize;
    assert_eq!(
        route["partition_dates"][date_idx],
        committed.trips[0].partition_date.to_string()
    );
    assert!(route["trips"][0].get("data").is_none());
    assert!(route["trips"][0]["status"].get("data").is_none());
    assert_eq!(route["trips"][0]["status"]["assigned"], false);
    assert_eq!(route["trips"][0]["status"]["status"], "EN_ROUTE");
    assert_eq!(route["trips"][0]["status"]["stop_id"], "102");
    assert_eq!(route["stops"], json!(["101", "102"]));
    assert_eq!(route["calls"]["call_offsets"], json!([0, 3]));
    assert_eq!(route["calls"]["stop"], json!([0, 1, 0]));
    assert_eq!(route["calls"]["sequence"], json!([0, 1, 2]));
    assert!(route["calls"].get("dwell").is_none());
    assert!(route["calls"].get("last_seen_at").is_none());
    assert!(route["calls"].get("stop_status").is_none());
    assert!(route["calls"].get("schedule_relationship").is_none());
    assert!(route["calls"].get("platform_edges").is_none());
    let base_time = route["calls"]["base_time"].as_i64().unwrap();
    assert_eq!(
        base_time + route["calls"]["arrival"][2].as_i64().unwrap(),
        (now + SignedDuration::from_mins(9)).as_second()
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
    let at = jiff::tz::TimeZone::UTC
        .to_timestamp(jiff::civil::date(2026, 1, 1).at(12, 0, 0, 0))
        .unwrap();
    let (inside, inside_stops) = subway_trip(
        at,
        &[
            ("101", SignedDuration::from_mins(20)),
            ("102", SignedDuration::from_hours(6)),
        ],
    );
    let (outside, outside_stops) = subway_trip(at, &[("101", SignedDuration::from_hours(5))]);
    let outside = CollectedTrip {
        original_id: "outside".into(),
        vehicle_id: "outside-vehicle".into(),
        ..outside
    };
    let position = subway_position(&inside, at - SignedDuration::from_secs(25));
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
        .get(&format!("/service/mta_subway?at={}", at.as_second()))
        .await;
    response.assert_status_ok();
    assert_eq!(response.headers()[CACHE_CONTROL], "public, max-age=3600");
    let body: Value = response.json();
    assert_eq!(body["at"], at.as_second());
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
            "updated_at": (at - SignedDuration::from_secs(25)).as_second(),
            "stop_id": "102",
            "assigned": false,
            "status": "EN_ROUTE"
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
            (at + SignedDuration::from_mins(20)).as_second(),
            (at + SignedDuration::from_hours(6)).as_second()
        ],
        "calls outside the selection window are included"
    );

    // An observation 6 minutes earlier is outside `[at - 5 min, at]`, so status is null at `at + 6 min`
    let after_window: Value = server
        .get(&format!(
            "/service/mta_subway?at={}",
            (at + SignedDuration::from_mins(6)).as_second()
        ))
        .await
        .json();
    assert!(
        after_window["routes"]["A"]["trips"][0]
            .get("status")
            .is_none(),
        "absent historical status should be omitted"
    );
}

#[tokio::test]
async fn historical_service_selects_by_arrival_or_departure_in_an_inclusive_window() {
    let ctx = TestContext::new();
    let stores = ctx.owners();
    stores.network.persist(mta_subway_dataset()).await.unwrap();
    let at = jiff::tz::TimeZone::UTC
        .to_timestamp(jiff::civil::date(2026, 1, 1).at(12, 0, 0, 0))
        .unwrap();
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
        let (trip, mut stops) = subway_trip(at, &[("101", SignedDuration::from_mins(arrival))]);
        stops[0].departure = at + SignedDuration::from_mins(departure);
        let trip = CollectedTrip {
            id: RunId::arbitrary(name),
            original_id: name.into(),
            vehicle_id: name.into(),
            created_at: at - SignedDuration::from_hours(9),
            updated_at: at - SignedDuration::from_hours(8),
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
        .get(&format!("/service/mta_subway?at={}", at.as_second()))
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
async fn trip_samples_endpoint_returns_chronological_and_windowed_samples() {
    let ctx = TestContext::new();
    let stores = ctx.owners();
    stores.network.persist(mta_subway_dataset()).await.unwrap();
    let base = jiff::tz::TimeZone::UTC
        .to_timestamp(jiff::civil::date(2026, 1, 2).at(4, 59, 30, 0))
        .unwrap();
    let (trip, stops) = subway_trip(base, &[("101", SignedDuration::from_mins(5))]);
    for offset in [0_i32, 30, 60] {
        let mut obs = subway_position(&trip, base + SignedDuration::from_secs(i64::from(offset)));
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
    let partition_date = backend::operations::identity::service_date(Source::MtaSubway, base);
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
    let base_time = body["base_time"].as_i64().unwrap();
    assert_eq!(body["vehicles"], json!(["service-vehicle"]));
    assert_eq!(body["stops"], json!(["102"]));
    let cols = &body["samples"];
    assert_eq!(
        cols["observed_at"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| base_time + s.as_i64().unwrap())
            .collect::<Vec<_>>(),
        vec![
            base.as_second(),
            base.as_second() + 30,
            base.as_second() + 60
        ]
    );
    assert_eq!(cols["vehicle"], json!([0, 0, 0]));
    assert_eq!(cols["stop"], json!([0, 0, 0]));
    assert_eq!(cols["assigned"], json!([false, false, false]));
    assert!(cols["lat"].as_array().unwrap()[0].as_f64().is_some());
    assert!(cols["lon"].as_array().unwrap()[0].as_f64().is_some());
    assert!(cols.get("passengers").is_none());
    assert!(cols.get("occupancy_status").is_none());

    let windowed = server
        .get(&format!(
            "/trips/mta_subway/{run_id}/samples?partition_date={partition_date}&start={}&end={}",
            base.as_second() + 15,
            base.as_second() + 45
        ))
        .await;
    windowed.assert_status_ok();
    let windowed_body: Value = windowed.json();
    assert_eq!(
        windowed_body["samples"]["observed_at"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        windowed_body["base_time"].as_i64().unwrap()
            + windowed_body["samples"]["observed_at"][0].as_i64().unwrap(),
        base.as_second() + 30
    );

    let wrong_date = partition_date.tomorrow().ok().unwrap();
    let wrong_partition = server
        .get(&format!(
            "/trips/mta_subway/{run_id}/samples?partition_date={wrong_date}"
        ))
        .await;
    wrong_partition.assert_status_ok();
    assert_eq!(
        wrong_partition.json::<Value>()["samples"]["observed_at"],
        json!([])
    );
}
