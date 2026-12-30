//! Unified recorded spool replay, trajectory, and history benchmark on the project filesystem.

use super::{BenchRoot, history_probe, memory_kib, process_write_bytes, storage_breakdown};
use anyhow::{Result, bail, ensure};
use backend::{recording::coverage::MAX_GAP, source::Source};
use fixtures::{
    replay::{self, Options},
    window::Window,
};
use jiff::{SignedDuration, Timestamp};
use serde_json::{Map, Value, json};
use std::{path::PathBuf, time::Instant};

pub struct RecordingArgs {
    pub profile: Option<&'static str>,
    pub workload: &'static str,
    pub derive_trajectories: bool,
    pub root: PathBuf,
    pub sources: Vec<Source>,
    pub from: Option<Timestamp>,
    pub warmup: SignedDuration,
    pub duration: SignedDuration,
}

pub async fn run(args: RecordingArgs) -> Result<Value> {
    let window = Window::resolve(
        &args.root,
        &args.sources,
        args.from,
        args.warmup,
        args.duration,
    )?;
    let bench_root = BenchRoot::new(args.workload)?;
    let initial_writes = process_write_bytes()?;
    let data_dir = bench_root.path().join("replay");
    let measurements = args
        .profile
        .map(|_| super::measurements::Measurements::start(&data_dir))
        .transpose()?;
    let (report, local) = replay::replay_with_app(Options {
        root: args.root.clone(),
        data_dir: data_dir.clone(),
        sources: args.sources.clone(),
        from: Some(window.from),
        to: Some(window.to),
        warmup_from: Some(window.warmup_from),
        paced: false,
        record_timings: true,
        retry_failures: false,
        speed: 1.0,
        serve_addr: None,
        derive_trajectories: args.derive_trajectories,
    })
    .await?;

    let mut live_trajectories = Map::new();
    if args.derive_trajectories {
        for &source in &args.sources {
            let count = local
                .state
                .trajectories
                .snapshot(source, None)
                .await?
                .map(|snap| snap.trips.len())
                .unwrap_or(0);
            live_trajectories.insert(source.to_string(), json!(count));
        }
    }
    let steady_rss_kib = memory_kib("VmRSS:");
    drop(local);
    let measurements = measurements.map(|m| m.finish(&window)).transpose()?;

    let writes = process_write_bytes()? - initial_writes;
    let breakdown = storage_breakdown(&data_dir)?;
    let bytes = breakdown.values().sum::<u64>();
    let started = Instant::now();
    let reopened = window.reopen(&data_dir)?;
    let reopen_ms = started.elapsed().as_secs_f64() * 1000.0;
    let history = reopened.ingestor.history();

    let mut results = Map::new();
    for &source in &args.sources {
        let commits = &report.timings[source.index()];
        let mut previous = window.from;
        for at in commits.iter().map(|commit| commit.at).chain([window.to]) {
            ensure!(
                at - previous <= MAX_GAP,
                "{source}: missing recording coverage between {previous} and {at}"
            );
            previous = at;
        }
        let Some(last) = commits.last() else {
            bail!("{source}: no measured realtime commits");
        };
        let mut latencies: Vec<_> = commits
            .iter()
            .map(|commit| commit.elapsed.as_secs_f64() * 1000.0)
            .collect();
        latencies.sort_by(f64::total_cmp);
        let percentile = |p: usize| latencies[(latencies.len() * p).div_ceil(100) - 1];
        let mut entry = Map::new();
        entry.insert("commits".into(), json!(commits.len()));
        entry.insert(
            "ingest_ms".into(),
            json!({
                "p50": percentile(50),
                "p95": percentile(95),
                "p99": percentile(99),
            }),
        );
        if args.derive_trajectories {
            entry.insert(
                "live_trajectories".into(),
                live_trajectories
                    .get(source.as_str())
                    .cloned()
                    .unwrap_or(json!(0)),
            );
        }
        entry.insert(
            "early".into(),
            history_probe(&history, source, commits[0].at).await?,
        );
        if args.derive_trajectories || commits.len() >= 2 {
            let mid = &commits[commits.len() / 2];
            entry.insert("mid".into(), history_probe(&history, source, mid.at).await?);
        }
        entry.insert(
            "recent".into(),
            history_probe(&history, source, last.at).await?,
        );
        results.insert(source.to_string(), Value::Object(entry));
    }

    let mut result = json!({
        "workload": args.workload,
        "input": {
            "root": args.root,
            "sources": args.sources.iter().map(Source::as_str).collect::<Vec<_>>(),
        },
        "warmup_from": window.warmup_from,
        "from": window.from,
        "to": window.to,
        "sources": results,
        "replay": report,
        "store_bytes": bytes,
        "store_bytes_by_path": breakdown,
        "write_amplification": if bytes > 0 { writes as f64 / bytes as f64 } else { 0.0 },
        "reopen_ms": reopen_ms,
        "realtime_commits_per_second": report.realtime_applied as f64 / report.measured_seconds,
        "steady_rss_kib": steady_rss_kib,
        "peak_rss_kib": memory_kib("VmHWM:"),
        "replay_process_write_bytes": writes,
    });
    drop(history);
    drop(reopened);
    if let Some(metrics) = measurements {
        result["measurements"] = metrics;
    }
    if args.profile == Some("72h") {
        result["lifecycle"] = super::lifecycle::compare(&data_dir, window.from, window.to).await?;
    }
    Ok(result)
}
