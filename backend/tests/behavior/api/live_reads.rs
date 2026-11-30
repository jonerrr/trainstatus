use crate::support::empty_app_state;
use axum_test::TestServer;
use backend::source::Source;
use http::StatusCode;

#[tokio::test]
async fn historical_endpoints_reject_invalid_timestamps_before_accessing_stores() {
    let (state, _ctx) = empty_app_state();
    let server = TestServer::new(backend::api::router(state).split_for_parts().0);

    for endpoint in ["service", "alerts", "trajectories"] {
        for at in ["soon", "9223372036854775807"] {
            server
                .get(&format!("/{endpoint}/mta_subway?at={at}"))
                .await
                .assert_status(StatusCode::BAD_REQUEST);
        }
    }
    for path in [
        "/service/mta_bus?route_ids=",
        "/service/njt_bus?route_ids=A,,B",
        "/service/mta_bus?route_ids=A,",
        "/service/mta_bus?route_ids=,A",
    ] {
        server
            .get(path)
            .await
            .assert_status(StatusCode::BAD_REQUEST);
    }
}

#[tokio::test]
async fn startup_live_service_is_unavailable_without_ingested_data() {
    let (state, _ctx) = empty_app_state();
    let server = TestServer::new(backend::api::router(state).split_for_parts().0);
    for (source, query) in [
        (Source::MtaSubway, ""),
        (Source::MtaBus, "?route_ids=B94"),
        (Source::NjtBus, "?route_ids=87"),
    ] {
        server
            .get(&format!("/service/{source}{query}"))
            .await
            .assert_status(StatusCode::SERVICE_UNAVAILABLE);
        let catalog = server.get(&format!("/catalog/{source}")).await;
        catalog.assert_status(StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(catalog.headers()[http::header::RETRY_AFTER], "30");
    }
}

#[tokio::test]
async fn trip_samples_endpoint_rejects_invalid_run_ids_and_windows() {
    let (state, _ctx) = empty_app_state();
    let server = TestServer::new(backend::api::router(state).split_for_parts().0);
    let valid_run = backend::operations::identity::RunId::ZERO.to_hex();

    server
        .get("/trips/mta_subway/not-a-hex-run-id/samples?partition_date=2026-10-05")
        .await
        .assert_status(StatusCode::BAD_REQUEST);
    for query in [
        "partition_date=2026-10-05&start=1700000000",
        "partition_date=2026-10-05&end=1700000000",
        "partition_date=2026-10-05&start=200&end=100",
        "partition_date=not-a-date",
    ] {
        server
            .get(&format!("/trips/mta_subway/{valid_run}/samples?{query}"))
            .await
            .assert_status(StatusCode::BAD_REQUEST);
    }
}
