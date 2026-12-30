use std::{fs, path::Path};

use backend::{
    integrations::provider::{CapturedResponse, ResponseOutcome},
    recording::{
        format::{AttemptOutcome, AttemptRecord, FailureStage, PayloadRef, Record, StreamKind},
        spool::Spool,
    },
    source::Source,
    storage::store::Storage,
    utils::clock::Clock,
};
use fixtures::{
    failures,
    replay::{self, Options},
};
use jiff::{SignedDuration, Timestamp};
use uuid::Uuid;

use crate::support::{TestContext, fixture_root};

fn base_time() -> Timestamp {
    "2026-10-07T00:00:00Z".parse().unwrap()
}

fn read_fixture(name: &str, rel: &str) -> CapturedResponse {
    CapturedResponse {
        name: name.to_owned(),
        key: None,
        outcome: ResponseOutcome::Body(
            fs::read(fixture_root().join("mta_subway").join(rel))
                .unwrap()
                .into(),
        ),
    }
}

fn seed_failure_spool(root: &Path) -> (Uuid, Uuid, Uuid) {
    let source = Source::MtaSubway;
    let session = Uuid::now_v7();
    let rev1 = Uuid::now_v7();
    let t0 = base_time();
    let static_at = t0 - SignedDuration::from_secs(120);
    let mut spool = Spool::open(root, 256 * 1024 * 1024).unwrap();
    let infra = read_fixture("infrastructure", "static/basic/raw/infrastructure.json");
    let exits = read_fixture("exit_strategy", "static/basic/raw/exit_strategy.json");
    let binding = spool
        .register_static_at(
            source,
            rev1,
            static_at,
            static_at,
            static_at,
            &[infra, exits],
        )
        .unwrap();

    spool
        .append(
            source,
            Record::Attempt(AttemptRecord {
                event_id: Uuid::now_v7(),
                session_id: session,
                mode: backend::recording::policy::CaptureMode::All,
                kind: StreamKind::Static,
                started_at: static_at,
                completed_at: static_at,
                captured_at: static_at,
                outcome: AttemptOutcome::Success,
                failure_stage: None,
                failed_input: None,
                static_revision_id: Some(rev1),
                static_binding: Some(binding),
                baseline_missing: false,
                retry_of: None,
                payload: PayloadRef::Inline(vec![]),
            }),
        )
        .unwrap();

    let trips = read_fixture("trips", "realtime/basic/raw/trips.json");
    let payload_digest = spool.stage_payload(source, &[trips]).unwrap();
    let decode_event_id = Uuid::now_v7();
    for (offset, id) in [(0, decode_event_id), (15, Uuid::now_v7())] {
        let at = t0 + SignedDuration::from_secs(offset);
        spool
            .append(
                source,
                Record::Attempt(AttemptRecord {
                    event_id: id,
                    session_id: session,
                    mode: backend::recording::policy::CaptureMode::All,
                    kind: StreamKind::Realtime,
                    started_at: at,
                    completed_at: at,
                    captured_at: at,
                    outcome: AttemptOutcome::Failed,
                    failure_stage: Some(FailureStage::Decode),
                    failed_input: Some("trips".into()),
                    static_revision_id: Some(rev1),
                    static_binding: None,
                    baseline_missing: false,
                    retry_of: None,
                    payload: PayloadRef::Blob(payload_digest.clone()),
                }),
            )
            .unwrap();
    }

    let status_event_id = Uuid::now_v7();
    let at_503 = t0 + SignedDuration::from_secs(30);
    spool
        .append(
            source,
            Record::Attempt(AttemptRecord {
                event_id: status_event_id,
                session_id: session,
                mode: backend::recording::policy::CaptureMode::All,
                kind: StreamKind::Realtime,
                started_at: at_503,
                completed_at: at_503,
                captured_at: at_503,
                outcome: AttemptOutcome::Failed,
                failure_stage: Some(FailureStage::Fetch),
                failed_input: Some("trips".into()),
                static_revision_id: Some(rev1),
                static_binding: None,
                baseline_missing: false,
                retry_of: None,
                payload: PayloadRef::Inline(vec![CapturedResponse {
                    name: "trips".into(),
                    key: None,
                    outcome: ResponseOutcome::Http(503),
                }]),
            }),
        )
        .unwrap();

    // Failed static candidate carrying valid bytes — retry must isolate it from rev1.
    let at_cand = t0 + SignedDuration::from_secs(45);
    let cand_infra = read_fixture("infrastructure", "static/basic/raw/infrastructure.json");
    let cand_exits = read_fixture("exit_strategy", "static/basic/raw/exit_strategy.json");
    let cand_digest = spool
        .stage_payload(source, &[cand_infra, cand_exits])
        .unwrap();
    spool
        .append(
            source,
            Record::Attempt(AttemptRecord {
                event_id: Uuid::now_v7(),
                session_id: session,
                mode: backend::recording::policy::CaptureMode::All,
                kind: StreamKind::Static,
                started_at: at_cand,
                completed_at: at_cand,
                captured_at: at_cand,
                outcome: AttemptOutcome::Failed,
                failure_stage: Some(FailureStage::Decode),
                failed_input: Some("infrastructure".into()),
                static_revision_id: None,
                static_binding: None,
                baseline_missing: false,
                retry_of: None,
                payload: PayloadRef::Blob(cand_digest),
            }),
        )
        .unwrap();

    spool.finish().unwrap();
    (rev1, decode_event_id, status_event_id)
}

