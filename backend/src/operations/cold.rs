//! Optional single-format cold day-pack store under `TRAINSTATUS_ARCHIVE_DIR`.

use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Instant,
};

use anyhow::ensure;
use jiff::civil::Date;
use moka::sync::Cache;

use super::{
    archive::{ArchiveStore, PartitionBounds},
    identity::partition_key,
    samples::SampleStore,
};
use crate::{
    network::assets::ShapeAssets, source::Source, storage::store::Storage,
    telemetry::metrics::metrics,
};

pub const DEFAULT_HOT_RETENTION_DAYS: u32 = 7;
pub const DEFAULT_MAX_OPEN_DAYS: u64 = 32;

#[derive(Clone, Debug)]
pub struct ArchiveConfig {
    pub root: PathBuf,
    pub hot_retention_days: u32,
    pub max_open_days: u64,
}

pub fn native_source_dir(root: &Path, source: Source) -> PathBuf {
    root.join("native").join(source.as_str())
}

pub fn native_day_dir(root: &Path, source: Source, date: Date) -> PathBuf {
    native_source_dir(root, source).join(partition_key(date))
}

pub fn native_shapes_dir(root: &Path, source: Source) -> PathBuf {
    native_source_dir(root, source).join("shapes")
}

/// Bounded LRU cache of immutable per-day `ArchiveStore` directories on cold storage.
#[derive(Clone)]
pub struct ColdArchiveStore {
    storage: Storage,
    pub hot_retention_days: u32,
    pub maintenance: Arc<Mutex<()>>,
    open_days: Cache<(Source, Date), Arc<ArchiveStore>>,
    shapes: Arc<[ShapeAssets; Source::ALL.len()]>,
}

impl ColdArchiveStore {
    pub fn open(config: ArchiveConfig) -> anyhow::Result<Self> {
        let storage = Storage::open(config.root)?;
        let shapes = Source::ALL
            .into_iter()
            .map(|source| ShapeAssets::open_dir(&native_shapes_dir(storage.root(), source)))
            .collect::<anyhow::Result<Vec<_>>>()?
            .try_into()
            .expect("one shape store per source");
        Ok(Self {
            storage,
            hot_retention_days: config.hot_retention_days,
            maintenance: Arc::default(),
            open_days: Cache::builder().max_capacity(config.max_open_days).build(),
            shapes: Arc::new(shapes),
        })
    }

    pub fn shapes(&self, source: Source) -> ShapeAssets {
        self.shapes[source.index()].clone()
    }

    pub fn root(&self) -> &Path {
        self.storage.root()
    }

    fn open_day(
        &self,
        archive: &ArchiveStore,
        source: Source,
        date: Date,
    ) -> anyhow::Result<Arc<ArchiveStore>> {
        let key = (source, date);
        if let Some(store) = self.open_days.get(&key) {
            return Ok(store);
        }
        let dir = native_day_dir(self.root(), source, date);
        ensure!(
            dir.join("manifest.trst").is_file() && dir.join("blocks").is_dir(),
            "missing cold archive for {source} {date}"
        );
        tracing::debug!(
            name: "trainstatus.archive.cold_open",
            {
                trainstatus.source = source.as_str(),
                service_date = %date,
            },
            "opening cold archive day-pack"
        );
        let samples = SampleStore::open(dir.join("blocks"))?;
        let store = Arc::new(archive.open_cold_day(dir, samples)?);
        self.open_days.insert(key, Arc::clone(&store));
        Ok(store)
    }

    pub fn day(
        &self,
        archive: &ArchiveStore,
        source: Source,
        date: Date,
    ) -> anyhow::Result<Arc<ArchiveStore>> {
        let result = self.open_day(archive, source, date).and_then(|day| {
            archive.check_cold_day(date, &day)?;
            Ok(day)
        });
        let outcome = match &result {
            Ok(_) => "hit",
            Err(error) => {
                tracing::warn!(
                    name: "trainstatus.archive.cold_read_failed",
                    {
                        trainstatus.source = source.as_str(),
                        service_date = %date,
                        error.message = %format_args!("{error:#}"),
                    },
                    "failed to open cold archive day-pack"
                );
                "error"
            }
        };
        if let Some(metrics) = metrics() {
            metrics.record_archive_cold_read(source, outcome);
        }
        result
    }

    // Until the SSD manifest switches ownership, retries may rebuild this directory.
    pub fn seal_day(
        &self,
        archive: &ArchiveStore,
        source: Source,
        date: Date,
        shapes: &ShapeAssets,
    ) -> anyhow::Result<PartitionBounds> {
        let dir = native_day_dir(self.root(), source, date);
        let started = Instant::now();
        let result = (|| -> anyhow::Result<_> {
            let count =
                archive.export_partition(date, &dir, shapes, &self.shapes[source.index()])?;
            ensure!(count > 0, "empty archive partition {date}");
            let samples = SampleStore::open(dir.join("blocks"))?;
            let verified = ArchiveStore::open(dir.clone(), source, samples)?;
            verified.verify_export(date, count)?;
            verified.collect_export_garbage()?;
            Ok((verified.partition(date)?.clone(), count, dir_size(&dir)?))
        })();
        let elapsed = started.elapsed();
        match &result {
            Ok((_, runs, bytes)) => {
                if let Some(metrics) = metrics() {
                    metrics.record_archive_seal(source, "success", elapsed.as_secs_f64(), *bytes);
                }
                tracing::info!(
                    name: "trainstatus.archive.sealed",
                    {
                        trainstatus.source = source.as_str(),
                        service_date = %date,
                        runs = *runs,
                        bytes = *bytes,
                        duration_ms = elapsed.as_millis() as u64,
                    },
                    "sealed cold archive day-pack"
                );
            }
            Err(error) => {
                if let Some(metrics) = metrics() {
                    metrics.record_archive_seal(source, "error", elapsed.as_secs_f64(), 0);
                }
                tracing::warn!(
                    name: "trainstatus.archive.seal_failed",
                    {
                        trainstatus.source = source.as_str(),
                        service_date = %date,
                        error.message = %format_args!("{error:#}"),
                    },
                    "failed to seal cold archive day-pack"
                );
            }
        }
        result.map(|(bounds, _, _)| bounds)
    }
}

fn dir_size(dir: &Path) -> anyhow::Result<u64> {
    let mut total = 0u64;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            total = total.saturating_add(dir_size(&entry.path())?);
        } else if file_type.is_file() {
            total = total.saturating_add(entry.metadata()?.len());
        }
    }
    Ok(total)
}
