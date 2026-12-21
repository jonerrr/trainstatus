use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use bytes::Bytes;
use chrono::{DateTime, NaiveDate, Utc};
use tokio::sync::{Notify, watch};
use uuid::Uuid;

use super::{
    format::{
        AttemptOutcome, AttemptRecord, FailureStage, PayloadRef, Record, SPOOL_VERSION_DIR,
        StreamKind,
    },
    policy::{
        CaptureConfig, CaptureMode, CaptureStateReason, classify_success, should_retain,
        validate_disjoint_dir,
    },
    runtime::CaptureRuntime,
    spool::{
        PollReader, Spool, inspect, load_payload_blob, load_static_blob, payload_file_path,
        scan_segments,
    },
};
use crate::{
    fixtures::{daily, window::Window, workload::Workload},
    integrations::provider::{CapturedResponse, Inputs, ResponseOutcome},
    network::{
        controller,
        dataset::NetworkDataset,
        index::{NetworkIndex, NetworkRevision},
        store::Network,
        types::{
            route::{Route, RouteData},
            stop::{MtaBusStopData, Stop, StopData},
        },
    },
    source::Source,
    sources::StaticAdapter,
    storage::store::Storage,
    utils::clock::Clock,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!("trainstatus-rec-{label}-{}", Uuid::now_v7()));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn body_resp(name: &str, key: Option<&str>, data: &'static [u8]) -> CapturedResponse {
    CapturedResponse {
        name: name.to_owned(),
        key: key.map(str::to_owned),
        outcome: ResponseOutcome::Body(Bytes::from_static(data)),
    }
}

fn attempt(
    session_id: Uuid,
    kind: StreamKind,
    at: DateTime<Utc>,
    outcome: AttemptOutcome,
    static_revision_id: Option<Uuid>,
    payload: PayloadRef,
) -> AttemptRecord {
    AttemptRecord {
        event_id: Uuid::now_v7(),
        session_id,
        mode: CaptureMode::All,
        kind,
        started_at: at,
        completed_at: at,
        captured_at: at,
        outcome,
        failure_stage: (outcome == AttemptOutcome::Failed).then_some(FailureStage::Validate),
        failed_input: None,
        static_revision_id,
        static_binding: None,
        baseline_missing: false,
        retry_of: None,
        payload,
    }
}

#[test]
fn disjoint_dir_rejects_nesting_in_both_directions() {
    let base = TempDir::new("disjoint");
    let data = base.0.join("data");
    let nested_capture = data.join("capture");
    let sibling_capture = base.0.join("capture");
    fs::create_dir_all(&data).unwrap();

    assert!(validate_disjoint_dir(&nested_capture, &data).is_err());
    assert!(validate_disjoint_dir(&base.0, &data).is_err());
    assert!(validate_disjoint_dir(&data, &data).is_err());
    assert!(validate_disjoint_dir(&sibling_capture, &data).is_ok());
}

#[test]
fn off_mode_creates_no_spool_and_lock_conflict_disables_capture_only() {
    let base = TempDir::new("lock");
    let missing = base.0.join("should-not-exist");
    let off = CaptureRuntime::start(Ok(CaptureConfig::disabled()));
    assert!(!off.is_active());
    assert_eq!(off.telemetry().reason(), CaptureStateReason::Off);
    assert!(!missing.exists());

    let spool_dir = base.0.join("spool");
    let _holder = Spool::open(&spool_dir, 64 * 1024 * 1024).unwrap();
    let conflicted = CaptureRuntime::start(Ok(CaptureConfig {
        mode: CaptureMode::All,
        dir: Some(spool_dir),
        max_bytes: 64 * 1024 * 1024,
    }));
    assert!(!conflicted.is_active());
    assert_eq!(
        conflicted.telemetry().reason(),
        CaptureStateReason::LockConflict
    );
}