#[tokio::test]
async fn failure_archive_extract_and_retry_recovers_realtime_and_isolates_static_candidate() {
    let ctx = TestContext::new();
    let spool = ctx.path().join("spool");
    let (rev1, decode_event_id, status_event_id) = seed_failure_spool(&spool);

    let entries = failures::list_failures(&spool, &[Source::MtaSubway], None, None).unwrap();
    assert_eq!(entries.len(), 3);

    let decode_entry = entries
        .iter()
        .find(|e| e.event_id == decode_event_id)
        .unwrap();
    assert_eq!(decode_entry.stage, Some(FailureStage::Decode));
    assert_eq!(decode_entry.repeat_count, 2);
    assert!(decode_entry.has_body_bytes);
    assert!(decode_entry.missing_dependencies.is_empty());

    let status_entry = entries
        .iter()
        .find(|e| e.event_id == status_event_id)
        .unwrap();
    assert_eq!(status_entry.stage, Some(FailureStage::Fetch));
    assert!(!status_entry.has_body_bytes);
    assert!(
        status_entry
            .missing_dependencies
            .contains(&"response_bytes")
    );

    let extract_dir = ctx.path().join("extracted");
    let extracted = failures::extract_event(
        &spool,
        decode_event_id,
        &extract_dir,
        Some(base_time() - SignedDuration::from_secs(120)),
    )
    .unwrap();
    assert_eq!(extracted.event_id, decode_event_id);
    assert!(extracted.warmup_events >= 1);
    assert!(extract_dir.join("case.json").is_file());
    let summary =
        backend::recording::spool::inspect(&extract_dir, Source::MtaSubway, false).unwrap();
    assert_eq!(summary.segments, 1);
    assert_eq!(summary.static_revisions, 1);
    assert_eq!(summary.payload_blobs, 1);
    assert_eq!(
        summary.realtime.failed + summary.static_refresh.successful,
        extracted.warmup_events as u64 + 1
    );
    let extract_replay = replay::replay(Options {
        root: extract_dir.clone(),
        data_dir: ctx.path().join("extracted-replay"),
        sources: vec![Source::MtaSubway],
        from: None,
        to: None,
        warmup_from: None,
        paced: false,
        record_timings: false,
        retry_failures: true,
        speed: 1.0,
        serve_addr: None,
        derive_trajectories: false,
    })
    .await
    .unwrap();
    assert_eq!(extract_replay.retry_outcomes.recovered, 1);
    assert_eq!(extract_replay.retry_outcomes.still_failing, 0);
    let case_text = fs::read_to_string(extract_dir.join("case.json")).unwrap();
    for forbidden in [
        "Authorization",
        "Cookie",
        "http://",
        "https://",
        "api_key",
        "password",
        "token",
    ] {
        assert!(
            !case_text.contains(forbidden),
            "exported metadata leaked {forbidden}"
        );
    }

    // Default replay preserves recorded failures without retrying them.
    let default_data = ctx.path().join("default-replay");
    let default_report = replay::replay(Options {
        root: spool.clone(),
        data_dir: default_data,
        sources: vec![Source::MtaSubway],
        from: Some(base_time()),
        to: None,
        warmup_from: None,
        paced: false,
        record_timings: false,
        retry_failures: false,
        speed: 1.0,
        serve_addr: None,
        derive_trajectories: false,
    })
    .await
    .unwrap();
    assert_eq!(default_report.failed_polls, 4);
    assert_eq!(default_report.realtime_applied, 0);
    assert_eq!(default_report.retry_outcomes.recovered, 0);

    // Retry replay recovers valid realtime polls and isolates the failed static candidate.
    let retry_data = ctx.path().join("retry-replay");
    let (retry_report, local) = replay::replay_with_app(Options {
        root: spool,
        data_dir: retry_data.clone(),
        sources: vec![Source::MtaSubway],
        from: Some(base_time()),
        to: None,
        warmup_from: None,
        paced: false,
        record_timings: false,
        retry_failures: true,
        speed: 1.0,
        serve_addr: None,
        derive_trajectories: false,
    })
    .await
    .unwrap();
    assert_eq!(retry_report.retry_outcomes.recovered, 3);
    assert_eq!(retry_report.retry_outcomes.insufficient_context, 1);
    assert_eq!(retry_report.retry_outcomes.still_failing, 0);
    assert_eq!(
        local
            .network
            .network_index()
            .get(Source::MtaSubway)
            .unwrap()
            .revision_id,
        rev1
    );
    drop(local);

    let reopened = backend::app::LocalApplication::open(
        Storage::open(&retry_data).unwrap(),
        Clock::Recorded(std::sync::Arc::new(std::sync::Mutex::new(
            base_time() + SignedDuration::from_secs(60),
        ))),
        backend::config::MapAssetsConfig::default(),
        None,
    )
    .unwrap();
    let service = reopened
        .ingestor
        .history()
        .load(
            Source::MtaSubway,
            base_time() + SignedDuration::from_secs(15),
            None,
        )
        .await
        .unwrap();
    let trip = service
        .trips
        .iter()
        .find(|trip| trip.original_id == "06 2236  MOT/BBR")
        .expect("recovered trip must survive reopen");
    assert_eq!(trip.updated_at.as_second(), 1_791_340_598);
}

