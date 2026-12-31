use crate::support::{TestContext, app_state};
use backend::{
    api::dto::{shapes::ShapesResponse, trajectories::Trajectories},
    geometry::Geom,
    network::{dataset::NetworkDataset, index::NetworkRevision},
    operations::{
        identity::RunId,
        ingestor::{IngestionChanges, SourceSnapshot},
        types::{
            position::{MtaBusPositionData, PositionData, VehicleObservation},
            trip::{
                BusStopTimeData, MtaBusData, StopScheduleRelationship, StopTimeData, StopVisit,
                TripData, TripRun,
            },
        },
    },
    source::Source,
};
use http::StatusCode;
use std::sync::Arc;

#[tokio::test]
async fn trajectory_live_hot_miss_returns_503_without_ingested_data() {
    let ctx = TestContext::new();
    let state = app_state(ctx.storage());
    let (router, _) = utoipa_axum::router::OpenApiRouter::new()
        .nest("/api/v1", backend::api::router(state))
        .split_for_parts();
    let server = axum_test::TestServer::new(router);
    let response = server.get("/api/v1/trajectories/mta_bus").await;
    response.assert_status(StatusCode::SERVICE_UNAVAILABLE);
    response.assert_header("retry-after", "30");

    let historical = server
        .get("/api/v1/trajectories/mta_bus?at=1780000000")
        .await;
    historical.assert_status(StatusCode::SERVICE_UNAVAILABLE);
    historical.assert_header("retry-after", "30");
}

#[tokio::test]
async fn trajectory_responses_keep_commit_time_and_support_etag_revalidation() {
    let ctx = TestContext::new();
    let state = app_state(ctx.storage());
    let committed_at = jiff::Timestamp::from_second(1_780_000_000).unwrap();
    let hot = state
        .trajectories
        .derive(Arc::new(SourceSnapshot {
            source: Source::MtaBus,
            committed_at,
            trips: vec![],
            stop_times: vec![],
            positions: vec![],
            changes: IngestionChanges::default(),
            network_revision: Arc::new(NetworkRevision::from_dataset(&NetworkDataset::new(
                Source::MtaBus,
            ))),
        }))
        .await
        .unwrap();
    state.trajectories.publish_live(Source::MtaBus, hot).await;
    let (router, _) = utoipa_axum::router::OpenApiRouter::new()
        .nest("/api/v1", backend::api::router(state))
        .split_for_parts();
    let server = axum_test::TestServer::new(router);

    let first = server.get("/api/v1/trajectories/mta_bus").await;
    first.assert_status_ok();
    first.assert_header("cache-control", "no-cache");
    let etag = first.header("etag").to_str().unwrap().to_owned();
    let body: Trajectories = first.json();
    assert_eq!(body.updated_at, Some(1_780_000_000));
    assert!(body.trips.id.is_empty());

    let second = server
        .get("/api/v1/trajectories/mta_bus")
        .add_header(http::header::IF_NONE_MATCH, etag.as_str())
        .await;
    second.assert_status(StatusCode::NOT_MODIFIED);
    second.assert_header("etag", etag.as_str());
    second.assert_header("cache-control", "no-cache");
}