#[test]
fn failures_mode_discards_auth_retry_success_and_keeps_degraded_and_baselines() {
    let auth_retried = vec![
        CapturedResponse {
            name: "njt_bus_getTripUpdates".into(),
            key: None,
            outcome: ResponseOutcome::Http(401),
        },
        body_resp("njt_bus_getTripUpdates", None, b"ok"),
    ];
    let (outcome, failed_input) = classify_success(false, &auth_retried);
    assert_eq!(outcome, AttemptOutcome::Success);
    assert!(failed_input.is_none());

    let degraded = vec![
        body_resp("mta_bus-trips", None, b"ok"),
        CapturedResponse {
            name: "oba_vehicles".into(),
            key: Some("MTABC".into()),
            outcome: ResponseOutcome::Http(503),
        },
    ];
    let (outcome, failed_input) = classify_success(false, &degraded);
    assert_eq!(outcome, AttemptOutcome::Degraded);
    assert_eq!(failed_input.as_deref(), Some("oba_vehicles"));

    let session = Uuid::now_v7();
    let at = DateTime::from_timestamp(1_791_340_000, 0).unwrap();
    let normal = attempt(
        session,
        StreamKind::Realtime,
        at,
        AttemptOutcome::Success,
        None,
        PayloadRef::Inline(vec![]),
    );
    let empty = attempt(
        session,
        StreamKind::Realtime,
        at,
        AttemptOutcome::Empty,
        None,
        PayloadRef::Inline(vec![]),
    );
    let degraded_rec = attempt(
        session,
        StreamKind::Realtime,
        at,
        AttemptOutcome::Degraded,
        None,
        PayloadRef::Inline(vec![]),
    );
    let failed_rec = attempt(
        session,
        StreamKind::Realtime,
        at,
        AttemptOutcome::Failed,
        None,
        PayloadRef::Inline(vec![]),
    );
    let baseline = attempt(
        session,
        StreamKind::Static,
        at,
        AttemptOutcome::Success,
        Some(Uuid::now_v7()),
        PayloadRef::Inline(vec![]),
    );

    assert!(!should_retain(CaptureMode::Failures, &normal));
    assert!(!should_retain(CaptureMode::Failures, &empty));
    assert!(should_retain(CaptureMode::Failures, &degraded_rec));
    assert!(should_retain(CaptureMode::Failures, &failed_rec));
    assert!(should_retain(CaptureMode::Failures, &baseline));
}

#[test]
fn identical_static_bytes_on_two_dates_keep_distinct_bindings_and_pin_old_revision() {
    let dir = TempDir::new("bindings");
    let source = Source::NjtBus;
    let session = Uuid::now_v7();
    let rev1 = Uuid::now_v7();
    let rev2 = Uuid::now_v7();
    let day1: DateTime<Utc> = "2026-10-07T02:00:00Z".parse().unwrap();
    let day2: DateTime<Utc> = "2026-10-08T02:00:00Z".parse().unwrap();
    let responses = [body_resp("gtfs", None, b"same-bytes")];

    let mut spool = Spool::open(&dir.0, 64 * 1024 * 1024).unwrap();
    let b1 = spool
        .register_static_at(source, rev1, day1, day1, day1, &responses)
        .unwrap();
    let b2 = spool
        .register_static_at(source, rev2, day2, day2, day2, &responses)
        .unwrap();
    assert_eq!(b1.blob_digest, b2.blob_digest);
    assert_ne!(b1.revision_id, b2.revision_id);
    assert_ne!(b1.imported_at, b2.imported_at);

    // Realtime attempt pinned to rev1 written *after* rev2 was registered must still bind to rev1.
    let rec = attempt(
        session,
        StreamKind::Realtime,
        day2 + chrono::Duration::seconds(5),
        AttemptOutcome::Success,
        Some(rev1),
        PayloadRef::Inline(vec![]),
    );
    spool.append(source, Record::Attempt(rec)).unwrap();

    // Unknown revision ID must flag baseline_missing without falling back to rev2.
    let missing_rev = Uuid::now_v7();
    let missing_rec = attempt(
        session,
        StreamKind::Realtime,
        day2 + chrono::Duration::seconds(10),
        AttemptOutcome::Success,
        Some(missing_rev),
        PayloadRef::Inline(vec![]),
    );
    spool.append(source, Record::Attempt(missing_rec)).unwrap();
    spool.finish().unwrap();

    let mut reader = PollReader::open(&dir.0, source, None, None).unwrap();
    let first = reader.next_attempt().unwrap().unwrap();
    assert_eq!(first.static_binding.unwrap().revision_id, rev1);
    assert!(!first.baseline_missing);
    let second = reader.next_attempt().unwrap().unwrap();
    assert!(second.static_binding.is_none());
    assert!(second.baseline_missing);

    assert_eq!(
        load_static_blob(&dir.0, source, &b1.blob_digest).unwrap()[0].name,
        "gtfs"
    );
}

