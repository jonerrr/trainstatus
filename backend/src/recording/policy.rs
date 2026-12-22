use std::{
    collections::BTreeMap,
    env,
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

#[derive(Debug, Clone)]
pub struct CaptureConfig {
    pub mode: CaptureMode,
    pub dir: Option<PathBuf>,
    pub max_bytes: u64,
}

impl CaptureConfig {
    pub fn disabled() -> Self {
        Self {
            mode: CaptureMode::Off,
            dir: None,
            max_bytes: DEFAULT_MAX_GIB * 1024 * 1024 * 1024,
        }
    }

    pub fn from_env(data_dir: &Path) -> Result<Self, (CaptureStateReason, String)> {
        let mode_raw = env::var("TRAINSTATUS_CAPTURE_MODE").unwrap_or_else(|_| "off".into());
        let mode = CaptureMode::from_str(&mode_raw)
            .map_err(|msg| (CaptureStateReason::InvalidConfig, msg))?;
        if mode == CaptureMode::Off {
            return Ok(Self::disabled());
        }
        let dir_raw = env::var_os("TRAINSTATUS_CAPTURE_DIR").ok_or_else(|| {
            (
                CaptureStateReason::InvalidConfig,
                "TRAINSTATUS_CAPTURE_DIR must be set when capture mode is enabled".into(),
            )
        })?;
        let dir = PathBuf::from(dir_raw);
        if dir.as_os_str().is_empty() {
            return Err((
                CaptureStateReason::InvalidConfig,
                "TRAINSTATUS_CAPTURE_DIR must not be empty".into(),
            ));
        }
        let max_gib = match env::var("TRAINSTATUS_CAPTURE_MAX_GIB") {
            Ok(raw) => raw.parse::<u64>().map_err(|_| {
                (
                    CaptureStateReason::InvalidConfig,
                    format!("invalid TRAINSTATUS_CAPTURE_MAX_GIB `{raw}`"),
                )
            })?,
            Err(_) => DEFAULT_MAX_GIB,
        };
        let max_bytes = max_gib
            .checked_mul(1024 * 1024 * 1024)
            .filter(|&bytes| bytes > 0)
            .ok_or_else(|| {
                (
                    CaptureStateReason::InvalidConfig,
                    "TRAINSTATUS_CAPTURE_MAX_GIB must be a positive integer".into(),
                )
            })?;
        let dir = validate_disjoint_dir(&dir, data_dir)?;
        Ok(Self {
            mode,
            dir: Some(dir),
            max_bytes,
        })
    }
}

pub fn validate_disjoint_dir(
    capture_dir: &Path,
    data_dir: &Path,
) -> Result<PathBuf, (CaptureStateReason, String)> {
    let resolved_data = resolve_path(data_dir).map_err(|err| {
        (
            CaptureStateReason::InvalidConfig,
            format!("cannot resolve TRAINSTATUS_DATA_DIR: {err}"),
        )
    })?;
    std::fs::create_dir_all(capture_dir).map_err(|err| {
        (
            CaptureStateReason::StorageUnavailable,
            format!(
                "cannot create capture directory {}: {err}",
                capture_dir.display()
            ),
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
    if resolved_capture.starts_with(&resolved_data) || resolved_data.starts_with(&resolved_capture)
    {
        return Err((
            CaptureStateReason::InvalidConfig,
            format!(
                "TRAINSTATUS_CAPTURE_DIR ({}) and TRAINSTATUS_DATA_DIR ({}) must be disjoint",
                resolved_capture.display(),
                resolved_data.display()
            ),
        ));
    }
    Ok(resolved_capture)
}

fn resolve_path(path: &Path) -> std::io::Result<PathBuf> {
    match path.canonicalize() {
        Ok(canonical) => Ok(canonical),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => std::path::absolute(path),
        Err(error) => Err(error),
    }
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