#[tokio::test]
async fn extract_with_blob_warmup_preserves_all_referenced_blobs() {
    let ctx = TestContext::new();
    let spool = ctx.path().join("warmup-blob-spool");
    let source = Source::MtaSubway;
    let session = Uuid::now_v7();
    let rev = Uuid::now_v7();
    let t0 = base_time();
    let mut writer = Spool::open(&spool, 256 * 1024 * 1024).unwrap();
    let binding = writer
        .register_static_at(
            source,
            rev,
            t0 - SignedDuration::from_secs(120),
            t0 - SignedDuration::from_secs(120),
            t0 - SignedDuration::from_secs(120),
            &[
                read_fixture("infrastructure", "static/basic/raw/infrastructure.json"),
                read_fixture("exit_strategy", "static/basic/raw/exit_strategy.json"),
            ],
        )
        .unwrap();
    writer
        .append(
            source,
            Record::Attempt(AttemptRecord {
                event_id: Uuid::now_v7(),
                session_id: session,
                mode: backend::recording::policy::CaptureMode::All,
                kind: StreamKind::Static,
                started_at: t0 - SignedDuration::from_secs(120),
                completed_at: t0 - SignedDuration::from_secs(120),
                captured_at: t0 - SignedDuration::from_secs(120),
                outcome: AttemptOutcome::Success,
                failure_stage: None,
                failed_input: None,
                static_revision_id: Some(rev),
                static_binding: Some(binding),
                baseline_missing: false,
                retry_of: None,
                payload: PayloadRef::Inline(vec![]),
            }),
        )
        .unwrap();
    let warmup_digest = writer
        .stage_payload(
            source,
            &[read_fixture("trips", "realtime/basic/raw/trips.json")],
        )
        .unwrap();
    writer
        .append(
            source,
            Record::Attempt(AttemptRecord {
                event_id: Uuid::now_v7(),
                session_id: session,
                mode: backend::recording::policy::CaptureMode::All,
                kind: StreamKind::Realtime,
                started_at: t0 - SignedDuration::from_secs(30),
                completed_at: t0 - SignedDuration::from_secs(30),
                captured_at: t0 - SignedDuration::from_secs(30),
                outcome: AttemptOutcome::Failed,
                failure_stage: Some(FailureStage::Decode),
                failed_input: Some("trips".into()),
                static_revision_id: Some(rev),
                static_binding: None,
                baseline_missing: false,
                retry_of: None,
                payload: PayloadRef::Blob(warmup_digest),
            }),
        )
        .unwrap();
    let target_id = Uuid::now_v7();
    let target_digest = writer
        .stage_payload(
            source,
            &[CapturedResponse {
                name: "trips".into(),
                key: None,
                outcome: ResponseOutcome::Http(503),
            }],
        )
        .unwrap();
    writer
        .append(
            source,
            Record::Attempt(AttemptRecord {
                event_id: target_id,
                session_id: session,
                mode: backend::recording::policy::CaptureMode::All,
                kind: StreamKind::Realtime,
                started_at: t0,
                completed_at: t0,
                captured_at: t0,
                outcome: AttemptOutcome::Failed,
                failure_stage: Some(FailureStage::Fetch),
                failed_input: Some("trips".into()),
                static_revision_id: Some(rev),
                static_binding: None,
                baseline_missing: false,
                retry_of: None,
                payload: PayloadRef::Blob(target_digest),
            }),
        )
        .unwrap();
    writer.finish().unwrap();

    let extract_dir = ctx.path().join("extracted-warmup");
    let case = failures::extract_event(
        &spool,
        target_id,
        &extract_dir,
        Some(t0 - SignedDuration::from_secs(120)),
    )
    .unwrap();
    assert_eq!(case.warmup_events, 2);
    let summary = backend::recording::spool::inspect(&extract_dir, source, false).unwrap();
    assert_eq!(summary.static_revisions, 1);
    assert_eq!(summary.payload_blobs, 2);
}

