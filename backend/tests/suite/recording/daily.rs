use std::fs;

use backend::{
    fixtures::{daily, window::Window, workload::Workload},
    recording::{
        format::{AttemptOutcome, GapReason, PayloadRef, Record, StreamKind},
        policy::CaptureMode,
        spool::{SegmentIndex, Spool, inspect, scan_segments},
    },
    source::Source,
    storage::codec,
};
use jiff::{SignedDuration, Timestamp};
use uuid::Uuid;

use super::{TempDir, attempt, body_resp};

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
    let before: Timestamp = "2026-10-06T23:59:00Z".parse().unwrap();
    let after: Timestamp = "2026-10-07T00:01:00Z".parse().unwrap();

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
        after + jiff::SignedDuration::from_secs(1),
        AttemptOutcome::Success,
        Some(rev_id),
        PayloadRef::Blob(payload_digest.clone()),
    );
    retry_rec.retry_of = Some(initial_id);
    spool.append(source, Record::Attempt(retry_rec)).unwrap();
    spool.finish().unwrap();

    daily::export_day(&src.0, jiff::civil::date(2026, 10, 7), &export_dir).unwrap();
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
fn coverage_excludes_failed_polls_and_rebuilds_index_and_export_verifies_day() {
    let root = TempDir::new("coverage");
    let source = Source::MtaBus;
    let session = Uuid::now_v7();
    let rev_id = Uuid::now_v7();
    let start: Timestamp = "2026-10-07T02:00:00Z".parse().unwrap();
    let mut spool = Spool::open(&root.0, 64 * 1024 * 1024).unwrap();
    spool
        .register_static_at(
            source,
            rev_id,
            start - SignedDuration::from_secs(60),
            start - SignedDuration::from_secs(60),
            start - SignedDuration::from_secs(60),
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
                    start + SignedDuration::from_secs(offset),
                    outcome,
                    Some(rev_id),
                    PayloadRef::Inline(vec![]),
                )),
            )
            .unwrap();
    }
    spool.finish().unwrap();

    let segments = scan_segments(&root.0, source).unwrap();
    assert_eq!(segments.len(), 1);
    let index_path = segments[0].path.with_extension("index");
    let resolve = |at| {
        Window::resolve(
            &root.0,
            &[source],
            at,
            SignedDuration::ZERO,
            SignedDuration::from_mins(2),
        )
    };
    assert!(resolve(Some(start)).is_err());
    assert_eq!(
        resolve(None).unwrap().from,
        start + SignedDuration::from_secs(180)
    );
    assert_eq!(
        segments.into_iter().next().unwrap().index.coverage.report()["gaps"][0]["seconds"],
        180
    );
    fs::write(&index_path, b"damaged cache").unwrap();
    assert_eq!(
        resolve(None).unwrap().from,
        start + SignedDuration::from_secs(180)
    );
    let summary = inspect(&root.0, source, true).unwrap();
    assert_eq!(
        codec::read::<SegmentIndex>(&index_path)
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
            start - SignedDuration::from_secs(60),
            start - SignedDuration::from_secs(60),
            start - SignedDuration::from_secs(60),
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
                start + SignedDuration::from_hours(24),
                AttemptOutcome::Success,
                Some(sub_rev),
                PayloadRef::Inline(vec![]),
            )),
        )
        .unwrap();
    spool.finish().unwrap();
    let files = scan_segments(&day_root.0, sub).unwrap();
    fs::write(&files[1].path, b"broken").unwrap();
    let output = day_root.0.join("export");
    daily::export_day(
        &day_root.0,
        start.to_zoned_datetime(jiff::tz::TimeZone::UTC).date(),
        &output,
    )
    .unwrap();
    assert_eq!(inspect(&output, sub, false).unwrap().realtime.successful, 1);
    assert!(
        daily::export_day(
            &day_root.0,
            start
                .to_zoned_datetime(jiff::tz::TimeZone::UTC)
                .date()
                .tomorrow()
                .ok()
                .unwrap(),
            &day_root.0.join("bad")
        )
        .is_err()
    );
}

#[test]
fn benchmark_coverage_splits_captured_gaps_and_excludes_failures_mode() {
    let dir = TempDir::new("coverage-mode-and-loss");
    let mut spool = Spool::open(&dir.0, 64 * 1024 * 1024).unwrap();
    let source = Source::MtaBus;
    let rev = Uuid::now_v7();
    let failures = Uuid::now_v7();
    let all = Uuid::now_v7();
    let start: Timestamp = "2026-10-07T00:57:50Z".parse().unwrap();
    let at = |seconds| start + SignedDuration::from_secs(seconds);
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
        SignedDuration::ZERO,
        SignedDuration::from_mins(1),
    )
    .unwrap();
    assert_eq!(window.from, at(150));
}
