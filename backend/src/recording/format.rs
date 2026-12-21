use std::fmt;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::policy::CaptureMode;
use crate::integrations::provider::CapturedResponse;

pub const SPOOL_VERSION_DIR: &str = "v3";
pub const MAGIC: &[u8; 4] = b"TFX3";

#[derive(Debug, Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamKind {
    Static,
    Realtime,
    Alerts,
}

impl StreamKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Static => "static",
            Self::Realtime => "realtime",
            Self::Alerts => "alerts",
        }
    }
}

impl fmt::Display for StreamKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureStage {
    Fetch,
    Decode,
    Normalize,
    Validate,
    Persist,
}

impl FailureStage {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Fetch => "fetch",
            Self::Decode => "decode",
            Self::Normalize => "normalize",
            Self::Validate => "validate",
            Self::Persist => "persist",
        }
    }
}

impl fmt::Display for FailureStage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttemptOutcome {
    Success,
    Empty,
    Degraded,
    Failed,
    Cancelled,
}

impl AttemptOutcome {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Empty => "empty",
            Self::Degraded => "degraded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GapReason {
    QueueOverflow,
    ByteBudgetExceeded,
    MissingBaseline,
    DiskBudgetReached,
    WriterFault,
}

impl GapReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::QueueOverflow => "queue_overflow",
            Self::ByteBudgetExceeded => "byte_budget_exceeded",
            Self::MissingBaseline => "missing_baseline",
            Self::DiskBudgetReached => "disk_budget_reached",
            Self::WriterFault => "writer_fault",
        }
    }
}

/// Binds a per-source import revision identity to its raw static capture blob and original expansion clock.
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct StaticBinding {
    pub revision_id: Uuid,
    pub blob_digest: String,
    pub imported_at: DateTime<Utc>,
    pub expanded_at: DateTime<Utc>,
    /// Lets replay identify the newer baseline even after a wall-clock correction.
    pub activated_at: DateTime<Utc>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PayloadRef {
    Inline(Vec<CapturedResponse>),
    Blob(String),
}

#[derive(Debug, Serialize, Deserialize)]
pub struct AttemptRecord {
    pub event_id: Uuid,
    pub session_id: Uuid,
    pub mode: super::policy::CaptureMode,
    pub kind: StreamKind,
    pub started_at: DateTime<Utc>,
    pub completed_at: DateTime<Utc>,
    pub captured_at: DateTime<Utc>,
    pub outcome: AttemptOutcome,
    pub failure_stage: Option<FailureStage>,
    pub failed_input: Option<String>,
    /// Revision ID pinned when this attempt started (for realtime/alerts) or assigned on static import.
    pub static_revision_id: Option<Uuid>,
    /// Resolved binding for this attempt's pinned revision (or newly activated revision for static success).
    pub static_binding: Option<StaticBinding>,
    pub baseline_missing: bool,
    pub retry_of: Option<Uuid>,
    pub payload: PayloadRef,
}

impl AttemptRecord {
    pub fn event_at(&self) -> DateTime<Utc> {
        self.captured_at
    }

    pub fn activates_static(&self) -> bool {
        self.kind == StreamKind::Static && self.outcome == AttemptOutcome::Success
    }

    pub fn is_complete_realtime(&self) -> bool {
        self.kind == StreamKind::Realtime
            && self.mode == super::policy::CaptureMode::All
            && matches!(
                self.outcome,
                AttemptOutcome::Success | AttemptOutcome::Empty | AttemptOutcome::Degraded
            )
            && self.static_binding.is_some()
            && !self.baseline_missing
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[expect(clippy::large_enum_variant, reason = "keep the hot poll record inline")]
pub enum Record {
    SessionStarted {
        id: Uuid,
        at: DateTime<Utc>,
        mode: CaptureMode,
        unclean_previous: bool,
    },
    SessionEnded {
        id: Uuid,
        at: DateTime<Utc>,
    },
    Gap {
        kind: Option<StreamKind>,
        at: DateTime<Utc>,
        dropped_events: u64,
        dropped_bytes: u64,
        reason: GapReason,
    },
    Attempt(AttemptRecord),
}

impl Record {
    pub fn event_at(&self) -> DateTime<Utc> {
        match self {
            Self::SessionStarted { at, .. }
            | Self::SessionEnded { at, .. }
            | Self::Gap { at, .. } => *at,
            Self::Attempt(attempt) => attempt.event_at(),
        }
    }
}

pub fn next_capture_at(last_at: Option<DateTime<Utc>>, now: DateTime<Utc>) -> DateTime<Utc> {
    last_at.map_or(now, |last| {
        now.max(last + chrono::TimeDelta::nanoseconds(1))
    })
}
