use super::*;
use crate::recording::spool::{PollReader, inspect};

#[tokio::test(start_paused = true)]
async fn shutdown_closes_full_queue_without_waiting_for_stalled_writer() {
    let (writer_done, done) = oneshot::channel();
    let (respond_to, _) = oneshot::channel();
    let mut commands = VecDeque::new();
    for _ in 0..MAX_QUEUE_EVENTS {
        let (tx, _) = oneshot::channel();
        commands.push_back(WriterCommand::CheckBinding {
            source: Source::MtaSubway,
            revision_id: Uuid::nil(),
            respond_to: tx,
        });
    }
    commands.pop_back();
    commands.push_back(WriterCommand::CheckBinding {
        source: Source::MtaSubway,
        revision_id: Uuid::nil(),
        respond_to,
    });
    let telemetry = Arc::new(CaptureTelemetry::new(
        CaptureMode::All,
        CaptureStateReason::Active,
    ));
    let inbox = Arc::new(WriterInbox {
        queue: Mutex::new(WriterQueue {
            open: true,
            commands,
            static_ready: VecDeque::new(),
            sources: Default::default(),
            done: Some(done),
        }),
        wake: Condvar::new(),
    });
    let runtime = CaptureRuntime {
        telemetry: telemetry.clone(),
        active: Some(Arc::new(ActiveRuntime {
            session_id: Uuid::nil(),
            inbox: inbox.clone(),
            telemetry,
            writer_handle: Mutex::new(None),
        })),
    };
    runtime.shutdown(Duration::from_secs(5)).await;
    let queue = inbox.queue.lock().unwrap();
    assert!(!queue.open);
    assert_eq!(queue.commands.len(), MAX_QUEUE_EVENTS);
    assert!(writer_done.send(()).is_err());
}

#[test]
fn admission_preserves_completion_time_and_places_loss_between_queued_polls() {
    let mut queue = WriterQueue {
        open: true,
        commands: VecDeque::new(),
        static_ready: VecDeque::new(),
        sources: Default::default(),
        done: None,
    };
    let source = Source::MtaSubway;
    let floor = Timestamp::UNIX_EPOCH + jiff::SignedDuration::from_secs(10);
    queue.sources[source.index()].last_at = Some(floor);
    let poll = |kind, completed_at| QueuedAttempt {
        source,
        record: AttemptRecord {
            event_id: Uuid::now_v7(),
            session_id: Uuid::nil(),
            mode: CaptureMode::All,
            kind,
            started_at: Timestamp::UNIX_EPOCH,
            completed_at,
            captured_at: Timestamp::UNIX_EPOCH,
            outcome: AttemptOutcome::Success,
            failure_stage: None,
            failed_input: None,
            static_revision_id: None,
            static_binding: None,
            baseline_missing: false,
            retry_of: None,
            payload: PayloadRef::Inline(vec![]),
        },
        capture: Arc::default(),
        static_activate: None,
        gap: None,
    };
    let earlier = floor - jiff::SignedDuration::from_secs(2);
    let later = floor - jiff::SignedDuration::from_secs(1);
    let (full, admitted) = queue.submit(poll(StreamKind::Alerts, later), later);
    assert!(!full && admitted);

    // Fill remaining slots to trigger QueueOverflow on the next realtime poll.
    for _ in 1..MAX_QUEUE_EVENTS {
        let (full, admitted) = queue.submit(poll(StreamKind::Alerts, later), later);
        assert!(!full && admitted);
    }
    let (full, admitted) = queue.submit(poll(StreamKind::Realtime, earlier), later);
    assert!(full && !admitted);

    // Free one slot so the next realtime poll records the pending gap.
    let first = match queue.commands.pop_front().unwrap() {
        WriterCommand::Attempt(first) => first,
        _ => panic!("expected the queued alert"),
    };
    assert!(first.gap.is_none());
    assert!(first.record.event_at() > floor);
    while queue.commands.len() > 1 {
        queue.commands.pop_front();
    }
    let last_alert = match queue.commands.back().unwrap() {
        WriterCommand::Attempt(a) => a.record.event_at(),
        _ => panic!("expected queued alert"),
    };

    let (full, admitted) = queue.submit(poll(StreamKind::Realtime, earlier), earlier);
    assert!(!full && admitted);
    let second = match queue.commands.pop_back().unwrap() {
        WriterCommand::Attempt(second) => second,
        _ => panic!("expected the queued realtime poll"),
    };
    let (gap_at, gap) = second.gap.unwrap();
    assert_eq!(gap.kind, Some(StreamKind::Realtime));
    assert_eq!(gap.dropped_events, 1);
    assert!(last_alert < gap_at && gap_at < second.record.event_at());
    assert_eq!(second.record.completed_at, earlier);
}

