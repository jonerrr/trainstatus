//! Dedicated history, trajectory, and passenger parity benchmark over a recorded `v3` spool.

use super::{BenchRoot, history_probe, memory_kib, process_write_bytes, store_bytes};
use anyhow::{Result, bail, ensure};
use backend::{
    fixtures::{
        replay::{self, Options},
        window::Window,
    },
    recording::coverage::MAX_GAP,
    source::Source,
};
use chrono::{DateTime, TimeDelta, Utc};
use serde_json::{Map, Value, json};
use std::{path::PathBuf, time::Instant};

pub struct HistoryArgs {
    pub root: PathBuf,
    pub sources: Vec<Source>,
    pub from: Option<DateTime<Utc>>,
    pub warmup: TimeDelta,
    pub duration: TimeDelta,
}

pub async fn run(args: HistoryArgs) -> Result<Value> {
    let window = Window::resolve(
        &args.root,
        &args.sources,
        args.from,
        args.warmup,
        args.duration,
    )?;
    let bench_root = BenchRoot::new("history")?;
    let initial_writes = process_write_bytes()?;
    let data_dir = bench_root.path().join("replay");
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
        derive_trajectories: true,
    })
    .await?;

    let mut live_trajectories = Map::new();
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
    drop(local);

    let writes = process_write_bytes()? - initial_writes;
    let bytes = store_bytes(bench_root.path())?;
    let steady_rss_kib = memory_kib("VmRSS:");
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
        let mid = &commits[commits.len() / 2];
        let mut latencies: Vec<_> = commits
            .iter()
            .map(|commit| commit.elapsed.as_secs_f64() * 1000.0)
            .collect();
        latencies.sort_by(f64::total_cmp);
        let percentile = |p: usize| latencies[(latencies.len() * p).div_ceil(100) - 1];
        results.insert(
            source.to_string(),
            json!({
                "commits": commits.len(),
                "ingest_ms": {
                    "p50": percentile(50),
                    "p95": percentile(95),
                    "p99": percentile(99),
                },
                "live_trajectories": live_trajectories.get(source.as_str()).cloned().unwrap_or(json!(0)),
                "early": history_probe(&history, source, commits[0].at).await?,
                "mid": history_probe(&history, source, mid.at).await?,
                "recent": history_probe(&history, source, last.at).await?,
            }),
        );
    }

    Ok(json!({
        "workload": "history",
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
        "write_amplification": if bytes > 0 { writes as f64 / bytes as f64 } else { 0.0 },
        "reopen_ms": reopen_ms,
        "realtime_commits_per_second": report.realtime_applied as f64 / report.measured_seconds,
        "steady_rss_kib": steady_rss_kib,
        "peak_rss_kib": memory_kib("VmHWM:"),
        "replay_process_write_bytes": writes,
    }))
}
