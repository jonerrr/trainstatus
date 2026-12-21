//! Offline failure listing and minimal event extraction from a `v3` capture spool.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs::{self, File},
    io::{BufWriter, Write},
    path::Path,
};

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use serde::Serialize;
use uuid::Uuid;

use super::Staging;

use crate::{
    integrations::provider::{CapturedResponse, ResponseOutcome},
    recording::{
        format::{
            AttemptOutcome, AttemptRecord, FailureStage, PayloadRef, StaticBinding, StreamKind,
        },
        spool::{self, PollReader},
    },
    source::Source,
};

#[derive(Debug, Clone, Serialize)]
pub struct InputSummary {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    pub outcome: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
}

impl From<&CapturedResponse> for InputSummary {
    fn from(response: &CapturedResponse) -> Self {
        let (outcome, status) = match &response.outcome {
            ResponseOutcome::Body(_) => ("body", None),
            ResponseOutcome::Malformed(_) => ("malformed", None),
            ResponseOutcome::Http(code) => ("http", Some(*code)),
            ResponseOutcome::Timeout => ("timeout", None),
            ResponseOutcome::Connect => ("connect", None),
            ResponseOutcome::BodyReadFailed => ("body_read_failed", None),
            ResponseOutcome::RequestFailed => ("request_failed", None),
            ResponseOutcome::Cancelled => ("cancelled", None),
        };
        Self {
            name: response.name.clone(),
            key: response.key.clone(),
            outcome,
            status,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct FailureEntry {
    pub event_id: Uuid,
    pub source: Source,
    pub stream: StreamKind,
    pub outcome: AttemptOutcome,
    pub stage: Option<FailureStage>,
    pub failed_input: Option<String>,
    pub started_at: DateTime<Utc>,
    pub completed_at: DateTime<Utc>,
    pub repeat_count: u64,
    pub retry_of: Option<Uuid>,
    pub available_inputs: Vec<InputSummary>,
    pub has_body_bytes: bool,
    pub static_binding: Option<StaticBinding>,
    pub missing_dependencies: Vec<&'static str>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ExtractedCase {
    pub event_id: Uuid,
    pub source: Source,
    pub stream: StreamKind,
    pub outcome: AttemptOutcome,
    pub stage: Option<FailureStage>,
    pub failed_input: Option<String>,
    pub started_at: DateTime<Utc>,
    pub completed_at: DateTime<Utc>,
    pub clock: DateTime<Utc>,
    pub static_binding: Option<StaticBinding>,
    pub retry_chain: Vec<Uuid>,
    pub available_inputs: Vec<InputSummary>,
    pub missing_dependencies: Vec<&'static str>,
    pub warmup_events: usize,
}

pub fn list_failures(
    root: &Path,
    sources: &[Source],
    from: Option<DateTime<Utc>>,
    to: Option<DateTime<Utc>>,
) -> Result<Vec<FailureEntry>> {
    let mut entries: Vec<FailureEntry> = Vec::new();
    let mut groups: HashMap<_, usize> = HashMap::new();

    for &source in sources {
        let mut reader = PollReader::open(root, source, from, to)?;
        while let Some(attempt) = reader.next_attempt()? {
            if !matches!(
                attempt.outcome,
                AttemptOutcome::Failed | AttemptOutcome::Degraded | AttemptOutcome::Cancelled
            ) {
                continue;
            }
            let (payload_digest, inline_inputs) = match &attempt.payload {
                PayloadRef::Blob(digest) => (Some(digest.clone()), Vec::new()),
                PayloadRef::Inline(responses) => (
                    None,
                    responses
                        .iter()
                        .map(|response| {
                            let input = InputSummary::from(response);
                            (input.name, input.key, input.outcome, input.status)
                        })
                        .collect(),
                ),
            };
            let key = (
                source,
                attempt.kind,
                attempt.outcome.as_str(),
                attempt.failure_stage.map(FailureStage::as_str),
                attempt.failed_input.clone(),
                attempt
                    .static_binding
                    .as_ref()
                    .map(|binding| binding.revision_id),
                payload_digest,
                inline_inputs,
            );
            if let Some(&idx) = groups.get(&key) {
                let entry = &mut entries[idx];
                entry.repeat_count += 1;
                if attempt.completed_at > entry.completed_at {
                    entry.completed_at = attempt.completed_at;
                }
            } else {
                // Compressed payload identity is enough to group repeated failures.
                let responses = spool::read_attempt_responses(root, source, &attempt);
                let (available_inputs, has_body_bytes, missing_dependencies) =
                    inspect_attempt_dependencies(root, source, &attempt, responses.as_deref().ok());
                let idx = entries.len();
                groups.insert(key, idx);
                entries.push(FailureEntry {
                    event_id: attempt.event_id,
                    source,
                    stream: attempt.kind,
                    outcome: attempt.outcome,
                    stage: attempt.failure_stage,
                    failed_input: attempt.failed_input,
                    started_at: attempt.started_at,
                    completed_at: attempt.completed_at,
                    repeat_count: 1,
                    retry_of: attempt.retry_of,
                    available_inputs,
                    has_body_bytes,
                    static_binding: attempt.static_binding,
                    missing_dependencies,
                });
            }
        }
    }
    entries.sort_by_key(|entry| (entry.started_at, entry.source.index(), entry.event_id));
    Ok(entries)
}

pub fn extract_event(
    root: &Path,
    event_id: Uuid,
    output: &Path,
    warmup_from: Option<DateTime<Utc>>,
) -> Result<ExtractedCase> {
    let stage = Staging::new(output)?;
    let mut found = None;
    for source in Source::ALL {
        let mut reader = PollReader::open(root, source, None, None)?;
        let mut events = BTreeMap::new();
        let mut target = None;
        while let Some(attempt) = reader.next_attempt()? {
            events.insert(
                attempt.event_id,
                RetryLink {
                    parent: attempt.retry_of,
                    at: attempt.event_at(),
                },
            );
            if attempt.event_id == event_id {
                target = Some(attempt);
            }
        }
        if let Some(target) = target {
            found = Some((source, target, events));
            break;
        }
    }
    let (source, target, events) =
        found.with_context(|| format!("event {event_id} not found in {}", root.display()))?;
    let retry_chain = build_retry_chain(&events, target.event_id);
    let target_at = target.event_at();

    let responses = spool::read_attempt_responses(root, source, &target);
    let (available_inputs, _has_body, missing_dependencies) =
        inspect_attempt_dependencies(root, source, &target, responses.as_deref().ok());

    let mut file = BufWriter::new(File::create(stage.path.join("responses.cbor"))?);
    ciborium::ser::into_writer(&responses.unwrap_or_default(), &mut file)?;
    file.flush()?;

    if let Some(binding) = &target.static_binding
        && !missing_dependencies.contains(&"static_baseline")
    {
        let src_blob = root
            .join(crate::recording::format::SPOOL_VERSION_DIR)
            .join(source.as_str())
            .join("static")
            .join(format!("{}.cbor.zst", binding.blob_digest));
        let dst_dir = stage.path.join("static");
        fs::create_dir_all(&dst_dir)?;
        fs::copy(
            &src_blob,
            dst_dir.join(format!("{}.cbor.zst", binding.blob_digest)),
        )?;
    }

    let warmup_events = if let Some(from) = warmup_from {
        ensure!(from <= target_at, "--warmup-from must not follow the event");
        let mut reader = PollReader::open(root, source, Some(from), Some(target_at))?;
        let mut writer = BufWriter::new(File::create(stage.path.join("warmup.cbor"))?);
        // An indefinite-length CBOR array keeps the warm-up stream in the case format.
        writer.write_all(&[0x9f])?;
        let mut count = 0;
        while let Some(attempt) = reader.next_attempt()? {
            ciborium::ser::into_writer(&attempt, &mut writer)?;
            count += 1;
        }
        writer.write_all(&[0xff])?;
        writer.flush()?;
        count
    } else {
        0
    };

    let case = ExtractedCase {
        event_id: target.event_id,
        source,
        stream: target.kind,
        outcome: target.outcome,
        stage: target.failure_stage,
        failed_input: target.failed_input.clone(),
        started_at: target.started_at,
        completed_at: target.completed_at,
        clock: target_at,
        static_binding: target.static_binding.clone(),
        retry_chain,
        available_inputs,
        missing_dependencies,
        warmup_events,
    };
    fs::write(
        stage.path.join("case.json"),
        serde_json::to_vec_pretty(&case)?,
    )?;
    stage.install()?;
    Ok(case)
}

fn inspect_attempt_dependencies(
    root: &Path,
    source: Source,
    attempt: &AttemptRecord,
    responses: Option<&[CapturedResponse]>,
) -> (Vec<InputSummary>, bool, Vec<&'static str>) {
    let mut missing = Vec::new();
    let (inputs, has_body_bytes) = match responses {
        Some(responses) => {
            let has_bytes = responses.iter().any(|r| {
                matches!(
                    r.outcome,
                    ResponseOutcome::Body(_) | ResponseOutcome::Malformed(_)
                )
            });
            let summaries = responses.iter().map(InputSummary::from).collect();
            if !has_bytes {
                missing.push("response_bytes");
            }
            (summaries, has_bytes)
        }
        None => {
            missing.push("payload_blob");
            missing.push("response_bytes");
            (Vec::new(), false)
        }
    };
    if attempt.kind == StreamKind::Realtime {
        let baseline_ok = !attempt.baseline_missing
            && attempt
                .static_binding
                .as_ref()
                .is_some_and(|b| spool::load_static_blob(root, source, &b.blob_digest).is_ok());
        if !baseline_ok {
            missing.push("static_baseline");
        }
    } else if let Some(binding) = &attempt.static_binding
        && spool::load_static_blob(root, source, &binding.blob_digest).is_err()
    {
        missing.push("static_baseline");
    }
    (inputs, has_body_bytes, missing)
}

struct RetryLink {
    parent: Option<Uuid>,
    at: DateTime<Utc>,
}

fn build_retry_chain(by_id: &BTreeMap<Uuid, RetryLink>, target_id: Uuid) -> Vec<Uuid> {
    let mut children: HashMap<Uuid, Vec<Uuid>> = HashMap::new();
    for (&id, link) in by_id {
        if let Some(parent) = link.parent {
            children.entry(parent).or_default().push(id);
        }
    }
    let mut root_id = target_id;
    let mut seen = BTreeSet::new();
    while seen.insert(root_id) {
        let Some(record) = by_id.get(&root_id) else {
            break;
        };
        if let Some(parent) = record.parent
            && by_id.contains_key(&parent)
        {
            root_id = parent;
        } else {
            break;
        }
    }
    let mut chain = Vec::new();
    let mut visited = BTreeSet::new();
    let mut stack = vec![root_id];
    while let Some(id) = stack.pop() {
        if !visited.insert(id) {
            continue;
        }
        chain.push(id);
        if let Some(next) = children.get(&id) {
            for &child in next {
                stack.push(child);
            }
        }
    }
    chain.sort_by_key(|id| by_id.get(id).map(|link| link.at).unwrap_or_default());
    chain
}
