//! Ordered provider inputs (`v3` spool), independent of the store that consumes them.
use std::{path::Path, sync::Arc};

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};

use crate::{
    alerts::types::AlertCollection,
    integrations::provider::{Inputs, ResponseOutcome},
    network::{dataset::NetworkDataset, index::NetworkRevision},
    operations::source::CollectedSnapshot,
    recording::{
        format::{AttemptOutcome, AttemptRecord, SPOOL_VERSION_DIR, StaticBinding, StreamKind},
        spool::{self, PollReader},
    },
    source::Source,
    sources,
    utils::clock::Clock,
};

struct Input {
    source: Source,
    reader: PollReader,
    next: Option<AttemptRecord>,
    active_static_at: Option<DateTime<Utc>>,
}

pub struct Workload {
    inputs: Vec<Input>,
}

pub struct RecordedPoll {
    pub source: Source,
    pub attempt: AttemptRecord,
    pub static_update: Option<StaticBinding>,
}

pub enum Decoded {
    Realtime(CollectedSnapshot),
    Alerts(AlertCollection),
    StaticCandidate(NetworkDataset),
    Failed,
    Cancelled,
    MissingStatic,
    Rejected(anyhow::Error),
    InsufficientContext,
    NoChange,
}

impl Workload {
    pub fn open(
        root: &Path,
        sources: &[Source],
        start: Option<DateTime<Utc>>,
        end: Option<DateTime<Utc>>,
    ) -> Result<Self> {
        ensure!(
            root.join(SPOOL_VERSION_DIR).is_dir(),
            "recording spool ({SPOOL_VERSION_DIR}) is missing"
        );
        let mut inputs = Vec::new();
        for &source in sources {
            let reader = PollReader::open(root, source, start, end)?;
            inputs.push(Input {
                source,
                reader,
                next: None,
                active_static_at: None,
            });
        }
        Ok(Self { inputs })
    }

    pub fn next_poll(&mut self) -> Result<Option<RecordedPoll>> {
        for input in &mut self.inputs {
            if input.next.is_none() {
                input.next = input.reader.next_attempt()?;
            }
        }
        let Some(input) = self
            .inputs
            .iter_mut()
            .filter(|input| input.next.is_some())
            .min_by_key(|input| {
                let next = input.next.as_ref().unwrap();
                (next.event_at(), input.source.index())
            })
        else {
            return Ok(None);
        };
        let attempt = input.next.take().unwrap();
        let mut static_update = None;
        if matches!(
            attempt.outcome,
            AttemptOutcome::Success | AttemptOutcome::Empty | AttemptOutcome::Degraded
        ) {
            let refreshing = attempt.kind == StreamKind::Static;
            ensure!(
                !refreshing || attempt.static_binding.is_some(),
                "successful static poll lacks a binding"
            );
            if let Some(binding) = &attempt.static_binding
                && (refreshing
                    || input
                        .active_static_at
                        .is_none_or(|active_at| binding.activated_at > active_at))
            {
                input.active_static_at = Some(binding.activated_at);
                static_update = Some(binding.clone());
            }
        }
        Ok(Some(RecordedPoll {
            source: input.source,
            attempt,
            static_update,
        }))
    }
}

impl RecordedPoll {
    /// Publish any static update before supplying the revision: NJT matches against its schedule.
    pub async fn decode(
        &self,
        root: &Path,
        revision: Option<Arc<NetworkRevision>>,
        clock: &Clock,
        is_retry: bool,
    ) -> Result<Decoded> {
        match self.attempt.outcome {
            AttemptOutcome::Failed if !is_retry => return Ok(Decoded::Failed),
            AttemptOutcome::Cancelled => return Ok(Decoded::Cancelled),
            AttemptOutcome::Failed
            | AttemptOutcome::Success
            | AttemptOutcome::Empty
            | AttemptOutcome::Degraded => {}
        }
        if self.attempt.kind == StreamKind::Static && !is_retry {
            return Ok(Decoded::NoChange);
        }
        let responses = spool::read_attempt_responses(root, self.source, &self.attempt)?;
        if is_retry
            && !responses.iter().any(|r| {
                matches!(
                    r.outcome,
                    ResponseOutcome::Body(_) | ResponseOutcome::Malformed(_)
                )
            })
        {
            return Ok(Decoded::InsufficientContext);
        }
        let provider = Inputs::Replay(&responses);
        match self.attempt.kind {
            StreamKind::Static => {
                match sources::static_adapter(self.source)
                    .collect(provider, clock)
                    .await
                {
                    Ok(dataset) => Ok(Decoded::StaticCandidate(dataset)),
                    Err(error) => Ok(Decoded::Rejected(error)),
                }
            }
            StreamKind::Alerts => {
                let alerts = sources::alerts_adapter(self.source)
                    .collect(provider, clock)
                    .await;
                Ok(match alerts {
                    Ok(Some(alerts)) => Decoded::Alerts(alerts),
                    Ok(None) => Decoded::NoChange,
                    Err(error) => Decoded::Rejected(error),
                })
            }
            StreamKind::Realtime
                if is_retry && (revision.is_none() || self.attempt.baseline_missing) =>
            {
                Ok(Decoded::InsufficientContext)
            }
            StreamKind::Realtime if revision.is_none() || self.attempt.baseline_missing => {
                Ok(Decoded::MissingStatic)
            }
            StreamKind::Realtime => {
                let revision = revision.context("static import did not publish a revision")?;
                let snapshot = sources::realtime_adapter(self.source)
                    .collect(provider, revision.clone())
                    .await;
                let mut snapshot = match snapshot {
                    Ok(snapshot) => snapshot,
                    Err(error) => return Ok(Decoded::Rejected(error)),
                };
                snapshot.network_revision = Some(revision);
                Ok(Decoded::Realtime(snapshot))
            }
        }
    }
}

pub async fn decode_static(
    root: &Path,
    source: Source,
    binding: &StaticBinding,
) -> Result<NetworkDataset> {
    let root = root.to_owned();
    let digest_owned = binding.blob_digest.clone();
    let responses =
        tokio::task::spawn_blocking(move || spool::load_static_blob(&root, source, &digest_owned))
            .await??;
    let clock = Clock::Recorded(Arc::new(std::sync::Mutex::new(binding.expanded_at)));
    sources::static_adapter(source)
        .collect(Inputs::Replay(&responses), &clock)
        .await
        .with_context(|| format!("decode {source} static blob {}", binding.blob_digest))
}
