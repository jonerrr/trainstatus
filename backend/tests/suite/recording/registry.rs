use std::{
    env, fs,
    path::Path,
    process::{Command, Output},
};

use backend::{
    integrations::provider::{CapturedResponse, ResponseOutcome},
    recording::{
        format::{AttemptOutcome, AttemptRecord, PayloadRef, Record, StreamKind},
        spool::Spool,
    },
    source::Source,
};
use fixtures::window::Window;
use jiff::{SignedDuration, Timestamp};
use serde_json::Value;

use crate::support::{TestContext, fixture_root};

fn midnight() -> Timestamp {
    "2026-10-07T00:00:00Z".parse().unwrap()
}

#[tokio::test]
async fn recorded_window_retains_warmup_but_measures_only_in_range_commits() -> anyhow::Result<()> {
    let context = TestContext::new();
    let spool = context.path().join("input");
    seed_spool(&spool);
    let source = Source::MtaSubway;
    let warmup = SignedDuration::from_secs(30);
    let length = SignedDuration::from_secs(45);
    let window = Window::resolve(&spool, &[source], None, warmup, length)?;
    assert_eq!(window.from, midnight());
    assert_eq!(window.to, midnight() + length);
    let pinned = Window::resolve(&spool, &[source], Some(midnight()), warmup, length)?;
    assert_eq!(pinned.warmup_from, window.warmup_from);
    assert!(
        Window::resolve(
            &spool,
            &[source],
            None,
            warmup,
            length + SignedDuration::from_secs(1)
        )
        .is_err()
    );
    assert!(Window::resolve(&spool, &[source, Source::MtaBus], None, warmup, length).is_err());
    let data_dir = context.path().join("replay");
    let report = window.replay(&spool, &data_dir, &[source]).await?;
    let commits: Vec<_> = report.timings[source.index()]
        .iter()
        .map(|commit| commit.at)
        .collect();
    let last = window.from + SignedDuration::from_secs(15);
    assert_eq!(commits, [window.from, last]);
    assert_eq!(report.static_imports, 0);
    assert_eq!(report.realtime_applied, 2);
    assert_eq!(report.last_realtime_commit_at, Some(last));
    assert_eq!(report.changed_visits, 0);
    let local = window.reopen(&data_dir)?;
    let service = local.ingestor.history().load(source, last, None).await?;
    // Poll completion advances the replay clock, not the provider's prediction timestamp.
    let trip = service
        .trips
        .iter()
        .find(|trip| trip.original_id == "06 2236  MOT/BBR")
        .unwrap();
    assert_eq!(trip.updated_at.as_second(), 1_791_340_598);
    assert!(
        service
            .stop_times
            .iter()
            .any(|visit| visit.trip_id == trip.id && visit.arrival.as_second() == 1_791_340_544)
    );
    Ok(())
}

