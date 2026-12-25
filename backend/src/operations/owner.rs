//! Shared operations owner: hot state, journal, checkpoints, and archive.

use super::active::{
    AcceptedPoll, ActiveState, PreparedPoll, apply_accepted, apply_prepared, drop_run,
    materialize_run, prepare_poll, prune_stale_positions, runs_for_window, stop_times_for,
};
use super::archive::{
    ArchiveBatch, ArchiveProjection, ArchiveStore, PartitionBounds, archived_path, build_dictionary,
};
use super::checkpoint;
use super::cold::{ArchiveConfig, ColdArchiveStore, native_shapes_dir};
use super::history::{ObservationSample, RetainedGeometry, RetainedService, RetainedTrajectories};
use super::identity::{RunId, partition_key, service_date};
use super::ingestor::SourceSnapshot;
use super::live::LiveSnapshots;
use super::samples::SampleStore;
use super::source::CollectedSnapshot;
use super::types::trip::{StopVisit, TripRun};
use crate::network::assets::ShapeAssets;
use crate::network::index::{IndexedStop, NetworkIndex, NetworkRevision};
use crate::source::Source;
use crate::storage::content::ContentId;
use crate::storage::journal::{Journal, JournalOpenOptions, JournalRecordId, JournalWatermark};
use crate::storage::store::Storage;
use crate::utils::clock::{Clock, trunc_micros};
use anyhow::Context;
use jiff::{Timestamp, civil::Date};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock, mpsc};
use std::thread::JoinHandle;

pub struct StaticReferenceMissing {
    pub source: Source,
    pub detail: String,
    pub snapshot: CollectedSnapshot,
}

impl std::fmt::Debug for StaticReferenceMissing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StaticReferenceMissing")
            .field("source", &self.source)
            .field("detail", &self.detail)
            .finish()
    }
}

impl std::fmt::Display for StaticReferenceMissing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "missing static reference for {}: {}",
            self.source, self.detail
        )
    }
}

impl std::error::Error for StaticReferenceMissing {}

/// Archive or checkpoint work failed after a durable poll commit; hot state and WAL remain authoritative.
#[derive(Debug, Clone)]
pub struct OperationsMaintenancePending {
    pub source: Source,
    pub detail: String,
}

impl std::fmt::Display for OperationsMaintenancePending {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "operations maintenance pending for {}: {}",
            self.source, self.detail
        )
    }
}

impl std::error::Error for OperationsMaintenancePending {}

const CHECKPOINT_FRAME_INTERVAL: u64 = 64;
const CHECKPOINT_MAX_AGE: jiff::SignedDuration = jiff::SignedDuration::from_hours(1);
const MAX_JOURNAL_FRAMES_WITHOUT_CHECKPOINT: u64 = 256;
const MAX_CONSECUTIVE_MAINTENANCE_FAILURES: u32 = 12;

/// In-memory hot state paired with the latest committed `ArchiveStore` handle so readers
/// observe a consistent hot+archive snapshot without waiting on disk I/O.
struct HotReadState {
    active: ActiveState,
    archive: ArchiveStore,
}

struct SourceWriter {
    source: Source,
    journal: Journal<AcceptedPoll>,
    checkpoint_dir: PathBuf,
    assets: ShapeAssets,
    archive: ArchiveStore,
    sample_store: SampleStore,
    frames_since_checkpoint: u64,
    last_checkpoint_at: Option<Timestamp>,
    last_appended: Option<JournalRecordId>,
    maintenance_failures: u32,
    maintenance_blocked: bool,
    live_snapshots: Option<LiveSnapshots>,
    unhealthy: Arc<[AtomicBool; Source::ALL.len()]>,
    clock: Clock,
}

impl SourceWriter {
    fn update_health(&self) {
        self.unhealthy[self.source.index()].store(
            self.maintenance_blocked || self.journal.is_poisoned(),
            Ordering::Release,
        );
    }

