use std::{
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicI64, AtomicU8, AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

use chrono::{DateTime, Utc};
use tokio::sync::oneshot;
use uuid::Uuid;

use super::{
    format::{
        AttemptOutcome, AttemptRecord, FailureStage, GapReason, PayloadRef, Record, StreamKind,
        next_capture_at,
    },
    policy::{
        CaptureConfig, CaptureMode, CaptureStateReason, MAX_QUEUE_EVENTS, REALTIME_MAX_QUEUE_BYTES,
        STATIC_MAX_QUEUE_BYTES, classify_success, should_retain,
    },
    spool::{BudgetExhausted, Spool, SpoolLockConflict},
};
use crate::{
    integrations::provider::{Capture, CaptureBudget, CapturedResponses, Inputs},
    source::Source,
};

pub struct CaptureTelemetry {
    mode: CaptureMode,
    reason: AtomicU8,
    last_event_micros: AtomicI64,
    realtime_budget: Arc<CaptureBudget>,
    static_budget: Arc<CaptureBudget>,
    disk_remaining_bytes: AtomicU64,
    seal_backlog: AtomicU64,
}

impl CaptureTelemetry {
    fn new(mode: CaptureMode, reason: CaptureStateReason) -> Self {
        Self {
            mode,
            reason: AtomicU8::new(reason as u8),
            last_event_micros: AtomicI64::new(0),
            realtime_budget: Arc::new(CaptureBudget::new(REALTIME_MAX_QUEUE_BYTES)),
            static_budget: Arc::new(CaptureBudget::new(STATIC_MAX_QUEUE_BYTES)),
            disk_remaining_bytes: AtomicU64::new(0),
            seal_backlog: AtomicU64::new(0),
        }
    }

    pub fn mode(&self) -> CaptureMode {
        self.mode
    }

    pub fn is_active(&self) -> bool {
        self.reason() == CaptureStateReason::Active
    }

    pub fn reason(&self) -> CaptureStateReason {
        match self.reason.load(Ordering::Acquire) {
            0 => CaptureStateReason::Off,
            1 => CaptureStateReason::Active,
            2 => CaptureStateReason::InvalidConfig,
            3 => CaptureStateReason::StorageUnavailable,
            4 => CaptureStateReason::LockConflict,
            5 => CaptureStateReason::BudgetExhausted,
            _ => CaptureStateReason::WriterFault,
        }
    }

    fn set_disabled(&self, reason: CaptureStateReason) {
        self.reason.store(reason as u8, Ordering::Release);
    }

    pub fn last_event_at(&self) -> Option<DateTime<Utc>> {
        let micros = self.last_event_micros.load(Ordering::Relaxed);
        (micros > 0)
            .then(|| DateTime::from_timestamp_micros(micros))
            .flatten()
    }

    pub fn queue_bytes(&self) -> u64 {
        self.realtime_budget.used() + self.static_budget.used()
    }

    pub fn disk_remaining_bytes(&self) -> u64 {
        self.disk_remaining_bytes.load(Ordering::Relaxed)
    }

    pub fn seal_backlog(&self) -> u64 {
        self.seal_backlog.load(Ordering::Relaxed)
    }
}

enum WriterCommand {
    Attempt(Box<QueuedAttempt>),
    CheckBinding {
        source: Source,
        revision_id: Uuid,
        respond_to: oneshot::Sender<bool>,
    },
}

struct QueuedAttempt {
    source: Source,
    record: AttemptRecord,
    capture: Arc<CapturedResponses>,
    static_activate: Option<(DateTime<Utc>, DateTime<Utc>)>,
    gap: Option<(DateTime<Utc>, PendingGap)>,
}

#[derive(Clone, Copy)]
struct PendingGap {
    kind: Option<StreamKind>,
    dropped_events: u64,
    dropped_bytes: u64,
    reason: GapReason,
}

impl PendingGap {
    fn record(self, at: DateTime<Utc>) -> Record {
        Record::Gap {
            kind: self.kind,
            at,
            dropped_events: self.dropped_events,
            dropped_bytes: self.dropped_bytes,
            reason: self.reason,
        }
    }
}

#[derive(Default)]
struct SourceQueue {
    last_at: Option<DateTime<Utc>>,
    gap: Option<PendingGap>,
}

impl SourceQueue {
    fn record_drop(&mut self, kind: StreamKind, bytes: u64, reason: GapReason) {
        let gap = self.gap.get_or_insert(PendingGap {
            kind: Some(kind),
            dropped_events: 0,
            dropped_bytes: 0,
            reason,
        });
        if gap.kind != Some(kind) {
            gap.kind = None;
        }
        gap.dropped_events += 1;
        gap.dropped_bytes += bytes;
    }
}

struct WriterQueue {
    sender: Option<mpsc::SyncSender<WriterCommand>>,
    sources: [SourceQueue; Source::ALL.len()],
    done: Option<oneshot::Receiver<()>>,
}

impl WriterQueue {
    /// Assign times under the same lock as queue admission so FIFO order is also time order.
    fn submit(&mut self, mut attempt: QueuedAttempt, now: DateTime<Utc>) -> bool {
        let Some(sender) = &self.sender else {
            return false;
        };
        let state = &mut self.sources[attempt.source.index()];
        let at = next_capture_at(state.last_at, now);
        attempt.gap = state.gap.map(|gap| (at, gap));
        let captured_at = if attempt.gap.is_some() {
            next_capture_at(Some(at), now)
        } else {
            at
        };
        attempt.record.captured_at = captured_at;
        match sender.try_send(WriterCommand::Attempt(Box::new(attempt))) {
            Ok(()) => {
                state.last_at = Some(captured_at);
                state.gap = None;
                false
            }
            Err(mpsc::TrySendError::Full(WriterCommand::Attempt(attempt))) => {
                state.record_drop(
                    attempt.record.kind,
                    attempt.capture.bytes(),
                    GapReason::QueueOverflow,
                );
                true
            }
            Err(_) => false,
        }
    }
}

struct ActiveRuntime {
    session_id: Uuid,
    queue: Mutex<WriterQueue>,
    telemetry: Arc<CaptureTelemetry>,
}

#[derive(Clone)]
pub struct CaptureRuntime {
    active: Option<Arc<ActiveRuntime>>,
    telemetry: Arc<CaptureTelemetry>,
}

impl CaptureRuntime {
    pub fn disabled() -> Self {
        Self {
            active: None,
            telemetry: Arc::new(CaptureTelemetry::new(
                CaptureMode::Off,
                CaptureStateReason::Off,
            )),
        }
    }

    pub fn start(config_result: Result<CaptureConfig, (CaptureStateReason, String)>) -> Self {
        let config = match config_result {
            Ok(config) => config,
            Err((reason, message)) => {
                tracing::error!(
                    name: "trainstatus.capture.disabled",
                    reason = reason.as_str(),
                    error = %message,
                    "capture disabled by invalid configuration or unavailable storage"
                );
                return Self {
                    active: None,
                    telemetry: Arc::new(CaptureTelemetry::new(CaptureMode::Off, reason)),
                };
            }
        };
        if config.mode == CaptureMode::Off {
            return Self::disabled();
        }
        let dir = config
            .dir
            .clone()
            .expect("enabled capture config requires a directory");
        let mut spool = match Spool::open(&dir, config.max_bytes) {
            Ok(spool) => spool,
            Err(error) => {
                let reason = if error.downcast_ref::<SpoolLockConflict>().is_some() {
                    CaptureStateReason::LockConflict
                } else {
                    CaptureStateReason::StorageUnavailable
                };
                tracing::error!(
                    name: "trainstatus.capture.disabled",
                    mode = config.mode.as_str(),
                    reason = reason.as_str(),
                    error = %format_args!("{error:#}"),
                    "capture disabled because spool could not be opened"
                );
                return Self {
                    active: None,
                    telemetry: Arc::new(CaptureTelemetry::new(config.mode, reason)),
                };
            }
        };

        let session_id = Uuid::now_v7();
        let started_at = Utc::now();
        for source in Source::ALL {
            let unclean_previous = spool.had_unclean_previous(source);
            if unclean_previous {
                tracing::warn!(
                    name: "trainstatus.capture.unclean_previous_session",
                    { trainstatus.source = source.as_str() },
                    "previous capture session did not close cleanly"
                );
            }
            if let Err(error) = spool.append(
                source,
                Record::SessionStarted {
                    id: session_id,
                    at: next_capture_at(spool.last_at(source), started_at),
                    mode: config.mode,
                    unclean_previous,
                },
            ) {
                let reason = if error.downcast_ref::<BudgetExhausted>().is_some() {
                    CaptureStateReason::BudgetExhausted
                } else {
                    CaptureStateReason::WriterFault
                };
                tracing::error!(
                    name: "trainstatus.capture.disabled",
                    mode = config.mode.as_str(),
                    reason = reason.as_str(),
                    error = %format_args!("{error:#}"),
                    "capture disabled while starting session"
                );
                return Self {
                    active: None,
                    telemetry: Arc::new(CaptureTelemetry::new(config.mode, reason)),
                };
            }
        }

        let telemetry = Arc::new(CaptureTelemetry::new(
            config.mode,
            CaptureStateReason::Active,
        ));
        telemetry
            .disk_remaining_bytes
            .store(spool.remaining_bytes(), Ordering::Relaxed);
        telemetry
            .seal_backlog
            .store(spool.seal_backlog(), Ordering::Relaxed);

        let (sender, receiver) = mpsc::sync_channel::<WriterCommand>(MAX_QUEUE_EVENTS);
        let (done_tx, done_rx) = oneshot::channel();
        let active = Arc::new(ActiveRuntime {
            session_id,
            queue: Mutex::new(WriterQueue {
                sender: Some(sender),
                sources: Source::ALL.map(|source| SourceQueue {
                    last_at: spool.last_at(source),
                    gap: None,
                }),
                done: Some(done_rx),
            }),
            telemetry: telemetry.clone(),
        });
        let writer_active = Arc::downgrade(&active);
        let writer_telemetry = telemetry.clone();
        let spawned = thread::Builder::new()
            .name("capture-writer".into())
            .spawn(move || {
                if let Err(error) = writer_loop(
                    &mut spool,
                    receiver,
                    writer_active,
                    &writer_telemetry,
                    session_id,
                ) {
                    let budget_exhausted = error.is::<BudgetExhausted>()
                        || error
                            .downcast_ref::<std::io::Error>()
                            .and_then(std::io::Error::get_ref)
                            .is_some_and(|cause| cause.is::<BudgetExhausted>());
                    let reason = if budget_exhausted {
                        CaptureStateReason::BudgetExhausted
                    } else {
                        CaptureStateReason::WriterFault
                    };
                    writer_telemetry.set_disabled(reason);
                    tracing::error!(
                        name: "trainstatus.capture.disabled",
                        reason = reason.as_str(),
                        error = %format_args!("{error:#}"),
                        "capture writer stopped after error; production ingestion continues"
                    );
                }
                drop(spool);
                let _ = done_tx.send(());
            });
        match spawned {
            Ok(_) => {
                tracing::info!(
                    name: "trainstatus.capture.started",
                    mode = config.mode.as_str(),
                    dir = %dir.display(),
                    "integrated provider capture active"
                );
                Self {
                    active: Some(active),
                    telemetry,
                }
            }
            Err(error) => {
                tracing::error!(
                    name: "trainstatus.capture.disabled",
                    mode = config.mode.as_str(),
                    reason = CaptureStateReason::WriterFault.as_str(),
                    error = %error,
                    "failed to spawn capture writer thread"
                );
                telemetry.set_disabled(CaptureStateReason::WriterFault);
                Self {
                    active: None,
                    telemetry,
                }
            }
        }
    }

    pub fn telemetry(&self) -> Arc<CaptureTelemetry> {
        self.telemetry.clone()
    }

    pub fn is_active(&self) -> bool {
        self.active.is_some() && self.telemetry.is_active()
    }

    pub fn begin_attempt(
        &self,
        source: Source,
        kind: StreamKind,
        static_revision_id: Option<Uuid>,
    ) -> AttemptHandle {
        self.begin(source, kind, static_revision_id, |active| {
            let budget = if kind == StreamKind::Static {
                &active.telemetry.static_budget
            } else {
                &active.telemetry.realtime_budget
            };
            AttemptPayload::Provider(Capture::bounded(budget.clone()))
        })
    }

    pub fn begin_retry_attempt(
        &self,
        source: Source,
        revision_id: Uuid,
        recovery: Option<RecoveryPayload>,
    ) -> AttemptHandle {
        match recovery {
            Some(recovery) => self.begin(source, StreamKind::Realtime, Some(revision_id), |_| {
                AttemptPayload::Retry(recovery)
            }),
            None => AttemptHandle(None),
        }
    }

    fn begin(
        &self,
        source: Source,
        kind: StreamKind,
        static_revision_id: Option<Uuid>,
        payload: impl FnOnce(&ActiveRuntime) -> AttemptPayload,
    ) -> AttemptHandle {
        AttemptHandle(
            self.active
                .as_ref()
                .filter(|_| self.telemetry.is_active())
                .map(|active| {
                    let payload = payload(active);
                    let retry_of = match &payload {
                        AttemptPayload::Retry(recovery) => Some(recovery.initial_event_id),
                        AttemptPayload::Provider(_) => None,
                    };
                    let now = Utc::now();
                    Attempt {
                        active: active.clone(),
                        source,
                        payload,
                        record: AttemptRecord {
                            event_id: Uuid::now_v7(),
                            session_id: active.session_id,
                            mode: active.telemetry.mode(),
                            kind,
                            started_at: now,
                            completed_at: now,
                            captured_at: now,
                            outcome: AttemptOutcome::Cancelled,
                            failure_stage: None,
                            failed_input: None,
                            static_revision_id,
                            static_binding: None,
                            baseline_missing: false,
                            retry_of,
                            payload: PayloadRef::Inline(Vec::new()),
                        },
                    }
                }),
        )
    }

    pub async fn reconnect_restored(&self, source: Source, revision_id: Uuid) -> bool {
        let Some(active) = self.active.as_ref().filter(|_| self.telemetry.is_active()) else {
            return true;
        };
        let (tx, rx) = oneshot::channel();
        let sent = active
            .queue
            .lock()
            .unwrap()
            .sender
            .as_ref()
            .is_some_and(|sender| {
                sender
                    .try_send(WriterCommand::CheckBinding {
                        source,
                        revision_id,
                        respond_to: tx,
                    })
                    .is_ok()
            });
        if !sent {
            return false;
        }
        rx.await.unwrap_or(false)
    }

    pub async fn shutdown(&self, timeout: Duration) {
        let Some(active) = self.active.as_ref() else {
            return;
        };
        let done = {
            let mut queue = active.queue.lock().unwrap();
            queue.sender.take();
            queue.done.take()
        };
        if let Some(done) = done {
            let _ = tokio::time::timeout(timeout, done).await;
        }
    }
}

pub struct RecoveryPayload {
    initial_event_id: Uuid,
    responses: Arc<CapturedResponses>,
}

pub struct AttemptHandle(Option<Attempt>);

enum AttemptPayload {
    Provider(Capture),
    Retry(RecoveryPayload),
}

struct Attempt {
    active: Arc<ActiveRuntime>,
    source: Source,
    record: AttemptRecord,
    payload: AttemptPayload,
}

impl AttemptHandle {
    pub fn inputs(&self) -> Inputs<'_> {
        match self.0.as_ref().map(|attempt| &attempt.payload) {
            Some(AttemptPayload::Provider(capture)) => Inputs::Record(capture),
            _ => Inputs::Live,
        }
    }

    pub fn finish_success(mut self, empty: bool) {
        if let Some(attempt) = self.0.take() {
            let outcome = if empty {
                AttemptOutcome::Empty
            } else {
                AttemptOutcome::Success
            };
            attempt.finish(outcome, None, None, false);
        }
    }

    pub fn finish_static_success(
        mut self,
        revision_id: Uuid,
        imported_at: DateTime<Utc>,
        expanded_at: DateTime<Utc>,
    ) {
        if let Some(mut attempt) = self.0.take() {
            attempt.record.static_revision_id = Some(revision_id);
            attempt.finish(
                AttemptOutcome::Success,
                None,
                Some((imported_at, expanded_at)),
                false,
            );
        }
    }

    pub fn finish_err(mut self, stage: Option<FailureStage>) {
        if let Some(attempt) = self.0.take() {
            attempt.finish(AttemptOutcome::Failed, stage, None, false);
        }
    }

    pub fn finish_static_recovery_initial(mut self) -> Option<RecoveryPayload> {
        self.0.take()?.finish(
            AttemptOutcome::Failed,
            Some(FailureStage::Validate),
            None,
            true,
        )
    }
}

