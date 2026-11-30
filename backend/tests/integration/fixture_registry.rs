use std::{
    env, fs,
    path::Path,
    process::{Command, Output},
};

use backend::{
    fixtures::{
        FixtureKind,
        recording::{Poll, PollOutcome, Record, spool::Spool},
    },
    integrations::provider::{CapturedResponse, ResponseOutcome},
    source::Source,
};
use chrono::{DateTime, Utc};
use serde_json::Value;

use crate::support::{TestContext, fixture_root};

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
    for date in ["2026-10-06", "2026-10-07"] {
        run(
            "fixtures:publish",
            &[
                "--root",
                spool.to_str().unwrap(),
                "--repository",
                &repository,
                "--date",
                date,
                "--plain-http",
            ],
        );
    }

    let day_1 = format!("{repository}:v1-day-20261006-r1");
    let day_2 = format!("{repository}:v1-day-20261007-r1");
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
        .find(|layer| path(layer).starts_with("v1/mta_subway/static/"))
        .unwrap();
    assert!(layers_2.contains(static_file));
    assert!(layers_2.iter().any(|layer| {
        path(layer).starts_with("v1/mta_subway/segments/") && !layers_1.contains(layer)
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
    let midnight = "2026-10-07T00:00:00Z";
    let last_at = "2026-10-07T00:00:45Z";
    let replay = |root: &Path, label, args: &[&str]| -> Value {
        let data = context.path().join(label);
        let mut command = Command::new(env!("CARGO_BIN_EXE_fixtures"));
        command.args([
            "replay",
            "--root",
            root.to_str().unwrap(),
            "--data-dir",
            data.to_str().unwrap(),
        ]);
        serde_json::from_slice(&checked(command.args(args)).stdout).unwrap()
    };
    let day = replay(&single, "storage-day", &["--from", midnight]);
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
            "2026-10-06T23:59:00Z",
            "--from",
            midnight,
            "--to",
            last_at,
        ],
    );
    assert_eq!(scenario["realtime_applied"], 2);
    assert_eq!(scenario["static_imports"], 0);
    assert_eq!(scenario["last_realtime_commit_at"], "2026-10-07T00:00:15Z");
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
    let fixture = |name: &str, path: &str| CapturedResponse {
        name: name.to_owned(),
        key: None,
        outcome: ResponseOutcome::Body(
            fs::read(fixture_root().join("mta_subway").join(path)).unwrap(),
        ),
    };
    let poll = |kind: FixtureKind, at: &str, static_id, responses| {
        let at: DateTime<Utc> = at.parse().unwrap();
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
    let mut spool = Spool::open(root, 256 * 1024 * 1024).unwrap();
    let Record::Poll(mut activation) = poll(
        FixtureKind::Static,
        "2026-10-06T23:58:00Z",
        None,
        vec![
            fixture("infrastructure", "static/basic/raw/infrastructure.json"),
            fixture("exit_strategy", "static/basic/raw/exit_strategy.json"),
        ],
    ) else {
        unreachable!()
    };
    spool.static_store().stage(source, &mut activation).unwrap();
    spool.append(source, Record::Poll(activation)).unwrap();
    let realtime = |at| {
        poll(
            FixtureKind::Realtime,
            at,
            None,
            vec![fixture("trips", "realtime/basic/raw/trips.json")],
        )
    };
    spool
        .append(source, realtime("2026-10-06T23:59:30Z"))
        .unwrap();
    spool
        .append(source, realtime("2026-10-07T00:00:00Z"))
        .unwrap();
    spool.finish().unwrap();
    drop(spool);
    let mut spool = Spool::open(root, 256 * 1024 * 1024).unwrap();
    for at in ["2026-10-07T00:00:15Z", "2026-10-07T00:00:45Z"] {
        spool.append(source, realtime(at)).unwrap();
    }
    spool.finish().unwrap();
}