    fn handle_commit(
        &mut self,
        hot: &RwLock<HotReadState>,
        snapshot: CollectedSnapshot,
        revision: Arc<NetworkRevision>,
    ) -> anyhow::Result<Arc<SourceSnapshot>> {
        let source = self.source;
        self.archive.reconcile_publication()?;
        let mut snapshot = snapshot;
        if self.archive.has_cold_days() {
            let before = snapshot.trips.len() + snapshot.positions.len();
            snapshot
                .trips
                .retain(|(trip, _)| !self.archive.is_cold(trip.partition_date));
            snapshot.positions.retain(|position| {
                position
                    .trip_id
                    .is_none_or(|run| !self.archive.is_cold(run.partition_date))
            });
            let discarded = before - snapshot.trips.len() - snapshot.positions.len();
            if discarded > 0 {
                tracing::warn!(
                    trainstatus.source = source.as_str(),
                    discarded,
                    "ignored updates for immutable cold partitions"
                );
            }
        }
        let CollectedSnapshot {
            trips, positions, ..
        } = ensure_static_references(source, snapshot, &revision)?;
        if (self.maintenance_blocked
            || self.frames_since_checkpoint >= MAX_JOURNAL_FRAMES_WITHOUT_CHECKPOINT)
            && let Err(error) = maintain(self, hot, &revision, true)
        {
            record_maintenance_failure(self, &error);
            self.update_health();
            return Err(anyhow::Error::new(OperationsMaintenancePending {
                source,
                detail: format!("{error:#}"),
            }));
        }
        let inputs = normalize_inputs(source, trips)?;
        let locators = {
            let guard = hot.read().expect("operations hot read lock");
            run_locators(&inputs, &positions, &guard.active)
        };
        let reopened = self.archive.shadow_runs_with_refs(&locators)?;
        let mut shadows = HashMap::with_capacity(reopened.len());
        let mut handles = HashMap::with_capacity(reopened.len());
        for (id, (handle, run)) in reopened {
            handles.insert(id, handle);
            shadows.insert(id, run);
        }

        let PreparedPoll {
            trips,
            stop_times,
            positions,
            mut frame,
            changes: public_changes,
            network_revision,
        } = {
            let guard = hot.read().expect("operations hot read lock");
            prepare_poll(
                &guard.active,
                &inputs,
                positions,
                &revision,
                &shadows,
                &self.assets,
                &handles,
            )?
        };

        let committed_at = trunc_micros(self.clock.now());
        frame.committed_at = committed_at;
        frame.source = source;
        frame.verify_invariants()?;

        let record_id = self.journal.next_record_id();
        if let Err(error) = self.journal.append(&frame) {
            self.update_health();
            return Err(error);
        }
        self.last_appended = Some(record_id);
        self.frames_since_checkpoint = self.frames_since_checkpoint.saturating_add(1);

        {
            let mut guard = hot.write().expect("operations hot write lock");
            apply_prepared(&mut guard.active, frame);
        }

        if let Err(error) = maintain(self, hot, &revision, false) {
            record_maintenance_failure(self, &error);
        }
        self.update_health();

        let persisted = Arc::new(SourceSnapshot {
            source,
            committed_at,
            trips,
            stop_times,
            positions,
            changes: public_changes,
            network_revision,
        });
        if let Some(live) = &self.live_snapshots {
            live.publish(Arc::clone(&persisted));
            if let Some(metrics) = crate::telemetry::metrics::metrics() {
                metrics.committed(persisted.as_ref());
            }
            let changes = persisted.changes;
            tracing::info!(
                name = "trainstatus.realtime.committed",
                trainstatus.changed.trips = changes.trips,
                trainstatus.changed.stop_times = changes.stop_times,
                trainstatus.changed.vehicle_observations = changes.positions,
                trainstatus.changed.resolved_shapes = changes.resolved_shapes,
                trips = persisted.trips.len(),
                stop_times = persisted.stop_times.len(),
                positions = persisted.positions.len(),
                "realtime snapshot committed"
            );
        }
        Ok(persisted)
    }
}

enum CommitReply {
    Async(tokio::sync::oneshot::Sender<anyhow::Result<Arc<SourceSnapshot>>>),
    Sync(mpsc::SyncSender<anyhow::Result<Arc<SourceSnapshot>>>),
}

impl CommitReply {
    fn send(self, result: anyhow::Result<Arc<SourceSnapshot>>) {
        match self {
            Self::Async(tx) => {
                let _ = tx.send(result);
            }
            Self::Sync(tx) => {
                let _ = tx.send(result);
            }
        }
    }
}

#[cfg(test)]
type InspectFn = Box<dyn FnOnce(&mut SourceWriter, &RwLock<HotReadState>) + Send>;

enum WriterRequest {
    Commit {
        snapshot: CollectedSnapshot,
        revision: Arc<NetworkRevision>,
        span: tracing::Span,
        reply: CommitReply,
    },
    Handoff {
        date: Date,
        expected: PartitionBounds,
        cold: PartitionBounds,
        reply: mpsc::SyncSender<anyhow::Result<bool>>,
    },
    #[cfg(test)]
    Inspect(InspectFn),
}