#[test]
#[ignore = "requires ORAS and a disposable localhost OCI registry"]
fn fixture_registry_round_trip() {
    let registry =
        env::var("TRAINSTATUS_FIXTURE_REGISTRY").expect("set the localhost OCI registry host:port");
    assert!(registry.starts_with("127.0.0.1:") || registry.starts_with("localhost:"));
    let repository = format!(
        "{registry}/trainstatus-fixtures-smoke-{}",
        uuid::Uuid::new_v4()
    );
    let context = TestContext::new();
    let spool = context.path().join("input");
    seed_spool(&spool);
    let cache = context.path().join("oras-cache");
    let run = |task, args: &[&str]| {
        checked(
            Command::new("mise")
                .current_dir(env!("CARGO_MANIFEST_DIR"))
                .args(["run", task])
                .args(args)
                .env("ORAS_CACHE", &cache),
        );
    };
    let today = midnight().to_zoned_datetime(jiff::tz::TimeZone::UTC).date();
    let yesterday = today.yesterday().ok().unwrap();
    for date in [yesterday, today] {
        run(
            "fixtures:publish",
            &[
                "--root",
                spool.to_str().unwrap(),
                "--repository",
                &repository,
                "--date",
                &date.to_string(),
                "--plain-http",
            ],
        );
    }

    let day_1 = format!("{repository}:v3-day-{}-r1", yesterday.strftime("%Y%m%d"));
    let day_2 = format!("{repository}:v3-day-{}-r1", today.strftime("%Y%m%d"));
    let manifest_1 = manifest(&day_1, false);
    let manifest_2 = manifest(&day_2, false);
    let layers_1 = manifest_1["layers"].as_array().unwrap();
    let layers_2 = manifest_2["layers"].as_array().unwrap();
    let path = |layer: &Value| {
        layer["annotations"]["org.opencontainers.image.title"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let static_file = layers_1
        .iter()
        .find(|layer| path(layer).starts_with("v3/mta_subway/static/"))
        .unwrap();
    assert!(layers_2.contains(static_file));
    assert!(layers_2.iter().any(|layer| {
        path(layer).starts_with("v3/mta_subway/segments/") && !layers_1.contains(layer)
    }));

    let single = context.path().join("single-spool");
    run(
        "fixtures:fetch",
        &[
            "--root",
            single.to_str().unwrap(),
            "--reference",
            &day_2,
            "--plain-http",
        ],
    );
    assert_eq!(
        fs::read(single.join(path(static_file))).unwrap(),
        fs::read(spool.join(path(static_file))).unwrap()
    );

    let pinned = |tag| {
        let descriptor = manifest(tag, true);
        format!("{repository}@{}", descriptor["digest"].as_str().unwrap())
    };
    let merged = context.path().join("merged-spool");
    run(
        "fixtures:fetch",
        &[
            "--root",
            merged.to_str().unwrap(),
            "--reference",
            &pinned(&day_1),
            "--reference",
            &pinned(&day_2),
            "--plain-http",
        ],
    );
    let timestamp = |offset| {
        (midnight() + SignedDuration::from_secs(offset))
            .round(jiff::Unit::Second)
            .unwrap()
            .to_string()
    };
    let start = timestamp(0);
    let last_at = timestamp(45);
    let replay = |root: &Path, label, args: &[&str]| -> Value {
        let data = context.path().join(label);
        let mut command = Command::new("cargo");
        command
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .env("MTA_API_URL", "https://mta.invalid")
            .args([
                "run",
                "--quiet",
                "--locked",
                "-p",
                "fixtures",
                "--",
                "replay",
                "--root",
                root.to_str().unwrap(),
                "--data-dir",
                data.to_str().unwrap(),
            ]);
        serde_json::from_slice(&checked(command.args(args)).stdout).unwrap()
    };
    let day = replay(&single, "storage-day", &["--from", &start]);
    assert_eq!(day["realtime_applied"], 3);
    assert_eq!(day["static_imports"], 1);
    assert!(day["changed_trips"].as_u64().unwrap() > 0);
    assert_eq!(day["last_realtime_commit_at"], last_at);

    let combined = replay(&merged, "storage-both", &[]);
    assert_eq!(combined["realtime_applied"], 4);
    assert_eq!(combined["last_realtime_commit_at"], last_at);

    let scenario = replay(
        &merged,
        "storage-scenario",
        &[
            "--warmup-from",
            &timestamp(-60),
            "--from",
            &start,
            "--to",
            &last_at,
        ],
    );
    assert_eq!(scenario["realtime_applied"], 2);
    assert_eq!(scenario["static_imports"], 0);
    assert_eq!(scenario["last_realtime_commit_at"], timestamp(15));
}

fn manifest(reference: &str, descriptor: bool) -> Value {
    let mut command = Command::new("oras");
    command.args(["manifest", "fetch", "--plain-http"]);
    if descriptor {
        command.arg("--descriptor");
    }
    serde_json::from_slice(&checked(command.arg(reference)).stdout).unwrap()
}

fn checked(command: &mut Command) -> Output {
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{command:?} failed\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn seed_spool(root: &Path) {
    let source = Source::MtaSubway;
    let session = uuid::Uuid::now_v7();
    let static_rev = uuid::Uuid::now_v7();
    let fixture = |name: &str, path: &str| CapturedResponse {
        name: name.to_owned(),
        key: None,
        outcome: ResponseOutcome::Body(
            fs::read(fixture_root().join("mta_subway").join(path))
                .unwrap()
                .into(),
        ),
    };
    let mut spool = Spool::open(root, 256 * 1024 * 1024).unwrap();
    let static_at = midnight() + SignedDuration::from_secs(-120);
    let binding = spool
        .register_static_at(
            source,
            static_rev,
            static_at,
            static_at,
            static_at,
            &[
                fixture("infrastructure", "static/basic/raw/infrastructure.json"),
                fixture("exit_strategy", "static/basic/raw/exit_strategy.json"),
            ],
        )
        .unwrap();
    spool
        .append(
            source,
            Record::Attempt(AttemptRecord {
                event_id: uuid::Uuid::now_v7(),
                session_id: session,
                mode: backend::recording::policy::CaptureMode::All,
                kind: StreamKind::Static,
                started_at: static_at,
                completed_at: static_at,
                captured_at: static_at,
                outcome: AttemptOutcome::Success,
                failure_stage: None,
                failed_input: None,
                static_revision_id: Some(static_rev),
                static_binding: Some(binding),
                baseline_missing: false,
                retry_of: None,
                payload: PayloadRef::Inline(vec![]),
            }),
        )
        .unwrap();
    let realtime = |spool: &mut Spool, offset: i64| {
        let at = midnight() + SignedDuration::from_secs(offset);
        spool
            .append(
                source,
                Record::Attempt(AttemptRecord {
                    event_id: uuid::Uuid::now_v7(),
                    session_id: session,
                    mode: backend::recording::policy::CaptureMode::All,
                    kind: StreamKind::Realtime,
                    started_at: at,
                    completed_at: at,
                    captured_at: at,
                    outcome: AttemptOutcome::Success,
                    failure_stage: None,
                    failed_input: None,
                    static_revision_id: Some(static_rev),
                    static_binding: None,
                    baseline_missing: false,
                    retry_of: None,
                    payload: PayloadRef::Inline(vec![fixture(
                        "trips",
                        "realtime/basic/raw/trips.json",
                    )]),
                }),
            )
            .unwrap();
    };
    realtime(&mut spool, -30);
    realtime(&mut spool, 0);
    spool.finish().unwrap();
    drop(spool);
    let mut spool = Spool::open(root, 256 * 1024 * 1024).unwrap();
    for offset in [15, 45] {
        realtime(&mut spool, offset);
    }
    spool.finish().unwrap();
}