impl Drop for AttemptHandle {
    fn drop(&mut self) {
        if let Some(attempt) = self.0.take() {
            attempt.finish(AttemptOutcome::Cancelled, None, None, false);
        }
    }
}

impl Attempt {
    fn finish(
        self,
        outcome: AttemptOutcome,
        stage: Option<FailureStage>,
        static_activate: Option<(DateTime<Utc>, DateTime<Utc>)>,
        keep_for_retry: bool,
    ) -> Option<RecoveryPayload> {
        let Attempt {
            active,
            source,
            mut record,
            payload,
        } = self;
        record.completed_at = Utc::now();
        record.outcome = outcome;
        let capture = match payload {
            AttemptPayload::Provider(capture) => {
                if outcome == AttemptOutcome::Failed
                    && let Some((decode, input)) = capture.failure_hint()
                {
                    record.failed_input = Some(input);
                    record.failure_stage = Some(if decode {
                        FailureStage::Decode
                    } else {
                        FailureStage::Fetch
                    });
                }
                match capture.finish() {
                    Ok(responses) => Arc::new(responses),
                    Err(bytes) => {
                        active.queue.lock().unwrap().sources[source.index()].record_drop(
                            record.kind,
                            bytes,
                            GapReason::ByteBudgetExceeded,
                        );
                        if let Some(metrics) = crate::telemetry::metrics::metrics() {
                            metrics.record_capture_drop(
                                source,
                                GapReason::ByteBudgetExceeded,
                                bytes,
                            );
                        }
                        return None;
                    }
                }
            }
            AttemptPayload::Retry(recovery) => recovery.responses,
        };
        match outcome {
            AttemptOutcome::Failed => {
                let stage = stage
                    .or(record.failure_stage)
                    .unwrap_or(FailureStage::Normalize);
                record.failure_stage = Some(stage);
                if let Some(metrics) = crate::telemetry::metrics::metrics() {
                    metrics.record_capture_failure(source, record.kind, stage);
                }
            }
            AttemptOutcome::Success | AttemptOutcome::Empty if static_activate.is_none() => {
                (record.outcome, record.failed_input) =
                    classify_success(outcome == AttemptOutcome::Empty, &capture.responses);
                if record.outcome == AttemptOutcome::Degraded {
                    record.failure_stage = Some(FailureStage::Fetch);
                }
            }
            _ => {}
        }
        let recovery = (keep_for_retry && !capture.responses.is_empty()).then(|| RecoveryPayload {
            initial_event_id: record.event_id,
            responses: capture.clone(),
        });
        if active.telemetry.is_active() && should_retain(record.mode, &record) {
            let bytes = capture.bytes();
            let mut queue = active.queue.lock().unwrap();
            let full = queue.submit(
                QueuedAttempt {
                    source,
                    record,
                    capture,
                    static_activate,
                    gap: None,
                },
                Utc::now(),
            );
            drop(queue);
            if full && let Some(metrics) = crate::telemetry::metrics::metrics() {
                metrics.record_capture_drop(source, GapReason::QueueOverflow, bytes);
            }
        }
        recovery
    }
}