struct SourceHandle {
    hot: Arc<RwLock<HotReadState>>,
    assets: ShapeAssets,
    tx: Mutex<Option<mpsc::Sender<WriterRequest>>>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for SourceHandle {
    fn drop(&mut self) {
        self.tx.lock().unwrap().take();
        if let Some(handle) = self.worker.lock().unwrap().take() {
            let _ = handle.join();
        }
    }
}

#[derive(Clone)]
pub struct OperationsOwner {
    clock: Clock,
    network_index: NetworkIndex,
    cold: Option<ColdArchiveStore>,
    // Declared before `_storage` so writer threads exit before the root lock is released.
    sources: Arc<[SourceHandle; Source::ALL.len()]>,
    unhealthy: Arc<[AtomicBool; Source::ALL.len()]>,
    _storage: Storage,
}

impl OperationsOwner {
    pub fn open(
        storage: Storage,
        network_index: NetworkIndex,
        clock: Clock,
        live_snapshots: Option<LiveSnapshots>,
        archive_config: Option<ArchiveConfig>,
    ) -> anyhow::Result<Arc<Self>> {
        let root = storage.directory("operations")?;
        let cold = archive_config.map(ColdArchiveStore::open).transpose()?;
        let unhealthy: Arc<[AtomicBool; Source::ALL.len()]> =
            Arc::new(std::array::from_fn(|_| AtomicBool::new(false)));
        let mut handles = Vec::with_capacity(Source::ALL.len());
        for source in Source::ALL {
            let mut assets = ShapeAssets::open(&storage, source)?;
            if let Some(cold) = &cold {
                assets = assets.with_fallback(native_shapes_dir(cold.root(), source));
            }
            let (active, mut writer) = open_source_writer(source, &root, assets.clone(), &clock)?;
            anyhow::ensure!(
                cold.is_some() || !writer.archive.has_cold_days(),
                "TRAINSTATUS_ARCHIVE_DIR required for {source} history"
            );
            writer.live_snapshots = live_snapshots.clone();
            writer.unhealthy = Arc::clone(&unhealthy);
            let hot = Arc::new(RwLock::new(HotReadState {
                active,
                archive: writer.archive.clone(),
            }));
            let (tx, rx) = mpsc::channel::<WriterRequest>();
            let thread_hot = Arc::clone(&hot);
            let worker = std::thread::Builder::new()
                .name(format!("ops-writer-{}", source.as_str()))
                .spawn(move || {
                    for request in rx {
                        match request {
                            WriterRequest::Commit {
                                snapshot,
                                revision,
                                span,
                                reply,
                            } => {
                                let _guard = span.enter();
                                let result = writer.handle_commit(&thread_hot, snapshot, revision);
                                reply.send(result);
                            }
                            WriterRequest::Handoff {
                                date,
                                expected,
                                cold,
                                reply,
                            } => {
                                let active = thread_hot
                                    .read()
                                    .expect("operations hot read lock")
                                    .active
                                    .run_summaries()
                                    .any(|run| run.partition_date == date);
                                // Failed checkpoints may still replay the partition into active state.
                                let result = if active || writer.maintenance_failures != 0 {
                                    Ok(false)
                                } else {
                                    writer.archive.handoff(date, &expected, cold)
                                };
                                if result.is_ok() {
                                    thread_hot
                                        .write()
                                        .expect("operations hot write lock")
                                        .archive = writer.archive.clone();
                                }
                                let _ = reply.send(result);
                            }
                            #[cfg(test)]
                            WriterRequest::Inspect(func) => {
                                func(&mut writer, &thread_hot);
                            }
                        }
                    }
                })?;
            handles.push(SourceHandle {
                hot,
                assets,
                tx: Mutex::new(Some(tx)),
                worker: Mutex::new(Some(worker)),
            });
        }
        let sources: Arc<[SourceHandle; 3]> =
            Arc::new([handles.remove(0), handles.remove(0), handles.remove(0)]);
        Ok(Arc::new(Self {
            clock,
            network_index,
            cold,
            sources,
            unhealthy,
            _storage: storage,
        }))
    }

    pub fn run_archive_maintenance(&self) -> anyhow::Result<usize> {
        let Some(cold) = &self.cold else {
            return Ok(0);
        };
        let _maintenance = cold.maintenance.lock().unwrap();
        let mut moved = 0;
        for source in Source::ALL {
            let cutoff = service_date(source, self.clock.now())
                .checked_sub(jiff::ToSpan::days(i64::from(cold.hot_retention_days)))?;
            let handle = &self.sources[source.index()];
            let (archive, active) = {
                let guard = handle.hot.read().expect("operations hot read lock");
                let active: HashSet<Date> = guard
                    .active
                    .run_summaries()
                    .map(|run| run.partition_date)
                    .collect();
                (guard.archive.clone(), active)
            };
            for date in archive.partition_dates() {
                if date > cutoff || active.contains(&date) {
                    continue;
                }
                let bounds = cold.seal_day(&archive, source, date, &handle.assets)?;
                let (reply, result) = mpsc::sync_channel(1);
                handle
                    .tx
                    .lock()
                    .unwrap()
                    .as_ref()
                    .context("operations writer closed")?
                    .send(WriterRequest::Handoff {
                        date,
                        expected: archive.partition(date)?.clone(),
                        cold: bounds,
                        reply,
                    })
                    .map_err(|_| anyhow::anyhow!("operations writer stopped for {source}"))?;
                if result
                    .recv()
                    .context("operations writer dropped handoff reply")??
                {
                    moved += 1;
                    if let Some(metrics) = crate::telemetry::metrics::metrics() {
                        metrics.record_archive_pruned(source, 1);
                    }
                }
            }
        }
        Ok(moved)
    }

    pub fn unhealthy_flags(&self) -> Arc<[AtomicBool; Source::ALL.len()]> {
        Arc::clone(&self.unhealthy)
    }

    pub fn network_index(&self) -> &NetworkIndex {
        &self.network_index
    }

