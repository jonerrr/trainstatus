use super::*;
use axum::{Router, http::StatusCode, routing::get};

#[tokio::test]
async fn capture_retains_raw_and_malformed_input_and_excludes_http_error_body() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let raw = "{ \"trips\" : [], \"unknown\" : 42 }\n";
    let body_with_error = "provider error that should stay out of the capture";
    let app = Router::new()
        .route("/raw", get(move || async move { raw }))
        .route("/bad", get(|| async { "{ malformed" }))
        .route(
            "/unavailable",
            get(move || async move { (StatusCode::SERVICE_UNAVAILABLE, body_with_error) }),
        );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let capture = Capture::default();
    let providers = ProviderConfig::for_test();
    let inputs = Inputs::Record(&providers, &capture);
    let request = |path| http::realtime().get(format!("http://{addr}/{path}"));
    let parsed: serde_json::Value = inputs
        .json(Input::new("trips"), |config| {
            assert!(std::ptr::eq(config, &providers));
            request("raw")
        })
        .await
        .unwrap();
    assert_eq!(parsed["trips"], serde_json::json!([]));
    assert_eq!(
        Inputs::Live(&providers)
            .json::<serde_json::Value>(Input::new("trips"), |config| {
                assert!(std::ptr::eq(config, &providers));
                request("raw")
            })
            .await
            .unwrap(),
        parsed
    );
    assert!(
        inputs
            .json::<serde_json::Value>(Input::keyed("bad", "agency"), |_| request("bad"))
            .await
            .unwrap_err()
            .is::<serde_json::Error>()
    );
    assert!(
        inputs
            .bytes(Input::new("alerts"), |_| request("unavailable"))
            .await
            .is_err()
    );
    // JSON path enforces error_for_status unconditionally and never buffers HTTP error pages.
    assert!(
        inputs
            .json::<serde_json::Value>(Input::new("infra_err"), |_| request("unavailable"))
            .await
            .is_err()
    );
    server.abort();
    let captured = capture.finish().unwrap();
    let responses = &captured.responses;

    assert_eq!(responses.len(), 4);
    assert!(
        matches!(&responses[0].outcome, ResponseOutcome::Body(bytes) if bytes.as_ref() == raw.as_bytes())
    );
    assert_eq!(responses[1].key.as_deref(), Some("agency"));
    assert!(
        matches!(&responses[1].outcome, ResponseOutcome::Malformed(bytes) if bytes.as_ref() == b"{ malformed")
    );
    assert!(matches!(&responses[2].outcome, ResponseOutcome::Http(503)));
    assert!(matches!(&responses[3].outcome, ResponseOutcome::Http(503)));

    let replay = Inputs::Replay(responses);
    let no_request = |_: &ProviderConfig| panic!("replay resolved a live request");
    assert_eq!(
        replay
            .json::<serde_json::Value>(Input::new("trips"), no_request)
            .await
            .unwrap(),
        parsed
    );
    assert!(
        replay
            .json::<serde_json::Value>(Input::keyed("bad", "agency"), no_request)
            .await
            .unwrap_err()
            .is::<serde_json::Error>()
    );
    let err = replay
        .bytes(Input::new("alerts"), no_request)
        .await
        .unwrap_err();
    assert_eq!(
        err.downcast_ref::<RecordedHttpStatus>(),
        Some(&RecordedHttpStatus {
            name: "alerts".into(),
            status: 503
        })
    );
    assert!(err.to_string().contains("503"));
    assert!(
        replay
            .bytes(Input::new("missing"), no_request)
            .await
            .is_err()
    );
}

#[test]
fn capture_overflow_releases_inflight_bytes_and_shared_payload_keeps_its_charge() {
    let budget = Arc::new(CaptureBudget::new(150));
    let capture = Capture::bounded(budget.clone());
    let first = capture.start(Input::new("page")).unwrap();
    let body = Bytes::from_static(b"provider body");
    capture.finish_body(first, &body);
    let second = capture.start(Input::new("page")).unwrap();
    capture.finish_body(second, &body);
    assert_eq!(budget.used(), 0);
    assert!(capture.start(Input::new("page")).is_none());
    assert!(matches!(capture.finish(), Err(162)));

    let capture = Capture::bounded(budget.clone());
    let input = capture.start(Input::new("page")).unwrap();
    capture.finish_body(input, &body);
    let payload = Arc::new(capture.finish().unwrap());
    let queued = payload.clone();
    drop(payload);
    assert_eq!(budget.used(), 81);
    drop(queued);
    assert_eq!(budget.used(), 0);
}
