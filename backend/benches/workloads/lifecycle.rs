//! Compare the same historical reads after retirement and after cold handoff.

use super::{process_write_bytes, storage_breakdown};
use anyhow::{Context, Result, ensure};
use backend::{
    api::dto::alerts::ApiAlert,
    app::LocalApplication,
    config::MapAssetsConfig,
    operations::{cold::ArchiveConfig, source::CollectedSnapshot},
    source::Source,
    storage::store::Storage,
    utils::clock::Clock,
};
use jiff::{SignedDuration, Timestamp};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::Path,
    sync::{Arc, Mutex},
    time::Instant,
};

fn digest(v: &impl serde::Serialize) -> Result<String> {
    let mut b = Vec::new();
    ciborium::ser::into_writer(v, &mut b)?;
    Ok(blake3::hash(&b).to_string())
}

async fn tick(app: &LocalApplication) -> Result<()> {
    for source in Source::ALL {
        app.ingestor
            .ingest(CollectedSnapshot {
                source,
                network_revision: None,
                renormalize: None,
                trips: vec![],
                positions: vec![],
            })
            .await?;
    }
    Ok(())
}

#[derive(serde::Deserialize)]
struct Probe {
    source: Source,
    route: String,
    at: Timestamp,
}

#[derive(Default)]
struct Queries {
    first: Vec<f64>,
    repeated: Vec<f64>,
    digest: blake3::Hasher,
}

impl Queries {
    fn summary(mut self) -> Value {
        fn median(ms: &mut [f64]) -> f64 {
            ms.sort_by(f64::total_cmp);
            ms[ms.len() / 2]
        }
        json!({
            "first_ms":median(&mut self.first),
            "repeat_ms":median(&mut self.repeated),
            "digest":self.digest.finalize().to_string(),
        })
    }
}

async fn query(app: &LocalApplication, probe: &Probe, kind: &str) -> Result<(f64, usize, String)> {
    let Probe {
        source,
        at,
        ref route,
    } = *probe;
    let history = app.ingestor.history();
    let (elapsed, n);
    let t = Instant::now();
    let d = match kind {
        "alerts" => {
            let a = app.state.alerts.get_all(source, Some(at)).await?;
            elapsed = t.elapsed().as_secs_f64() * 1000.;
            n = a.len();
            let mut v = a.iter().map(ApiAlert::from).collect::<Vec<_>>();
            v.sort_by_key(|x| x.id);
            digest(&v)?
        }
        "trajectory" => {
            let tr = history.load_trajectories(source, at).await?;
            elapsed = t.elapsed().as_secs_f64() * 1000.;
            let net = tr.network.context("missing geometry")?;
            n = tr.service.trips.len();
            let stops = net
                .stops
                .iter()
                .map(|(id, s)| (id, (&s.geom, &s.data)))
                .collect::<BTreeMap<_, _>>();
            digest(&(
                tr.service.trips,
                tr.service.stop_times,
                tr.anchors.into_iter().collect::<BTreeMap<_, _>>(),
                net.routes.iter().collect::<BTreeMap<_, _>>(),
                stops,
                net.shapes.len(),
            ))?
        }
        _ => {
            let row = history
                .load(
                    source,
                    at,
                    (kind == "filtered").then(|| std::slice::from_ref(route)),
                )
                .await?;
            elapsed = t.elapsed().as_secs_f64() * 1000.;
            n = row.trips.len();
            digest(&(
                row.trips,
                row.stop_times,
                row.anchors.into_iter().collect::<BTreeMap<_, _>>(),
            ))?
        }
    };

    Ok((elapsed, n, d))
}

async fn probe_all(app: &LocalApplication, probes: &[Probe]) -> Result<Value> {
    let mut groups = BTreeMap::<String, Queries>::new();
    for probe in probes {
        for kind in ["filtered", "full", "trajectory", "alerts"] {
            let (first, count, hash) = query(app, probe, kind).await?;
            let mut repeat = [0.; 3];
            for ms in &mut repeat {
                let (elapsed, n, digest) = query(app, probe, kind).await?;
                ensure!(
                    n == count && hash == digest,
                    "unstable {} {} {kind}",
                    probe.source,
                    probe.at
                );
                *ms = elapsed;
            }
            repeat.sort_by(f64::total_cmp);
            let group = groups
                .entry(format!("{}.{kind}", probe.source))
                .or_default();
            group.first.push(first);
            group.repeated.push(repeat[1]);
            for field in [
                json!(probe.at),
                json!(probe.route),
                json!(count),
                json!(hash),
            ] {
                group.digest.update(field.to_string().as_bytes());
            }
        }
    }
    Ok(json!(
        groups
            .into_iter()
            .map(|(k, v)| (k, v.summary()))
            .collect::<BTreeMap<_, _>>()
    ))
}

pub async fn compare(data: &Path, from: Timestamp, to: Timestamp) -> Result<Value> {
    let mut out = json!({});
    let archive = data.with_file_name("archive");
    // Age all partitions beyond the seven-day hot window, then tick again after handoff to reclaim blocks.
    let now = Arc::new(Mutex::new(to + SignedDuration::from_hours(216)));
    let open = |cold: bool| {
        LocalApplication::open(
            Storage::open(data)?,
            Clock::Recorded(now.clone()),
            MapAssetsConfig::default(),
            cold.then(|| ArchiveConfig {
                root: archive.clone(),
                hot_retention_days: 7,
                max_open_days: 32,
            }),
        )
    };
    let app = open(false)?;
    tick(&app).await?;
    drop(app);
    let probes = include_str!("probes.jsonl")
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<Vec<Probe>, _>>()?;
    ensure!(
        probes.iter().all(|p| p.at >= from && p.at < to),
        "probe outside measured window"
    );
    for cold in [false, true] {
        if cold {
            let app = open(true)?;
            let writes = process_write_bytes()?;
            let start = Instant::now();
            let moved = app.ingestor.run_archive_maintenance()?;
            let elapsed = start.elapsed().as_secs_f64();
            ensure!(moved > 0, "no partitions moved");
            out["handoff"] = json!({
                "moved":moved,
                "elapsed_seconds":elapsed,
                "write_bytes":process_write_bytes()?-writes,
            });
            *now.lock().unwrap() = to + SignedDuration::from_hours(218);
            tick(&app).await?;
            drop(app);
        }
        let start = Instant::now();
        let app = open(cold)?;
        let reopen = start.elapsed().as_secs_f64() * 1000.;

        let queries = probe_all(&app, &probes).await?;
        let data_bytes: u64 = storage_breakdown(data)?.values().sum();
        let archive_bytes: u64 = if cold {
            storage_breakdown(&archive)?.values().sum()
        } else {
            0
        };
        out[if cold { "cold" } else { "hot" }] = json!({
            "queries":queries,
            "reopen_ms":reopen,
            "data_bytes":data_bytes,
            "archive_bytes":archive_bytes,
            "total_bytes":data_bytes+archive_bytes,
            "comparisons":probes.len()*4,
        });
    }
    for (key, hot) in out["hot"]["queries"].as_object().unwrap() {
        ensure!(
            hot["digest"] == out["cold"]["queries"][key]["digest"],
            "archive mismatch: {key}"
        );
    }
    Ok(out)
}