    fn validate_commit(
        &self,
        snapshot: CollectedSnapshot,
    ) -> anyhow::Result<(Source, Arc<NetworkRevision>, CollectedSnapshot)> {
        let source = snapshot.source;
        anyhow::ensure!(
            snapshot
                .positions
                .iter()
                .all(|position| position.data.source() == source),
            "Observation has another source"
        );
        let revision = snapshot
            .network_revision
            .clone()
            .or_else(|| self.network_index.get(source))
            .context("Static transit index is not initialized")?;
        anyhow::ensure!(
            revision.source == source,
            "Pinned network belongs to another source"
        );
        Ok((source, revision, snapshot))
    }

    pub fn commit(&self, snapshot: CollectedSnapshot) -> anyhow::Result<Arc<SourceSnapshot>> {
        let (source, revision, snapshot) = self.validate_commit(snapshot)?;
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        let request = WriterRequest::Commit {
            snapshot,
            revision,
            span: tracing::Span::current(),
            reply: CommitReply::Sync(reply_tx),
        };
        let sender = self.sources[source.index()]
            .tx
            .lock()
            .unwrap()
            .clone()
            .context("operations writer closed")?;
        sender
            .send(request)
            .map_err(|_| anyhow::anyhow!("operations writer stopped for {source}"))?;
        reply_rx
            .recv()
            .map_err(|_| anyhow::anyhow!("operations writer dropped reply for {source}"))?
    }

    pub async fn commit_async(
        &self,
        snapshot: CollectedSnapshot,
    ) -> anyhow::Result<Arc<SourceSnapshot>> {
        let (source, revision, snapshot) = self.validate_commit(snapshot)?;
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        let request = WriterRequest::Commit {
            snapshot,
            revision,
            span: tracing::Span::current(),
            reply: CommitReply::Async(reply_tx),
        };
        // Dispatch synchronously so the writer finishes commit and live publication even if caller drops.
        let sender = self.sources[source.index()]
            .tx
            .lock()
            .unwrap()
            .clone()
            .context("operations writer closed")?;
        sender
            .send(request)
            .map_err(|_| anyhow::anyhow!("operations writer stopped for {source}"))?;
        reply_rx
            .await
            .map_err(|_| anyhow::anyhow!("operations writer dropped reply for {source}"))?
    }

    #[cfg(test)]
    fn with_writer<R: Send + 'static>(
        &self,
        source: Source,
        f: impl FnOnce(&mut SourceWriter, &RwLock<HotReadState>) -> R + Send + 'static,
    ) -> R {
        let (done_tx, done_rx) = mpsc::sync_channel(1);
        let sender = self.sources[source.index()]
            .tx
            .lock()
            .unwrap()
            .clone()
            .expect("operations writer open");
        sender
            .send(WriterRequest::Inspect(Box::new(move |writer, hot| {
                let result = f(writer, hot);
                hot.write().expect("operations hot write lock").archive = writer.archive.clone();
                let _ = done_tx.send(result);
            })))
            .expect("send writer inspect");
        done_rx.recv().expect("receive writer inspect")
    }

    pub async fn load_service(
        &self,
        source: Source,
        at: Timestamp,
        route_ids: Option<&[String]>,
    ) -> anyhow::Result<RetainedService> {
        let owner = self.clone();
        let routes = route_ids.map(|ids| ids.to_vec());
        tokio::task::spawn_blocking(move || owner.load_service_blocking(source, at, routes)).await?
    }

    fn load_service_blocking(
        &self,
        source: Source,
        at: Timestamp,
        route_ids: Option<Vec<String>>,
    ) -> anyhow::Result<RetainedService> {
        let handle = &self.sources[source.index()];
        let (mut trips, mut stop_times, hot_run_ids, hot_series, sample_store, archive) = {
            let guard = handle.hot.read().expect("operations hot read lock");
            let routes = route_ids.as_deref();
            let trips = runs_for_window(&guard.active, at, routes);
            let stop_times = stop_times_for(&trips, &guard.active);
            let hot_run_ids: HashSet<RunId> = guard.active.run_ids().collect();
            let hot_ids: Vec<_> = trips.iter().map(|trip| trip.id).collect();
            let hot_series = guard.active.state.clone_series(&hot_ids);
            let sample_store = guard.active.sample_store.clone();
            let archive = guard.archive.clone();
            (
                trips,
                stop_times,
                hot_run_ids,
                hot_series,
                sample_store,
                archive,
            )
        };
        let routes = route_ids.as_deref();
        let mut anchors = HashMap::new();
        for (id, series) in hot_series {
            if let Some(sample) = series.latest_observation(&sample_store, at)? {
                anchors.insert(id, sample);
            }
        }
        let (mut archived_trips, mut archived_stops, _) =
            archive.query_service(at, routes, &hot_run_ids, ArchiveProjection::Passenger)?;
        let archived_anchors = archive.observation_anchors(at, &archived_trips)?;
        for (id, sample) in archived_anchors {
            anchors.entry(id).or_insert(sample);
        }
        if let Some(cold) = &self.cold {
            for date in archive.cold_dates(at) {
                let day = cold.day(&archive, source, date)?;
                let (cold_trips, cold_stops, _) =
                    day.query_service(at, routes, &HashSet::new(), ArchiveProjection::Passenger)?;
                let cold_anchors = day.observation_anchors(at, &cold_trips)?;
                anchors.extend(cold_anchors);
                archived_trips.extend(cold_trips);
                archived_stops.extend(cold_stops);
            }
        }
        merge_service(&mut trips, &mut stop_times, archived_trips, archived_stops);
        Ok(RetainedService {
            trips,
            stop_times,
            anchors,
        })
    }

