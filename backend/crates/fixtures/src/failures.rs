//! Offline failure listing and minimal event extraction from a `v3` capture spool.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs,
    path::Path,
};

use anyhow::{Context, Result, ensure};
use jiff::Timestamp;
use serde::Serialize;
use uuid::Uuid;

use super::Staging;

use backend::{
    integrations::provider::{CapturedResponse, ResponseOutcome},
    recording::{
        format::{
            AttemptOutcome, AttemptRecord, FailureStage, PayloadRef, Record, SPOOL_VERSION_DIR,
            StaticBinding, StreamKind,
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
    pub started_at: Timestamp,
    pub completed_at: Timestamp,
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
    pub started_at: Timestamp,
    pub completed_at: Timestamp,
    pub clock: Timestamp,
    pub static_binding: Option<StaticBinding>,
    pub retry_chain: Vec<Uuid>,
    pub available_inputs: Vec<InputSummary>,
    pub missing_dependencies: Vec<&'static str>,
    pub warmup_events: usize,
}

pub fn list_failures(
    root: &Path,
    sources: &[Source],
    from: Option<Timestamp>,
    to: Option<Timestamp>,
) -> Result<Vec<FailureEntry>> {
    ensure!(
        root.join(SPOOL_VERSION_DIR).is_dir(),
        "{} is not a {SPOOL_VERSION_DIR} recording spool",
        root.display()
    );
    let mut entries: Vec<FailureEntry> = Vec::new();
    let mut groups: HashMap<_, usize> = HashMap::new();
    let mut verified_static: HashMap<(Source, String), bool> = HashMap::new();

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
                    inspect_attempt_dependencies(
                        root,
                        source,
                        &attempt,
                        responses.as_deref().ok(),
                        &mut verified_static,
                    );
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
    warmup_from: Option<Timestamp>,
) -> Result<ExtractedCase> {
    ensure!(
        root.join(SPOOL_VERSION_DIR).is_dir(),
        "{} is not a {SPOOL_VERSION_DIR} recording spool",
        root.display()
    );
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
    let mut verified_static = HashMap::new();
    let (available_inputs, _has_body, missing_dependencies) = inspect_attempt_dependencies(
        root,
        source,
        &target,
        responses.as_deref().ok(),
        &mut verified_static,
    );

    let chain_ids: BTreeSet<Uuid> = retry_chain.iter().copied().collect();
    if let Some(from) = warmup_from {
        ensure!(from <= target_at, "--warmup-from must not follow the event");
    }
    let mut selected: BTreeMap<Uuid, AttemptRecord> = BTreeMap::new();
    let mut warmup_events = 0usize;
    let mut reader = PollReader::open(root, source, None, None)?;
    while let Some(attempt) = reader.next_attempt()? {
        let at = attempt.event_at();
        let in_warmup = warmup_from.is_some_and(|from| at >= from && at < target_at);
        let in_chain = chain_ids.contains(&attempt.event_id);
        if in_warmup && !in_chain {
            warmup_events += 1;
        }
        if in_warmup || in_chain {
            selected.insert(attempt.event_id, attempt);
        }
    }
    selected.entry(target.event_id).or_insert(target);
    let case = {
        let target = selected
            .get(&event_id)
            .expect("target event was included in extracted spool");
        ExtractedCase {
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
        }
    };

    let mut attempts: Vec<AttemptRecord> = selected.into_values().collect();
    attempts.sort_by_key(|attempt| (attempt.event_at(), attempt.event_id));

    let mut static_digests = BTreeSet::new();
    let mut payload_digests = BTreeSet::new();
    for attempt in &attempts {
        if let Some(binding) = &attempt.static_binding {
            static_digests.insert(binding.blob_digest.clone());
        }
        if let PayloadRef::Blob(digest) = &attempt.payload {
            payload_digests.insert(digest.clone());
        }
    }
    for (subdir, digests) in [("static", static_digests), ("payloads", payload_digests)] {
        let src_dir = root
            .join(SPOOL_VERSION_DIR)
            .join(source.as_str())
            .join(subdir);
        let dst_dir = stage
            .path
            .join(SPOOL_VERSION_DIR)
            .join(source.as_str())
            .join(subdir);
        for digest in digests {
            if spool::verify_blob_checksum(root, source, subdir, &digest).is_ok() {
                fs::create_dir_all(&dst_dir)?;
                fs::copy(
                    src_dir.join(format!("{digest}.cbor.zst")),
                    dst_dir.join(format!("{digest}.cbor.zst")),
                )?;
            }
        }
    }

    let records: Vec<Record> = attempts.into_iter().map(Record::Attempt).collect();
    spool::write_sealed_segment(&stage.path, source, &records)?;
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
    verified_static: &mut HashMap<(Source, String), bool>,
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
    let check_static = |digest: &str, cache: &mut HashMap<(Source, String), bool>| -> bool {
        let key = (source, digest.to_owned());
        *cache
            .entry(key)
            .or_insert_with(|| spool::verify_blob_checksum(root, source, "static", digest).is_ok())
    };
    if attempt.kind == StreamKind::Realtime {
        let baseline_ok = !attempt.baseline_missing
            && attempt
                .static_binding
                .as_ref()
                .is_some_and(|b| check_static(&b.blob_digest, verified_static));
        if !baseline_ok {
            missing.push("static_baseline");
        }
    } else if let Some(binding) = &attempt.static_binding
        && !check_static(&binding.blob_digest, verified_static)
    {
        missing.push("static_baseline");
    }
    (inputs, has_body_bytes, missing)
}

struct RetryLink {
    parent: Option<Uuid>,
    at: Timestamp,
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
