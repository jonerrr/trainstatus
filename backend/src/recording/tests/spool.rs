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

#[test]
fn verified_binding_evicts_corrupt_or_missing_static_blob() {
    let dir = TempDir::new("binding-evict");
    let source = Source::MtaBus;
    let session = Uuid::now_v7();
    let rev = Uuid::now_v7();
    let t0: Timestamp = "2026-10-07T02:00:00Z".parse().unwrap();

    let mut spool = Spool::open(&dir.0, 64 * 1024 * 1024).unwrap();
    let binding = spool
        .register_static_at(
            source,
            rev,
            t0,
            t0,
            t0,
            &[body_resp("infrastructure", None, b"valid")],
        )
        .unwrap();
    assert!(spool.verified_binding(source, rev).unwrap().is_some());

    let static_file = dir
        .0
        .join(SPOOL_VERSION_DIR)
        .join(source.as_str())
        .join("static")
        .join(format!("{}.cbor.zst", binding.blob_digest));
    std::fs::remove_file(&static_file).unwrap();

    assert!(spool.verified_binding(source, rev).unwrap().is_none());
    spool
        .append(
            source,
            Record::Attempt(attempt(
                session,
                StreamKind::Realtime,
                t0 + SignedDuration::from_secs(5),
                AttemptOutcome::Success,
                Some(rev),
                PayloadRef::Inline(vec![]),
            )),
        )
        .unwrap();
    spool.finish().unwrap();
    drop(spool);

    let mut reopened = Spool::open(&dir.0, 64 * 1024 * 1024).unwrap();
    assert!(reopened.verified_binding(source, rev).unwrap().is_none());

    let mut reader = PollReader::open(&dir.0, source, None, None).unwrap();
    let rec = reader.next_attempt().unwrap().unwrap();
    assert!(rec.static_binding.is_none());
    assert!(rec.baseline_missing);
}

#[test]
fn clean_session_end_uses_index_and_truncated_first_active_frame_marks_unclean() {
    let dir = TempDir::new("clean-session-index");
    let source = Source::MtaSubway;
    let session = Uuid::now_v7();
    let t0: Timestamp = "2026-10-07T03:00:00Z".parse().unwrap();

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
    spool
        .append(
            source,
            Record::SessionEnded {
                id: session,
                at: t0 + SignedDuration::from_secs(10),
            },
        )
        .unwrap();
    spool.finish().unwrap();
    drop(spool);

    let segments = scan_segments(&dir.0, source).unwrap();
    assert_eq!(segments.len(), 1);
    assert!(segments[0].index.session_closed);

    // Replace the sealed segment body with invalid bytes while leaving its index intact
    // to prove Spool::open trusts index.session_closed without rescanning the segment.
    let seg_path = segments[0].path.clone();
    std::fs::write(&seg_path, b"not-zstd").unwrap();
    let reopened_clean = Spool::open(&dir.0, 64 * 1024 * 1024).unwrap();
    assert!(!reopened_clean.had_unclean_previous(source));
    drop(reopened_clean);

    // Leaving a truncated first frame in active.cbor must mark unclean_previous even
    // when the previous closed segment ended cleanly.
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
    drop(file);

    let reopened_unclean = Spool::open(&dir.0, 64 * 1024 * 1024).unwrap();
    assert!(reopened_unclean.had_unclean_previous(source));
    assert!(!active_path.exists());
}

#[test]
fn recover_active_truncates_zero_tails_but_rejects_mid_file_corruption() {
    let dir = TempDir::new("active-torn-tail");
    let source = Source::MtaBus;
    let session = Uuid::now_v7();
    let t0: Timestamp = "2026-10-07T04:00:00Z".parse().unwrap();
    let active_path = dir
        .0
        .join(SPOOL_VERSION_DIR)
        .join(source.as_str())
        .join("active.cbor");
    let write_record = |file: &mut std::fs::File, record: &Record| {
        let mut payload = Vec::new();
        ciborium::ser::into_writer(record, &mut payload).unwrap();
        let checksum = blake3::hash(&payload);
        let mut header = [0u8; 48];
        header[..4].copy_from_slice(MAGIC);
        header[4..8].copy_from_slice(&(payload.len() as u32).to_le_bytes());
        let header_checksum = blake3::hash(&header[..8]);
        header[8..16].copy_from_slice(&header_checksum.as_bytes()[..8]);
        header[16..].copy_from_slice(checksum.as_bytes());
        file.write_all(&header).unwrap();
        file.write_all(&payload).unwrap();
        (header, payload)
    };
    let make_attempt = |secs: i64| {
        Record::Attempt(attempt(
            session,
            StreamKind::Realtime,
            t0 + SignedDuration::from_secs(secs),
            AttemptOutcome::Success,
            None,
            PayloadRef::Inline(vec![]),
        ))
    };

    // (a) Zero-filled tail after a valid frame.
    std::fs::create_dir_all(active_path.parent().unwrap()).unwrap();
    let mut file = std::fs::File::create(&active_path).unwrap();
    let (h1, p1) = write_record(&mut file, &make_attempt(0));
    file.write_all(&[0u8; 128]).unwrap();
    drop(file);
    let mut spool = Spool::open(&dir.0, 64 * 1024 * 1024).unwrap();
    spool.finish().unwrap();
    drop(spool);
    let mut reader = PollReader::open(&dir.0, source, None, None).unwrap();
    assert!(reader.next_attempt().unwrap().is_some());
    assert!(reader.next_attempt().unwrap().is_none());
    drop(reader);

    // (b) Valid header with a zeroed body at the tail.
    let dir_b = TempDir::new("active-zero-body");
    let active_b = dir_b
        .0
        .join(SPOOL_VERSION_DIR)
        .join(source.as_str())
        .join("active.cbor");
    std::fs::create_dir_all(active_b.parent().unwrap()).unwrap();
    let mut file = std::fs::File::create(&active_b).unwrap();
    file.write_all(&h1).unwrap();
    file.write_all(&p1).unwrap();
    let (h2, p2) = write_record(&mut file, &make_attempt(5));
    let pos = h1.len() + p1.len() + h2.len();
    drop(file);
    let mut bytes = std::fs::read(&active_b).unwrap();
    bytes[pos..].fill(0);
    std::fs::write(&active_b, &bytes).unwrap();
    let mut spool = Spool::open(&dir_b.0, 64 * 1024 * 1024).unwrap();
    spool.finish().unwrap();
    drop(spool);
    let mut reader = PollReader::open(&dir_b.0, source, None, None).unwrap();
    assert!(reader.next_attempt().unwrap().is_some());
    assert!(reader.next_attempt().unwrap().is_none());
    drop(reader);

    // (c) Corrupt frame before a valid following frame must fail closed.
    let dir_c = TempDir::new("active-mid-corrupt");
    let active_c = dir_c
        .0
        .join(SPOOL_VERSION_DIR)
        .join(source.as_str())
        .join("active.cbor");
    std::fs::create_dir_all(active_c.parent().unwrap()).unwrap();
    let mut file = std::fs::File::create(&active_c).unwrap();
    file.write_all(&h1).unwrap();
    file.write_all(&p1).unwrap();
    file.write_all(&h2).unwrap();
    let mut corrupt_p2 = p2;
    corrupt_p2[0] ^= 0xff;
    file.write_all(&corrupt_p2).unwrap();
    write_record(&mut file, &make_attempt(10));
    drop(file);
    assert!(Spool::open(&dir_c.0, 64 * 1024 * 1024).is_err());
}