    pub async fn load_trajectories(
        &self,
        source: Source,
        at: Timestamp,
    ) -> anyhow::Result<RetainedTrajectories> {
        let owner = self.clone();
        tokio::task::spawn_blocking(move || owner.load_trajectories_blocking(source, at)).await?
    }

    fn load_trajectories_blocking(
        &self,
        source: Source,
        at: Timestamp,
    ) -> anyhow::Result<RetainedTrajectories> {
        let handle = &self.sources[source.index()];
        let assets = handle.assets.clone();
        let (mut trips, mut stop_times, hot_run_ids, hot_series, sample_store, archive) = {
            let guard = handle.hot.read().expect("operations hot read lock");
            let trips = runs_for_window(&guard.active, at, None);
            let stop_times = stop_times_for(&trips, &guard.active);
            let hot_run_ids: HashSet<RunId> = guard.active.run_ids().collect();
            let hot_ids: Vec<_> = trips.iter().map(|trip| trip.id).collect();
            let hot_series = guard.active.state.clone_series(&hot_ids);
            let sample_store = guard.active.sample_store.clone();
            let archive = guard.archive.clone();
            (
                trips,
                stop_times,
                hot_run_ids,
                hot_series,
                sample_store,
                archive,
            )
        };
        let mut anchors = HashMap::new();
        for (id, series) in hot_series {
            if let Some(sample) = series.latest_anchor(&sample_store, at)? {
                anchors.insert(id, sample);
            }
        }
        let (mut archived_trips, mut archived_stops, mut dictionary) =
            archive.query_service(at, None, &hot_run_ids, ArchiveProjection::Trajectory)?;
        let mut archived_anchors = archive.gps_anchors(at, &archived_trips)?;
        if let Some(cold) = &self.cold {
            for date in archive.cold_dates(at) {
                let day = cold.day(&archive, source, date)?;
                let (cold_trips, cold_stops, cold_dict) =
                    day.query_service(at, None, &HashSet::new(), ArchiveProjection::Trajectory)?;
                let cold_anchors = day.gps_anchors(at, &cold_trips)?;
                archived_anchors.extend(cold_anchors);
                for (id, color) in cold_dict.routes {
                    dictionary.routes.entry(id).or_insert(color);
                }
                for (id, stop) in cold_dict.stops {
                    dictionary.stops.entry(id).or_insert(stop);
                }
                archived_trips.extend(cold_trips);
                archived_stops.extend(cold_stops);
            }
        }
        merge_service(&mut trips, &mut stop_times, archived_trips, archived_stops);
        let service = RetainedService {
            trips,
            stop_times,
            anchors: HashMap::new(),
        };
        if service.trips.is_empty() {
            return Ok(RetainedTrajectories {
                service,
                network: None,
                anchors: HashMap::new(),
            });
        }
        for (id, sample) in archived_anchors {
            anchors.entry(id).or_insert(sample);
        }
        let network = Some(build_retained_geometry(
            source,
            &service,
            &self.network_index,
            &dictionary,
            &assets,
        )?);
        Ok(RetainedTrajectories {
            service,
            network,
            anchors,
        })
    }

    /// Loads retained observation samples for `run_id` within inclusive `[start, end]`.
    pub async fn load_run_samples(
        &self,
        source: Source,
        run_id: RunId,
        partition_date: Date,
        start: Timestamp,
        end: Timestamp,
    ) -> anyhow::Result<Vec<ObservationSample>> {
        let owner = self.clone();
        tokio::task::spawn_blocking(move || {
            owner.load_run_samples_blocking(source, run_id, partition_date, Some((start, end)))
        })
        .await?
    }

    /// Loads all retained observation samples for `run_id`.
    pub async fn load_all_run_samples(
        &self,
        source: Source,
        run_id: RunId,
        partition_date: Date,
    ) -> anyhow::Result<Vec<ObservationSample>> {
        let owner = self.clone();
        tokio::task::spawn_blocking(move || {
            owner.load_run_samples_blocking(source, run_id, partition_date, None)
        })
        .await?
    }

