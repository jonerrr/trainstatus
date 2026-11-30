use super::*;
use crate::{
    app::LocalApplication,
    feed::{Alert, EntitySelector, FeedEntity, FeedHeader, FeedMessage, MercuryAlert},
    fixtures::{
        daily,
        replay::{self, Options},
    },
    storage::store::Storage,
    utils::clock::Clock,
};
use prost::Message;
use std::sync::Mutex;

#[tokio::test]
async fn replay_across_daily_spools_matches_the_original_recording() {
    let folder = std::env::temp_dir().join(format!("trainstatus-replay-{}", uuid::Uuid::new_v4()));
    let spool_dir = folder.join("spool");
    let mut spool = Spool::open(&spool_dir, 256 * 1024 * 1024).unwrap();
    let source = Source::MtaSubway;
    let midnight: DateTime<Utc> = "2026-10-07T00:00:00Z".parse().unwrap();
    let before_midnight = midnight - chrono::Duration::seconds(30);
    let after_midnight = midnight + chrono::Duration::seconds(30);
    let poll = |kind, at, static_id, responses| {
        Record::Poll(Poll {
            kind,
            sequence: 0,
            scheduled_at: at,
            started_at: at,
            completed_at: at,
            outcome: PollOutcome::Success,
            static_id,
            static_activated_at: (kind == FixtureKind::Static).then_some(at),
            responses,
        })
    };
    let fixture = |name: &str, path: &str| CapturedResponse {
        name: name.to_owned(),
        key: None,
        outcome: ResponseOutcome::Body(
            std::fs::read(
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("tests/fixtures/mta_subway")
                    .join(path),
            )
            .unwrap(),
        ),
    };
    let Record::Poll(mut activation) = poll(
        FixtureKind::Static,
        midnight - chrono::Duration::hours(1),
        None,
        vec![
            fixture("infrastructure", "static/basic/raw/infrastructure.json"),
            fixture("exit_strategy", "static/basic/raw/exit_strategy.json"),
        ],
    ) else {
        unreachable!()
    };
    spool.static_store().stage(source, &mut activation).unwrap();
    let static_id = activation.static_id.clone().unwrap();
    spool.append(source, Record::Poll(activation)).unwrap();
    spool.finish().unwrap();
    drop(spool);

    let raw_segment = folder.join("polls.cbor");
    let mut file = File::create(&raw_segment).unwrap();
    let mut write_poll = |record| write_frame(&mut file, &encode(&record).unwrap()).unwrap();
    let realtime = |at| {
        poll(
            FixtureKind::Realtime,
            at,
            Some(static_id.clone()),
            vec![fixture("trips", "realtime/basic/raw/trips.json")],
        )
    };
    let alerts = |at: DateTime<Utc>, mercury: bool| {
        let feed = FeedMessage {
            header: FeedHeader {
                gtfs_realtime_version: "2.0".into(),
                ..Default::default()
            },
            entity: vec![FeedEntity {
                id: "test-alert".into(),
                alert: Some(Alert {
                    mercury_alert: mercury.then(|| MercuryAlert {
                        created_at: before_midnight.timestamp() as u64,
                        updated_at: before_midnight.timestamp() as u64,
                        ..Default::default()
                    }),
                    informed_entity: ["A", "UNKNOWN"]
                        .into_iter()
                        .map(|route| EntitySelector {
                            route_id: Some(route.into()),
                            ..Default::default()
                        })
                        .collect(),
                    ..Default::default()
                }),
                ..Default::default()
            }],
        };
        poll(
            FixtureKind::Alerts,
            at,
            Some(static_id.clone()),
            vec![CapturedResponse {
                name: "mta_subway_alerts".into(),
                key: None,
                outcome: ResponseOutcome::Body(feed.encode_to_vec()),
            }],
        )
    };
    write_poll(realtime(before_midnight));
    write_poll(alerts(midnight, true));
    write_poll(realtime(midnight));
    let cleared_at = midnight + chrono::Duration::seconds(15);
    write_poll(alerts(cleared_at, false));
    write_poll(realtime(after_midnight));
    drop(file);
    let segments_dir = spool_dir.join(format!("v1/{source}/segments"));
    let closed = close_active(
        &raw_segment,
        &segments_dir,
        Some(&PollBounds {
            first: before_midnight,
            last: after_midnight,
            static_id: Some(static_id.clone()),
        }),
    )
    .unwrap();
    seal(&closed).unwrap();

    let earlier_day = folder.join("earlier-day");
    let later_day = folder.join("later-day");
    daily::export_day(&spool_dir, before_midnight.date_naive(), &earlier_day).unwrap();
    daily::export_day(&spool_dir, midnight.date_naive(), &later_day).unwrap();
    let segments = scan_segments(&later_day, source).unwrap();
    assert_eq!(segments.len(), 1);
    assert_eq!(segments[0].first_at, before_midnight);
    assert_eq!(segments[0].last_at, after_midnight);

    let merged = folder.join("merged");
    daily::restore_days(&[later_day.clone(), earlier_day], &merged).unwrap();
    assert_eq!(inspect(&merged, source).unwrap().segments, 2);

    // The range in the filename must let replay skip this segment without opening it,
    // even though it begins in the same hour as the end of replay.
    for outside in [before_midnight - chrono::Duration::hours(2), after_midnight] {
        let corrupt = folder.join("corrupt.cbor");
        fs::write(&corrupt, b"corrupt segment").unwrap();
        let closed = close_active(
            &corrupt,
            &segments_dir,
            Some(&PollBounds {
                first: outside,
                last: outside,
                static_id: None,
            }),
        )
        .unwrap();
        fs::rename(&closed, closed.with_extension("cbor.zst")).unwrap();
    }

    let options = |root, name, from| Options {
        root,
        data_dir: folder.join(name),
        sources: vec![source],
        from: Some(from),
        to: Some(after_midnight),
        warmup_from: None,
        paced: false,
    };
    let original = replay::replay(options(spool_dir, "original", before_midnight))
        .await
        .unwrap();
    let joined = replay::replay(options(merged.clone(), "merged-state", before_midnight))
        .await
        .unwrap();
    let single = replay::replay(options(later_day.clone(), "single", midnight))
        .await
        .unwrap();
    assert_eq!(original.realtime_applied, 2);
    assert_eq!(joined.realtime_applied, original.realtime_applied);
    assert_eq!(single.realtime_applied, 1);
    assert_eq!(single.static_imports, 1);
    for report in [&original, &joined, &single] {
        assert_eq!(report.last_realtime_commit_at, Some(midnight));
        assert_eq!(report.alerts_applied, 2);
        assert_eq!(report.empty_polls_applied, 1);
    }

    let open = |name| {
        let clock = Clock::Recorded(Arc::new(Mutex::new(midnight)));
        LocalApplication::open(Storage::open(folder.join(name)).unwrap(), clock).unwrap()
    };
    let original_service = open("original")
        .ingestor
        .history()
        .load(source, midnight, None)
        .await
        .unwrap();
    let joined_service = open("merged-state")
        .ingestor
        .history()
        .load(source, midnight, None)
        .await
        .unwrap();
    assert!(!original_service.trips.is_empty());
    assert_eq!(joined_service.trips, original_service.trips);
    assert_eq!(joined_service.stop_times, original_service.stop_times);
    for name in ["original", "single"] {
        let local = open(name);
        let alerts = local
            .state
            .alerts
            .get_all(source, Some(midnight))
            .await
            .unwrap();
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].recorded_at, midnight);
        assert_eq!(alerts[0].entities.len(), 1);
        assert_eq!(alerts[0].entities[0].route_id.as_deref(), Some("A"));
        assert!(
            local
                .state
                .alerts
                .get_all(source, Some(cleared_at))
                .await
                .unwrap()
                .is_empty()
        );
    }

    let missing = folder.join("missing");
    std::fs::remove_file(later_day.join(format!("v1/{source}/static/{static_id}.cbor.zst")))
        .unwrap();
    let error = daily::restore_days(std::slice::from_ref(&later_day), &missing).unwrap_err();
    assert!(format!("{error:#}").contains(&static_id));
    assert!(!missing.exists());

    let conflicting = &segments[0].path;
    fs::remove_file(conflicting).unwrap();
    fs::write(conflicting, b"different bytes at the same path").unwrap();
    let output = folder.join("conflicting");
    let error = daily::restore_days(&[merged, later_day], &output).unwrap_err();
    assert!(format!("{error:#}").contains("conflicting spool file"));
    assert!(!output.exists());
    std::fs::remove_dir_all(folder).unwrap();
}
