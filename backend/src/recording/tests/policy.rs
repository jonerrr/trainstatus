use std::fs;

use bytes::Bytes;
use chrono::DateTime;
use uuid::Uuid;

use super::{TempDir, attempt, body_resp};
use crate::{
    integrations::provider::{CapturedResponse, ResponseOutcome},
    recording::{
        format::{AttemptOutcome, FailureStage, PayloadRef, StreamKind},
        policy::{CaptureMode, classify_success, should_retain, validate_disjoint_dir},
    },
};

#[test]
fn disjoint_dir_rejects_nesting_in_both_directions() {
    let base = TempDir::new("disjoint");
    let data = base.0.join("data");
    let nested_capture = data.join("capture");
    let sibling_capture = base.0.join("capture");
    fs::create_dir_all(&data).unwrap();

    assert!(validate_disjoint_dir(&nested_capture, &data).is_err());
    assert!(validate_disjoint_dir(&base.0, &data).is_err());
    assert!(validate_disjoint_dir(&data, &data).is_err());
    assert!(validate_disjoint_dir(&sibling_capture, &data).is_ok());
}

#[test]
fn failures_mode_discards_auth_retry_success_and_keeps_degraded_and_baselines() {
    let auth_retried = vec![
        CapturedResponse {
            name: "njt_bus_getTripUpdates".into(),
            key: None,
            outcome: ResponseOutcome::Http(401),
        },
        body_resp("njt_bus_getTripUpdates", None, b"ok"),
    ];
    let (outcome, failed_input, stage) = classify_success(false, &auth_retried);
    assert_eq!(outcome, AttemptOutcome::Success);
    assert!(failed_input.is_none());
    assert!(stage.is_none());

    let degraded = vec![
        body_resp("mta_bus-trips", None, b"ok"),
        CapturedResponse {
            name: "oba_vehicles".into(),
            key: Some("MTABC".into()),
            outcome: ResponseOutcome::Http(503),
        },
    ];
    let (outcome, failed_input, stage) = classify_success(false, &degraded);
    assert_eq!(outcome, AttemptOutcome::Degraded);
    assert_eq!(failed_input.as_deref(), Some("oba_vehicles"));
    assert_eq!(stage, Some(FailureStage::Fetch));

    let malformed_degraded = vec![
        body_resp("mta_bus-trips", None, b"ok"),
        CapturedResponse {
            name: "oba_vehicles".into(),
            key: Some("MTABC".into()),
            outcome: ResponseOutcome::Malformed(Bytes::from_static(b"{bad")),
        },
    ];
    let (outcome, failed_input, stage) = classify_success(false, &malformed_degraded);
    assert_eq!(outcome, AttemptOutcome::Degraded);
    assert_eq!(failed_input.as_deref(), Some("oba_vehicles"));
    assert_eq!(stage, Some(FailureStage::Decode));

    let session = Uuid::now_v7();
    let at = DateTime::from_timestamp(1_791_340_000, 0).unwrap();
    let normal = attempt(
        session,
        StreamKind::Realtime,
        at,
        AttemptOutcome::Success,
        None,
        PayloadRef::Inline(vec![]),
    );
    let empty = attempt(
        session,
        StreamKind::Realtime,
        at,
        AttemptOutcome::Empty,
        None,
        PayloadRef::Inline(vec![]),
    );
    let degraded_rec = attempt(
        session,
        StreamKind::Realtime,
        at,
        AttemptOutcome::Degraded,
        None,
        PayloadRef::Inline(vec![]),
    );
    let failed_rec = attempt(
        session,
        StreamKind::Realtime,
        at,
        AttemptOutcome::Failed,
        None,
        PayloadRef::Inline(vec![]),
    );
    let baseline = attempt(
        session,
        StreamKind::Static,
        at,
        AttemptOutcome::Success,
        Some(Uuid::now_v7()),
        PayloadRef::Inline(vec![]),
    );

    assert!(!should_retain(CaptureMode::Failures, &normal));
    assert!(!should_retain(CaptureMode::Failures, &empty));
    assert!(should_retain(CaptureMode::Failures, &degraded_rec));
    assert!(should_retain(CaptureMode::Failures, &failed_rec));
    assert!(should_retain(CaptureMode::Failures, &baseline));
}
