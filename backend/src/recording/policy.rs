use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    str::FromStr,
};

use serde::{Deserialize, Serialize};

use super::format::{AttemptOutcome, AttemptRecord, FailureStage};
use crate::integrations::provider::{CapturedResponse, ResponseOutcome};

pub const DEFAULT_MAX_GIB: u64 = 64;
pub const SEALING_HEADROOM_CAP: u64 = 512 * 1024 * 1024;
pub const MAX_QUEUE_EVENTS: usize = 512;
pub const REALTIME_MAX_QUEUE_BYTES: u64 = 64 * 1024 * 1024;
pub const STATIC_MAX_QUEUE_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Debug, Default, Copy, Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureMode {
    #[default]
    Off,
    Failures,
    All,
}

impl CaptureMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Failures => "failures",
            Self::All => "all",
        }
    }
}

impl FromStr for CaptureMode {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "off" | "" => Ok(Self::Off),
            "failures" => Ok(Self::Failures),
            "all" => Ok(Self::All),
            other => Err(format!(
                "invalid TRAINSTATUS_CAPTURE_MODE `{other}` (expected off, failures, or all)"
            )),
        }
    }
}

#[repr(u8)]
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub enum CaptureStateReason {
    Off,
    Active,
    InvalidConfig,
    StorageUnavailable,
    LockConflict,
    BudgetExhausted,
    WriterFault,
}

impl CaptureStateReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Active => "active",
            Self::InvalidConfig => "invalid_config",
            Self::StorageUnavailable => "storage_unavailable",
            Self::LockConflict => "lock_conflict",
            Self::BudgetExhausted => "budget_exhausted",
            Self::WriterFault => "writer_fault",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureConfig {
    Disabled,
    Failures { dir: PathBuf, max_bytes: u64 },
    All { dir: PathBuf, max_bytes: u64 },
}

pub fn ensure_disjoint_pair(
    capture_dir: &Path,
    other_dir: &Path,
    other_label: &str,
) -> Result<(PathBuf, PathBuf), (CaptureStateReason, String)> {
    let resolved_other = resolve_path(other_dir).map_err(|err| {
        (
            CaptureStateReason::InvalidConfig,
            format!("cannot resolve {other_label}: {err}"),
        )
    })?;
    let resolved_capture = resolve_path(capture_dir).map_err(|err| {
        (
            CaptureStateReason::StorageUnavailable,
            format!(
                "cannot resolve capture directory {}: {err}",
                capture_dir.display()
            ),
        )
    })?;
    if resolved_capture.starts_with(&resolved_other)
        || resolved_other.starts_with(&resolved_capture)
    {
        return Err((
            CaptureStateReason::InvalidConfig,
            format!(
                "TRAINSTATUS_CAPTURE_DIR ({}) and {other_label} ({}) must be disjoint",
                resolved_capture.display(),
                resolved_other.display()
            ),
        ));
    }
    Ok((resolved_capture, resolved_other))
}

pub fn validate_disjoint_dir(
    capture_dir: &Path,
    data_dir: &Path,
) -> Result<PathBuf, (CaptureStateReason, String)> {
    let (resolved_capture, _) =
        ensure_disjoint_pair(capture_dir, data_dir, "TRAINSTATUS_DATA_DIR")?;
    std::fs::create_dir_all(&resolved_capture).map_err(|err| {
        (
            CaptureStateReason::StorageUnavailable,
            format!(
                "cannot create capture directory {}: {err}",
                resolved_capture.display()
            ),
        )
    })?;
    Ok(resolved_capture)
}

/// Canonicalize via the longest existing ancestor so disjointness checks never
/// require creating `capture_dir` before validation succeeds.
fn resolve_path(path: &Path) -> std::io::Result<PathBuf> {
    let absolute = std::path::absolute(path)?;
    let mut ancestor = absolute.as_path();
    let mut missing = Vec::new();
    while !ancestor.exists() {
        let Some(name) = ancestor.file_name() else {
            break;
        };
        missing.push(name);
        let Some(parent) = ancestor.parent() else {
            break;
        };
        ancestor = parent;
    }
    let mut resolved = ancestor
        .canonicalize()
        .unwrap_or_else(|_| ancestor.to_path_buf());
    for part in missing.into_iter().rev() {
        resolved.push(part);
    }
    Ok(resolved)
}

/// Classifies a completed poll using only the **final** captured attempt for each
/// logical `(name, key)` input, so a retried-and-succeeded auth refresh counts as
/// a normal success (or empty) rather than degraded.
pub fn classify_success(
    empty: bool,
    responses: &[CapturedResponse],
) -> (AttemptOutcome, Option<String>, Option<FailureStage>) {
    if responses
        .iter()
        .any(|response| !matches!(response.outcome, ResponseOutcome::Body(_)))
    {
        let final_by_input: BTreeMap<_, _> = responses
            .iter()
            .map(|response| ((&response.name, &response.key), &response.outcome))
            .collect();
        let mut fetch_failure = None;
        for ((name, _), outcome) in final_by_input {
            match outcome {
                ResponseOutcome::Body(_) => {}
                ResponseOutcome::Malformed(_) => {
                    return (
                        AttemptOutcome::Degraded,
                        Some(name.clone()),
                        Some(FailureStage::Decode),
                    );
                }
                _ => {
                    fetch_failure.get_or_insert(name);
                }
            }
        }
        if let Some(name) = fetch_failure {
            return (
                AttemptOutcome::Degraded,
                Some(name.clone()),
                Some(FailureStage::Fetch),
            );
        }
    }
    if empty {
        (AttemptOutcome::Empty, None, None)
    } else {
        (AttemptOutcome::Success, None, None)
    }
}

pub fn should_retain(mode: CaptureMode, record: &AttemptRecord) -> bool {
    match mode {
        CaptureMode::Off => false,
        CaptureMode::All => true,
        CaptureMode::Failures => {
            matches!(
                record.outcome,
                AttemptOutcome::Failed | AttemptOutcome::Degraded | AttemptOutcome::Cancelled
            ) || record.activates_static()
        }
    }
}

pub fn sealing_headroom(max_bytes: u64) -> u64 {
    SEALING_HEADROOM_CAP.min(max_bytes / 10)
}