fn writer_loop(
    spool: &mut Spool,
    receiver: mpsc::Receiver<WriterCommand>,
    active: Weak<ActiveRuntime>,
    telemetry: &CaptureTelemetry,
    session_id: Uuid,
) -> anyhow::Result<()> {
    while let Ok(command) = receiver.recv() {
        match command {
            WriterCommand::Attempt(attempt) => {
                let QueuedAttempt {
                    source,
                    mut record,
                    mut capture,
                    static_activate,
                    gap,
                } = *attempt;
                if let Some((at, gap)) = gap {
                    spool.append(source, gap.record(at))?;
                }
                if let Some((imported_at, expanded_at)) = static_activate {
                    let revision_id = record.static_revision_id.expect("static revision");
                    record.static_binding = Some(spool.register_static_at(
                        source,
                        revision_id,
                        imported_at,
                        expanded_at,
                        record.captured_at,
                        &capture.responses,
                    )?);
                } else if record.retry_of.is_some()
                    || !matches!(
                        record.outcome,
                        AttemptOutcome::Success | AttemptOutcome::Empty
                    )
                {
                    if !capture.responses.is_empty() {
                        record.payload =
                            PayloadRef::Blob(spool.stage_payload(source, &capture.responses)?);
                    }
                } else {
                    let capture =
                        Arc::get_mut(&mut capture).expect("ordinary poll owns its responses");
                    record.payload = PayloadRef::Inline(std::mem::take(&mut capture.responses));
                }
                let at = record.event_at();
                spool.append(source, Record::Attempt(record))?;
                telemetry
                    .last_event_micros
                    .fetch_max(at.timestamp_micros(), Ordering::Relaxed);
                telemetry
                    .disk_remaining_bytes
                    .store(spool.remaining_bytes(), Ordering::Relaxed);
                telemetry
                    .seal_backlog
                    .store(spool.seal_backlog(), Ordering::Relaxed);
            }
            WriterCommand::CheckBinding {
                source,
                revision_id,
                respond_to,
            } => {
                let _ = respond_to.send(spool.verified_binding(source, revision_id)?.is_some());
            }
        }
    }
    // A graceful shutdown can drain a final gap even if no further attempt arrived.
    let Some(active) = active.upgrade() else {
        return spool.flush_and_close_fast();
    };
    let gaps = {
        let mut queue = active.queue.lock().unwrap();
        Source::ALL.map(|source| queue.sources[source.index()].gap.take())
    };
    let now = Utc::now();
    for (source, gap) in Source::ALL.into_iter().zip(gaps) {
        if let Some(gap) = gap {
            spool.append(
                source,
                gap.record(next_capture_at(spool.last_at(source), now)),
            )?;
        }
        let at = next_capture_at(spool.last_at(source), now);
        spool.append(source, Record::SessionEnded { id: session_id, at })?;
    }
    spool.flush_and_close_fast()
}

#[cfg(test)]
#[path = "tests/runtime.rs"]
mod tests;
