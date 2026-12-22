mod capture;
mod daily;
mod failures;
mod fixtures;
mod registry;
mod workload;

use std::{fs, path::PathBuf};

use backend::{
    integrations::provider::{CapturedResponse, ResponseOutcome},
    recording::{
        format::{AttemptOutcome, AttemptRecord, FailureStage, PayloadRef, StreamKind},
        policy::CaptureMode,
    },
};
use bytes::Bytes;
use chrono::{DateTime, Utc};
use uuid::Uuid;

pub struct TempDir(pub PathBuf);

impl TempDir {
    pub fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!("trainstatus-rec-{label}-{}", Uuid::now_v7()));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub fn body_resp(name: &str, key: Option<&str>, data: &'static [u8]) -> CapturedResponse {
    CapturedResponse {
        name: name.to_owned(),
        key: key.map(str::to_owned),
        outcome: ResponseOutcome::Body(Bytes::from_static(data)),
    }
}

pub fn attempt(
    session_id: Uuid,
    kind: StreamKind,
    at: DateTime<Utc>,
    outcome: AttemptOutcome,
    static_revision_id: Option<Uuid>,
    payload: PayloadRef,
) -> AttemptRecord {
    AttemptRecord {
        event_id: Uuid::now_v7(),
        session_id,
        mode: CaptureMode::All,
        kind,
        started_at: at,
        completed_at: at,
        captured_at: at,
        outcome,
        failure_stage: (outcome == AttemptOutcome::Failed).then_some(FailureStage::Validate),
        failed_input: None,
        static_revision_id,
        static_binding: None,
        baseline_missing: false,
        retry_of: None,
        payload,
    }
}
