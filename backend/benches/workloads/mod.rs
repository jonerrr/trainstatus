pub mod ingestion;
mod lifecycle;
mod measurements;
pub mod recording;
pub mod retention;
pub mod static_restart;

use anyhow::{Context, Result, ensure};
use backend::{operations::history::History, source::Source};
use jiff::Timestamp;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    time::Instant,
};
use uuid::Uuid;

/// Isolated storage directory on the project filesystem (never RAM-backed `/tmp`).
pub struct BenchRoot {
    path: PathBuf,
}

impl BenchRoot {
    pub fn new(label: &str) -> Result<Self> {
        let base = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("bench-tmp");
        fs::create_dir_all(&base)
            .with_context(|| format!("create benchmark root parent {}", base.display()))?;
        let path = base.join(format!("{label}-{}", Uuid::now_v7()));
        fs::create_dir(&path)
            .with_context(|| format!("create benchmark root {}", path.display()))?;
        Ok(Self { path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for BenchRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

pub fn fixture_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

pub fn memory_kib(field: &str) -> u64 {
    fs::read_to_string("/proc/self/status")
        .unwrap()
        .lines()
        .find_map(|line| {
            line.strip_prefix(field)
                .map(|s| s.split_whitespace().next().unwrap().parse().unwrap())
        })
        .unwrap()
}

/// Count logical bytes without reading payloads into the cache before reopen.
pub fn storage_breakdown(root: &Path) -> Result<BTreeMap<PathBuf, u64>> {
    let mut sizes = BTreeMap::new();
    let mut pending = vec![root.to_owned()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            let relative = path.strip_prefix(root)?;
            let depth = if relative.starts_with("operations") {
                3 // source, then journal, checkpoint, archive or shared blocks
            } else if relative.starts_with("network") || relative.starts_with("alerts") {
                2
            } else {
                1
            };
            if relative.components().count() < depth && path.is_dir() {
                pending.push(path);
            } else {
                sizes.insert(relative.to_owned(), store_bytes(&path)?);
            }
        }
    }
    Ok(sizes)
}

fn store_bytes(path: &Path) -> Result<u64> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() {
        return Ok(metadata.len());
    }
    let mut bytes = 0;
    for entry in fs::read_dir(path)? {
        bytes += store_bytes(&entry?.path())?;
    }
    Ok(bytes)
}

pub fn process_write_bytes() -> Result<u64> {
    let io = fs::read_to_string("/proc/self/io")?;
    let bytes = io
        .lines()
        .find_map(|line| line.strip_prefix("write_bytes: "))
        .ok_or_else(|| anyhow::anyhow!("missing process write counter"))?;
    Ok(bytes.parse()?)
}

pub async fn history_probe(history: &History, source: Source, at: Timestamp) -> Result<Value> {
    let start = Instant::now();
    let service = history.load(source, at, None).await?;
    let first_ms = start.elapsed().as_secs_f64() * 1000.0;
    let start = Instant::now();
    let repeated = history.load(source, at, None).await?;
    let repeat_ms = start.elapsed().as_secs_f64() * 1000.0;
    ensure!(
        service.trips == repeated.trips
            && service.stop_times == repeated.stop_times
            && service.anchors == repeated.anchors,
        "{source}: historical reads disagree at {at}"
    );
    let trip = service
        .trips
        .iter()
        .filter(|trip| service.anchors.contains_key(&trip.id))
        .min_by_key(|trip| trip.id)
        .ok_or_else(|| anyhow::anyhow!("{source}: no anchored trip at {at}"))?;
    let samples = history
        .load_run_samples(
            source,
            trip.id,
            trip.partition_date,
            at - jiff::SignedDuration::from_mins(5),
            at,
        )
        .await?;
    ensure!(
        samples.last() == service.anchors.get(&trip.id),
        "{source}: recovered telemetry disagrees with history"
    );
    Ok(json!({
        "at": at,
        "first_ms": first_ms,
        "repeat_ms": repeat_ms,
        "trips": service.trips.len(),
        "visits": service.stop_times.len(),
        "anchors": service.anchors.len(),
        "sample_run": trip.id,
        "samples": samples.len(),
    }))
}