#[test]
fn capture_order_survives_unclean_recovery_with_deduplicated_payloads() {
    let dir = TempDir::new("ordering");
    let source = Source::MtaBus;
    let session = Uuid::now_v7();
    let t0: DateTime<Utc> = "2026-10-07T01:00:00Z".parse().unwrap();
    let t1 = t0 + chrono::Duration::seconds(10);
    let t2 = t0 + chrono::Duration::seconds(20);

    let mut spool = Spool::open(&dir.0, 64 * 1024 * 1024).unwrap();
    spool
        .append(
            source,
            Record::SessionStarted {
                id: session,
                at: t0,
                mode: CaptureMode::All,
                unclean_previous: false,
            },
        )
        .unwrap();
    let payload = [body_resp("mta_bus-trips", None, b"bad-payload")];
    let digest1 = spool.stage_payload(source, &payload).unwrap();
    let digest2 = spool.stage_payload(source, &payload).unwrap();
    assert_eq!(digest1, digest2);
    assert!(payload_file_path(&dir.0, source, &digest1).is_file());

    // A late enqueue keeps its original completion timestamp for diagnostics.
    spool
        .append(
            source,
            Record::Attempt(attempt(
                session,
                StreamKind::Alerts,
                t2,
                AttemptOutcome::Failed,
                None,
                PayloadRef::Blob(digest1.clone()),
            )),
        )
        .unwrap();
    let mut late = attempt(
        session,
        StreamKind::Realtime,
        t2 + chrono::TimeDelta::nanoseconds(1),
        AttemptOutcome::Failed,
        None,
        PayloadRef::Blob(digest2),
    );
    late.completed_at = t1;
    spool.append(source, Record::Attempt(late)).unwrap();
    spool.finish().unwrap();
    drop(spool);

    // Simulate a truncated tail in active.cbor to trigger unclean previous detection.
    let active_path = dir
        .0
        .join(SPOOL_VERSION_DIR)
        .join(source.as_str())
        .join("active.cbor");
    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&active_path)
        .unwrap();
    file.write_all(super::format::MAGIC).unwrap();
    file.write_all(b"partial").unwrap();
    drop(file);

    let mut reopened = Spool::open(&dir.0, 64 * 1024 * 1024).unwrap();
    assert!(reopened.had_unclean_previous(source));
    reopened
        .append(
            source,
            Record::SessionEnded {
                id: session,
                at: t2 + chrono::Duration::seconds(5),
            },
        )
        .unwrap();
    reopened.finish().unwrap();

    let mut reader = PollReader::open(&dir.0, source, None, None).unwrap();
    let first = reader.next_attempt().unwrap().unwrap();
    let second = reader.next_attempt().unwrap().unwrap();
    assert_eq!(first.event_at(), t2);
    assert_eq!(second.event_at(), t2 + chrono::TimeDelta::nanoseconds(1));
    assert_eq!(second.completed_at, t1);
    assert_eq!(
        load_payload_blob(&dir.0, source, &digest1).unwrap()[0].name,
        "mta_bus-trips"
    );

    let summary = inspect(&dir.0, source, true).unwrap();
    assert_eq!(summary.payload_blobs, 1);
    assert_eq!(summary.realtime.failed, 1);
    assert_eq!(summary.alerts.failed, 1);
}

