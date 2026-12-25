//! Immutable archive records with versioned service-date heads and a sealed manifest.

use super::active::{ArchivedRun, RetainedDictionary};
use super::history::{GpsSample, ObservationSample};
use super::identity::{RunId, partition_key};
use super::samples::{SampleRoot, SampleStore, SourceSampleSeries};
use crate::network::{
    assets::ShapeAssets,
    types::stop::{MtaBusStopData, MtaSubwayStopData, NjtBusStopData, StopData},
};
use crate::source::Source;
use crate::storage::blocks::{BlockStore, RecordRef};
use crate::storage::codec::{read, write_atomic};
use crate::storage::content::ContentId;
use jiff::{Timestamp, civil::Date};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ArchiveManifest {
    pub source: Source,
    pub sequence: u64,
    pub partitions: HashMap<String, PartitionBounds>,
    cold: BTreeMap<Date, PartitionBounds>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PartitionBounds {
    root: HeadNodeRef,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct HeadNodeRef {
    record: RecordRef,
    first: RunId,
    last: RunId,
    min_call: Timestamp,
    max_call: Timestamp,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
enum HeadNode {
    Leaf(Vec<RunHeadEntry>),
    Branch(Vec<HeadNodeRef>),
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct ServiceDateHeadPage {
    pub service_date: String,
    pub runs: HashMap<RunId, RunHeadEntry>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RunHeadEntry {
    pub run_id: RunId,
    pub version: u64,
    pub min_call: Timestamp,
    pub max_call: Timestamp,
    pub updated_at: Timestamp,
    route_id: String,
    passenger: HashedRecord,
    dictionary: RecordRef,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    samples: Option<Arc<SampleRoot>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArchiveProjection {
    Passenger,
    Trajectory,
}

/// Stable WAL reference to the exact immutable archive version used for reopening.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ArchiveRunRef {
    source: Source,
    head: RunHeadEntry,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct ArchiveBatch {
    pub source: Source,
    pub runs: Vec<ArchivedRun>,
    pub dictionary: RetainedDictionary,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct HashedRecord {
    hash: ContentId,
    record: RecordRef,
}
enum StagedRecord {
    Reused(HashedRecord),
    New { hash: ContentId, index: usize },
}

impl StagedRecord {
    fn finish(self, records: &[RecordRef]) -> HashedRecord {
        match self {
            Self::Reused(record) => record,
            Self::New { hash, index } => HashedRecord {
                hash,
                record: records[index].clone(),
            },
        }
    }
}

#[derive(Serialize, Deserialize)]
struct PassengerRecord {
    run: super::native_types::PassengerRecord,
    min_call: Timestamp,
    max_call: Timestamp,
}

#[derive(Clone)]
pub struct ArchiveStore {
    source: Source,
    blocks: BlockStore,
    pub sample_store: SampleStore,
    manifest_path: PathBuf,
    manifest: Arc<ArchiveManifest>,
    roots: Arc<Mutex<Vec<Weak<ArchiveManifest>>>>,
    publication_uncertain: bool,
}

impl ArchiveStore {
    pub fn manifest_seq(&self) -> u64 {
        self.manifest.sequence
    }

    /// Resolve an uncertain root replacement before checkpointing or collecting.
    pub fn reconcile_publication(&mut self) -> anyhow::Result<()> {
        if !self.publication_uncertain {
            return Ok(());
        }
        if self.manifest_path.exists() {
            let published: ArchiveManifest = read(&self.manifest_path)?;
            anyhow::ensure!(
                published.source == self.source,
                "archive manifest source mismatch"
            );
            anyhow::ensure!(
                published.sequence >= self.manifest.sequence
                    && published.sequence <= self.manifest.sequence.saturating_add(1),
                "archive manifest sequence changed unexpectedly"
            );
            crate::storage::sync::fsync_file(&self.manifest_path)?;
            crate::storage::sync::fsync_parent(&self.manifest_path)?;
            self.manifest = Arc::new(published);
            self.roots
                .lock()
                .unwrap()
                .push(Arc::downgrade(&self.manifest));
        } else {
            anyhow::ensure!(
                self.manifest.sequence == 0 && self.manifest.partitions.is_empty(),
                "published archive manifest is missing"
            );
            crate::storage::sync::fsync_parent(&self.manifest_path)?;
        }
        self.publication_uncertain = false;
        Ok(())
    }

    /// Trace current and reader-pinned roots after checkpoint and WAL reset.
    pub fn live_blocks(&self, checkpoint_dir: &Path) -> anyhow::Result<HashSet<ContentId>> {
        anyhow::ensure!(
            !self.publication_uncertain,
            "cannot collect blocks with uncertain archive publication"
        );
        let mut live = HashSet::new();
        let checkpoint = checkpoint_dir.join(super::checkpoint::MANIFEST_NAME);
        if checkpoint.exists() {
            let meta: super::checkpoint::SourceCheckpointMeta = read(&checkpoint)?;
            anyhow::ensure!(meta.source == self.source, "checkpoint source mismatch");
            live.extend(meta.runs.iter().map(|run| run.passenger.location.block));
            for root in meta.samples.values() {
                self.sample_store.live_blocks_root(Some(root), &mut live)?;
            }
        }
        let roots = {
            let mut registry = self.roots.lock().unwrap();
            let roots: Vec<_> = registry.iter().filter_map(Weak::upgrade).collect();
            registry.retain(|root| root.strong_count() != 0);
            roots
        };
        for root in roots {
            for partition in root.partitions.values() {
                self.trace_node(&partition.root, &mut live)?;
            }
        }
        Ok(live)
    }

    pub fn open(
        archive_dir: PathBuf,
        source: Source,
        sample_store: SampleStore,
    ) -> anyhow::Result<Self> {
        std::fs::create_dir_all(&archive_dir)?;
        let manifest_path = archive_dir.join("manifest.trst");
        let manifest: ArchiveManifest = if manifest_path.exists() {
            read(&manifest_path)?
        } else {
            ArchiveManifest {
                source,
                sequence: 0,
                partitions: HashMap::new(),
                cold: BTreeMap::new(),
            }
        };
        anyhow::ensure!(
            manifest.source == source,
            "archive manifest source mismatch"
        );
        let manifest = Arc::new(manifest);
        let roots = Arc::new(Mutex::new(vec![Arc::downgrade(&manifest)]));
        let blocks = sample_store.blocks().clone();
        Ok(Self {
            source,
            sample_store,
            blocks,
            manifest_path,
            manifest,
            roots,
            publication_uncertain: false,
        })
    }

    /// Latest sealed records for explicit `(service_date, run_id)` locators only.
    pub fn shadow_runs(
        &self,
        locators: &HashMap<String, Vec<RunId>>,
    ) -> anyhow::Result<HashMap<RunId, ArchivedRun>> {
        Ok(self
            .shadow_runs_with_refs(locators)?
            .into_iter()
            .map(|(id, (_, run))| (id, run))
            .collect())
    }

    /// Select and materialize archive baselines together with replayable references.
    pub fn shadow_runs_with_refs(
        &self,
        locators: &HashMap<String, Vec<RunId>>,
    ) -> anyhow::Result<HashMap<RunId, (ArchiveRunRef, ArchivedRun)>> {
        let mut latest: HashMap<RunId, RunHeadEntry> = HashMap::new();
        for (date, run_ids) in locators {
            let wanted: BTreeSet<_> = run_ids.iter().copied().collect();
            let Some(page) = self.load_selected_heads(&self.manifest, date, |page| {
                wanted.range(page.first..=page.last).next().is_some()
            })?
            else {
                continue;
            };
            for (run_id, entry) in page.runs {
                if !wanted.contains(&run_id) {
                    continue;
                }
                match latest.get(&run_id) {
                    Some(current) if current.version >= entry.version => {}
                    _ => {
                        latest.insert(run_id, entry);
                    }
                }
            }
        }
        let mut out = HashMap::new();
        for (run_id, entry) in latest {
            let run = self.load_run(&entry)?;
            out.insert(
                run_id,
                (
                    ArchiveRunRef {
                        source: self.source,
                        head: entry,
                    },
                    run,
                ),
            );
        }
        Ok(out)
    }

    /// Resolve the original baseline even after later archive publications.
    pub fn read_run_ref(&self, reference: &ArchiveRunRef) -> anyhow::Result<ArchivedRun> {
        anyhow::ensure!(
            reference.source == self.source,
            "archive baseline source mismatch"
        );
        self.load_run(&reference.head)
    }

    pub fn query_service(
        &self,
        at: Timestamp,
        route_ids: Option<&[String]>,
        hot_run_ids: &HashSet<RunId>,
        projection: ArchiveProjection,
    ) -> anyhow::Result<(
        Vec<super::types::trip::TripRun>,
        Vec<super::types::trip::StopVisit>,
        RetainedDictionary,
    )> {
        let end = at + jiff::SignedDuration::from_hours(4);
        let mut candidates: HashMap<RunId, RunHeadEntry> = HashMap::new();
        let dates = self
            .manifest
            .partitions
            .iter()
            .filter(|(_, bounds)| bounds.root.max_call >= at && bounds.root.min_call <= end)
            .map(|(date, _)| date);
        for date in dates {
            let Some(page) = self.load_selected_heads(&self.manifest, date, |page| {
                page.max_call >= at && page.min_call <= end
            })?
            else {
                continue;
            };
            for (run_id, entry) in page.runs {
                if hot_run_ids.contains(&run_id) {
                    continue;
                }
                match candidates.get(&run_id) {
                    Some(current) if current.version >= entry.version => {}
                    _ => {
                        candidates.insert(run_id, entry);
                    }
                }
            }
        }
        let mut trips = Vec::new();
        let mut stop_times = Vec::new();
        let mut dictionary = RetainedDictionary {
            routes: HashMap::new(),
            stops: HashMap::new(),
        };
        for entry in candidates.into_values() {
            if entry.max_call < at || entry.min_call > end {
                continue;
            }
            if route_ids.is_some_and(|routes| !routes.iter().any(|r| r == &entry.route_id)) {
                continue;
            }
            let run = self.read_passenger(&entry)?;
            let eligible = run.visits.iter().any(|v| {
                (v.arrival >= at && v.arrival <= end) || (v.departure >= at && v.departure <= end)
            });
            if !eligible {
                continue;
            }
            let aliases: Vec<String> = run
                .shapes
                .iter()
                .map(|b| format!("{}@{}", b.provider_shape_id, b.asset_id))
                .collect();
            let mut trip = run.trip;
            trip.shape_ids = aliases;
            trips.push(trip);
            stop_times.extend(run.visits);
            if projection == ArchiveProjection::Trajectory {
                let retained = self.read_dictionary(&entry.dictionary)?;
                dictionary.routes.extend(retained.routes);
                dictionary.stops.extend(retained.stops);
            }
        }
        trips.sort_by_key(|t| t.id);
        stop_times.sort_by_key(|v| (v.trip_id, v.stop_sequence));
        Ok((trips, stop_times, dictionary))
    }

    pub fn gps_anchors(
        &self,
        at: Timestamp,
        trips: &[super::types::trip::TripRun],
    ) -> anyhow::Result<HashMap<RunId, GpsSample>> {
        self.load_anchors(trips, |store, root| store.latest_anchor_sealed(root, at))
    }

    pub fn observation_anchors(
        &self,
        at: Timestamp,
        trips: &[super::types::trip::TripRun],
    ) -> anyhow::Result<HashMap<RunId, ObservationSample>> {
        self.load_anchors(trips, |store, root| {
            store.latest_observation_sealed(self.source, root, at)
        })
    }

    fn load_anchors<T>(
        &self,
        trips: &[super::types::trip::TripRun],
        read: impl Fn(&SampleStore, Option<&SampleRoot>) -> anyhow::Result<Option<T>>,
    ) -> anyhow::Result<HashMap<RunId, T>> {
        let mut dates: HashMap<Date, Vec<RunId>> = HashMap::new();
        for trip in trips {
            dates.entry(trip.partition_date).or_default().push(trip.id);
        }
        let mut anchors = HashMap::new();
        for (date, run_ids) in dates {
            let wanted: BTreeSet<_> = run_ids.iter().copied().collect();
            let Some(page) =
                self.load_selected_heads(&self.manifest, &partition_key(date), |page| {
                    wanted.range(page.first..=page.last).next().is_some()
                })?
            else {
                continue;
            };
            for run_id in run_ids {
                let Some(entry) = page.runs.get(&run_id) else {
                    continue;
                };
                if let Some(sample) = read(&self.sample_store, entry.samples.as_deref())? {
                    anchors.insert(run_id, sample);
                }
            }
        }
        Ok(anchors)
    }

    fn find_run_entry(
        &self,
        run_id: RunId,
        partition_date: Date,
    ) -> anyhow::Result<Option<RunHeadEntry>> {
        let Some(page) =
            self.load_selected_heads(&self.manifest, &partition_key(partition_date), |page| {
                run_id >= page.first && run_id <= page.last
            })?
        else {
            return Ok(None);
        };
        Ok(page.runs.get(&run_id).cloned())
    }

    pub fn partition_dates(&self) -> Vec<Date> {
        let mut dates: Vec<Date> = self
            .manifest
            .partitions
            .keys()
            .filter_map(|key| Date::strptime("%Y-%m-%d", key).ok())
            .collect();
        dates.sort_unstable();
        dates
    }

    pub fn has_cold_days(&self) -> bool {
        !self.manifest.cold.is_empty()
    }

    pub fn is_cold(&self, date: Date) -> bool {
        self.manifest.cold.contains_key(&date)
    }

    pub fn cold_dates(&self, at: Timestamp) -> impl Iterator<Item = Date> {
        let end = at + jiff::SignedDuration::from_hours(4);
        self.manifest
            .cold
            .iter()
            .filter_map(move |(&date, bounds)| {
                (bounds.root.max_call >= at && bounds.root.min_call <= end).then_some(date)
            })
    }

    pub fn partition(&self, date: Date) -> anyhow::Result<&PartitionBounds> {
        self.manifest
            .partitions
            .get(&partition_key(date))
            .ok_or_else(|| anyhow::anyhow!("missing archive partition {date}"))
    }

    pub fn check_cold_day(&self, date: Date, day: &Self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.manifest.cold[&date].root.record == day.partition(date)?.root.record,
            "cold archive root mismatch for {date}"
        );
        Ok(())
    }

    pub fn collect_export_garbage(&self) -> anyhow::Result<()> {
        let mut live = HashSet::new();
        for partition in self.manifest.partitions.values() {
            self.trace_node(&partition.root, &mut live)?;
        }
        self.blocks.collect_garbage(&live)
    }

    pub fn verify_export(&self, date: Date, expected: usize) -> anyhow::Result<()> {
        let page = self
            .load_selected_heads(&self.manifest, &partition_key(date), |_| true)?
            .ok_or_else(|| anyhow::anyhow!("missing exported partition {date}"))?;
        anyhow::ensure!(
            page.runs.len() == expected,
            "incomplete exported partition {date}"
        );
        let mut dictionaries = HashSet::new();
        for entry in page.runs.values() {
            self.read_passenger(entry)?;
            if dictionaries.insert(&entry.dictionary) {
                self.read_dictionary(&entry.dictionary)?;
            }
            self.sample_store
                .all_sealed(self.source, entry.samples.as_deref())?;
        }
        Ok(())
    }

    /// Repacks one sealed service-date partition into a standalone `ArchiveStore` at `dest_dir`
    /// and copies referenced shape assets into `cold_shapes_dir`.
    pub fn export_partition(
        &self,
        date: Date,
        dest_dir: &Path,
        shapes: &ShapeAssets,
        cold_shapes_dir: &Path,
    ) -> anyhow::Result<usize> {
        let date_key = partition_key(date);
        let Some(page) = self.load_selected_heads(&self.manifest, &date_key, |_| true)? else {
            return Ok(0);
        };
        if page.runs.is_empty() {
            return Ok(0);
        }
        let mut entries: Vec<RunHeadEntry> = page.runs.into_values().collect();
        entries.sort_unstable_by_key(|entry| entry.run_id);
        let run_count = entries.len();

        let dest_samples = SampleStore::open(dest_dir.join("blocks"))?;
        let mut dest = ArchiveStore::open(dest_dir.to_path_buf(), self.source, dest_samples)?;
        let mut copied_shapes = HashSet::new();
        let mut remapped = Vec::with_capacity(run_count);
        for chunk in entries.chunks(1024) {
            let sample_roots: Vec<Option<&SampleRoot>> =
                chunk.iter().map(|entry| entry.samples.as_deref()).collect();
            let copied_samples = self
                .sample_store
                .copy_roots(&sample_roots, &dest.sample_store)?;

            let mut raw_passengers = Vec::with_capacity(chunk.len());
            for entry in chunk {
                let raw = self.blocks.read_raw(&entry.passenger.record)?;
                let decoded: PassengerRecord = crate::storage::codec::decode_file_bytes(&raw)?;
                let archived = decoded
                    .run
                    .into_archived(SourceSampleSeries::empty(self.source));
                for binding in &archived.shapes {
                    if copied_shapes.insert(binding.asset_id) {
                        shapes.copy_to(binding.asset_id, cold_shapes_dir)?;
                    }
                }
                raw_passengers.push(raw);
            }
            let new_passenger_refs = dest.blocks.write_raw(&raw_passengers)?;

            let mut unique_dicts: Vec<RecordRef> = Vec::new();
            let mut dict_indices: HashMap<RecordRef, usize> = HashMap::new();
            let mut raw_dicts: Vec<Vec<u8>> = Vec::new();
            let mut entry_dict_idx = Vec::with_capacity(chunk.len());
            for entry in chunk {
                let idx = if let Some(&idx) = dict_indices.get(&entry.dictionary) {
                    idx
                } else {
                    let idx = unique_dicts.len();
                    raw_dicts.push(self.blocks.read_raw(&entry.dictionary)?);
                    unique_dicts.push(entry.dictionary.clone());
                    dict_indices.insert(entry.dictionary.clone(), idx);
                    idx
                };
                entry_dict_idx.push(idx);
            }
            let new_dict_refs = dest.blocks.write_raw(&raw_dicts)?;

            for (((entry, passenger_ref), dict_idx), samples) in chunk
                .iter()
                .zip(new_passenger_refs)
                .zip(entry_dict_idx)
                .zip(copied_samples)
            {
                remapped.push(RunHeadEntry {
                    run_id: entry.run_id,
                    version: 1,
                    min_call: entry.min_call,
                    max_call: entry.max_call,
                    updated_at: entry.updated_at,
                    route_id: entry.route_id.clone(),
                    passenger: HashedRecord {
                        hash: entry.passenger.hash,
                        record: passenger_ref,
                    },
                    dictionary: new_dict_refs[dict_idx].clone(),
                    samples,
                });
            }
        }
        let root = dest.insert_heads(
            None,
            remapped,
            crate::storage::format::MAX_CODEC_UNCOMPRESSED,
        )?;
        let manifest = ArchiveManifest {
            source: self.source,
            sequence: 1,
            cold: BTreeMap::new(),
            partitions: HashMap::from([(date_key, PartitionBounds { root })]),
        };
        dest.commit_manifest(manifest, write_atomic)?;
        Ok(run_count)
    }

    pub fn handoff(
        &mut self,
        date: Date,
        expected: &PartitionBounds,
        cold: PartitionBounds,
    ) -> anyhow::Result<bool> {
        self.reconcile_publication()?;
        // A late update may have reached a new checkpoint while the copy was running.
        if self.partition(date)?.root.record != expected.root.record {
            return Ok(false);
        }
        let mut draft = (*self.manifest).clone();
        draft.partitions.remove(&partition_key(date));
        draft.cold.insert(date, cold);
        draft.sequence = draft
            .sequence
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("archive publication sequence exhausted"))?;
        self.commit_manifest(draft, write_atomic)?;
        Ok(true)
    }

    /// Loads retained observation samples for one archived run in inclusive `[start, end]`.
    pub fn load_run_samples(
        &self,
        run_id: RunId,
        partition_date: Date,
        start: Timestamp,
        end: Timestamp,
    ) -> anyhow::Result<Vec<ObservationSample>> {
        let Some(entry) = self.find_run_entry(run_id, partition_date)? else {
            return Ok(Vec::new());
        };
        self.sample_store
            .window_sealed(self.source, entry.samples.as_deref(), start, end)
    }

    /// Loads all retained observation samples for one archived run.
    pub fn load_all_run_samples(
        &self,
        run_id: RunId,
        partition_date: Date,
    ) -> anyhow::Result<Vec<ObservationSample>> {
        let Some(entry) = self.find_run_entry(run_id, partition_date)? else {
            return Ok(Vec::new());
        };
        self.sample_store
            .all_sealed(self.source, entry.samples.as_deref())
    }

    pub fn append_batch(&mut self, batch: ArchiveBatch) -> anyhow::Result<()> {
        self.append_batch_bounded(batch, crate::storage::format::MAX_CODEC_UNCOMPRESSED)
    }

    fn append_batch_bounded(
        &mut self,
        mut batch: ArchiveBatch,
        budget: usize,
    ) -> anyhow::Result<()> {
        self.reconcile_publication()?;
        if batch.runs.is_empty() {
            return Ok(());
        }
        anyhow::ensure!(batch.source == self.source, "archive source mismatch");
        let sample_runs: Vec<_> = batch
            .runs
            .iter_mut()
            .map(|run| {
                (
                    run.trip.id,
                    std::mem::replace(&mut run.samples, SourceSampleSeries::empty(self.source)),
                )
            })
            .collect();
        let mut sample_roots = self
            .sample_store
            .flush_source_tails(self.source, sample_runs)?;
        for run in &mut batch.runs {
            let root = sample_roots.remove(&run.trip.id).flatten();
            run.samples = SourceSampleSeries::from_root(self.source, root);
        }
        let mut manifest_draft = (*self.manifest).clone();
        let version = manifest_draft
            .sequence
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("archive publication sequence exhausted"))?;
        let passengers: Vec<_> = batch
            .runs
            .iter()
            .map(|run| {
                anyhow::ensure!(
                    run.trip.data.source() == self.source,
                    "archive run source mismatch"
                );
                Ok(PassengerRecord {
                    run: super::native_types::PassengerRecord::from_archived(run)?,
                    min_call: run.min_call,
                    max_call: run.max_call,
                })
            })
            .collect::<anyhow::Result<_>>()?;
        let dictionary_refs = self.write_dictionaries(&batch.runs, &batch.dictionary)?;
        let mut new_passengers = Vec::new();
        let mut staged = Vec::with_capacity(batch.runs.len());
        let mut wanted: HashMap<String, BTreeSet<RunId>> = HashMap::new();
        for run in &batch.runs {
            wanted
                .entry(partition_key(run.trip.partition_date))
                .or_default()
                .insert(run.trip.id);
        }
        let mut previous_heads = HashMap::new();
        for (date, ids) in &wanted {
            if let Some(page) = self.load_selected_heads(&self.manifest, date, |node| {
                ids.range(node.first..=node.last).next().is_some()
            })? {
                previous_heads.extend(page.runs.into_iter().filter(|(id, _)| ids.contains(id)));
            }
        }
        for (run, passenger) in batch.runs.iter().zip(&passengers) {
            let date = partition_key(run.trip.partition_date);
            let previous = previous_heads.get(&run.trip.id);
            let passenger = stage_record(
                passenger,
                previous.map(|p| &p.passenger),
                &mut new_passengers,
            )?;
            staged.push((date, passenger));
        }
        let passenger_refs = self.blocks.write(&new_passengers)?;

        let mut updates: HashMap<String, Vec<RunHeadEntry>> = HashMap::new();
        for ((run, (date, passenger)), dictionary) in
            batch.runs.iter().zip(staged).zip(dictionary_refs)
        {
            let entry = RunHeadEntry {
                run_id: run.trip.id,
                version,
                min_call: run.min_call,
                max_call: run.max_call,
                updated_at: run.trip.updated_at,
                route_id: run.trip.route_id.clone(),
                passenger: passenger.finish(&passenger_refs),
                dictionary,
                samples: run.samples.root().cloned(),
            };
            updates.entry(date).or_default().push(entry);
        }
        for (date, mut entries) in updates {
            entries.sort_unstable_by_key(|entry| entry.run_id);
            let root = self.insert_heads(
                manifest_draft
                    .partitions
                    .get(&date)
                    .map(|partition| &partition.root),
                entries,
                budget,
            )?;
            manifest_draft
                .partitions
                .insert(date, PartitionBounds { root });
        }
        manifest_draft.sequence = version;
        self.commit_manifest(manifest_draft, write_atomic)
    }

    fn commit_manifest(
        &mut self,
        manifest_draft: ArchiveManifest,
        publish: impl FnOnce(&Path, &ArchiveManifest) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        // Before root replacement, failed attempts only leave unreachable files.
        if let Err(error) = publish(&self.manifest_path, &manifest_draft) {
            self.publication_uncertain = true;
            return Err(error);
        }
        self.manifest = Arc::new(manifest_draft);
        self.roots
            .lock()
            .unwrap()
            .push(Arc::downgrade(&self.manifest));
        Ok(())
    }

    fn write_dictionaries(
        &self,
        runs: &[ArchivedRun],
        dictionary: &RetainedDictionary,
    ) -> anyhow::Result<Vec<RecordRef>> {
        match self.source {
            Source::MtaBus => self.write_typed_dictionaries(runs, dictionary, |data| match data {
                StopData::MtaBus(value) => Some(value),
                _ => None,
            }),
            Source::MtaSubway => {
                self.write_typed_dictionaries(runs, dictionary, |data| match data {
                    StopData::MtaSubway(value) => Some(value),
                    _ => None,
                })
            }
            Source::NjtBus => self.write_typed_dictionaries(runs, dictionary, |data| match data {
                StopData::NjtBus(value) => Some(value),
                _ => None,
            }),
        }
    }

    fn write_typed_dictionaries<'a, T: Serialize + 'a>(
        &self,
        runs: &[ArchivedRun],
        dictionary: &'a RetainedDictionary,
        select: impl Fn(&'a crate::network::types::stop::StopData) -> Option<&'a T>,
    ) -> anyhow::Result<Vec<RecordRef>> {
        let mut records = Vec::with_capacity(runs.len());
        for run in runs {
            let mut routes = BTreeMap::new();
            let mut stops = BTreeMap::new();
            if let Some((key, value)) = dictionary.routes.get_key_value(&run.trip.route_id) {
                routes.insert(key, value);
            }
            for visit in &run.visits {
                if let Some((key, (geom, data))) = dictionary.stops.get_key_value(&visit.stop_id) {
                    let data = select(data).ok_or_else(|| {
                        anyhow::anyhow!("archive dictionary stop source mismatch")
                    })?;
                    stops.insert(key, (geom, data));
                }
            }
            records.push(DictionaryRecord { routes, stops });
        }
        self.blocks.write(&records)
    }

    fn read_dictionary(&self, record: &RecordRef) -> anyhow::Result<RetainedDictionary> {
        fn decode<T: serde::de::DeserializeOwned>(
            blocks: &BlockStore,
            record: &RecordRef,
            wrap: impl Fn(T) -> StopData,
        ) -> anyhow::Result<RetainedDictionary> {
            let record: DictionaryRecord<String, String, crate::geometry::Geom, T> =
                blocks.read(record)?;
            Ok(RetainedDictionary {
                routes: record.routes.into_iter().collect(),
                stops: record
                    .stops
                    .into_iter()
                    .map(|(id, (geom, data))| (id, (geom, wrap(data))))
                    .collect(),
            })
        }
        match self.source {
            Source::MtaBus => decode::<MtaBusStopData>(&self.blocks, record, StopData::MtaBus),
            Source::MtaSubway => {
                decode::<MtaSubwayStopData>(&self.blocks, record, StopData::MtaSubway)
            }
            Source::NjtBus => decode::<NjtBusStopData>(&self.blocks, record, StopData::NjtBus),
        }
    }

    fn load_selected_heads(
        &self,
        root: &ArchiveManifest,
        date: &str,
        include: impl Fn(&HeadNodeRef) -> bool,
    ) -> anyhow::Result<Option<ServiceDateHeadPage>> {
        let Some(partition) = root.partitions.get(date) else {
            return Ok(None);
        };
        let mut result = ServiceDateHeadPage {
            service_date: date.to_owned(),
            runs: HashMap::new(),
        };
        self.collect_heads(&partition.root, &include, &mut result.runs)?;
        Ok(Some(result))
    }

    fn collect_heads(
        &self,
        node: &HeadNodeRef,
        include: &impl Fn(&HeadNodeRef) -> bool,
        out: &mut HashMap<RunId, RunHeadEntry>,
    ) -> anyhow::Result<()> {
        if !include(node) {
            return Ok(());
        }
        match self.blocks.read::<HeadNode>(&node.record)? {
            HeadNode::Leaf(entries) => {
                for entry in entries {
                    anyhow::ensure!(
                        out.insert(entry.run_id, entry).is_none(),
                        "duplicate archive head"
                    );
                }
            }
            HeadNode::Branch(children) => {
                for child in children {
                    self.collect_heads(&child, include, out)?;
                }
            }
        }
        Ok(())
    }

    fn trace_node(&self, node: &HeadNodeRef, live: &mut HashSet<ContentId>) -> anyhow::Result<()> {
        if !live.insert(node.record.block) {
            return Ok(());
        }
        match self.blocks.read::<HeadNode>(&node.record)? {
            HeadNode::Leaf(entries) => {
                for entry in entries {
                    live.insert(entry.passenger.record.block);
                    live.insert(entry.dictionary.block);
                    self.sample_store
                        .live_blocks_root(entry.samples.as_deref(), live)?;
                }
            }
            HeadNode::Branch(children) => {
                for child in children {
                    self.trace_node(&child, live)?;
                }
            }
        }
        Ok(())
    }

    fn write_node(&self, node: HeadNode, budget: usize) -> anyhow::Result<Vec<HeadNodeRef>> {
        let len = match &node {
            HeadNode::Leaf(items) => items.len(),
            HeadNode::Branch(items) => items.len(),
        };
        anyhow::ensure!(len > 0, "empty archive node");
        if len > 64 || !fits_codec_budget(&node, budget)? {
            anyhow::ensure!(len > 1, "archive head entry exceeds codec bound");
            let (left, right) = match node {
                HeadNode::Leaf(mut items) => {
                    let right = items.split_off(len / 2);
                    (HeadNode::Leaf(items), HeadNode::Leaf(right))
                }
                HeadNode::Branch(mut items) => {
                    let right = items.split_off(len / 2);
                    (HeadNode::Branch(items), HeadNode::Branch(right))
                }
            };
            let mut refs = self.write_node(left, budget)?;
            refs.extend(self.write_node(right, budget)?);
            return Ok(refs);
        }
        let (first, last, min_call, max_call) = match &node {
            HeadNode::Leaf(items) => (
                items.first().unwrap().run_id,
                items.last().unwrap().run_id,
                items.iter().map(|item| item.min_call).min().unwrap(),
                items.iter().map(|item| item.max_call).max().unwrap(),
            ),
            HeadNode::Branch(items) => (
                items.first().unwrap().first,
                items.last().unwrap().last,
                items.iter().map(|item| item.min_call).min().unwrap(),
                items.iter().map(|item| item.max_call).max().unwrap(),
            ),
        };
        let record = self.blocks.write(&[node])?.pop().expect("one archive node");
        Ok(vec![HeadNodeRef {
            record,
            first,
            last,
            min_call,
            max_call,
        }])
    }

    fn insert_node(
        &self,
        root: Option<&HeadNodeRef>,
        entries: Vec<RunHeadEntry>,
        budget: usize,
    ) -> anyhow::Result<Vec<HeadNodeRef>> {
        let Some(root) = root else {
            return self.write_node(HeadNode::Leaf(entries), budget);
        };
        match self.blocks.read::<HeadNode>(&root.record)? {
            HeadNode::Leaf(items) => {
                let mut merged: std::collections::BTreeMap<_, _> = items
                    .into_iter()
                    .map(|entry| (entry.run_id, entry))
                    .collect();
                merged.extend(entries.into_iter().map(|entry| (entry.run_id, entry)));
                self.write_node(HeadNode::Leaf(merged.into_values().collect()), budget)
            }
            HeadNode::Branch(children) => {
                let mut groups: Vec<Vec<RunHeadEntry>> =
                    (0..children.len()).map(|_| Vec::new()).collect();
                for entry in entries {
                    let index = children
                        .partition_point(|child| child.last < entry.run_id)
                        .min(children.len() - 1);
                    groups[index].push(entry);
                }
                let mut updated = Vec::new();
                for (child, entries) in children.into_iter().zip(groups) {
                    if entries.is_empty() {
                        updated.push(child);
                    } else {
                        updated.extend(self.insert_node(Some(&child), entries, budget)?);
                    }
                }
                self.write_node(HeadNode::Branch(updated), budget)
            }
        }
    }

    fn insert_heads(
        &self,
        root: Option<&HeadNodeRef>,
        entries: Vec<RunHeadEntry>,
        budget: usize,
    ) -> anyhow::Result<HeadNodeRef> {
        let mut roots = self.insert_node(root, entries, budget)?;
        while roots.len() > 1 {
            roots = self.write_node(HeadNode::Branch(roots), budget)?;
        }
        Ok(roots.pop().expect("inserted archive heads"))
    }

    fn read_passenger(&self, entry: &RunHeadEntry) -> anyhow::Result<ArchivedRun> {
        let record: PassengerRecord = self.blocks.read(&entry.passenger.record)?;
        let mut run = record
            .run
            .into_archived(SourceSampleSeries::empty(self.source));
        run.min_call = record.min_call;
        run.max_call = record.max_call;
        anyhow::ensure!(
            run.trip.id == entry.run_id,
            "archive passenger run ID mismatch"
        );
        anyhow::ensure!(
            run.trip.data.source() == self.source,
            "archive passenger source mismatch"
        );
        anyhow::ensure!(
            run.min_call == entry.min_call && run.max_call == entry.max_call,
            "archive passenger bounds mismatch"
        );
        Ok(run)
    }

    /// Read just the passenger record of a pinned baseline.
    pub fn read_passenger_ref(&self, reference: &ArchiveRunRef) -> anyhow::Result<ArchivedRun> {
        anyhow::ensure!(
            reference.source == self.source,
            "archive baseline source mismatch"
        );
        self.read_passenger(&reference.head)
    }

    /// Read baseline samples in an inclusive window without fetching unrelated chunks.
    pub fn read_sample_window(
        &self,
        reference: &ArchiveRunRef,
        start: Timestamp,
        end: Timestamp,
    ) -> anyhow::Result<Vec<ObservationSample>> {
        anyhow::ensure!(
            reference.source == self.source,
            "archive baseline source mismatch"
        );
        anyhow::ensure!(start <= end, "invalid archive sample window");
        self.sample_store
            .window_sealed(self.source, reference.head.samples.as_deref(), start, end)
    }

    fn load_run(&self, entry: &RunHeadEntry) -> anyhow::Result<ArchivedRun> {
        let mut run = self.read_passenger(entry)?;
        if let Some(root) = &entry.samples {
            self.sample_store.validate_root(root)?;
        }
        run.samples = SourceSampleSeries::from_root(self.source, entry.samples.clone());
        Ok(run)
    }
}

fn stage_record<'a, T: Serialize + ?Sized>(
    value: &'a T,
    previous: Option<&HashedRecord>,
    pending: &mut Vec<&'a T>,
) -> anyhow::Result<StagedRecord> {
    struct HashWriter(blake3::Hasher);
    impl std::io::Write for HashWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.update(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut writer = HashWriter(blake3::Hasher::new());
    ciborium::ser::into_writer(value, &mut writer)?;
    let hash = ContentId::hash(writer.0.finalize().as_bytes());
    if let Some(previous) = previous.filter(|old| old.hash == hash) {
        return Ok(StagedRecord::Reused(previous.clone()));
    }
    let index = pending.len();
    pending.push(value);
    Ok(StagedRecord::New { hash, index })
}

pub fn build_dictionary(
    runs: &[ArchivedRun],
    revision: &crate::network::index::NetworkRevision,
) -> anyhow::Result<RetainedDictionary> {
    let mut dictionary = RetainedDictionary {
        routes: HashMap::new(),
        stops: HashMap::new(),
    };
    for run in runs {
        if let Some(route) = revision.routes.get(&run.trip.route_id) {
            dictionary
                .routes
                .entry(run.trip.route_id.clone())
                .or_insert_with(|| route.color.clone());
        }
        for visit in &run.visits {
            if let Some(stop) = revision.stops.get(&visit.stop_id) {
                dictionary.stops.insert(
                    visit.stop_id.clone(),
                    (stop.geom.clone(), stop.data.clone()),
                );
            }
        }
    }
    Ok(dictionary)
}

pub fn archived_path(base: &Path, source: Source) -> PathBuf {
    base.join(source.as_str()).join("archive")
}

#[derive(Serialize, Deserialize)]
struct DictionaryRecord<K: Ord, V, G, T> {
    routes: BTreeMap<K, V>,
    stops: BTreeMap<K, (G, T)>,
}

/// Measure CBOR bytes without allocating an oversized buffer.
fn fits_codec_budget(value: &impl Serialize, budget: usize) -> anyhow::Result<bool> {
    struct Counter {
        remaining: usize,
        exceeded: bool,
    }
    impl std::io::Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if bytes.len() > self.remaining {
                self.exceeded = true;
                return Err(std::io::Error::other("archive codec budget exceeded"));
            }
            self.remaining -= bytes.len();
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut counter = Counter {
        remaining: budget,
        exceeded: false,
    };
    let result = ciborium::ser::into_writer(value, &mut counter);
    if counter.exceeded {
        return Ok(false);
    }
    result?;
    Ok(true)
}

#[cfg(test)]
#[path = "tests/archive_bounds.rs"]
mod bounds_tests;