#[tokio::test]
async fn replay_keeps_new_catalog_while_deriving_trajectories_for_an_older_pinned_poll() {
    let ctx = TestContext::new();
    let spool = ctx.path().join("traj-spool");
    let source = Source::MtaSubway;
    let session = Uuid::now_v7();
    let old_revision = Uuid::now_v7();
    let active_revision = Uuid::now_v7();
    let t0 = base_time();
    let static_at = t0 - SignedDuration::from_secs(60);

    let mut writer = Spool::open(&spool, 256 * 1024 * 1024).unwrap();
    let static_responses = [
        read_fixture("infrastructure", "static/basic/raw/infrastructure.json"),
        read_fixture("exit_strategy", "static/basic/raw/exit_strategy.json"),
    ];
    for (revision, at) in [
        (old_revision, static_at),
        (active_revision, t0 - SignedDuration::from_secs(10)),
    ] {
        let binding = writer
            .register_static_at(
                source,
                revision,
                if revision == active_revision {
                    static_at - SignedDuration::from_secs(1)
                } else {
                    static_at
                },
                at,
                at,
                &static_responses,
            )
            .unwrap();
        writer
            .append(
                source,
                Record::Attempt(AttemptRecord {
                    event_id: Uuid::now_v7(),
                    session_id: session,
                    mode: backend::recording::policy::CaptureMode::All,
                    kind: StreamKind::Static,
                    started_at: at,
                    completed_at: at,
                    captured_at: at,
                    outcome: AttemptOutcome::Success,
                    failure_stage: None,
                    failed_input: None,
                    static_revision_id: Some(revision),
                    static_binding: Some(binding),
                    baseline_missing: false,
                    retry_of: None,
                    payload: PayloadRef::Inline(vec![]),
                }),
            )
            .unwrap();
    }
    writer
        .append(
            source,
            Record::Attempt(AttemptRecord {
                event_id: Uuid::now_v7(),
                session_id: session,
                mode: backend::recording::policy::CaptureMode::All,
                kind: StreamKind::Realtime,
                started_at: t0 - SignedDuration::from_secs(20),
                completed_at: t0,
                captured_at: t0,
                outcome: AttemptOutcome::Success,
                failure_stage: None,
                failed_input: None,
                static_revision_id: Some(old_revision),
                static_binding: None,
                baseline_missing: false,
                retry_of: None,
                payload: PayloadRef::Inline(vec![read_fixture(
                    "trips",
                    "realtime/basic/raw/trips.json",
                )]),
            }),
        )
        .unwrap();
    writer.finish().unwrap();

    let data_dir = ctx.path().join("traj-replay");
    let (report, local) = replay::replay_with_app(Options {
        root: spool,
        data_dir,
        sources: vec![source],
        from: None,
        to: None,
        warmup_from: None,
        paced: false,
        record_timings: false,
        retry_failures: false,
        speed: 1.0,
        serve_addr: None,
        derive_trajectories: true,
    })
    .await
    .unwrap();
    assert_eq!(report.realtime_applied, 1);
    assert_eq!(report.static_imports, 2);
    assert_eq!(
        local
            .network
            .network_index()
            .get(source)
            .unwrap()
            .revision_id,
        active_revision,
    );
    assert_eq!(
        local
            .ingestor
            .live_snapshots
            .get(source)
            .unwrap()
            .network_revision
            .revision_id,
        old_revision,
    );
    let snap = local
        .state
        .trajectories
        .snapshot(source, None)
        .await
        .unwrap()
        .expect("live trajectory snapshot must be derived during replay");
    assert!(!snap.trips.is_empty());
}