    fn load_run_samples_blocking(
        &self,
        source: Source,
        run_id: RunId,
        partition_date: Date,
        window: Option<(Timestamp, Timestamp)>,
    ) -> anyhow::Result<Vec<ObservationSample>> {
        let handle = &self.sources[source.index()];
        let (hot_run, hot_series, sample_store, archive) = {
            let guard = handle.hot.read().expect("operations hot read lock");
            let hot_run = guard.active.run_summary(&run_id);
            if hot_run.is_some_and(|run| run.partition_date != partition_date) {
                return Ok(Vec::new());
            }
            (
                hot_run,
                guard.active.state.clone_run_series(&run_id),
                guard.active.sample_store.clone(),
                guard.archive.clone(),
            )
        };
        if let Some(series) = hot_series {
            return match window {
                Some((start, end)) => series.window(&sample_store, start, end),
                None => series.all(&sample_store),
            };
        }
        if hot_run.is_some() {
            return Ok(Vec::new());
        }
        let day;
        let store = if archive.is_cold(partition_date) {
            day = self.cold.as_ref().context("cold archive disabled")?.day(
                &archive,
                source,
                partition_date,
            )?;
            day.as_ref()
        } else {
            &archive
        };
        match window {
            Some((start, end)) => store.load_run_samples(run_id, partition_date, start, end),
            None => store.load_all_run_samples(run_id, partition_date),
        }
    }
}

fn ensure_static_references(
    source: Source,
    snapshot: CollectedSnapshot,
    revision: &NetworkRevision,
) -> anyhow::Result<CollectedSnapshot> {
    let mut missing = None;
    'check: {
        for (trip, stops) in &snapshot.trips {
            let route_id = trip.route_id.to_uppercase();
            if !revision.routes.contains_key(&route_id) {
                missing = Some(format!("route {}", trip.route_id));
                break 'check;
            }
            for stop in stops {
                let stop_id = stop.stop_id.to_uppercase();
                if !revision.stops.contains_key(&stop_id) {
                    missing = Some(format!("stop {}", stop.stop_id));
                    break 'check;
                }
            }
        }
        for position in &snapshot.positions {
            if let Some(stop_id) = &position.stop_id
                && !revision.stops.contains_key(&stop_id.to_uppercase())
            {
                missing = Some(format!("position stop {stop_id}"));
                break 'check;
            }
        }
    }
    if let Some(detail) = missing {
        return Err(anyhow::Error::new(StaticReferenceMissing {
            source,
            detail,
            snapshot,
        }));
    }
    Ok(snapshot)
}

fn open_source_writer(
    source: Source,
    root: &Path,
    assets: ShapeAssets,
    clock: &Clock,
) -> anyhow::Result<(ActiveState, SourceWriter)> {
    let source_dir = root.join(source.as_str());
    std::fs::create_dir_all(&source_dir)?;
    let checkpoint_dir = source_dir.join("checkpoint");
    std::fs::create_dir_all(&checkpoint_dir)?;
    let journal_path = source_dir.join("journal");
    let sample_store = SampleStore::open(source_dir.join("blocks"))?;
    let checkpoint::LoadedCheckpoint { mut active, head } =
        checkpoint::load_active(&checkpoint_dir, source, sample_store.clone())?;
    let watermark = head.as_ref().map(|head| head.watermark);
    let mut last_checkpoint_at = head.as_ref().map(|head| head.checkpointed_at);
    let journal_options = if head.is_some() {
        let mark = watermark.context("checkpoint manifest missing journal watermark")?;
        if !journal_path.exists() {
            anyhow::bail!(
                "operations journal missing while checkpoint exists at {}",
                journal_path.display()
            );
        }
        JournalOpenOptions::after_checkpoint(JournalWatermark::from(mark))
    } else {
        JournalOpenOptions::default()
    };
    let mut archive =
        ArchiveStore::open(archived_path(root, source), source, sample_store.clone())?;
    if let Some(head) = &head {
        anyhow::ensure!(
            archive.manifest_seq() >= head.archive_manifest_seq,
            "archive root is older than the committed checkpoint for {source}"
        );
    }
    let mut max_replayed = None;
    let (mut journal, summary) =
        Journal::open_with_watermark_replay(&journal_path, journal_options, |id, reader| {
            let frame: AcceptedPoll =
                ciborium::de::from_reader(reader).context("decode operations journal frame")?;
            let baselines = frame
                .baselines
                .iter()
                .map(|handle| archive.read_run_ref(handle))
                .collect::<anyhow::Result<Vec<_>>>()?;
            apply_accepted(&mut active, &frame, &baselines).context("replay accepted poll")?;
            max_replayed = Some(id);
            Ok(())
        })?;
    if head.is_none() {
        anyhow::ensure!(
            journal.next_record_id().generation == 0,
            "checkpoint missing after journal reset for {source}"
        );
        anyhow::ensure!(
            archive.manifest_seq() == 0 || max_replayed.is_some(),
            "archive root has no checkpoint or accepted journal for {source}"
        );
    }
    if let Some(record_id) = max_replayed {
        archive.reconcile_publication()?;
        let checkpointed_at = trunc_micros(clock.now());
        checkpoint::write_active(
            &checkpoint_dir,
            &mut active,
            record_id,
            archive.manifest_seq(),
            checkpointed_at,
        )?;
        journal.reset()?;
        let mut live = archive.live_blocks(&checkpoint_dir)?;
        active.sample_store.live_pinned_blocks(&mut live)?;
        active.sample_store.blocks().collect_garbage(&live)?;
        last_checkpoint_at = Some(checkpointed_at);
    } else if let Some(watermark_id) = watermark {
        let next = journal.next_record_id();
        if summary.frames_replayed > 0
            && next.generation == watermark_id.generation
            && next.sequence > watermark_id.sequence
        {
            journal.reset()?;
        }
    }
    let writer = SourceWriter {
        source,
        journal,
        checkpoint_dir,
        assets,
        archive,
        sample_store,
        frames_since_checkpoint: 0,
        last_checkpoint_at,
        last_appended: None,
        maintenance_failures: 0,
        maintenance_blocked: false,
        live_snapshots: None,
        unhealthy: Arc::new(std::array::from_fn(|_| AtomicBool::new(false))),
        clock: clock.clone(),
    };
    Ok((active, writer))
}