#[test]
fn budget_exhaustion_disables_capture_without_panicking() {
    let dir = TempDir::new("budget");
    let runtime = CaptureRuntime::start(Ok(CaptureConfig {
        mode: CaptureMode::All,
        dir: Some(dir.0.clone()),
        max_bytes: 700,
    }));
    // Trigger writes exceeding the effective budget (90% of 700 bytes).
    for _ in 0..4 {
        let handle = runtime.begin_attempt(Source::MtaSubway, StreamKind::Realtime, None);
        let _ = handle.inputs();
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

#[test]
fn export_and_restore_preserves_static_and_payload_blobs_across_midnight() {
    let src = TempDir::new("export-src");
    let day_out = TempDir::new("export-day");
    let restored_out = TempDir::new("export-restored");
    let export_dir = day_out.0.join("day");
    let restored_dir = restored_out.0.join("restored");
    let source = Source::MtaSubway;
    let session = Uuid::now_v7();
    let rev_id = Uuid::now_v7();
    let before: DateTime<Utc> = "2026-10-06T23:59:00Z".parse().unwrap();
    let after: DateTime<Utc> = "2026-10-07T00:01:00Z".parse().unwrap();

    let mut spool = Spool::open(&src.0, 64 * 1024 * 1024).unwrap();
    let binding = spool
        .register_static_at(
            source,
            rev_id,
            before,
            before,
            before,
            &[body_resp("infrastructure", None, b"{}")],
        )
        .unwrap();
    let payload_digest = spool
        .stage_payload(source, &[body_resp("trips", None, b"{bad")])
        .unwrap();
    let mut static_rec = attempt(
        session,
        StreamKind::Static,
        before,
        AttemptOutcome::Success,
        Some(rev_id),
        PayloadRef::Inline(vec![]),
    );
    static_rec.static_binding = Some(binding.clone());
    spool.append(source, Record::Attempt(static_rec)).unwrap();
    let failed_rec = attempt(
        session,
        StreamKind::Realtime,
        after,
        AttemptOutcome::Failed,
        Some(rev_id),
        PayloadRef::Blob(payload_digest.clone()),
    );
    let initial_id = failed_rec.event_id;
    spool.append(source, Record::Attempt(failed_rec)).unwrap();
    let mut retry_rec = attempt(
        session,
        StreamKind::Realtime,
        after + chrono::Duration::seconds(1),
        AttemptOutcome::Success,
        Some(rev_id),
        PayloadRef::Blob(payload_digest.clone()),
    );
    retry_rec.retry_of = Some(initial_id);
    spool.append(source, Record::Attempt(retry_rec)).unwrap();
    spool.finish().unwrap();

    daily::export_day(
        &src.0,
        NaiveDate::from_ymd_opt(2026, 10, 7).unwrap(),
        &export_dir,
    )
    .unwrap();
    daily::restore_days(&[export_dir], &restored_dir).unwrap();

    let mut workload = Workload::open(&restored_dir, &[source], Some(after), None).unwrap();
    // Initial failed attempt does not activate a baseline in default replay.
    let p1 = workload.next_poll().unwrap().unwrap();
    assert_eq!(p1.attempt.outcome, AttemptOutcome::Failed);
    assert!(p1.static_update.is_none());
    assert!(matches!(p1.attempt.payload, PayloadRef::Blob(ref d) if d == &payload_digest));
    // Linked retry success hydrates the out-of-window baseline at its original imported_at.
    let p2 = workload.next_poll().unwrap().unwrap();
    assert_eq!(p2.attempt.outcome, AttemptOutcome::Success);
    assert_eq!(p2.static_update.as_ref().unwrap().revision_id, rev_id);
    assert_eq!(p2.static_update.as_ref().unwrap().imported_at, before);
    assert_eq!(p2.attempt.retry_of, Some(initial_id));
    assert!(matches!(p2.attempt.payload, PayloadRef::Blob(ref d) if d == &payload_digest));
}

#[test]
fn cross_source_with_stops_preserves_revision_id_and_imported_at() {
    let dataset = NetworkDataset::new(Source::MtaBus);
    let rev = NetworkRevision::from_dataset(&dataset);
    let catalog = crate::network::catalog::CatalogResponse {
        body: Bytes::from_static(b"{}"),
        etag: "new-etag".into(),
    };
    let updated = rev.with_stops(vec![], catalog);
    assert_eq!(updated.revision_id, rev.revision_id);
    assert_eq!(updated.imported_at, rev.imported_at);
}

struct BlockingStaticAdapter {
    started: Arc<Notify>,
    release: Arc<Notify>,
    calls: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl StaticAdapter for BlockingStaticAdapter {
    fn source(&self) -> Source {
        Source::MtaBus
    }

    async fn collect(&self, _inputs: Inputs<'_>, _clock: &Clock) -> anyhow::Result<NetworkDataset> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.started.notify_waiters();
        self.release.notified().await;
        anyhow::bail!("background capture refresh failed")
    }
}

#[tokio::test]
async fn capture_only_refresh_does_not_block_or_fail_fresh_ensure_updated() {
    let dir = TempDir::new("capture-refresh");
    let storage = Storage::open(&dir.0).unwrap();
    let index = NetworkIndex::new();
    let network = Network::new(storage, index, Clock::System).unwrap();
    let mut dataset = NetworkDataset::new(Source::MtaBus);
    dataset.routes.push(Route {
        id: "B1".into(),
        long_name: "B1".into(),
        short_name: "B1".into(),
        color: "000000".into(),
        text_color: "FFFFFF".into(),
        data: RouteData::MtaBus(crate::network::types::route::MtaBusRouteData {
            sort_key: 0,
            service_types: vec![],
            borough: None,
            name_prefix: "B".into(),
            name_number: 1,
            name_suffix: None,
            directions: vec![],
            shape_ids: vec![],
        }),
    });
    dataset.stops.push(Stop {
        id: "1".into(),
        name: "Stop".into(),
        geom: geo::Point::new(-73.9, 40.7).into(),
        nearby_stops: vec![],
        routes: vec![],
        data: StopData::MtaBus(MtaBusStopData {
            bearing: None,
            is_boardable: true,
            direction: crate::network::types::stop::CompassDirection::Unknown,
        }),
    });
    network.persist(dataset).await.unwrap();

    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let calls = Arc::new(AtomicUsize::new(0));
    let (_stop, stop_rx) = watch::channel(false);
    let controller = controller::run(
        &network,
        vec![Arc::new(BlockingStaticAdapter {
            started: started.clone(),
            release: release.clone(),
            calls: calls.clone(),
        })],
        &Clock::System,
        &CaptureRuntime::disabled(),
        stop_rx,
    )
    .await;

    let bg = {
        let controller = controller.clone();
        tokio::spawn(async move { controller.request_capture_refresh(Source::MtaBus).await })
    };
    started.notified().await;

    // While the capture-initiated refresh is blocked, ensure_updated must return Ok immediately.
    tokio::time::timeout(
        Duration::from_secs(1),
        controller.ensure_updated(Source::MtaBus),
    )
    .await
    .expect("ensure_updated must not block on capture-only refresh")
    .expect("ensure_updated must succeed using fresh restored revision");

    release.notify_waiters();
    assert!(bg.await.unwrap().is_err());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    controller.shutdown();
}

#[test]
fn workload_orders_sources_and_activates_each_baseline_on_first_success() {
    let root = TempDir::new("workload-order");
    let session = Uuid::now_v7();
    let bus_rev = Uuid::now_v7();
    let subway_rev = Uuid::now_v7();
    let start: DateTime<Utc> = "2026-10-07T02:00:00Z".parse().unwrap();
    let static_at = start - chrono::Duration::seconds(60);
    let mut spool = Spool::open(&root.0, 64 * 1024 * 1024).unwrap();
    let bus_binding = spool
        .register_static_at(
            Source::MtaBus,
            bus_rev,
            static_at,
            static_at,
            static_at,
            &[body_resp("infrastructure", None, b"{}")],
        )
        .unwrap();
    let subway_binding = spool
        .register_static_at(
            Source::MtaSubway,
            subway_rev,
            static_at,
            static_at,
            static_at,
            &[body_resp("infrastructure", None, b"{}")],
        )
        .unwrap();
    for (source, offset, outcome, rev) in [
        (Source::MtaBus, 0, AttemptOutcome::Failed, bus_rev),
        (Source::MtaBus, 1, AttemptOutcome::Success, bus_rev),
        (Source::MtaSubway, 1, AttemptOutcome::Success, subway_rev),
        (Source::MtaBus, 2, AttemptOutcome::Success, bus_rev),
    ] {
        spool
            .append(
                source,
                Record::Attempt(attempt(
                    session,
                    StreamKind::Realtime,
                    start + chrono::Duration::seconds(offset),
                    outcome,
                    Some(rev),
                    PayloadRef::Inline(vec![]),
                )),
            )
            .unwrap();
    }
    spool.finish().unwrap();

    let mut workload = Workload::open(
        &root.0,
        &[Source::MtaBus, Source::MtaSubway],
        Some(start),
        None,
    )
    .unwrap();
    let mut events = Vec::new();
    while let Some(event) = workload.next_poll().unwrap() {
        events.push((
            event.source,
            event.attempt.outcome,
            event.static_update.map(|b| b.revision_id),
        ));
    }
    assert_eq!(
        events,
        [
            (Source::MtaBus, AttemptOutcome::Failed, None),
            (
                Source::MtaSubway,
                AttemptOutcome::Success,
                Some(subway_binding.revision_id)
            ),
            (
                Source::MtaBus,
                AttemptOutcome::Success,
                Some(bus_binding.revision_id)
            ),
            (Source::MtaBus, AttemptOutcome::Success, None),
        ]
    );
}

#[test]
fn coverage_excludes_failed_polls_and_rebuilds_index_and_export_verifies_day() {
    use crate::fixtures::window::Window;
    use chrono::TimeDelta;

    let root = TempDir::new("coverage");
    let source = Source::MtaBus;
    let session = Uuid::now_v7();
    let rev_id = Uuid::now_v7();
    let start: DateTime<Utc> = "2026-10-07T02:00:00Z".parse().unwrap();
    let mut spool = Spool::open(&root.0, 64 * 1024 * 1024).unwrap();
    spool
        .register_static_at(
            source,
            rev_id,
            start - TimeDelta::seconds(60),
            start - TimeDelta::seconds(60),
            start - TimeDelta::seconds(60),
            &[body_resp("infrastructure", None, b"{}")],
        )
        .unwrap();
    for (offset, kind, outcome) in [
        (0, StreamKind::Realtime, AttemptOutcome::Success),
        (60, StreamKind::Realtime, AttemptOutcome::Failed),
        (120, StreamKind::Alerts, AttemptOutcome::Success),
        (180, StreamKind::Realtime, AttemptOutcome::Empty),
        (240, StreamKind::Realtime, AttemptOutcome::Degraded),
        (300, StreamKind::Realtime, AttemptOutcome::Success),
    ] {
        spool
            .append(
                source,
                Record::Attempt(attempt(
                    session,
                    kind,
                    start + TimeDelta::seconds(offset),
                    outcome,
                    Some(rev_id),
                    PayloadRef::Inline(vec![]),
                )),
            )
            .unwrap();
    }
    spool.finish().unwrap();

    let segments = super::spool::scan_segments(&root.0, source).unwrap();
    assert_eq!(segments.len(), 1);
    let index_path = segments[0].path.with_extension("index");
    let resolve = |at| {
        Window::resolve(
            &root.0,
            &[source],
            at,
            TimeDelta::zero(),
            TimeDelta::minutes(2),
        )
    };
    assert!(resolve(Some(start)).is_err());
    assert_eq!(resolve(None).unwrap().from, start + TimeDelta::seconds(180));
    assert_eq!(
        segments.into_iter().next().unwrap().index.coverage.report()["gaps"][0]["seconds"],
        180
    );
    fs::write(&index_path, b"damaged cache").unwrap();
    assert_eq!(resolve(None).unwrap().from, start + TimeDelta::seconds(180));
    let summary = inspect(&root.0, source, true).unwrap();
    assert_eq!(
        crate::storage::codec::read::<super::spool::SegmentIndex>(&index_path)
            .unwrap()
            .coverage
            .spans,
        summary.coverage.spans
    );
    fs::remove_file(&index_path).unwrap();
    assert!(resolve(Some(start)).is_err());

    // Export skips unrelated damaged segment from another day and verifies the selected day.
    let day_root = TempDir::new("export-damage");
    let sub = Source::MtaSubway;
    let sub_rev = Uuid::now_v7();
    let mut spool = Spool::open(&day_root.0, 64 * 1024 * 1024).unwrap();
    spool
        .register_static_at(
            sub,
            sub_rev,
            start - TimeDelta::seconds(60),
            start - TimeDelta::seconds(60),
            start - TimeDelta::seconds(60),
            &[body_resp("infrastructure", None, b"{}")],
        )
        .unwrap();
    spool
        .append(
            sub,
            Record::Attempt(attempt(
                session,
                StreamKind::Realtime,
                start,
                AttemptOutcome::Success,
                Some(sub_rev),
                PayloadRef::Inline(vec![]),
            )),
        )
        .unwrap();
    spool
        .append(
            sub,
            Record::Attempt(attempt(
                session,
                StreamKind::Realtime,
                start + TimeDelta::days(1),
                AttemptOutcome::Success,
                Some(sub_rev),
                PayloadRef::Inline(vec![]),
            )),
        )
        .unwrap();
    spool.finish().unwrap();
    let files = super::spool::scan_segments(&day_root.0, sub).unwrap();
    fs::write(&files[1].path, b"broken").unwrap();
    let output = day_root.0.join("export");
    daily::export_day(&day_root.0, start.date_naive(), &output).unwrap();
    assert_eq!(inspect(&output, sub, false).unwrap().realtime.successful, 1);
    assert!(
        daily::export_day(
            &day_root.0,
            start.date_naive().succ_opt().unwrap(),
            &day_root.0.join("bad")
        )
        .is_err()
    );
}

#[tokio::test]
async fn njt_v3_replay_uses_registered_static_binding_and_original_clock() {
    use crate::fixtures::workload::decode_static;

    let root = TempDir::new("njt-static-v3");
    let source = Source::NjtBus;
    let rev_id = Uuid::now_v7();
    let expanded_at: DateTime<Utc> = "2026-07-01T03:59:59Z".parse().unwrap();
    let imported_at: DateTime<Utc> = "2026-07-01T04:00:01Z".parse().unwrap();
    let responses = [
        body_resp(
            "gtfs",
            None,
            include_bytes!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/njt_bus/static/basic/raw/patterns_gtfs.zip"
            )),
        ),
        CapturedResponse {
            name: "operating_patterns".into(),
            key: Some("0".into()),
            outcome: ResponseOutcome::Body(
                serde_json::to_vec(&serde_json::json!({
                    "features": [{
                        "attributes": {"OBJECTID": 1, "BUS_PATTERN": "801-3", "ROUTE_DIR": "801O"},
                        "geometry": {"paths": [[[-74.33059, 40.56729], [-74.35106, 40.55772]]]}
                    }],
                    "exceededTransferLimit": false
                }))
                .unwrap()
                .into(),
            ),
        },
    ];
    let mut spool = Spool::open(&root.0, 64 * 1024 * 1024).unwrap();
    let binding = spool
        .register_static_at(
            source,
            rev_id,
            imported_at,
            expanded_at,
            imported_at,
            &responses,
        )
        .unwrap();
    spool.finish().unwrap();

    let dataset = decode_static(&root.0, source, &binding).await.unwrap();
    dataset.validate().unwrap();
    let dates: std::collections::BTreeSet<_> = dataset
        .scheduled_trips
        .iter()
        .map(|trip| trip.start_date.to_string())
        .collect();
    assert_eq!(
        dates,
        ["2026-06-29", "2026-06-30", "2026-07-01"]
            .map(str::to_owned)
            .into()
    );
}

#[test]
fn poll_reader_streams_rotations_and_spool_rejects_backdated_capture() {
    use chrono::TimeDelta;
    let dir = TempDir::new("ordered-rotations");
    let mut spool = Spool::open(&dir.0, 64 * 1024 * 1024).unwrap();
    let source = Source::MtaBus;
    let session = Uuid::now_v7();
    let start: DateTime<Utc> = "2026-10-07T01:00:00Z".parse().unwrap();
    let record = |seconds| {
        Record::Attempt(attempt(
            session,
            StreamKind::Realtime,
            start + TimeDelta::seconds(seconds),
            AttemptOutcome::Failed,
            None,
            PayloadRef::Inline(vec![]),
        ))
    };
    for seconds in [0, 10, 3600] {
        spool.append(source, record(seconds)).unwrap();
    }
    assert!(spool.append(source, record(20)).is_err());
    spool.finish().unwrap();
    assert_eq!(scan_segments(&dir.0, source).unwrap().len(), 2);
    drop(spool);

    let reopened = Spool::open(&dir.0, 64 * 1024 * 1024).unwrap();
    assert_eq!(reopened.last_at(source), Some(start + TimeDelta::hours(1)));
    let mut reader =
        PollReader::open(&dir.0, source, Some(start + TimeDelta::seconds(1)), None).unwrap();
    for expected in [10, 3600] {
        assert_eq!(
            reader.next_attempt().unwrap().unwrap().event_at(),
            start + TimeDelta::seconds(expected)
        );
    }
    assert!(reader.next_attempt().unwrap().is_none());
}

#[test]
fn benchmark_coverage_splits_captured_gaps_and_excludes_failures_mode() {
    use crate::recording::format::GapReason;
    use chrono::TimeDelta;
    let dir = TempDir::new("coverage-mode-and-loss");
    let mut spool = Spool::open(&dir.0, 64 * 1024 * 1024).unwrap();
    let source = Source::MtaBus;
    let rev = Uuid::now_v7();
    let failures = Uuid::now_v7();
    let all = Uuid::now_v7();
    let start: DateTime<Utc> = "2026-10-07T00:57:50Z".parse().unwrap();
    let at = |seconds| start + TimeDelta::seconds(seconds);
    spool
        .register_static_at(
            source,
            rev,
            start,
            start,
            start,
            &[body_resp("infrastructure", None, b"{}")],
        )
        .unwrap();
    for seconds in [0, 30, 60, 90, 120, 150, 180, 210] {
        if seconds == 150 {
            spool
                .append(
                    source,
                    Record::Gap {
                        kind: Some(StreamKind::Realtime),
                        at: at(130),
                        dropped_events: 2,
                        dropped_bytes: 100,
                        reason: GapReason::QueueOverflow,
                    },
                )
                .unwrap();
        }
        let (session, mode) = if seconds <= 60 {
            (failures, CaptureMode::Failures)
        } else {
            (all, CaptureMode::All)
        };
        let mut poll = attempt(
            session,
            StreamKind::Realtime,
            at(seconds),
            AttemptOutcome::Degraded,
            Some(rev),
            PayloadRef::Inline(vec![]),
        );
        poll.mode = mode;
        spool.append(source, Record::Attempt(poll)).unwrap();
    }
    spool.finish().unwrap();
    let summary = inspect(&dir.0, source, false).unwrap();
    assert_eq!(
        summary.coverage.spans,
        [(at(90), at(120)), (at(150), at(210))]
    );

    let window = Window::resolve(
        &dir.0,
        &[source],
        None,
        TimeDelta::zero(),
        TimeDelta::minutes(1),
    )
    .unwrap();
    assert_eq!(window.from, at(150));
}
