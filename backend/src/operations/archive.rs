//! Immutable archive records with versioned service-date heads and a sealed manifest.

use super::history::{HistoryProjection, HistoryWindow, ObservationSample};
use super::identity::{RunId, partition_key};
use super::native_types::ShapeBinding;
use super::samples::{SampleRoot, SampleStore, SourceSampleSeries};
use super::types::trip::{StopVisit, TripRun};
use crate::geometry::Geom;
use crate::network::{
    assets::ShapeAssets,
    types::stop::{MtaBusStopData, MtaSubwayStopData, NjtBusStopData, StopData},
};
use crate::source::Source;
use crate::storage::blocks::{BlockStore, RecordRef};
use crate::storage::codec::{read, record_digest, write_atomic};
use crate::storage::content::ContentId;
use jiff::{Timestamp, civil::Date};
use moka::sync::Cache;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, hash_map::Entry};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};

/// Archive/API boundary representation; not the active store or WAL layout.
#[derive(Clone, Serialize, Deserialize)]
pub struct ArchivedRun {
    pub trip: TripRun,
    pub visits: Vec<StopVisit>,
    pub samples: SourceSampleSeries,
    pub shapes: Vec<ShapeBinding>,
    pub min_call: Timestamp,
    pub max_call: Timestamp,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct RetainedDictionary {
    pub routes: HashMap<String, String>,
    pub stops: HashMap<String, (Geom, StopData)>,
}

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
    // Unchanged partitions share their complete mark list across manifest generations.
    #[serde(skip)]
    live_blocks: Arc<OnceLock<Box<[ContentId]>>>,
}