#[tokio::test]
async fn shapes_endpoint_serves_immutable_cached_shapes_and_validates_keys() {
    let ctx = TestContext::new();
    let state = app_state(ctx.storage());
    let mut dataset = NetworkDataset::new(Source::MtaBus);
    let line = geo::LineString::from(vec![(-74.0, 40.7), (-73.99, 40.7), (-73.99, 40.71)]);
    dataset.routes.push(backend::network::types::route::Route {
        id: "B94".into(),
        short_name: "B94".into(),
        long_name: "Test".into(),
        color: "#00AEEF".into(),
        text_color: "#FFFFFF".into(),
        data: backend::network::types::route::RouteData::MtaBus(
            backend::network::types::route::MtaBusRouteData {
                sort_key: 0,
                service_types: vec![],
                borough: None,
                name_prefix: "B".into(),
                name_number: 94,
                name_suffix: None,
                directions: vec![],
                shape_ids: vec!["s1".into()],
            },
        ),
    });
    dataset.stops.push(backend::network::types::stop::Stop {
        id: "S1".into(),
        name: "Stop 1".into(),
        geom: Geom::from(geo::Point::new(-74.0, 40.7)),
        nearby_stops: vec![],
        data: backend::network::types::stop::StopData::MtaBus(
            backend::network::types::stop::MtaBusStopData {
                bearing: None,
                is_boardable: true,
                direction: backend::network::types::stop::CompassDirection::N,
            },
        ),
        routes: vec![],
    });
    dataset.shapes.push(backend::network::types::shape::Shape {
        id: "s1".into(),
        source: Source::MtaBus,
        geom: Geom::from(line),
    });

    let at = jiff::tz::TimeZone::UTC
        .to_timestamp(jiff::civil::date(2026, 1, 15).at(12, 0, 0, 0))
        .unwrap();
    let trip_id = RunId::arbitrary("shape-test");
    let hot = state
        .trajectories
        .derive(Arc::new(SourceSnapshot {
            source: Source::MtaBus,
            committed_at: at,
            trips: vec![TripRun {
                id: trip_id,
                original_id: "orig".into(),
                vehicle_id: "veh".into(),
                route_id: "B94".into(),
                shape_ids: vec!["s1".into()],
                direction: 0,
                created_at: at,
                updated_at: at,
                partition_date: at.to_zoned_datetime(jiff::tz::TimeZone::UTC).date(),
                data: TripData::MtaBus(MtaBusData { deviation: None }),
            }],
            stop_times: vec![StopVisit {
                trip_id,
                stop_sequence: 1,
                stop_id: "S1".into(),
                arrival: at + jiff::SignedDuration::from_secs(30),
                departure: at + jiff::SignedDuration::from_secs(30),
                updated_at: at,
                data: StopTimeData::MtaBus(BusStopTimeData {
                    schedule_relationship: StopScheduleRelationship::Scheduled,
                }),
            }],
            positions: vec![VehicleObservation {
                vehicle_id: "veh".into(),
                trip_id: Some(trip_id),
                stop_id: None,
                updated_at: at,
                data: PositionData::MtaBus(MtaBusPositionData {
                    bearing: 0.0,
                    passengers: None,
                    capacity: None,
                    status: None,
                    phase: None,
                }),
                geom: Some(Geom::from(geo::Point::new(-74.0, 40.7))),
            }],
            changes: IngestionChanges::default(),
            network_revision: Arc::new(NetworkRevision::from_dataset(&dataset)),
        }))
        .await
        .unwrap();
    let shape_key = hot.trips[0].trajectory.shape.key.clone();
    state.trajectories.publish_live(Source::MtaBus, hot).await;

    let (router, _) = utoipa_axum::router::OpenApiRouter::new()
        .nest("/api/v1", backend::api::router(state))
        .split_for_parts();
    let server = axum_test::TestServer::new(router);

    server
        .get("/api/v1/shapes/mta_bus?keys=")
        .await
        .assert_status(StatusCode::BAD_REQUEST);

    let full = server
        .get(&format!("/api/v1/shapes/mta_bus?keys={shape_key}"))
        .await;
    full.assert_status_ok();
    full.assert_header("cache-control", "public, max-age=31536000, immutable");
    let body: ShapesResponse = full.json();
    let shape = body.shapes.get(&shape_key).expect("shape present");
    assert_eq!(shape.coords_e7.len(), 6);
    assert_eq!(shape.distances_mm.len(), 3);

    server
        .get("/api/v1/shapes/mta_bus?keys=missing")
        .await
        .assert_status(StatusCode::BAD_REQUEST);

    let missing = "0".repeat(64);
    let partial = server
        .get(&format!(
            "/api/v1/shapes/mta_bus?keys={shape_key},{missing}"
        ))
        .await;
    partial.assert_status_ok();
    partial.assert_header("cache-control", "no-store");
    let partial_body: ShapesResponse = partial.json();
    assert!(partial_body.shapes.contains_key(&shape_key));
    assert!(!partial_body.shapes.contains_key(&missing));
}
