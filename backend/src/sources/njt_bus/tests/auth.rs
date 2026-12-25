use super::*;
use crate::integrations::provider::{Capture, ResponseOutcome};
use axum::{Router, http::StatusCode, routing::post};
use std::sync::atomic::{AtomicUsize, Ordering};

#[tokio::test]
async fn stale_rejection_reuses_refreshed_token_and_replays_final_attempt() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let attempts = std::sync::Arc::new(AtomicUsize::new(0));
    let counter = attempts.clone();
    let app = Router::new().route(
        "/",
        post(move || async move {
            if counter.fetch_add(1, Ordering::Relaxed) == 0 {
                *NJT_GTFS_TOKEN.get().unwrap().lock().await = Some(("new".into(), Instant::now()));
                (StatusCode::UNAUTHORIZED, "rejected")
            } else {
                (StatusCode::OK, "accepted")
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let cache = NJT_GTFS_TOKEN.get_or_init(|| Mutex::new(None));
    *cache.lock().await = Some(("old".into(), Instant::now()));
    let capture = Capture::default();
    let body = download(
        Inputs::Record(&ProviderConfig::for_test(), &capture),
        "feed",
        http::realtime(),
        &url,
    )
    .await
    .unwrap();
    *cache.lock().await = None;
    server.abort();
    assert_eq!(attempts.load(Ordering::Relaxed), 2);
    let captured = capture.finish().unwrap();
    let responses = &captured.responses;
    assert!(matches!(responses[0].outcome, ResponseOutcome::Http(401)));
    assert_eq!(body, "accepted");
    assert_eq!(
        download(Inputs::Replay(responses), "feed", http::realtime(), &url,)
            .await
            .unwrap(),
        body
    );

    // Replaying a recorded 401/403 must return a typed HTTP status error without panicking
    // on the live NJT token cache or constructing a request.
    let err = download(
        Inputs::Replay(&responses[..1]),
        "feed",
        http::realtime(),
        &url,
    )
    .await
    .unwrap_err();
    assert_eq!(
        err.downcast_ref::<crate::integrations::provider::RecordedHttpStatus>()
            .map(|status| status.status),
        Some(401)
    );
}
