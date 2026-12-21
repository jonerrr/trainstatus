use super::*;

#[tokio::test(start_paused = true)]
async fn shutdown_closes_full_queue_without_waiting_for_stalled_writer() {
    let (sender, receiver) = mpsc::sync_channel(1);
    let (writer_done, done) = oneshot::channel();
    let (respond_to, _) = oneshot::channel();
    sender
        .try_send(WriterCommand::CheckBinding {
            source: Source::MtaSubway,
            revision_id: Uuid::nil(),
            respond_to,
        })
        .unwrap();
    let telemetry = Arc::new(CaptureTelemetry::new(
        CaptureMode::All,
        CaptureStateReason::Active,
    ));
    let runtime = CaptureRuntime {
        telemetry: telemetry.clone(),
        active: Some(Arc::new(ActiveRuntime {
            session_id: Uuid::nil(),
            queue: Mutex::new(WriterQueue {
                sender: Some(sender),
                sources: Default::default(),
                done: Some(done),
            }),
            telemetry,
        })),
    };
    runtime.shutdown(Duration::from_secs(5)).await;
    assert!(matches!(
        receiver.try_recv(),
        Ok(WriterCommand::CheckBinding { .. })
    ));
    assert!(matches!(
        receiver.try_recv(),
        Err(mpsc::TryRecvError::Disconnected)
    ));
    assert!(writer_done.send(()).is_err());
}

#[test]
fn admission_preserves_completion_time_and_places_loss_between_queued_polls() {
    let (sender, receiver) = mpsc::sync_channel(1);
    let mut queue = WriterQueue {
        sender: Some(sender),
        sources: Default::default(),
        done: None,
    };
    let source = Source::MtaSubway;
    let floor = DateTime::UNIX_EPOCH + chrono::TimeDelta::seconds(10);
    queue.sources[source.index()].last_at = Some(floor);
    let poll = |kind, completed_at| QueuedAttempt {
        source,
        record: AttemptRecord {
            event_id: Uuid::now_v7(),
            session_id: Uuid::nil(),
            mode: CaptureMode::All,
            kind,
            started_at: DateTime::UNIX_EPOCH,
            completed_at,
            captured_at: DateTime::UNIX_EPOCH,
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
    let earlier = floor - chrono::TimeDelta::seconds(2);
    let later = floor - chrono::TimeDelta::seconds(1);
    assert!(!queue.submit(poll(StreamKind::Alerts, later), later));
    assert!(queue.submit(poll(StreamKind::Realtime, earlier), later));

    let WriterCommand::Attempt(first) = receiver.try_recv().unwrap() else {
        panic!("expected the queued alert");
    };
    assert!(first.gap.is_none());
    assert!(first.record.event_at() > floor);

    assert!(!queue.submit(poll(StreamKind::Realtime, earlier), earlier));
    let WriterCommand::Attempt(second) = receiver.try_recv().unwrap() else {
        panic!("expected the queued realtime poll");
    };
    let (gap_at, gap) = second.gap.unwrap();
    assert_eq!(gap.kind, Some(StreamKind::Realtime));
    assert_eq!(gap.dropped_events, 1);
    assert!(first.record.event_at() < gap_at && gap_at < second.record.event_at());
    assert_eq!(second.record.completed_at, earlier);
}
