use super::*;
use crate::fixtures::recording::Poll;

struct TempRoot(PathBuf);

impl TempRoot {
    fn new() -> Self {
        Self(std::env::temp_dir().join(format!("trainstatus-recording-test-{}", Uuid::new_v4())))
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn poll(kind: FixtureKind, outcome: PollOutcome) -> Poll {
    let at = DateTime::from_timestamp(1_780_000_000, 0).unwrap();
    Poll {
        kind,
        outcome,
        static_id: None,
        sequence: 0,
        scheduled_at: at,
        started_at: at,
        completed_at: at,
        static_activated_at: (kind == FixtureKind::Static && outcome == PollOutcome::Success)
            .then_some(at),
        responses: vec![CapturedResponse {
            name: "feed".to_owned(),
            key: None,
            outcome: ResponseOutcome::Body(b"fixture bytes".to_vec()),
        }],
    }
}

fn activate(spool: &mut Spool, source: Source) -> String {
    let mut poll = poll(FixtureKind::Static, PollOutcome::Success);
    spool.static_store().stage(source, &mut poll).unwrap();
    let id = poll.static_id.clone().unwrap();
    spool.append(source, Record::Poll(poll)).unwrap();
    id
}

#[test]
fn restart_recovers_complete_polls_and_preserves_static_revision() {
    let root = TempRoot::new();
    let source = Source::NjtBus;
    let mut spool = Spool::open(&root.0, 1_000_000).unwrap();
    assert!(Spool::open(&root.0, 1_000_000).is_err());
    let revision = activate(&mut spool, source);
    spool
        .append(
            source,
            Record::Poll(poll(FixtureKind::Realtime, PollOutcome::Success)),
        )
        .unwrap();
    drop(spool);

    let mut tail = OpenOptions::new()
        .append(true)
        .open(root.0.join("v1/njt_bus/active.cbor"))
        .unwrap();
    tail.write_all(b"TFX1 partial frame").unwrap();
    drop(tail);

    let mut spool = Spool::open(&root.0, 1_000_000).unwrap();
    assert_eq!(
        spool.sources[source.index()].static_id.as_ref(),
        Some(&revision)
    );
    let same_revision = activate(&mut spool, source);
    assert_eq!(same_revision, revision);
    spool
        .append(
            source,
            Record::Poll(poll(FixtureKind::Realtime, PollOutcome::Empty)),
        )
        .unwrap();
    spool
        .append(
            source,
            Record::Poll(poll(FixtureKind::Realtime, PollOutcome::Failed)),
        )
        .unwrap();
    spool.finish().unwrap();

    let summary = inspect(&root.0, source).unwrap();
    assert_eq!(summary.segments, 2);
    assert_eq!(summary.static_revisions, 1);
    assert_eq!(summary.static_refresh.successful, 2);
    assert_eq!(summary.realtime.successful, 1);
    assert_eq!(summary.realtime.empty, 1);
    assert_eq!(summary.realtime.failed, 1);
    assert_eq!(summary.realtime_without_static, 0);

    fs::remove_file(
        root.0
            .join(format!("v1/njt_bus/static/{revision}.cbor.zst")),
    )
    .unwrap();
    assert!(inspect(&root.0, source).is_err());
}

#[test]
fn restart_rejects_complete_frames_with_corrupt_payload_without_truncating() {
    let root = TempRoot::new();
    let source = Source::MtaSubway;
    let mut spool = Spool::open(&root.0, 1_000_000).unwrap();
    spool
        .append(
            source,
            Record::Poll(poll(FixtureKind::Realtime, PollOutcome::Success)),
        )
        .unwrap();
    drop(spool);

    let path = root.0.join("v1/mta_subway/active.cbor");
    let mut corrupt = fs::read(&path).unwrap();
    corrupt[HEADER_BYTES] ^= 1;
    fs::write(&path, &corrupt).unwrap();
    let error = Spool::open(&root.0, 1_000_000).err().unwrap();
    assert!(format!("{error:#}").contains("capture frame checksum mismatch"));
    assert_eq!(fs::read(path).unwrap(), corrupt);
}

#[test]
fn alert_polls_use_the_revision_active_when_queued() {
    let root = TempRoot::new();
    let source = Source::MtaBus;
    let mut spool = Spool::open(&root.0, 1_000_000).unwrap();
    let first = activate(&mut spool, source);
    spool.finish().unwrap();
    drop(spool);
    let mut spool = Spool::open(&root.0, 1_000_000).unwrap();
    let mut change = poll(FixtureKind::Static, PollOutcome::Success);
    change.responses[0].outcome = ResponseOutcome::Body(b"changed static".to_vec());
    spool.static_store().stage(source, &mut change).unwrap();
    let before = change.completed_at + chrono::Duration::milliseconds(500);
    let activation = change.completed_at + chrono::Duration::seconds(1);
    change.static_activated_at = Some(activation);
    let mut earlier = poll(FixtureKind::Alerts, PollOutcome::Success);
    earlier.completed_at = before;
    spool.append(source, Record::Poll(earlier)).unwrap();
    let second = change.static_id.clone().unwrap();
    spool.append(source, Record::Poll(change)).unwrap();
    assert_ne!(first, second);
    // The new revision is durable in the active file when the recorder stops.
    drop(spool);
    let mut spool = Spool::open(&root.0, 1_000_000).unwrap();
    let mut after = poll(FixtureKind::Alerts, PollOutcome::Success);
    after.completed_at = activation + chrono::Duration::seconds(1);
    spool.append(source, Record::Poll(after)).unwrap();
    spool.finish().unwrap();

    let mut reader = PollReader::open(&root.0, source, None, None).unwrap();
    reader.next_poll().unwrap().unwrap();
    let earlier_alert = reader.next_poll().unwrap().unwrap();
    assert_eq!(earlier_alert.event_at(), before);
    assert_eq!(earlier_alert.static_id, Some(first));
    assert_eq!(reader.next_poll().unwrap().unwrap().event_at(), activation);
    let later_alert = reader.next_poll().unwrap().unwrap();
    assert_eq!(
        later_alert.event_at(),
        activation + chrono::Duration::seconds(1)
    );
    assert_eq!(later_alert.static_id, Some(second));
}

#[tokio::test]
async fn replay_continues_after_conflicting_bus_visits() {
    use crate::{
        app::LocalApplication,
        feed::{
            FeedEntity, FeedHeader, FeedMessage, TripDescriptor, TripUpdate, VehicleDescriptor,
            trip_update::{StopTimeEvent, StopTimeUpdate},
        },
        fixtures::replay,
        storage::store::Storage,
        utils::clock::Clock,
    };
    use prost::Message;
    use serde_json::json;

    let root = TempRoot::new();
    let source = Source::MtaBus;
    let mut spool = Spool::open(&root.0, 1_000_000).unwrap();
    let response = |name: &str, key: Option<&str>, bytes: Vec<u8>| CapturedResponse {
        name: name.into(),
        key: key.map(str::to_owned),
        outcome: ResponseOutcome::Body(bytes),
    };
    let json_response = |name, key, value: serde_json::Value| {
        response(name, key, serde_json::to_vec(&value).unwrap())
    };
    let mut static_poll = poll(FixtureKind::Static, PollOutcome::Success);
    static_poll.responses = vec![
        json_response(
            "infrastructure",
            None,
            json!({
                "routes": [{"routeId":"B65","routeName":"B65","color":"008080","sortKey":0,"serviceTypes":[],"directions":[]}],
                "stops": [{"stopId":301110,"nameParts":["Bus stop"],"latitude":40.68,"longitude":-73.95}],
                "shapes": {"shapeToSegment":{},"segments":[]}
            }),
        ),
        json_response(
            "routes-for-agency",
            Some("MTABC"),
            json!({"code":200,"data":{"list":[]}}),
        ),
        json_response(
            "routes-for-agency",
            Some("MTA NYCT"),
            json!({
                "code":200,"data":{"list":[{"id":"MTA NYCT_B65","shortName":"B65","longName":"B65"}]}
            }),
        ),
        json_response(
            "stops-for-route",
            Some("MTA NYCT_B65"),
            json!({"code":200,"data":{"entry":{"stopGroupings":[]}}}),
        ),
    ];
    let start = static_poll.event_at();
    spool
        .static_store()
        .stage(source, &mut static_poll)
        .unwrap();
    spool.append(source, Record::Poll(static_poll)).unwrap();

    for (offset, conflict) in [(1, false), (2, true), (3, false)] {
        let mut realtime = poll(FixtureKind::Realtime, PollOutcome::Success);
        realtime.completed_at = start + chrono::Duration::seconds(offset);
        let visit = |delay| StopTimeUpdate {
            stop_sequence: Some(1),
            stop_id: Some("301110".into()),
            arrival: Some(StopTimeEvent {
                time: Some(realtime.completed_at.timestamp() + delay),
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut visits = vec![visit(60)];
        if conflict {
            visits.push(visit(120));
        }
        let mut feed = FeedMessage {
            header: FeedHeader {
                gtfs_realtime_version: "2.0".into(),
                timestamp: Some(realtime.completed_at.timestamp() as u64),
                ..Default::default()
            },
            entity: vec![FeedEntity {
                id: "bus-trip".into(),
                trip_update: Some(TripUpdate {
                    trip: TripDescriptor {
                        trip_id: Some("bus-trip".into()),
                        route_id: Some("B65".into()),
                        direction_id: Some(0),
                        start_date: Some(start.format("%Y%m%d").to_string()),
                        ..Default::default()
                    },
                    vehicle: Some(VehicleDescriptor {
                        id: Some("bus".into()),
                        ..Default::default()
                    }),
                    stop_time_update: visits,
                    ..Default::default()
                }),
                ..Default::default()
            }],
        };
        let trips = response("mta_bus-trips", None, feed.encode_to_vec());
        feed.entity.clear();
        realtime.responses = vec![
            trips,
            response("mta_bus-positions", None, feed.encode_to_vec()),
        ];
        spool.append(source, Record::Poll(realtime)).unwrap();
    }
    spool.finish().unwrap();

    let data_dir = root.0.join("replayed");
    let report = replay::replay(replay::Options {
        root: root.0.clone(),
        data_dir: data_dir.clone(),
        sources: vec![source],
        from: None,
        to: None,
        warmup_from: None,
        paced: false,
    })
    .await
    .unwrap();
    assert_eq!(report.rejected_polls, 1);
    assert_eq!(report.realtime_applied, 2);
    assert_eq!(report.changed_visits, 2);
    assert_eq!(
        report.last_realtime_commit_at,
        Some(start + chrono::Duration::seconds(3))
    );

    let application =
        LocalApplication::open(Storage::open(data_dir).unwrap(), Clock::System).unwrap();
    let service = application
        .ingestor
        .history()
        .load(source, start, None)
        .await
        .unwrap();
    assert_eq!(service.stop_times.len(), 1);
    assert_eq!(service.stop_times[0].stop_id, "301110");
    assert_eq!(
        service.stop_times[0].arrival,
        start + chrono::Duration::seconds(63)
    );
}
