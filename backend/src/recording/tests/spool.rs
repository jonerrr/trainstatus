use std::{fs::OpenOptions, io::Write};

use jiff::{SignedDuration, Timestamp};
use uuid::Uuid;

use super::{TempDir, attempt, body_resp};
use crate::{
    recording::{
        format::{AttemptOutcome, MAGIC, PayloadRef, Record, SPOOL_VERSION_DIR, StreamKind},
        policy::CaptureMode,
        spool::{
            PollReader, Spool, inspect, load_payload_blob, load_static_blob, payload_file_path,
            scan_segments,
        },
    },
    source::Source,
};

#[test]
fn identical_static_bytes_on_two_dates_keep_distinct_bindings_and_pin_old_revision() {
    let dir = TempDir::new("bindings");
    let source = Source::NjtBus;
    let session = Uuid::now_v7();
    let rev1 = Uuid::now_v7();
    let rev2 = Uuid::now_v7();
    let day1: Timestamp = "2026-10-07T02:00:00Z".parse().unwrap();
    let day2: Timestamp = "2026-10-08T02:00:00Z".parse().unwrap();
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
        day2 + jiff::SignedDuration::from_secs(5),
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
        day2 + jiff::SignedDuration::from_secs(10),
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
    let t0: Timestamp = "2026-10-07T01:00:00Z".parse().unwrap();
    let t1 = t0 + jiff::SignedDuration::from_secs(10);
    let t2 = t0 + jiff::SignedDuration::from_secs(20);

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
        t2 + SignedDuration::from_nanos(1),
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
    file.write_all(MAGIC).unwrap();
    file.write_all(b"partial").unwrap();
    drop(file);

    let mut reopened = Spool::open(&dir.0, 64 * 1024 * 1024).unwrap();
    assert!(reopened.had_unclean_previous(source));
    reopened
        .append(
            source,
            Record::SessionEnded {
                id: session,
                at: t2 + jiff::SignedDuration::from_secs(5),
            },
        )
        .unwrap();
    reopened.finish().unwrap();

    let mut reader = PollReader::open(&dir.0, source, None, None).unwrap();
    let first = reader.next_attempt().unwrap().unwrap();
    let second = reader.next_attempt().unwrap().unwrap();
    assert_eq!(first.event_at(), t2);
    assert_eq!(second.event_at(), t2 + SignedDuration::from_nanos(1));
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
fn poll_reader_streams_rotations_and_spool_rejects_backdated_capture() {
    let dir = TempDir::new("ordered-rotations");
    let mut spool = Spool::open(&dir.0, 64 * 1024 * 1024).unwrap();
    let source = Source::MtaBus;
    let session = Uuid::now_v7();
    let start: Timestamp = "2026-10-07T01:00:00Z".parse().unwrap();
    let record = |seconds| {
        Record::Attempt(attempt(
            session,
            StreamKind::Realtime,
            start + SignedDuration::from_secs(seconds),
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
    assert_eq!(
        reopened.last_at(source),
        Some(start + SignedDuration::from_hours(1))
    );
    let mut reader = PollReader::open(
        &dir.0,
        source,
        Some(start + SignedDuration::from_secs(1)),
        None,
    )
    .unwrap();
    for expected in [10, 3600] {
        assert_eq!(
            reader.next_attempt().unwrap().unwrap().event_at(),
            start + SignedDuration::from_secs(expected)
        );
    }
    assert!(reader.next_attempt().unwrap().is_none());
}