impl PartitionBounds {
    fn new(root: HeadNodeRef) -> Self {
        Self {
            root,
            live_blocks: Arc::default(),
        }
    }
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

type ServiceHeads = HashMap<RunId, RunHeadEntry>;
type HeadCache = Cache<RecordRef, Arc<HeadNode>>;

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
    service_heads: HeadCache,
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
    pub fn collect_garbage(&self, checkpoint_dir: &Path) -> anyhow::Result<()> {
        let mut live = self.live_blocks(checkpoint_dir)?;
        self.sample_store.live_pinned_blocks(&mut live)?;
        self.blocks.collect_garbage(&live)?;
        Ok(())
    }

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
        let mut marked = HashSet::new();
        for root in &roots {
            for partition in root.partitions.values() {
                if !marked.insert(&partition.root.record) {
                    continue;
                }
                let blocks = match partition.live_blocks.get() {
                    Some(blocks) => blocks,
                    None => {
                        // Trace independently: blocks shared with another root may outlive it.
                        let mut blocks = HashSet::new();
                        self.trace_node(&partition.root, &mut blocks, &mut HashSet::new())?;
                        partition
                            .live_blocks
                            .get_or_init(|| blocks.into_iter().collect())
                    }
                };
                live.extend(blocks.iter().copied());
            }
        }
        Ok(live)
    }

    pub fn open(
        archive_dir: PathBuf,
        source: Source,
        sample_store: SampleStore,
    ) -> anyhow::Result<Self> {
        let heads = Cache::builder()
            .max_capacity(48 * 1024 * 1024)
            .weigher(|_: &RecordRef, node: &Arc<HeadNode>| {
                let bytes = match node.as_ref() {
                    HeadNode::Branch(children) => children.capacity() * size_of::<HeadNodeRef>(),
                    HeadNode::Leaf(entries) => {
                        entries.capacity() * size_of::<RunHeadEntry>()
                            + entries
                                .iter()
                                .map(|entry| {
                                    entry.route_id.capacity()
                                        + usize::from(entry.samples.is_some())
                                            * (size_of::<SampleRoot>() + 16)
                                })
                                .sum::<usize>()
                    }
                };
                (128 + bytes) as u32
            })
            .build();
        Self::open_with_heads(archive_dir, source, sample_store, heads)
    }

    // Cold days share the source's query budget rather than allocating one per open day.
    pub fn open_cold_day(&self, dir: PathBuf, samples: SampleStore) -> anyhow::Result<Self> {
        Self::open_with_heads(dir, self.source, samples, self.service_heads.clone())
    }

    fn open_with_heads(
        archive_dir: PathBuf,
        source: Source,
        sample_store: SampleStore,
        service_heads: HeadCache,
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
            service_heads,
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
            let Some(page) = self.load_selected_heads(date, |page| {
                wanted.range(page.first..=page.last).next().is_some()
            })?
            else {
                continue;
            };
            for (run_id, entry) in page {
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
        projection: HistoryProjection,
    ) -> anyhow::Result<HistoryWindow> {
        let end = at + jiff::SignedDuration::from_hours(4);
        let matches = |entry: &RunHeadEntry| {
            entry.max_call >= at
                && entry.min_call <= end
                && route_ids.is_none_or(|routes| routes.contains(&entry.route_id))
                && !hot_run_ids.contains(&entry.run_id)
        };
        let mut candidates = ServiceHeads::new();
        let overlaps = |node: &HeadNodeRef| node.max_call >= at && node.min_call <= end;
        for root in self
            .manifest
            .partitions
            .values()
            .map(|p| &p.root)
            .filter(|root| overlaps(root))
        {
            let mut last = None;
            self.visit_query_heads(root, &overlaps, &mut |entry| {
                anyhow::ensure!(
                    last.is_none_or(|id| id < entry.run_id),
                    "unordered or duplicate archive head"
                );
                last = Some(entry.run_id);
                if !matches(entry) {
                    return Ok(());
                }
                if candidates
                    .get(&entry.run_id)
                    .is_none_or(|head| head.version < entry.version)
                {
                    candidates.insert(entry.run_id, entry.clone());
                }
                Ok(())
            })?;
        }
        let mut window = HistoryWindow::default();
        let mut seen_dictionaries = HashSet::new();
        for entry in candidates.values() {
            let run = self.read_passenger(entry)?;
            let eligible = run.visits.iter().any(|v| {
                (v.arrival >= at && v.arrival <= end) || (v.departure >= at && v.departure <= end)
            });
            if !eligible {
                continue;
            }
            let aliases: Vec<String> = run.shapes.iter().map(ShapeBinding::alias).collect();
            let mut trip = run.trip;
            trip.shape_ids = aliases;
            window.service.trips.push(trip);
            window.service.stop_times.extend(run.visits);
            let samples = entry.samples.as_deref();
            match projection {
                HistoryProjection::Passenger => {
                    if let Some(sample) =
                        self.sample_store
                            .latest_observation_sealed(self.source, samples, at)?
                    {
                        window.service.anchors.insert(entry.run_id, sample);
                    }
                }
                HistoryProjection::Trajectory => {
                    if let Some(sample) = self.sample_store.latest_anchor_sealed(samples, at)? {
                        window.gps.insert(entry.run_id, sample);
                    }
                    if seen_dictionaries.insert(&entry.dictionary) {
                        let retained = self.read_dictionary(&entry.dictionary)?;
                        window.dictionary.routes.extend(retained.routes);
                        window.dictionary.stops.extend(retained.stops);
                    }
                }
            }
        }
        Ok(window)
    }

    fn find_run_entry(
        &self,
        run_id: RunId,
        partition_date: Date,
    ) -> anyhow::Result<Option<RunHeadEntry>> {
        let Some(page) = self.load_selected_heads(&partition_key(partition_date), |page| {
            run_id >= page.first && run_id <= page.last
        })?
        else {
            return Ok(None);
        };
        Ok(page.get(&run_id).cloned())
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
        let mut visited = HashSet::new();
        for partition in self.manifest.partitions.values() {
            self.trace_node(&partition.root, &mut live, &mut visited)?;
        }
        self.blocks.collect_garbage(&live)
    }

    pub fn verify_export(&self, date: Date, expected: usize) -> anyhow::Result<()> {
        let page = self
            .load_selected_heads(&partition_key(date), |_| true)?
            .ok_or_else(|| anyhow::anyhow!("missing exported partition {date}"))?;
        anyhow::ensure!(
            page.len() == expected,
            "incomplete exported partition {date}"
        );
        let mut dictionaries = HashSet::new();
        for entry in page.values() {
            self.read_passenger(entry)?;
            if dictionaries.insert(&entry.dictionary) {
                self.read_dictionary(&entry.dictionary)?;
            }
            self.sample_store
                .all_sealed(self.source, entry.samples.as_deref())?;
        }
        Ok(())
    }

    fn copy_dictionaries(
        &self,
        entries: &[RunHeadEntry],
        dest: &BlockStore,
    ) -> anyhow::Result<HashMap<RecordRef, RecordRef>> {
        let mut records: Vec<_> = entries.iter().map(|entry| &entry.dictionary).collect();
        records.sort_unstable();
        records.dedup();

        // Separate batches can contain the same IDs with different historical values.
        // Compare complete encoded records, keeping only one chunk of bytes in memory.
        let mut by_content = HashMap::new();
        let mut locations = Vec::new();
        let mut remapped = HashMap::with_capacity(records.len());
        for chunk in records.chunks(1024) {
            let mut pending = Vec::new();
            let mut slots = Vec::with_capacity(chunk.len());
            for record in chunk {
                let bytes = self.blocks.read_raw(record)?;
                let slot = by_content
                    .entry(ContentId::hash(&bytes))
                    .or_insert_with(|| {
                        let slot = locations.len() + pending.len();
                        pending.push(bytes);
                        slot
                    });
                slots.push(*slot);
            }
            locations.extend(dest.write_raw(pending)?);
            for (&record, slot) in chunk.iter().zip(slots) {
                remapped.insert(record.clone(), locations[slot].clone());
            }
        }
        Ok(remapped)
    }

    /// Repacks one sealed service-date partition into a standalone `ArchiveStore` at `dest_dir`
    /// and copies referenced shape assets into `cold_shapes`.
    pub fn export_partition(
        &self,
        date: Date,
        dest_dir: &Path,
        shapes: &ShapeAssets,
        cold_shapes: &ShapeAssets,
    ) -> anyhow::Result<usize> {
        let date_key = partition_key(date);
        let Some(page) = self.load_selected_heads(&date_key, |_| true)? else {
            return Ok(0);
        };
        if page.is_empty() {
            return Ok(0);
        }
        let mut entries: Vec<RunHeadEntry> = page.into_values().collect();
        entries.sort_unstable_by_key(|entry| entry.run_id);
        let run_count = entries.len();

        let dest_samples = SampleStore::open(dest_dir.join("blocks"))?;
        let mut dest = ArchiveStore::open(dest_dir.to_path_buf(), self.source, dest_samples)?;
        let dictionaries = self.copy_dictionaries(&entries, &dest.blocks)?;
        let mut shape_ids = BTreeSet::new();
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
                    shape_ids.insert(binding.asset_id);
                }
                raw_passengers.push(raw);
            }
            let new_passenger_refs = dest.blocks.write_raw(raw_passengers)?;

            for ((entry, passenger_ref), samples) in
                chunk.iter().zip(new_passenger_refs).zip(copied_samples)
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
                    dictionary: dictionaries[&entry.dictionary].clone(),
                    samples,
                });
            }
        }
        shapes.copy_to(&shape_ids, cold_shapes)?;
        let root = dest.insert_heads(
            None,
            remapped,
            crate::storage::format::MAX_CODEC_UNCOMPRESSED,
        )?;
        let manifest = ArchiveManifest {
            source: self.source,
            sequence: 1,
            cold: BTreeMap::new(),
            partitions: HashMap::from([(date_key, PartitionBounds::new(root))]),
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

    fn append_batch_bounded(&mut self, batch: ArchiveBatch, budget: usize) -> anyhow::Result<()> {
        self.reconcile_publication()?;
        if batch.runs.is_empty() {
            return Ok(());
        }
        anyhow::ensure!(batch.source == self.source, "archive source mismatch");
        let sample_runs = batch
            .runs
            .iter()
            .map(|run| (run.trip.id, run.samples.clone()));
        let mut sample_roots = self
            .sample_store
            .flush_source_tails(self.source, sample_runs)?;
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
            if let Some(page) = self.load_selected_heads(date, |node| {
                ids.range(node.first..=node.last).next().is_some()
            })? {
                previous_heads.extend(page.into_iter().filter(|(id, _)| ids.contains(id)));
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
                samples: sample_roots.remove(&run.trip.id),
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
                .insert(date, PartitionBounds::new(root));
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
        // Within one batch each ID resolves to exactly one value. Visit order
        // and repeated stops do not change the retained dictionary.
        let mut indices = HashMap::new();
        let mut slots = Vec::with_capacity(runs.len());
        let mut records = Vec::new();
        for run in runs {
            let mut stop_ids: Vec<_> = run.visits.iter().map(|v| &v.stop_id).collect();
            stop_ids.sort_unstable();
            stop_ids.dedup();
            match indices.entry((&run.trip.route_id, stop_ids)) {
                Entry::Occupied(entry) => {
                    slots.push(*entry.get());
                    continue;
                }
                Entry::Vacant(entry) => slots.push(*entry.insert(records.len())),
            }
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
        let locations = self.blocks.write(&records)?;
        Ok(slots
            .into_iter()
            .map(|slot| locations[slot].clone())
            .collect())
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

    fn visit_query_heads(
        &self,
        node: &HeadNodeRef,
        include: &impl Fn(&HeadNodeRef) -> bool,
        visit: &mut impl FnMut(&RunHeadEntry) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        if !include(node) {
            return Ok(());
        }
        let page = self
            .service_heads
            .try_get_with(node.record.clone(), || {
                self.blocks.read::<HeadNode>(&node.record).map(Arc::new)
            })
            .map_err(|error| anyhow::anyhow!("{error:#}"))?;
        match page.as_ref() {
            HeadNode::Leaf(entries) => {
                for entry in entries {
                    visit(entry)?;
                }
            }
            HeadNode::Branch(children) => {
                for child in children {
                    self.visit_query_heads(child, include, visit)?;
                }
            }
        }
        Ok(())
    }

    fn load_selected_heads(
        &self,
        date: &str,
        include: impl Fn(&HeadNodeRef) -> bool,
    ) -> anyhow::Result<Option<ServiceHeads>> {
        let Some(partition) = self.manifest.partitions.get(date) else {
            return Ok(None);
        };
        let mut result = HashMap::new();
        self.collect_heads(&partition.root, &include, &mut result)?;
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

    fn trace_node(
        &self,
        node: &HeadNodeRef,
        live: &mut HashSet<ContentId>,
        visited: &mut HashSet<RecordRef>,
    ) -> anyhow::Result<()> {
        // Sibling slots share a block but can point to different descendants.
        live.insert(node.record.block);
        if !visited.insert(node.record.clone()) {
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
                    self.trace_node(&child, live, visited)?;
                }
            }
        }
        Ok(())
    }

    fn split_node(
        node: HeadNode,
        budget: usize,
        pending: &mut Vec<HeadNode>,
    ) -> anyhow::Result<()> {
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
            Self::split_node(left, budget, pending)?;
            return Self::split_node(right, budget, pending);
        }
        pending.push(node);
        Ok(())
    }

    fn write_nodes(&self, nodes: Vec<HeadNode>) -> anyhow::Result<Vec<HeadNodeRef>> {
        let records = self.blocks.write(&nodes)?;
        Ok(nodes
            .into_iter()
            .zip(records)
            .map(|(node, record)| {
                let (first, last, min_call, max_call) = match node {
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
                HeadNodeRef {
                    record,
                    first,
                    last,
                    min_call,
                    max_call,
                }
            })
            .collect())
    }

    fn insert_node(
        &self,
        root: Option<&HeadNodeRef>,
        entries: Vec<RunHeadEntry>,
        budget: usize,
        pending: &mut Vec<HeadNode>,
    ) -> anyhow::Result<()> {
        let Some(root) = root else {
            return Self::split_node(HeadNode::Leaf(entries), budget, pending);
        };
        match self.blocks.read::<HeadNode>(&root.record)? {
            HeadNode::Leaf(items) => {
                let mut merged: std::collections::BTreeMap<_, _> = items
                    .into_iter()
                    .map(|entry| (entry.run_id, entry))
                    .collect();
                merged.extend(entries.into_iter().map(|entry| (entry.run_id, entry)));
                Self::split_node(
                    HeadNode::Leaf(merged.into_values().collect()),
                    budget,
                    pending,
                )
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
                let mut changed = Vec::new();
                // A few untouched slots would otherwise pin nearly obsolete sibling blocks.
                let repack =
                    groups.iter().filter(|group| !group.is_empty()).count() > children.len() / 2;
                for (child, entries) in children.into_iter().zip(groups) {
                    if entries.is_empty() && !repack {
                        updated.push(child);
                    } else if entries.is_empty() {
                        let node = self.blocks.read::<HeadNode>(&child.record)?;
                        Self::split_node(node, budget, &mut changed)?;
                    } else {
                        self.insert_node(Some(&child), entries, budget, &mut changed)?;
                    }
                }
                updated.extend(self.write_nodes(changed)?);
                updated.sort_unstable_by_key(|child| child.first);
                Self::split_node(HeadNode::Branch(updated), budget, pending)
            }
        }
    }

    fn insert_heads(
        &self,
        root: Option<&HeadNodeRef>,
        entries: Vec<RunHeadEntry>,
        budget: usize,
    ) -> anyhow::Result<HeadNodeRef> {
        let mut pending = Vec::new();
        self.insert_node(root, entries, budget, &mut pending)?;
        loop {
            let mut roots = self.write_nodes(pending)?;
            if roots.len() == 1 {
                return Ok(roots.pop().unwrap());
            }
            let count = roots.len();
            pending = Vec::new();
            Self::split_node(HeadNode::Branch(roots), budget, &mut pending)?;
            anyhow::ensure!(pending.len() < count, "archive budget cannot fit a branch");
        }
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
    let hash = record_digest(value)?;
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
) -> RetainedDictionary {
    let mut dictionary = RetainedDictionary {
        routes: HashMap::new(),
        stops: HashMap::new(),
    };
    for run in runs {
        let route_id = &run.trip.route_id;
        if !dictionary.routes.contains_key(route_id)
            && let Some(route) = revision.routes.get(route_id)
        {
            dictionary
                .routes
                .insert(route_id.clone(), route.color.clone());
        }
        for visit in &run.visits {
            if !dictionary.stops.contains_key(&visit.stop_id)
                && let Some(stop) = revision.stops.get(&visit.stop_id)
            {
                dictionary.stops.insert(
                    visit.stop_id.clone(),
                    (stop.geom.clone(), stop.data.clone()),
                );
            }
        }
    }
    dictionary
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
