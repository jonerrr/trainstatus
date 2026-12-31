use std::{
    collections::VecDeque,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicI64, AtomicU8, AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

use jiff::Timestamp;
use tokio::sync::oneshot;
use uuid::Uuid;

use super::{
    format::{
        AttemptOutcome, AttemptRecord, FailureStage, GapReason, PayloadRef, Record, StaticBinding,
        StreamKind, next_capture_at,
    },
    policy::{
        CaptureConfig, CaptureMode, CaptureStateReason, MAX_QUEUE_EVENTS, REALTIME_MAX_QUEUE_BYTES,
        STATIC_MAX_QUEUE_BYTES, classify_success, should_retain,
    },
    spool::{BudgetExhausted, SYNC_INTERVAL, Spool, SpoolLockConflict},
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

    pub fn last_event_at(&self) -> Option<Timestamp> {
        let micros = self.last_event_micros.load(Ordering::Relaxed);
        (micros > 0)
            .then(|| Timestamp::from_microsecond(micros).ok())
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
    static_activate: Option<(Timestamp, Timestamp)>,
    gap: Option<(Timestamp, PendingGap)>,
}

#[derive(Clone, Copy)]
struct PendingGap {
    kind: Option<StreamKind>,
    dropped_events: u64,
    dropped_bytes: u64,
    reason: GapReason,
}

impl PendingGap {
    fn record(self, at: Timestamp) -> Record {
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
    last_at: Option<Timestamp>,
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

struct StaticJob {
    attempt: Box<QueuedAttempt>,
}

struct StaticReady {
    attempt: Box<QueuedAttempt>,
    digest: anyhow::Result<String>,
}

struct WriterQueue {
    open: bool,
    commands: VecDeque<WriterCommand>,
    static_ready: VecDeque<StaticReady>,
    sources: [SourceQueue; Source::ALL.len()],
    done: Option<oneshot::Receiver<()>>,
}

struct WriterInbox {
    queue: Mutex<WriterQueue>,
    wake: Condvar,
}

const STATIC_QUEUE_HEADROOM: usize = 32;

impl WriterQueue {
    /// Assign times under the same lock as queue admission so FIFO order is also time order.
    fn submit(&mut self, mut attempt: QueuedAttempt, now: Timestamp) -> (bool, bool) {
        if !self.open {
            return (false, false);
        }
        let state = &mut self.sources[attempt.source.index()];
        let limit = if attempt.static_activate.is_some() {
            MAX_QUEUE_EVENTS + STATIC_QUEUE_HEADROOM
        } else {
            MAX_QUEUE_EVENTS
        };
        if self.commands.len() >= limit {
            state.record_drop(
                attempt.record.kind,
                attempt.capture.bytes(),
                GapReason::QueueOverflow,
            );
            return (true, false);
        }
        let at = next_capture_at(state.last_at, now);
        attempt.gap = state.gap.map(|gap| (at, gap));
        let captured_at = if attempt.gap.is_some() {
            next_capture_at(Some(at), now)
        } else {
            at
        };
        attempt.record.captured_at = captured_at;
        self.commands
            .push_back(WriterCommand::Attempt(Box::new(attempt)));
        state.last_at = Some(captured_at);
        state.gap = None;
        (false, true)
    }
}

struct ActiveRuntime {
    session_id: Uuid,
    inbox: Arc<WriterInbox>,
    telemetry: Arc<CaptureTelemetry>,
    writer_handle: Mutex<Option<thread::JoinHandle<()>>>,
}

impl Drop for ActiveRuntime {
    fn drop(&mut self) {
        {
            let mut queue = self.inbox.queue.lock().unwrap();
            queue.open = false;
            self.inbox.wake.notify_all();
        }
        if let Some(handle) = self.writer_handle.get_mut().unwrap().take()
            && handle.thread().id() != thread::current().id()
        {
            let _ = handle.join();
        }
    }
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
        let (mode, dir, max_bytes) = match config_result {
            Ok(CaptureConfig::Disabled) => return Self::disabled(),
            Ok(CaptureConfig::Failures { dir, max_bytes }) => {
                (CaptureMode::Failures, dir, max_bytes)
            }
            Ok(CaptureConfig::All { dir, max_bytes }) => (CaptureMode::All, dir, max_bytes),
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
        let mut spool = match Spool::open(&dir, max_bytes) {
            Ok(spool) => spool,
            Err(error) => {
                let reason = if error.downcast_ref::<SpoolLockConflict>().is_some() {
                    CaptureStateReason::LockConflict
                } else {
                    CaptureStateReason::StorageUnavailable
                };
                tracing::error!(
                    name: "trainstatus.capture.disabled",
                    mode = mode.as_str(),
                    reason = reason.as_str(),
                    error = %format_args!("{error:#}"),
                    "capture disabled because spool could not be opened"
                );
                return Self {
                    active: None,
                    telemetry: Arc::new(CaptureTelemetry::new(mode, reason)),
                };
            }
        };

        let session_id = Uuid::now_v7();
        let started_at = Timestamp::now();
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
                    mode,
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
                    mode = mode.as_str(),
                    reason = reason.as_str(),
                    error = %format_args!("{error:#}"),
                    "capture disabled while starting session"
                );
                return Self {
                    active: None,
                    telemetry: Arc::new(CaptureTelemetry::new(mode, reason)),
                };
            }
        }

        let telemetry = Arc::new(CaptureTelemetry::new(mode, CaptureStateReason::Active));
        telemetry
            .disk_remaining_bytes
            .store(spool.remaining_bytes(), Ordering::Relaxed);
        telemetry
            .seal_backlog
            .store(spool.seal_backlog(), Ordering::Relaxed);

        let (done_tx, done_rx) = oneshot::channel();
        let inbox = Arc::new(WriterInbox {
            queue: Mutex::new(WriterQueue {
                open: true,
                commands: VecDeque::new(),
                static_ready: VecDeque::new(),
                sources: Source::ALL.map(|source| SourceQueue {
                    last_at: spool.last_at(source),
                    gap: None,
                }),
                done: Some(done_rx),
            }),
            wake: Condvar::new(),
        });
        let active = Arc::new(ActiveRuntime {
            session_id,
            inbox: inbox.clone(),
            telemetry: telemetry.clone(),
            writer_handle: Mutex::new(None),
        });
        let writer_telemetry = telemetry.clone();
        let spawned = thread::Builder::new()
            .name("capture-writer".into())
            .spawn(move || {
                let mut static_worker = match StaticStagerWorker::start(&spool, inbox.clone()) {
                    Ok(worker) => worker,
                    Err(error) => {
                        disable_writer(
                            &writer_telemetry,
                            &inbox,
                            CaptureStateReason::WriterFault,
                            &error,
                        );
                        drop(spool);
                        let _ = done_tx.send(());
                        return;
                    }
                };
                if let Err(error) = writer_loop(
                    &mut spool,
                    inbox.clone(),
                    &writer_telemetry,
                    &mut static_worker,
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
                    disable_writer(&writer_telemetry, &inbox, reason, &error);
                }
                static_worker.join();
                drop(spool);
                let _ = done_tx.send(());
            });
        match spawned {
            Ok(handle) => {
                *active.writer_handle.lock().unwrap() = Some(handle);
                tracing::info!(
                    name: "trainstatus.capture.started",
                    mode = mode.as_str(),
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
                    mode = mode.as_str(),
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
                    let now = Timestamp::now();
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
        let sent = {
            let mut queue = active.inbox.queue.lock().unwrap();
            if queue.open && queue.commands.len() < MAX_QUEUE_EVENTS {
                queue.commands.push_back(WriterCommand::CheckBinding {
                    source,
                    revision_id,
                    respond_to: tx,
                });
                active.inbox.wake.notify_one();
                true
            } else {
                false
            }
        };
        if !sent {
            return !self.telemetry.is_active();
        }
        tokio::time::timeout(Duration::from_secs(5), rx)
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or(true)
    }

    pub async fn shutdown(&self, timeout: Duration) {
        let Some(active) = self.active.as_ref() else {
            return;
        };
        let done = {
            let mut queue = active.inbox.queue.lock().unwrap();
            queue.open = false;
            active.inbox.wake.notify_all();
            queue.done.take()
        };
        if let Some(done) = done
            && tokio::time::timeout(timeout, done).await.is_err()
        {
            tracing::warn!(
                name: "trainstatus.capture.shutdown_timeout",
                "capture writer did not finish within shutdown timeout; detaching thread"
            );
            // Dropping the JoinHandle detaches so ActiveRuntime::drop cannot block unboundedly.
            let _ = active.writer_handle.lock().unwrap().take();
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
    pub fn inputs<'a>(&'a self, providers: &'a crate::config::ProviderConfig) -> Inputs<'a> {
        match self.0.as_ref().map(|attempt| &attempt.payload) {
            Some(AttemptPayload::Provider(capture)) => Inputs::Record(providers, capture),
            _ => Inputs::Live(providers),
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
        imported_at: Timestamp,
        expanded_at: Timestamp,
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
        static_activate: Option<(Timestamp, Timestamp)>,
        keep_for_retry: bool,
    ) -> Option<RecoveryPayload> {
        let Attempt {
            active,
            source,
            mut record,
            payload,
        } = self;
        record.completed_at = Timestamp::now();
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
                        if record.mode == CaptureMode::Failures
                            && matches!(outcome, AttemptOutcome::Success | AttemptOutcome::Empty)
                            && static_activate.is_none()
                        {
                            return None;
                        }
                        active.inbox.queue.lock().unwrap().sources[source.index()].record_drop(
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
                (record.outcome, record.failed_input, record.failure_stage) =
                    classify_success(outcome == AttemptOutcome::Empty, &capture.responses);
            }
            _ => {}
        }
        let recovery = (keep_for_retry && !capture.responses.is_empty()).then(|| RecoveryPayload {
            initial_event_id: record.event_id,
            responses: capture.clone(),
        });
        if active.telemetry.is_active() && should_retain(record.mode, &record) {
            let bytes = capture.bytes();
            let (full, admitted) = {
                let mut queue = active.inbox.queue.lock().unwrap();
                queue.submit(
                    QueuedAttempt {
                        source,
                        record,
                        capture,
                        static_activate,
                        gap: None,
                    },
                    Timestamp::now(),
                )
            };
            if admitted {
                active.inbox.wake.notify_one();
            }
            if full && let Some(metrics) = crate::telemetry::metrics::metrics() {
                metrics.record_capture_drop(source, GapReason::QueueOverflow, bytes);
            }
        }
        recovery
    }
}

struct StaticStagerWorker {
    sender: Option<mpsc::Sender<StaticJob>>,
    handle: Option<thread::JoinHandle<()>>,
}

impl StaticStagerWorker {
    fn start(spool: &Spool, inbox: Arc<WriterInbox>) -> anyhow::Result<Self> {
        let stager = spool.blob_stager();
        let (sender, receiver) = mpsc::channel::<StaticJob>();
        let handle = thread::Builder::new()
            .name("capture-static".into())
            .spawn(move || {
                for StaticJob { attempt } in receiver {
                    let digest = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        stager.stage_static(attempt.source, &attempt.capture.responses)
                    }))
                    .unwrap_or_else(|_| Err(anyhow::anyhow!("capture static stager panicked")));
                    let mut queue = inbox.queue.lock().unwrap();
                    queue
                        .static_ready
                        .push_back(StaticReady { attempt, digest });
                    inbox.wake.notify_one();
                }
            })?;
        Ok(Self {
            sender: Some(sender),
            handle: Some(handle),
        })
    }

    fn submit(&self, job: StaticJob) -> anyhow::Result<()> {
        self.sender
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("capture static stager closed"))?
            .send(job)
            .map_err(|_| anyhow::anyhow!("capture static stager stopped early"))
    }

    fn join(&mut self) {
        self.sender.take();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for StaticStagerWorker {
    fn drop(&mut self) {
        self.join();
    }
}

fn disable_writer(
    telemetry: &CaptureTelemetry,
    inbox: &WriterInbox,
    reason: CaptureStateReason,
    error: &anyhow::Error,
) {
    telemetry.set_disabled(reason);
    {
        let mut queue = inbox.queue.lock().unwrap();
        queue.open = false;
        queue.commands.clear();
        queue.static_ready.clear();
    }
    tracing::error!(
        name: "trainstatus.capture.disabled",
        reason = reason.as_str(),
        error = %format_args!("{error:#}"),
        "capture writer stopped after error; production ingestion continues"
    );
}

fn writer_loop(
    spool: &mut Spool,
    inbox: Arc<WriterInbox>,
    telemetry: &CaptureTelemetry,
    static_worker: &mut StaticStagerWorker,
    session_id: Uuid,
) -> anyhow::Result<()> {
    let mut pending_static = [0usize; Source::ALL.len()];
    let mut held: [VecDeque<WriterCommand>; Source::ALL.len()] =
        std::array::from_fn(|_| VecDeque::new());

    enum NextItem {
        Static(StaticReady),
        Command(WriterCommand),
        Shutdown,
    }

    loop {
        let next = {
            let mut queue = inbox.queue.lock().unwrap();
            loop {
                if let Some(ready) = queue.static_ready.pop_front() {
                    break NextItem::Static(ready);
                }
                if let Some(command) = queue.commands.pop_front() {
                    break NextItem::Command(command);
                }
                if !queue.open && pending_static.iter().all(|&count| count == 0) {
                    break NextItem::Shutdown;
                }
                let (returned_queue, timeout) =
                    inbox.wake.wait_timeout(queue, SYNC_INTERVAL).unwrap();
                queue = returned_queue;
                if timeout.timed_out() && queue.static_ready.is_empty() && queue.commands.is_empty()
                {
                    drop(queue);
                    spool.sync_due()?;
                    queue = inbox.queue.lock().unwrap();
                }
            }
        };

        match next {
            NextItem::Static(StaticReady {
                mut attempt,
                digest,
            }) => {
                let source = attempt.source;
                pending_static[source.index()] -= 1;
                let digest = digest?;
                let (imported_at, expanded_at) = attempt
                    .static_activate
                    .take()
                    .expect("static activation metadata");
                let revision_id = attempt.record.static_revision_id.expect("static revision");
                let binding = StaticBinding {
                    revision_id,
                    blob_digest: digest,
                    imported_at,
                    expanded_at,
                    activated_at: attempt.record.captured_at,
                };
                spool.commit_static_binding(source, binding.clone())?;
                attempt.record.static_binding = Some(binding);
                append_attempt(spool, telemetry, *attempt)?;
                while pending_static[source.index()] == 0 {
                    let Some(command) = held[source.index()].pop_front() else {
                        break;
                    };
                    dispatch_command(
                        spool,
                        telemetry,
                        static_worker,
                        &mut pending_static,
                        command,
                    )?;
                }
                spool.sync_due()?;
            }
            NextItem::Command(command) => {
                let source = command_source(&command);
                if pending_static[source.index()] > 0 {
                    let should_drop = held[source.index()].len() >= MAX_QUEUE_EVENTS
                        && matches!(
                            &command,
                            WriterCommand::Attempt(attempt) if attempt.static_activate.is_none()
                        );
                    if should_drop {
                        if let WriterCommand::Attempt(attempt) = command {
                            let bytes = attempt.capture.bytes();
                            let mut queue = inbox.queue.lock().unwrap();
                            let state = &mut queue.sources[source.index()];
                            if let Some((_, gap)) = attempt.gap {
                                match &mut state.gap {
                                    Some(entry) => {
                                        if entry.kind != gap.kind {
                                            entry.kind = None;
                                        }
                                        entry.dropped_events += gap.dropped_events;
                                        entry.dropped_bytes += gap.dropped_bytes;
                                    }
                                    None => state.gap = Some(gap),
                                }
                            }
                            state.record_drop(attempt.record.kind, bytes, GapReason::QueueOverflow);
                            drop(queue);
                            if let Some(metrics) = crate::telemetry::metrics::metrics() {
                                metrics.record_capture_drop(
                                    source,
                                    GapReason::QueueOverflow,
                                    bytes,
                                );
                            }
                        }
                    } else {
                        held[source.index()].push_back(command);
                    }
                } else {
                    dispatch_command(
                        spool,
                        telemetry,
                        static_worker,
                        &mut pending_static,
                        command,
                    )?;
                }
                spool.sync_due()?;
            }
            NextItem::Shutdown => break,
        }
    }

    static_worker.join();
    // A graceful shutdown (or final runtime drop) drains any pending gap and closes the session.
    let gaps = {
        let mut queue = inbox.queue.lock().unwrap();
        Source::ALL.map(|source| queue.sources[source.index()].gap.take())
    };
    let now = Timestamp::now();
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

fn command_source(command: &WriterCommand) -> Source {
    match command {
        WriterCommand::Attempt(attempt) => attempt.source,
        WriterCommand::CheckBinding { source, .. } => *source,
    }
}

fn dispatch_command(
    spool: &mut Spool,
    telemetry: &CaptureTelemetry,
    static_worker: &StaticStagerWorker,
    pending_static: &mut [usize; Source::ALL.len()],
    command: WriterCommand,
) -> anyhow::Result<()> {
    match command {
        WriterCommand::Attempt(attempt) if attempt.static_activate.is_some() => {
            pending_static[attempt.source.index()] += 1;
            static_worker.submit(StaticJob { attempt })
        }
        WriterCommand::Attempt(mut attempt) => {
            let source = attempt.source;
            if attempt.record.retry_of.is_some()
                || !matches!(
                    attempt.record.outcome,
                    AttemptOutcome::Success | AttemptOutcome::Empty
                )
            {
                if !attempt.capture.responses.is_empty() {
                    attempt.record.payload =
                        PayloadRef::Blob(spool.stage_payload(source, &attempt.capture.responses)?);
                }
            } else {
                let capture =
                    Arc::get_mut(&mut attempt.capture).expect("ordinary poll owns its responses");
                attempt.record.payload = PayloadRef::Inline(std::mem::take(&mut capture.responses));
            }
            append_attempt(spool, telemetry, *attempt)
        }
        WriterCommand::CheckBinding {
            source,
            revision_id,
            respond_to,
        } => {
            let _ = respond_to.send(spool.verified_binding(source, revision_id)?.is_some());
            Ok(())
        }
    }
}

fn append_attempt(
    spool: &mut Spool,
    telemetry: &CaptureTelemetry,
    attempt: QueuedAttempt,
) -> anyhow::Result<()> {
    let QueuedAttempt {
        source,
        record,
        gap,
        ..
    } = attempt;
    if let Some((at, gap)) = gap {
        spool.append(source, gap.record(at))?;
    }
    let at = record.event_at();
    spool.append(source, Record::Attempt(record))?;
    telemetry
        .last_event_micros
        .fetch_max(at.as_microsecond(), Ordering::Relaxed);
    telemetry
        .disk_remaining_bytes
        .store(spool.remaining_bytes(), Ordering::Relaxed);
    telemetry
        .seal_backlog
        .store(spool.seal_backlog(), Ordering::Relaxed);
    Ok(())
}

#[cfg(test)]
#[path = "tests/runtime.rs"]
mod tests;