#[test]
fn off_mode_creates_no_spool_and_lock_conflict_disables_capture_only() {
    let base = super::super::tests::TempDir::new("lock");
    let missing = base.0.join("should-not-exist");
    let off = CaptureRuntime::start(Ok(CaptureConfig::Disabled));
    assert!(!off.is_active());
    assert_eq!(off.telemetry().reason(), CaptureStateReason::Off);
    assert!(!missing.exists());

    let spool_dir = base.0.join("spool");
    let _holder = Spool::open(&spool_dir, 64 * 1024 * 1024).unwrap();
    let conflicted = CaptureRuntime::start(Ok(CaptureConfig::All {
        dir: spool_dir,
        max_bytes: 64 * 1024 * 1024,
    }));
    assert!(!conflicted.is_active());
    assert_eq!(
        conflicted.telemetry().reason(),
        CaptureStateReason::LockConflict
    );
}

#[test]
fn budget_exhaustion_disables_capture_without_panicking() {
    let dir = super::super::tests::TempDir::new("budget");
    let runtime = CaptureRuntime::start(Ok(CaptureConfig::All {
        dir: dir.0.clone(),
        max_bytes: 700,
    }));
    // Trigger writes exceeding the effective budget (90% of 700 bytes).
    for _ in 0..4 {
        let handle = runtime.begin_attempt(Source::MtaSubway, StreamKind::Realtime, None);
        handle.finish_err(Some(FailureStage::Persist));
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while runtime.is_active() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(matches!(
        runtime.telemetry().reason(),
        CaptureStateReason::BudgetExhausted | CaptureStateReason::WriterFault
    ));
}

#[tokio::test]
async fn writer_fault_releases_queued_binding_check() {
    let dir = super::super::tests::TempDir::new("binding-check-fault");
    let runtime = CaptureRuntime::start(Ok(CaptureConfig::All {
        dir: dir.0.clone(),
        max_bytes: 700,
    }));
    assert!(runtime.is_active());
    let active = runtime.active.as_ref().unwrap();
    let source = Source::MtaSubway;
    let mut handle = runtime.begin_attempt(source, StreamKind::Realtime, None);
    let attempt = handle.0.take().unwrap();
    let AttemptPayload::Provider(capture) = attempt.payload else {
        panic!("expected recording inputs");
    };
    capture.record_body(
        crate::integrations::provider::Input::new("subway"),
        &bytes::Bytes::from(vec![0; 1024]),
    );
    let (respond_to, response) = oneshot::channel();
    {
        let mut queue = active.inbox.queue.lock().unwrap();
        let mut record = attempt.record;
        record.outcome = AttemptOutcome::Success;
        let (_, admitted) = queue.submit(
            QueuedAttempt {
                source,
                record,
                capture: Arc::new(capture.finish().unwrap()),
                static_activate: None,
                gap: None,
            },
            Timestamp::now(),
        );
        assert!(admitted);
        queue.commands.push_back(WriterCommand::CheckBinding {
            source,
            revision_id: Uuid::nil(),
            respond_to,
        });
    }
    active.inbox.wake.notify_one();
    assert!(
        tokio::time::timeout(Duration::from_secs(2), response)
            .await
            .unwrap()
            .is_err()
    );
    assert_eq!(
        runtime.telemetry().reason(),
        CaptureStateReason::BudgetExhausted
    );
    runtime.shutdown(Duration::from_secs(2)).await;
}

#[tokio::test]
async fn static_staging_preserves_same_source_order_and_allows_other_sources() {
    let dir = super::super::tests::TempDir::new("static-staging");
    let runtime = CaptureRuntime::start(Ok(CaptureConfig::All {
        dir: dir.0.clone(),
        max_bytes: 64 * 1024 * 1024,
    }));
    assert!(runtime.is_active());

    let rev_id = Uuid::now_v7();
    let imported_at = Timestamp::now();
    // Large semi-incompressible payload so static compression takes noticeable work on capture-static.
    let mut big = Vec::with_capacity(4 * 1024 * 1024);
    let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
    for _ in 0..(big.capacity() / 8) {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        big.extend_from_slice(&state.to_le_bytes());
    }
    let providers = crate::config::ProviderConfig::for_test();
    let record_body = |inputs: Inputs<'_>, name: &'static str, body: bytes::Bytes| {
        let Inputs::Record(_, capture) = inputs else {
            panic!("expected recording inputs");
        };
        capture.record_body(crate::integrations::provider::Input::new(name), &body);
    };

    let static_handle = runtime.begin_attempt(Source::MtaBus, StreamKind::Static, None);
    record_body(
        static_handle.inputs(&providers),
        "gtfs",
        bytes::Bytes::from(big),
    );
    static_handle.finish_static_success(rev_id, imported_at, imported_at);

    let bus_rt = runtime.begin_attempt(Source::MtaBus, StreamKind::Realtime, Some(rev_id));
    record_body(
        bus_rt.inputs(&providers),
        "mta_bus-trips",
        bytes::Bytes::from_static(b"bus"),
    );
    bus_rt.finish_success(false);

    let subway_rt = runtime.begin_attempt(Source::MtaSubway, StreamKind::Realtime, None);
    record_body(
        subway_rt.inputs(&providers),
        "subway",
        bytes::Bytes::from_static(b"sub"),
    );
    subway_rt.finish_success(false);

    runtime.shutdown(Duration::from_secs(10)).await;
    Spool::open(&dir.0, 64 * 1024 * 1024)
        .unwrap()
        .finish()
        .unwrap();

    let mut bus_reader = PollReader::open(&dir.0, Source::MtaBus, None, None).unwrap();
    let first = bus_reader.next_attempt().unwrap().unwrap();
    assert_eq!(first.kind, StreamKind::Static);
    assert!(first.activates_static());
    assert_eq!(first.static_binding.as_ref().unwrap().revision_id, rev_id);
    let second = bus_reader.next_attempt().unwrap().unwrap();
    assert_eq!(second.kind, StreamKind::Realtime);
    assert!(!second.baseline_missing);
    assert_eq!(second.static_binding.as_ref().unwrap().revision_id, rev_id);
    assert!(bus_reader.next_attempt().unwrap().is_none());

    let mut sub_reader = PollReader::open(&dir.0, Source::MtaSubway, None, None).unwrap();
    let sub = sub_reader.next_attempt().unwrap().unwrap();
    assert_eq!(sub.kind, StreamKind::Realtime);
    assert_eq!(sub.outcome, AttemptOutcome::Success);
    assert!(sub_reader.next_attempt().unwrap().is_none());

    let bus_summary = inspect(&dir.0, Source::MtaBus, false).unwrap();
    assert_eq!(bus_summary.static_revisions, 1);
    assert_eq!(bus_summary.realtime.successful, 1);
    let sub_summary = inspect(&dir.0, Source::MtaSubway, false).unwrap();
    assert_eq!(sub_summary.realtime.successful, 1);
}

#[test]
fn dropping_runtime_joins_writer_and_releases_spool_lock() {
    let dir = super::super::tests::TempDir::new("drop-joins");
    let runtime = CaptureRuntime::start(Ok(CaptureConfig::All {
        dir: dir.0.clone(),
        max_bytes: 64 * 1024 * 1024,
    }));
    assert!(runtime.is_active());
    drop(runtime);

    // Dropping the last CaptureRuntime must have stopped the writer and released spool.lock.
    let mut spool = Spool::open(&dir.0, 64 * 1024 * 1024)
        .expect("spool lock should be released when runtime drops");
    assert!(!spool.had_unclean_previous(Source::MtaSubway));
    spool.finish().unwrap();
}

#[tokio::test]
async fn failures_mode_byte_budget_overflow_on_ordinary_success_records_no_gap() {
    let dir = super::super::tests::TempDir::new("failures-overflow");
    let runtime = CaptureRuntime::start(Ok(CaptureConfig::Failures {
        dir: dir.0.clone(),
        max_bytes: 64 * 1024 * 1024,
    }));
    assert!(runtime.is_active());

    let source = Source::MtaBus;
    let tiny_budget = Arc::new(CaptureBudget::new(16));
    let capture = Capture::bounded(tiny_budget);
    // Exceeds the 16-byte capture budget so capture.finish() returns Err(bytes).
    capture.record_body_if_fits(
        crate::integrations::provider::Input::new("mta_bus-trips"),
        &bytes::Bytes::from(vec![0u8; 64]),
    );
    let active = runtime.active.as_ref().unwrap().clone();
    let now = Timestamp::now();
    let attempt = Attempt {
        active,
        source,
        payload: AttemptPayload::Provider(capture),
        record: AttemptRecord {
            event_id: Uuid::now_v7(),
            session_id: runtime.active.as_ref().unwrap().session_id,
            mode: CaptureMode::Failures,
            kind: StreamKind::Realtime,
            started_at: now,
            completed_at: now,
            captured_at: now,
            outcome: AttemptOutcome::Cancelled,
            failure_stage: None,
            failed_input: None,
            static_revision_id: None,
            static_binding: None,
            baseline_missing: false,
            retry_of: None,
            payload: PayloadRef::Inline(vec![]),
        },
    };
    assert!(
        attempt
            .finish(AttemptOutcome::Success, None, None, false)
            .is_none()
    );

    runtime.shutdown(Duration::from_secs(5)).await;
    Spool::open(&dir.0, 64 * 1024 * 1024)
        .unwrap()
        .finish()
        .unwrap();
    let summary = inspect(&dir.0, source, false).unwrap();
    assert_eq!(summary.gaps, 0);
    assert_eq!(summary.dropped_events, 0);
}
