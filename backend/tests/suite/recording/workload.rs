use backend::{
    fixtures::workload::{Workload, decode_static},
    integrations::provider::{CapturedResponse, ResponseOutcome},
    recording::{
        format::{AttemptOutcome, PayloadRef, Record, StreamKind},
        spool::Spool,
    },
    source::Source,
};
use chrono::{DateTime, Utc};
use uuid::Uuid;

use super::{TempDir, attempt, body_resp};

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

#[tokio::test]
async fn njt_v3_replay_uses_registered_static_binding_and_original_clock() {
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