#[test]
fn list_failures_and_extract_reject_missing_spool_root() {
    let ctx = TestContext::new();
    let empty = ctx.path().join("not-a-spool");
    fs::create_dir(&empty).unwrap();
    assert!(failures::list_failures(&empty, &[Source::MtaSubway], None, None).is_err());
    assert!(
        failures::extract_event(&empty, Uuid::now_v7(), &ctx.path().join("out"), None).is_err()
    );
}

#[test]
fn extract_event_does_not_double_count_retry_chain_in_warmup_events() {
    let ctx = TestContext::new();
    let spool = ctx.path().join("retry-warmup-spool");
    let source = Source::MtaSubway;
    let session = Uuid::now_v7();
    let t0 = base_time();
    let mut writer = Spool::open(&spool, 64 * 1024 * 1024).unwrap();
    let parent_id = Uuid::now_v7();
    let child_id = Uuid::now_v7();
    let unrelated_id = Uuid::now_v7();

    for (id, offset, retry_of) in [
        (unrelated_id, -20, None),
        (parent_id, -10, None),
        (child_id, 0, Some(parent_id)),
    ] {
        let at = t0 + SignedDuration::from_secs(offset);
        writer
            .append(
                source,
                Record::Attempt(AttemptRecord {
                    event_id: id,
                    session_id: session,
                    mode: backend::recording::policy::CaptureMode::All,
                    kind: StreamKind::Realtime,
                    started_at: at,
                    completed_at: at,
                    captured_at: at,
                    outcome: AttemptOutcome::Failed,
                    failure_stage: Some(FailureStage::Fetch),
                    failed_input: Some("trips".into()),
                    static_revision_id: None,
                    static_binding: None,
                    baseline_missing: false,
                    retry_of,
                    payload: PayloadRef::Inline(vec![]),
                }),
            )
            .unwrap();
    }
    writer.finish().unwrap();

    let out = ctx.path().join("extracted-retry");
    let case = failures::extract_event(
        &spool,
        child_id,
        &out,
        Some(t0 - SignedDuration::from_secs(30)),
    )
    .unwrap();
    assert_eq!(case.retry_chain, vec![parent_id, child_id]);
    assert_eq!(case.warmup_events, 1);
}
