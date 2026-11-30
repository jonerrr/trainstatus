use super::*;

#[tokio::test]
async fn capture_retains_raw_and_malformed_input_and_excludes_http_error_body() {
    use axum::{Router, http::StatusCode, routing::get};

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
    let inputs = Inputs::Record(&capture);
    let request = |path| http::realtime().get(format!("http://{addr}/{path}"));
    let parsed: serde_json::Value = inputs
        .json(Input::new("trips"), || request("raw"), true)
        .await
        .unwrap();
    assert_eq!(parsed["trips"], serde_json::json!([]));
    assert_eq!(
        Inputs::Live
            .json::<serde_json::Value>(Input::new("trips"), || request("raw"), true)
            .await
            .unwrap(),
        parsed
    );
    assert!(
        inputs
            .json::<serde_json::Value>(Input::keyed("bad", "agency"), || request("bad"), true)
            .await
            .is_err()
    );
    assert!(
        inputs
            .bytes(Input::new("alerts"), || request("unavailable"))
            .await
            .is_err()
    );
    server.abort();
    let responses = capture.into_responses();

    assert_eq!(responses.len(), 3);
    assert!(
        matches!(&responses[0].outcome, ResponseOutcome::Body(bytes) if bytes == raw.as_bytes())
    );
    assert_eq!(responses[1].key.as_deref(), Some("agency"));
    assert!(
        matches!(&responses[1].outcome, ResponseOutcome::Malformed(bytes) if bytes == b"{ malformed")
    );
    assert!(matches!(&responses[2].outcome, ResponseOutcome::Http(503)));

    let replay = Inputs::Replay(&responses);
    let no_request = || panic!("replay resolved a live request");
    assert_eq!(
        replay
            .json::<serde_json::Value>(Input::new("trips"), no_request, true)
            .await
            .unwrap(),
        parsed
    );
    assert!(
        replay
            .json::<serde_json::Value>(Input::keyed("bad", "agency"), no_request, true)
            .await
            .unwrap_err()
            .is::<serde_json::Error>()
    );
    assert!(
        replay
            .bytes(Input::new("alerts"), no_request)
            .await
            .unwrap_err()
            .to_string()
            .contains("503")
    );
}
