use crate::support::{TestContext, app_state, unavailable_app_state};
use axum_test::TestServer;

#[tokio::test]
async fn liveness_route_returns_ok() {
    let ctx = TestContext::new();
    let (router, _) = backend::api::router(app_state(ctx.storage())).split_for_parts();
    let server = TestServer::new(router);

    let response = server.get("/health/live").await;
    response.assert_status_ok();
    response.assert_text("OK");
}

#[tokio::test]
async fn readiness_route_returns_ok_when_storage_is_available() {
    let ctx = TestContext::new();
    let state = app_state(ctx.storage());
    let (router, _) = backend::api::router(state).split_for_parts();
    let server = TestServer::new(router);

    let response = server.get("/health/ready").await;
    response.assert_status_ok();
    response.assert_text("OK");
}

#[tokio::test]
async fn readiness_route_returns_unavailable_when_storage_is_unavailable() {
    let (state, _ctx) = unavailable_app_state();
    let (router, _) = backend::api::router(state).split_for_parts();
    let server = TestServer::new(router);

    let response = server.get("/health/ready").await;
    response.assert_status_service_unavailable();
}

#[tokio::test]
async fn readiness_route_returns_unavailable_when_owner_is_uncertain_or_unhealthy() {
    use std::sync::atomic::Ordering;

    let ctx = TestContext::new();
    let local = crate::support::local_application(ctx.storage());
    let (router, _) = backend::api::router(local.state.clone()).split_for_parts();
    let server = TestServer::new(router);

    server.get("/health/ready").await.assert_status_ok();

    local
        .network
        .publication_uncertain()
        .store(true, Ordering::Release);
    server
        .get("/health/ready")
        .await
        .assert_status_service_unavailable();

    local
        .network
        .publication_uncertain()
        .store(false, Ordering::Release);
    server.get("/health/ready").await.assert_status_ok();

    local
        .state
        .alerts
        .publication_uncertain()
        .store(true, Ordering::Release);
    server
        .get("/health/ready")
        .await
        .assert_status_service_unavailable();

    local
        .state
        .alerts
        .publication_uncertain()
        .store(false, Ordering::Release);
    local.ingestor.unhealthy_flags()[backend::source::Source::MtaSubway.index()]
        .store(true, Ordering::Release);
    server
        .get("/health/ready")
        .await
        .assert_status_service_unavailable();
}
