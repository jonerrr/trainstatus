//! Immutable checkpoint roots reuse unchanged passenger and GPS blocks.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::Context;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::{
    identity::RunId,
    native_state::{ActiveState, State},
    native_types::{MtaBus, MtaSubway, NjtBus, Observation, Run, SourceSpec},
    samples::{SamplePageCodec, SampleRoot, SampleSeries, SampleStore},
};
use crate::{
    source::Source,
    storage::{
        blocks::RecordRef,
        codec::{read, record_digest, write_atomic},
        content::ContentId,
        journal::{JournalRecordId, JournalWatermark},
        sync::{create_dir_durable, fsync_parent},
    },
};

pub const MANIFEST_NAME: &str = "manifest.trst";
const GENERATIONS: &str = "generations";
const GLOBAL: &str = "global.trst";

#[derive(Clone, Serialize, Deserialize)]
pub struct SourceCheckpointMeta {
    pub source: Source,
    pub generation: u64,
    pub journal_watermark: JournalWatermark,
    pub archive_manifest_seq: u64,
    #[serde(with = "jiff::fmt::serde::timestamp::microsecond::required")]
    pub checkpointed_at: Timestamp,
    pub runs: Vec<RunRecords>,
    pub samples: HashMap<RunId, Arc<SampleRoot>>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Record {
    digest: ContentId,
    pub location: RecordRef,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct RunRecords {
    pub id: RunId,
    pub passenger: Record,
}

#[derive(Deserialize)]
#[serde(bound(deserialize = "S::Position: serde::de::DeserializeOwned"))]
struct GlobalPage<S: SourceSpec> {
    positions: HashMap<String, Observation<S>>,
}

#[derive(Serialize)]
#[serde(bound(serialize = "S::Position: Serialize"))]
struct GlobalPageRef<'a, S: SourceSpec> {
    positions: &'a HashMap<String, Observation<S>>,
}

fn generation_dir(root: &Path, generation: u64) -> PathBuf {
    root.join(GENERATIONS).join(generation.to_string())
}

pub struct LoadedCheckpoint {
    pub active: ActiveState,
    pub head: Option<CheckpointHead>,
}

#[derive(Clone, Copy)]
pub struct CheckpointHead {
    pub watermark: JournalRecordId,
    pub archive_manifest_seq: u64,
    pub checkpointed_at: Timestamp,
}

pub fn load_active(
    checkpoint_dir: &Path,
    source: Source,
    sample_store: SampleStore,
) -> anyhow::Result<LoadedCheckpoint> {
    let mut active = ActiveState::new(source, sample_store);
    let manifest_path = checkpoint_dir.join(MANIFEST_NAME);
    if !manifest_path.exists() {
        return Ok(LoadedCheckpoint { active, head: None });
    }
    let meta: SourceCheckpointMeta = read(&manifest_path)?;
    anyhow::ensure!(meta.source == source, "checkpoint source mismatch");
    let global = generation_dir(checkpoint_dir, meta.generation).join(GLOBAL);
    for root in meta.samples.values() {
        active.sample_store().validate_root(root)?;
    }
    with_source!(ActiveState, &mut active, |state| load_source(
        state,
        meta.runs,
        meta.samples,
        &global
    ))?;
    Ok(LoadedCheckpoint {
        active,
        head: Some(CheckpointHead {
            watermark: meta.journal_watermark.into(),
            archive_manifest_seq: meta.archive_manifest_seq,
            checkpointed_at: meta.checkpointed_at,
        }),
    })
}

pub enum CheckpointSwap {
    MtaBus(HashMap<RunId, Arc<SampleSeries<MtaBus>>>),
    MtaSubway(HashMap<RunId, Arc<SampleSeries<MtaSubway>>>),
    NjtBus(HashMap<RunId, Arc<SampleSeries<NjtBus>>>),
}

pub fn write_active(
    checkpoint_dir: &Path,
    active: &mut ActiveState,
    watermark: JournalRecordId,
    archive_manifest_seq: u64,
    checkpointed_at: Timestamp,
) -> anyhow::Result<()> {
    let swap = write_active_readonly(
        checkpoint_dir,
        active,
        watermark,
        archive_manifest_seq,
        checkpointed_at,
    )?;
    apply_checkpoint_swap(active, swap);
    Ok(())
}

pub fn write_active_readonly(
    checkpoint_dir: &Path,
    active: &ActiveState,
    watermark: JournalRecordId,
    archive_manifest_seq: u64,
    checkpointed_at: Timestamp,
) -> anyhow::Result<CheckpointSwap> {
    let manifest_path = checkpoint_dir.join(MANIFEST_NAME);
    let previous: Option<SourceCheckpointMeta> = if manifest_path.exists() {
        Some(read(&manifest_path)?)
    } else {
        None
    };
    let generation = previous.as_ref().map_or(Ok(0), |meta| {
        meta.generation
            .checked_add(1)
            .context("checkpoint generation overflow")
    })?;
    let directory = generation_dir(checkpoint_dir, generation);
    if directory.exists() {
        std::fs::remove_dir_all(&directory)?;
    }
    create_dir_durable(&directory)?;

    let previous_runs: HashMap<_, _> = previous
        .as_ref()
        .map(|meta| meta.runs.iter().map(|run| (run.id, run)).collect())
        .unwrap_or_default();
    let mut meta = SourceCheckpointMeta {
        source: active.source(),
        generation,
        journal_watermark: watermark.into(),
        archive_manifest_seq,
        checkpointed_at,
        runs: Vec::new(),
        samples: HashMap::new(),
    };
    let global = directory.join(GLOBAL);
    let swap = match active {
        ActiveState::MtaBus(state) => {
            CheckpointSwap::MtaBus(write_source(state, &previous_runs, &global, &mut meta)?)
        }
        ActiveState::MtaSubway(state) => {
            CheckpointSwap::MtaSubway(write_source(state, &previous_runs, &global, &mut meta)?)
        }
        ActiveState::NjtBus(state) => {
            CheckpointSwap::NjtBus(write_source(state, &previous_runs, &global, &mut meta)?)
        }
    };
    write_atomic(&manifest_path, &meta)?;
    if let Err(error) = prune_generations(checkpoint_dir, generation) {
        tracing::warn!(%error, "checkpoint generation cleanup failed");
    }
    Ok(swap)
}

pub fn apply_checkpoint_swap(active: &mut ActiveState, swap: CheckpointSwap) {
    match (active, swap) {
        (ActiveState::MtaBus(state), CheckpointSwap::MtaBus(samples)) => state.samples = samples,
        (ActiveState::MtaSubway(state), CheckpointSwap::MtaSubway(samples)) => {
            state.samples = samples
        }
        (ActiveState::NjtBus(state), CheckpointSwap::NjtBus(samples)) => state.samples = samples,
        _ => unreachable!("checkpoint sample source matched active state"),
    }
}

fn load_source<S: SourceSpec>(
    state: &mut State<S>,
    records: Vec<RunRecords>,
    samples: HashMap<RunId, Arc<SampleRoot>>,
    global_path: &Path,
) -> anyhow::Result<()> {
    for (id, root) in samples {
        state
            .samples
            .insert(id, Arc::new(SampleSeries::from_root(Some(root))));
    }
    for record in records {
        let mut run: Run<S> = state
            .sample_store
            .blocks()
            .read(&record.passenger.location)?;
        anyhow::ensure!(run.id == record.id, "checkpoint run identity mismatch");
        anyhow::ensure!(
            run.visits
                .iter()
                .all(|(sequence, visit)| *sequence == visit.stop_sequence),
            "checkpoint visit sequence mismatch"
        );
        run.refresh_bounds();
        anyhow::ensure!(
            state.runs.insert(record.id, run).is_none(),
            "duplicate checkpoint run"
        );
    }
    let global: GlobalPage<S> = read(global_path)?;
    anyhow::ensure!(
        global
            .positions
            .iter()
            .all(|(vehicle, position)| vehicle == &position.vehicle_id),
        "checkpoint vehicle identity mismatch"
    );
    state.positions = global.positions;
    Ok(())
}

fn write_source<S: SamplePageCodec>(
    state: &State<S>,
    previous: &HashMap<RunId, &RunRecords>,
    global_path: &Path,
    meta: &mut SourceCheckpointMeta,
) -> anyhow::Result<HashMap<RunId, Arc<SampleSeries<S>>>> {
    let mut series = state.samples.clone();
    meta.samples = state.sample_store.seal_tails(&mut series)?;
    let blocks = state.sample_store.blocks();
    let mut runs: Vec<_> = state.runs.values().collect();
    runs.sort_unstable_by_key(|run| run.id);
    let mut changed = Vec::new();
    let mut records = Vec::with_capacity(runs.len());
    for run in runs {
        let digest = record_digest(run)?;
        let old = previous
            .get(&run.id)
            .filter(|old| old.passenger.digest == digest);
        let index = changed.len();
        if old.is_none() {
            changed.push(run);
        }
        records.push((run.id, digest, old.map(|old| old.passenger.clone()), index));
    }
    let locations = blocks.write(&changed)?;
    meta.runs = records
        .into_iter()
        .map(|(id, digest, old, index)| RunRecords {
            id,
            passenger: old.unwrap_or_else(|| Record {
                digest,
                location: locations[index].clone(),
            }),
        })
        .collect();
    write_atomic(
        global_path,
        &GlobalPageRef {
            positions: &state.positions,
        },
    )?;
    Ok(series)
}

fn prune_generations(root: &Path, current: u64) -> anyhow::Result<()> {
    let directory = root.join(GENERATIONS);
    let current = current.to_string();
    for entry in std::fs::read_dir(&directory)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() && entry.file_name() != current.as_str() {
            std::fs::remove_dir_all(entry.path())?;
        }
    }
    fsync_parent(&directory.join("removed"))?;
    Ok(())
}
