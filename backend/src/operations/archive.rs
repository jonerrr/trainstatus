//! Immutable archive records with versioned service-date heads and a sealed manifest.

use super::history::{HistoryProjection, HistoryWindow, ObservationSample};
use super::identity::{RunId, partition_key};
use super::native_types::PassengerRecord;
#[cfg(test)]
use super::native_types::ShapeBinding;
use super::samples::{SampleRoot, SampleStore, SourceSampleSeries};
#[cfg(test)]
use super::types::trip::{StopVisit, TripRun};
use crate::source::Source;
use crate::storage::blocks::{BlockStore, RecordRef};
use crate::storage::codec::{fits_cbor_budget, read, record_digest, write_atomic};
use crate::storage::content::ContentId;
use crate::storage::format::OPERATIONS_SCHEMA_VERSION;
use crate::storage::pins::PinRegistry;
use crate::storage::sync::create_dir_durable;
use jiff::{Timestamp, civil::Date};
use moka::sync::Cache;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

/// Retired passenger state paired with its sealed sample root.
#[derive(Clone, Debug)]
pub struct ArchivedRun {
    pub passenger: PassengerRecord,
    pub samples: SourceSampleSeries,
}

#[cfg(test)]
impl ArchivedRun {
    pub fn for_test(
        trip: TripRun,
        visits: Vec<StopVisit>,
        shapes: Vec<ShapeBinding>,
        samples: SourceSampleSeries,
    ) -> Self {
        Self {
            passenger: PassengerRecord::from_test_parts(trip, visits, shapes)
                .expect("valid test archived run"),
            samples,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ArchiveManifest {
    pub schema_version: u32,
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
    pub min_call: Timestamp,
    pub max_call: Timestamp,
    route_id: String,
    passenger: HashedRecord,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    samples: Option<Arc<SampleRoot>>,
}

/// Stable WAL reference to the exact immutable archive version used for reopening.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ArchiveRunRef {
    source: Source,
    head: RunHeadEntry,
}

#[derive(Clone, Debug)]
pub struct ArchiveBatch {
    pub source: Source,
    pub runs: Vec<ArchivedRun>,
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

#[derive(Clone)]
pub struct ArchiveStore {
    source: Source,
    blocks: BlockStore,
    pub sample_store: SampleStore,
    manifest_path: PathBuf,
    manifest: Arc<ArchiveManifest>,
    roots: PinRegistry<ArchiveManifest>,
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
                published.schema_version == OPERATIONS_SCHEMA_VERSION,
                "unsupported archive manifest schema version {} (expected {OPERATIONS_SCHEMA_VERSION})",
                published.schema_version
            );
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
            self.roots.register(&self.manifest);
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
            anyhow::ensure!(
                meta.schema_version == OPERATIONS_SCHEMA_VERSION,
                "unsupported checkpoint schema version {} (expected {OPERATIONS_SCHEMA_VERSION})",
                meta.schema_version
            );
            anyhow::ensure!(meta.source == self.source, "checkpoint source mismatch");
            live.insert(meta.positions.block);
            live.extend(meta.runs.iter().map(|run| run.passenger.location.block));
            for root in meta.samples.values() {
                self.sample_store.live_blocks_root(Some(root), &mut live)?;
            }
        }
        let roots = self.roots.live();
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
        create_dir_durable(&archive_dir)?;
        let manifest_path = archive_dir.join("manifest.trst");
        let manifest: ArchiveManifest = if manifest_path.exists() {
            let manifest: ArchiveManifest = read(&manifest_path)?;
            anyhow::ensure!(
                manifest.schema_version == OPERATIONS_SCHEMA_VERSION,
                "unsupported archive manifest schema version {} (expected {OPERATIONS_SCHEMA_VERSION})",
                manifest.schema_version
            );
            manifest
        } else {
            ArchiveManifest {
                schema_version: OPERATIONS_SCHEMA_VERSION,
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
        let roots = PinRegistry::new();
        roots.register(&manifest);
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
    #[cfg(test)]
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
                if wanted.contains(&run_id) {
                    latest.insert(run_id, entry);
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
                candidates.insert(entry.run_id, entry.clone());
                Ok(())
            })?;
        }
        let mut window = HistoryWindow::default();
        for entry in candidates.values() {
            let passenger = self.read_passenger(entry)?;
            if !passenger.has_call_in(at, end) {
                continue;
            }
            window.service.trips.push(passenger.passenger_trip());
            window.service.stop_times.extend(passenger.stop_times());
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

    pub fn newest_cold_date(&self) -> Option<Date> {
        self.manifest.cold.keys().next_back().copied()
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

    pub fn verify_cold_manifest(&self, date: Date, manifest_path: &Path) -> anyhow::Result<()> {
        let published: ArchiveManifest = read(manifest_path)?;
        anyhow::ensure!(
            published.schema_version == OPERATIONS_SCHEMA_VERSION,
            "unsupported cold archive manifest schema version {} (expected {OPERATIONS_SCHEMA_VERSION})",
            published.schema_version
        );
        anyhow::ensure!(
            published.source == self.source,
            "cold archive manifest source mismatch"
        );
        let expected = &self.manifest.cold[&date].root.record;
        let actual = published
            .partitions
            .get(&partition_key(date))
            .ok_or_else(|| anyhow::anyhow!("missing exported partition {date}"))?;
        anyhow::ensure!(
            expected == &actual.root.record,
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
        for entry in page.values() {
            self.read_passenger(entry)?;
            self.sample_store
                .all_sealed(self.source, entry.samples.as_deref())?;
        }
        Ok(())
    }

    /// Repacks one sealed service-date partition into a standalone `ArchiveStore` at `dest_dir`.
    pub fn export_partition(&self, date: Date, dest_dir: &Path) -> anyhow::Result<usize> {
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
        let mut remapped = Vec::with_capacity(run_count);
        for chunk in entries.chunks(1024) {
            let sample_roots: Vec<Option<&SampleRoot>> =
                chunk.iter().map(|entry| entry.samples.as_deref()).collect();
            let copied_samples = self
                .sample_store
                .copy_roots(&sample_roots, &dest.sample_store)?;

            let mut raw_passengers = Vec::with_capacity(chunk.len());
            for entry in chunk {
                raw_passengers.push(self.blocks.read_raw(&entry.passenger.record)?);
            }
            let new_passenger_refs = dest.blocks.write_raw(raw_passengers)?;

            for ((entry, passenger_ref), samples) in
                chunk.iter().zip(new_passenger_refs).zip(copied_samples)
            {
                remapped.push(RunHeadEntry {
                    run_id: entry.run_id,
                    min_call: entry.min_call,
                    max_call: entry.max_call,
                    route_id: entry.route_id.clone(),
                    passenger: HashedRecord {
                        hash: entry.passenger.hash,
                        record: passenger_ref,
                    },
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
            schema_version: OPERATIONS_SCHEMA_VERSION,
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
        let sample_runs = batch
            .runs
            .iter()
            .map(|run| (run.passenger.id(), run.samples.clone()));
        let mut sample_roots = self
            .sample_store
            .flush_source_tails(self.source, sample_runs)?;
        let mut manifest_draft = (*self.manifest).clone();
        let version = manifest_draft
            .sequence
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("archive publication sequence exhausted"))?;
        let mut bounds_per_run = Vec::with_capacity(batch.runs.len());
        let mut wanted: HashMap<String, BTreeSet<RunId>> = HashMap::new();
        for run in &mut batch.runs {
            anyhow::ensure!(
                run.passenger.source() == self.source,
                "archive run source mismatch"
            );
            let bounds = run.passenger.call_bounds();
            let date = partition_key(run.passenger.partition_date());
            wanted
                .entry(date.clone())
                .or_default()
                .insert(run.passenger.id());
            bounds_per_run.push((date, bounds));
        }
        let mut previous_heads = HashMap::new();
        for (date, ids) in &wanted {
            if let Some(page) = self.load_selected_heads(date, |node| {
                ids.range(node.first..=node.last).next().is_some()
            })? {
                previous_heads.extend(page.into_iter().filter(|(id, _)| ids.contains(id)));
            }
        }
        let mut new_passengers = Vec::new();
        let mut staged = Vec::with_capacity(batch.runs.len());
        for (run, (date, bounds)) in batch.runs.iter().zip(bounds_per_run) {
            let previous = previous_heads.get(&run.passenger.id());
            let passenger = stage_record(
                &run.passenger,
                previous.map(|p| &p.passenger),
                &mut new_passengers,
            )?;
            staged.push((date, bounds, passenger));
        }
        let passenger_refs = self.blocks.write(&new_passengers)?;

        let mut updates: HashMap<String, Vec<RunHeadEntry>> = HashMap::new();
        for (run, (date, (min_call, max_call), passenger)) in batch.runs.iter().zip(staged) {
            let run_id = run.passenger.id();
            let entry = RunHeadEntry {
                run_id,
                min_call,
                max_call,
                route_id: run.passenger.route_id().to_owned(),
                passenger: passenger.finish(&passenger_refs),
                samples: sample_roots.remove(&run_id),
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
        self.roots.register(&self.manifest);
        Ok(())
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

    fn read_passenger(&self, entry: &RunHeadEntry) -> anyhow::Result<PassengerRecord> {
        let mut passenger: PassengerRecord = self.blocks.read(&entry.passenger.record)?;
        let (min_call, max_call) = passenger.call_bounds();
        anyhow::ensure!(
            passenger.id() == entry.run_id,
            "archive passenger run ID mismatch"
        );
        anyhow::ensure!(
            passenger.source() == self.source,
            "archive passenger source mismatch"
        );
        anyhow::ensure!(
            min_call == entry.min_call && max_call == entry.max_call,
            "archive passenger bounds mismatch"
        );
        Ok(passenger)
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
        let passenger = self.read_passenger(entry)?;
        if let Some(root) = &entry.samples {
            self.sample_store.validate_root(root)?;
        }
        Ok(ArchivedRun {
            passenger,
            samples: SourceSampleSeries::from_root(self.source, entry.samples.clone()),
        })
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

pub fn archived_path(base: &Path, source: Source) -> PathBuf {
    base.join(source.as_str()).join("archive")
}

fn fits_codec_budget(value: &impl Serialize, budget: usize) -> anyhow::Result<bool> {
    fits_cbor_budget(value, budget)
}

#[cfg(test)]
#[path = "tests/archive_bounds.rs"]
mod bounds_tests;