fn run_locators(
    inputs: &[(TripRun, Vec<super::source::CollectedVisit>)],
    positions: &[super::source::CollectedObservation],
    active: &ActiveState,
) -> HashMap<String, Vec<RunId>> {
    let mut locators: HashMap<String, Vec<RunId>> = HashMap::new();
    let mut seen = HashSet::new();
    let runs = inputs
        .iter()
        .map(|(trip, _)| super::identity::RunRef::from(trip))
        .chain(positions.iter().filter_map(|position| position.trip_id));
    for run in runs {
        if active.contains_run(&run.id) || !seen.insert(run.id) {
            continue;
        }
        locators
            .entry(partition_key(run.partition_date))
            .or_default()
            .push(run.id);
    }
    locators
}

fn maintain(
    writer: &mut SourceWriter,
    hot: &RwLock<HotReadState>,
    revision: &NetworkRevision,
    force_checkpoint: bool,
) -> anyhow::Result<()> {
    let now = writer.clock.now();
    if force_checkpoint || should_checkpoint(writer, now) {
        maybe_archive(writer, hot, revision, now)?;
        let watermark = writer
            .last_appended
            .context("maintenance requires an accepted watermark")?;
        write_checkpoint(writer, hot, watermark, now)?;
        writer.frames_since_checkpoint = 0;
        writer.last_checkpoint_at = Some(now);
    }
    writer.maintenance_failures = 0;
    writer.maintenance_blocked = false;
    Ok(())
}

fn record_maintenance_failure(writer: &mut SourceWriter, error: &anyhow::Error) {
    writer.maintenance_failures = writer.maintenance_failures.saturating_add(1);
    if writer.maintenance_failures >= MAX_CONSECUTIVE_MAINTENANCE_FAILURES
        || writer.frames_since_checkpoint >= MAX_JOURNAL_FRAMES_WITHOUT_CHECKPOINT
    {
        writer.maintenance_blocked = true;
    }
    tracing::warn!(
        source = ?writer.source,
        error = %error,
        failures = writer.maintenance_failures,
        frames_since_checkpoint = writer.frames_since_checkpoint,
        "operations maintenance pending"
    );
}

fn should_checkpoint(writer: &SourceWriter, now: Timestamp) -> bool {
    writer.frames_since_checkpoint >= CHECKPOINT_FRAME_INTERVAL
        || writer
            .last_checkpoint_at
            .is_none_or(|at| now - at > CHECKPOINT_MAX_AGE)
}

fn write_checkpoint(
    writer: &mut SourceWriter,
    hot: &RwLock<HotReadState>,
    watermark: JournalRecordId,
    now: Timestamp,
) -> anyhow::Result<()> {
    writer.archive.reconcile_publication()?;
    let swap = {
        let guard = hot.read().expect("operations hot read lock");
        checkpoint::write_active_readonly(
            &writer.checkpoint_dir,
            &guard.active,
            watermark,
            writer.archive.manifest_seq(),
            trunc_micros(now),
        )?
    };
    {
        let mut guard = hot.write().expect("operations hot write lock");
        checkpoint::apply_checkpoint_swap(&mut guard.active, swap);
        guard.archive = writer.archive.clone();
    }
    writer.journal.reset()?;
    let mut live = writer.archive.live_blocks(&writer.checkpoint_dir)?;
    writer.sample_store.live_pinned_blocks(&mut live)?;
    writer.sample_store.blocks().collect_garbage(&live)?;
    Ok(())
}

/// Duplicate occurrences in one poll: highest `updated_at`, first row on ties.
pub fn select_poll_run_winner(
    entries: Vec<(TripRun, Vec<super::source::CollectedVisit>)>,
) -> anyhow::Result<(TripRun, Vec<super::source::CollectedVisit>)> {
    let mut iter = entries.into_iter();
    let mut best = iter.next().context("empty run batch in poll dedup")?;
    for candidate in iter {
        if candidate.0.updated_at > best.0.updated_at {
            best = candidate;
        }
    }
    Ok(best)
}

fn maybe_archive(
    writer: &mut SourceWriter,
    hot: &RwLock<HotReadState>,
    revision: &NetworkRevision,
    now: Timestamp,
) -> anyhow::Result<()> {
    let cutoff = now - jiff::SignedDuration::from_hours(2);
    let (to_archive, run_ids) = {
        let guard = hot.read().expect("operations hot read lock");
        let mut to_archive = Vec::new();
        let mut run_ids = Vec::new();
        for summary in guard.active.run_summaries() {
            if summary.updated_at > cutoff
                || summary
                    .max_departure
                    .is_some_and(|departure| departure > now)
            {
                continue;
            }
            let trip = guard
                .active
                .get_trip(&summary.id)
                .expect("active summary belongs to a run");
            to_archive.push(materialize_run(&guard.active, &trip));
            run_ids.push(summary.id);
        }
        (to_archive, run_ids)
    };
    if to_archive.is_empty() {
        return Ok(());
    }
    let dictionary = build_dictionary(&to_archive, revision)?;
    let batch = ArchiveBatch {
        source: writer.source,
        runs: to_archive,
        dictionary,
    };
    writer.archive.append_batch(batch)?;
    {
        let mut guard = hot.write().expect("operations hot write lock");
        for run_id in &run_ids {
            drop_run(&mut guard.active, *run_id);
        }
        prune_stale_positions(&mut guard.active, now);
        guard.archive = writer.archive.clone();
    }
    Ok(())
}

fn normalize_inputs(
    source: Source,
    trips: Vec<(TripRun, Vec<super::source::CollectedVisit>)>,
) -> anyhow::Result<Vec<(TripRun, Vec<super::source::CollectedVisit>)>> {
    let mut seen = HashMap::<RunId, Vec<(TripRun, Vec<super::source::CollectedVisit>)>>::new();
    let mut partition_anchor = HashMap::<RunId, jiff::civil::Date>::new();
    for (mut trip, stops) in trips {
        trip.created_at = trunc_micros(trip.created_at);
        trip.updated_at = trunc_micros(trip.updated_at);
        trip.route_id = trip.route_id.to_uppercase();
        let anchor = partition_anchor
            .entry(trip.id)
            .or_insert(trip.partition_date);
        trip.partition_date = *anchor;
        anyhow::ensure!(trip.data.source() == source, "Run has another source");
        seen.entry(trip.id).or_default().push((trip, stops));
    }
    let mut inputs = Vec::new();
    for entries in seen.into_values() {
        inputs.push(select_poll_run_winner(entries)?);
    }
    inputs.sort_by(|(left, _), (right, _)| {
        left.original_id
            .cmp(&right.original_id)
            .then(left.created_at.cmp(&right.created_at))
            .then(left.direction.cmp(&right.direction))
    });
    Ok(inputs)
}

fn merge_service(
    trips: &mut Vec<TripRun>,
    stop_times: &mut Vec<StopVisit>,
    archived_trips: Vec<TripRun>,
    archived_stops: Vec<StopVisit>,
) {
    trips.extend(archived_trips);
    trips.sort_by_key(|t| t.id);
    stop_times.extend(archived_stops);
    stop_times.sort_by_key(|v| (v.trip_id, v.stop_sequence));
}

fn build_retained_geometry(
    source: Source,
    service: &RetainedService,
    index: &NetworkIndex,
    dictionary: &super::active::RetainedDictionary,
    assets: &ShapeAssets,
) -> anyhow::Result<RetainedGeometry> {
    let mut routes = HashMap::new();
    for trip in &service.trips {
        if routes.contains_key(&trip.route_id) {
            continue;
        }
        if let Some(color) = index.route_color(source, &trip.route_id) {
            routes.insert(trip.route_id.clone(), color);
        } else if let Some(color) = dictionary.routes.get(&trip.route_id) {
            routes.insert(trip.route_id.clone(), color.clone());
        }
    }
    let mut stops = HashMap::new();
    for visit in &service.stop_times {
        if stops.contains_key(&visit.stop_id) {
            continue;
        }
        if let Some(stop) = index.stop(source, &visit.stop_id) {
            stops.insert(visit.stop_id.clone(), stop);
        } else if let Some((geom, data)) = dictionary.stops.get(&visit.stop_id) {
            stops.insert(
                visit.stop_id.clone(),
                IndexedStop {
                    geom: geom.clone(),
                    data: data.clone(),
                },
            );
        }
    }
    let mut bindings = HashMap::new();
    for trip in &service.trips {
        for alias in &trip.shape_ids {
            if bindings.contains_key(alias) {
                continue;
            }
            let (_, asset) = alias
                .rsplit_once('@')
                .context("invalid accepted shape identifier")?;
            bindings.insert(alias.clone(), ContentId::parse_hex(asset)?);
        }
    }
    let shapes = match index.get(source) {
        Some(revision) => revision.shapes.with_bindings(bindings, assets.clone()),
        None => crate::network::shape_index::ShapeIndex::from_assets(assets.clone(), bindings),
    };
    Ok(RetainedGeometry {
        source,
        routes,
        stops,
        shapes,
    })
}

#[cfg(test)]
#[path = "tests/maintenance.rs"]
mod tests;

#[cfg(test)]
#[path = "tests/reopen_once.rs"]
mod reopen_once;

#[cfg(test)]
#[path = "tests/cold_archive.rs"]
mod cold_archive;
