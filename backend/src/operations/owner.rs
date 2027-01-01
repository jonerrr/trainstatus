//! Shared operations owner: hot state, journal, checkpoints, and archive.

use super::archive::{ArchiveBatch, ArchiveStore, PartitionBounds, archived_path};
use super::checkpoint;
use super::cold::{ArchiveConfig, ColdArchiveStore};
use super::history::{
    HistoryProjection, HistoryWindow, ObservationSample, RetainedGeometry, RetainedService,
    RetainedTrajectories,
};
use super::identity::{RunId, partition_key, service_date};
use super::ingestor::SourceSnapshot;
use super::live::LiveSnapshots;
use super::native_poll::{
    AcceptedPoll, PreparedPoll, apply_accepted, apply_prepared, prepare_poll,
};
use super::native_state::ActiveState;
use super::samples::SampleStore;
use super::source::CollectedSnapshot;
use super::types::trip::TripRun;
use crate::network::assets::ShapeAssets;
use crate::network::index::{NetworkIndex, NetworkRevision};
use crate::source::Source;
use crate::storage::content::ContentId;
use crate::storage::journal::{Journal, JournalRecordId};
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
    frames_since_checkpoint: u64,
    last_checkpoint_at: Option<Timestamp>,
    last_appended: Option<JournalRecordId>,
    maintenance_failures: u32,
    maintenance_blocked: bool,
    live_snapshots: Option<LiveSnapshots>,
    unhealthy: Arc<[AtomicBool; Source::ALL.len()]>,
    fenced: Arc<[AtomicBool; Source::ALL.len()]>,
    clock: Clock,
}

/// The writer thread only exits early by panicking, which `update_health` cannot report.
struct WriterExitGuard {
    source: Source,
    unhealthy: Arc<[AtomicBool; Source::ALL.len()]>,
    fenced: Arc<[AtomicBool; Source::ALL.len()]>,
}

impl Drop for WriterExitGuard {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.fenced[self.source.index()].store(true, Ordering::Release);
            self.unhealthy[self.source.index()].store(true, Ordering::Release);
        }
    }
}

impl SourceWriter {
    fn update_health(&self) {
        let poisoned = self.journal.is_poisoned();
        self.fenced[self.source.index()].store(poisoned, Ordering::Release);
        self.unhealthy[self.source.index()]
            .store(self.maintenance_blocked || poisoned, Ordering::Release);
    }

    fn handle_commit(
        &mut self,
        hot: &RwLock<HotReadState>,
        snapshot: CollectedSnapshot,
        revision: &NetworkRevision,
    ) -> anyhow::Result<Arc<SourceSnapshot>> {
        self.journal.ensure_healthy()?;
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
        } = ensure_static_references(source, snapshot, revision)?;
        if (self.maintenance_blocked
            || self.frames_since_checkpoint >= MAX_JOURNAL_FRAMES_WITHOUT_CHECKPOINT)
            && let Err(error) = maintain(self, hot, self.clock.now())
        {
            record_maintenance_failure(self, &error);
            return Err(anyhow::Error::new(OperationsMaintenancePending {
                source,
                detail: format!("{error:#}"),
            }));
        }
        let (inputs, locators) = {
            let guard = hot.read().expect("operations hot read lock");
            let inputs = normalize_inputs(source, trips, &guard.active)?;
            let locators = run_locators(&inputs, &positions, &guard.active);
            (inputs, locators)
        };
        let reopened = self.archive.shadow_runs_with_refs(&locators)?;
        let PreparedPoll {
            trips,
            stop_times,
            positions,
            frame,
            changes: public_changes,
            network_revision,
        } = {
            let guard = hot.read().expect("operations hot read lock");
            prepare_poll(
                &guard.active,
                &inputs,
                positions,
                revision,
                &reopened,
                &self.assets,
                &self.clock,
            )?
        };

        let committed_at = frame.committed_at;

        let record_id = self.journal.next_record_id();
        self.journal.append(&frame)?;
        self.last_appended = Some(record_id);
        self.frames_since_checkpoint = self.frames_since_checkpoint.saturating_add(1);

        {
            let mut guard = hot.write().expect("operations hot write lock");
            apply_prepared(&mut guard.active, frame);
        }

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
    ArchiveSnapshot(mpsc::SyncSender<(ArchiveStore, HashSet<Date>)>),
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
    fenced: Arc<[AtomicBool; Source::ALL.len()]>,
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
        let unhealthy: Arc<[AtomicBool; Source::ALL.len()]> =
            Arc::new(std::array::from_fn(|_| AtomicBool::new(false)));
        let fenced: Arc<[AtomicBool; Source::ALL.len()]> =
            Arc::new(std::array::from_fn(|_| AtomicBool::new(false)));
        let mut opened = Vec::with_capacity(Source::ALL.len());
        for source in Source::ALL {
            let assets = network_index.shape_assets(storage.root(), source)?;
            let (active, writer) = open_source_writer(source, &root, assets.clone(), &clock)?;
            opened.push((source, assets, active, writer));
        }
        for (source, _, _, writer) in &opened {
            if let Some(date) = writer.archive.newest_cold_date() {
                let config = archive_config.as_ref().with_context(|| {
                    format!("TRAINSTATUS_ARCHIVE_DIR required for {source} history")
                })?;
                // Check read-only before ColdArchiveStore::open creates locks or shape indexes.
                ColdArchiveStore::verify_day(&config.root, &writer.archive, *source, date)
                    .with_context(|| {
                        format!(
                            "TRAINSTATUS_ARCHIVE_DIR {} does not hold {source} history",
                            config.root.display()
                        )
                    })?;
            }
        }
        let cold = archive_config
            .map(|config| ColdArchiveStore::open(&storage, config))
            .transpose()?;
        let mut handles = Vec::with_capacity(Source::ALL.len());
        for (source, assets, active, mut writer) in opened {
            writer.live_snapshots = live_snapshots.clone();
            writer.unhealthy = Arc::clone(&unhealthy);
            writer.fenced = Arc::clone(&fenced);
            let exit_guard = WriterExitGuard {
                source,
                unhealthy: Arc::clone(&unhealthy),
                fenced: Arc::clone(&fenced),
            };
            let hot = Arc::new(RwLock::new(HotReadState {
                active,
                archive: writer.archive.clone(),
            }));
            let (tx, rx) = mpsc::channel::<WriterRequest>();
            let thread_hot = Arc::clone(&hot);
            let worker = std::thread::Builder::new()
                .name(format!("ops-writer-{}", source.as_str()))
                .spawn(move || {
                    let _exit_guard = exit_guard;
                    for request in rx {
                        match request {
                            WriterRequest::Commit {
                                snapshot,
                                revision,
                                span,
                                reply,
                            } => {
                                let _guard = span.enter();
                                let result = writer.handle_commit(&thread_hot, snapshot, &revision);
                                // Replay can advance its clock as soon as the durable poll returns.
                                let now = writer.clock.now();
                                let due = result.is_ok() && should_checkpoint(&writer, now);
                                writer.update_health();
                                reply.send(result);
                                if due {
                                    if let Err(error) = maintain(&mut writer, &thread_hot, now) {
                                        record_maintenance_failure(&mut writer, &error);
                                    }
                                    writer.update_health();
                                }
                            }
                            WriterRequest::ArchiveSnapshot(reply) => {
                                // Include retirements from all previously acknowledged polls.
                                let guard = thread_hot.read().expect("operations hot read lock");
                                let active = guard.active.active_dates();
                                let _ = reply.send((guard.archive.clone(), active));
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
                                    .has_date(date);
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
        let sources: Arc<[SourceHandle; Source::ALL.len()]> = Arc::new(
            handles
                .try_into()
                .ok()
                .expect("one writer handle per source"),
        );
        Ok(Arc::new(Self {
            clock,
            network_index,
            cold,
            sources,
            unhealthy,
            fenced,
            _storage: storage,
        }))
    }

    fn dispatch(&self, source: Source, request: WriterRequest) -> anyhow::Result<()> {
        self.sources[source.index()]
            .tx
            .lock()
            .unwrap()
            .as_ref()
            .context("operations writer closed")?
            .send(request)
            .map_err(|_| anyhow::anyhow!("operations writer stopped for {source}"))
    }

    pub fn run_archive_maintenance(&self) -> anyhow::Result<usize> {
        self.run_archive_maintenance_until(|| false)
    }

    pub fn run_archive_maintenance_until(
        &self,
        should_stop: impl Fn() -> bool,
    ) -> anyhow::Result<usize> {
        let Some(cold) = &self.cold else {
            return Ok(0);
        };
        let _maintenance = cold.maintenance.lock().unwrap();
        let mut moved = 0;
        let mut first_error: Option<anyhow::Error> = None;
        for source in Source::ALL {
            if should_stop() {
                break;
            }
            let cutoff = match service_date(source, self.clock.now())
                .checked_sub(jiff::ToSpan::days(i64::from(cold.hot_retention_days)))
            {
                Ok(cutoff) => cutoff,
                Err(error) => {
                    tracing::warn!(
                        name: "trainstatus.archive.source_failed",
                        {
                            trainstatus.source = source.as_str(),
                            error = %format_args!("{error:#}"),
                        },
                        "failed to compute archive cutoff; continuing with remaining sources"
                    );
                    first_error.get_or_insert_with(|| error.into());
                    continue;
                }
            };
            let (archive, active) = match (|| -> anyhow::Result<_> {
                let (reply, result) = mpsc::sync_channel(1);
                self.dispatch(source, WriterRequest::ArchiveSnapshot(reply))?;
                result
                    .recv()
                    .context("operations writer dropped archive snapshot")
            })() {
                Ok(snapshot) => snapshot,
                Err(error) => {
                    tracing::warn!(
                        name: "trainstatus.archive.source_failed",
                        {
                            trainstatus.source = source.as_str(),
                            error = %format_args!("{error:#}"),
                        },
                        "failed to read archive snapshot; continuing with remaining sources"
                    );
                    first_error.get_or_insert(error);
                    continue;
                }
            };
            for date in archive.partition_dates() {
                if should_stop() {
                    break;
                }
                if date > cutoff || active.contains(&date) {
                    continue;
                }
                let result = (|| -> anyhow::Result<bool> {
                    let bounds = cold.seal_day(&archive, source, date)?;
                    let (reply, result) = mpsc::sync_channel(1);
                    self.dispatch(
                        source,
                        WriterRequest::Handoff {
                            date,
                            expected: archive.partition(date)?.clone(),
                            cold: bounds,
                            reply,
                        },
                    )?;
                    result
                        .recv()
                        .context("operations writer dropped handoff reply")?
                })();
                match result {
                    Ok(true) => {
                        moved += 1;
                        if let Some(metrics) = crate::telemetry::metrics::metrics() {
                            metrics.record_archive_pruned(source, 1);
                        }
                    }
                    Ok(false) => {}
                    Err(error) => {
                        tracing::warn!(
                            name: "trainstatus.archive.day_failed",
                            {
                                trainstatus.source = source.as_str(),
                                service_date = %date,
                                error = %format_args!("{error:#}"),
                            },
                            "failed to archive day; continuing with remaining days"
                        );
                        first_error.get_or_insert(error);
                    }
                }
            }
        }
        if let Some(error) = first_error {
            return Err(error);
        }
        Ok(moved)
    }

    pub fn unhealthy_flags(&self) -> Arc<[AtomicBool; Source::ALL.len()]> {
        Arc::clone(&self.unhealthy)
    }

    /// Sources that cannot accept writes until storage is reopened.
    pub fn fenced_flags(&self) -> Arc<[AtomicBool; Source::ALL.len()]> {
        Arc::clone(&self.fenced)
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
        self.dispatch(source, request)?;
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
        self.dispatch(source, request)?;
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
        self.dispatch(
            source,
            WriterRequest::Inspect(Box::new(move |writer, hot| {
                let result = f(writer, hot);
                hot.write().expect("operations hot write lock").archive = writer.archive.clone();
                let _ = done_tx.send(result);
            })),
        )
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
        tokio::task::spawn_blocking(move || {
            owner.load_service_blocking(source, at, routes.as_deref())
        })
        .await?
    }

    fn load_service_blocking(
        &self,
        source: Source,
        at: Timestamp,
        routes: Option<&[String]>,
    ) -> anyhow::Result<RetainedService> {
        Ok(self
            .load_window(source, at, routes, HistoryProjection::Passenger)?
            .service)
    }

    fn load_window(
        &self,
        source: Source,
        at: Timestamp,
        routes: Option<&[String]>,
        projection: HistoryProjection,
    ) -> anyhow::Result<HistoryWindow> {
        let handle = &self.sources[source.index()];
        let (hot, archive) = {
            let guard = handle.hot.read().expect("operations hot read lock");
            (guard.active.window(at, routes), guard.archive.clone())
        };
        let mut window = archive.query_service(at, routes, &hot.resident, projection)?;
        if let Some(cold) = &self.cold {
            for date in archive.cold_dates(at) {
                let day = cold.day(&archive, source, date)?;
                window.extend_cold(day.query_service(at, routes, &HashSet::new(), projection)?);
            }
        }
        for (id, series) in hot.series {
            match projection {
                HistoryProjection::Passenger => {
                    if let Some(sample) = series.latest_observation(&archive.sample_store, at)? {
                        window.service.anchors.insert(id, sample);
                    }
                }
                HistoryProjection::Trajectory => {
                    if let Some(sample) = series.latest_anchor(&archive.sample_store, at)? {
                        window.gps.insert(id, sample);
                    }
                }
            }
        }
        window.service.trips.extend(hot.trips);
        window.service.trips.sort_by_key(|trip| trip.id);
        window.service.stop_times.extend(hot.stop_times);
        window
            .service
            .stop_times
            .sort_by_key(|visit| (visit.trip_id, visit.stop_sequence));
        Ok(window)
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
        let HistoryWindow { service, gps } =
            self.load_window(source, at, None, HistoryProjection::Trajectory)?;
        let network = if service.trips.is_empty() {
            None
        } else {
            Some(build_retained_geometry(
                source,
                &service,
                &self.network_index,
                &self.sources[source.index()].assets,
            )?)
        };
        Ok(RetainedTrajectories {
            service,
            network,
            anchors: gps,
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
        let (hot_run, hot_series, archive) = {
            let guard = handle.hot.read().expect("operations hot read lock");
            let hot_run = guard.active.partition_date(&run_id);
            if hot_run.is_some_and(|date| date != partition_date) {
                return Ok(Vec::new());
            }
            (hot_run, guard.active.series(&run_id), guard.archive.clone())
        };
        if hot_run.is_some() {
            let Some(series) = hot_series else {
                return Ok(Vec::new());
            };
            return match window {
                Some((start, end)) => series.window(&archive.sample_store, start, end),
                None => series.all(&archive.sample_store),
            };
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
    crate::storage::sync::create_dir_durable(&source_dir)?;
    let checkpoint_dir = source_dir.join("checkpoint");
    crate::storage::sync::create_dir_durable(&checkpoint_dir)?;
    let journal_path = source_dir.join("journal");
    let sample_store = SampleStore::open(source_dir.join("blocks"))?;
    let checkpoint::LoadedCheckpoint { mut active, head } =
        checkpoint::load_active(&checkpoint_dir, source, sample_store.clone())?;
    let watermark = head.as_ref().map(|head| head.watermark);
    let mut last_checkpoint_at = head.as_ref().map(|head| head.checkpointed_at);
    let journal_watermark = if head.is_some() {
        let mark = watermark.context("checkpoint manifest missing journal watermark")?;
        if !journal_path.exists() {
            anyhow::bail!(
                "operations journal missing while checkpoint exists at {}",
                journal_path.display()
            );
        }
        Some(mark)
    } else {
        None
    };
    let mut archive = ArchiveStore::open(archived_path(root, source), source, sample_store)?;
    if let Some(head) = &head {
        anyhow::ensure!(
            archive.manifest_seq() >= head.archive_manifest_seq,
            "archive root is older than the committed checkpoint for {source}"
        );
    }
    let mut max_replayed = None;
    let (mut journal, _) =
        Journal::open_with_watermark_replay(&journal_path, journal_watermark, |id, reader| {
            let frame: AcceptedPoll =
                ciborium::de::from_reader(reader).context("decode operations journal frame")?;
            let baselines = frame
                .baselines
                .iter()
                .map(|handle| archive.read_run_ref(handle))
                .collect::<anyhow::Result<Vec<_>>>()?;
            apply_accepted(&mut active, frame, &baselines).context("replay accepted poll")?;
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
        collect_garbage(source, &archive, &checkpoint_dir);
        last_checkpoint_at = Some(checkpointed_at);
    } else if let Some(watermark_id) = watermark {
        let next = journal.next_record_id();
        if next.generation == watermark_id.generation && next.sequence > watermark_id.sequence {
            journal.reset()?;
        }
    }
    let writer = SourceWriter {
        source,
        journal,
        checkpoint_dir,
        assets,
        archive,
        frames_since_checkpoint: 0,
        last_checkpoint_at,
        last_appended: None,
        maintenance_failures: 0,
        maintenance_blocked: false,
        live_snapshots: None,
        unhealthy: Arc::new(std::array::from_fn(|_| AtomicBool::new(false))),
        fenced: Arc::new(std::array::from_fn(|_| AtomicBool::new(false))),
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
        if active.partition_date(&run.id).is_some() || !seen.insert(run.id) {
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
    now: Timestamp,
) -> anyhow::Result<()> {
    let start = std::time::Instant::now();
    maybe_archive(writer, hot, now)?;
    let retire_us = start.elapsed().as_micros() as u64;
    let watermark = writer
        .last_appended
        .context("maintenance requires an accepted watermark")?;
    write_checkpoint(writer, hot, watermark, now)?;
    tracing::debug!(
        target: "trainstatus::maintenance",
        source = %writer.source,
        at = now.as_second(),
        retire_us,
        checkpoint_us = start.elapsed().as_micros() as u64 - retire_us,
        "completed maintenance"
    );
    writer.frames_since_checkpoint = 0;
    writer.last_checkpoint_at = Some(now);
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
    collect_garbage(writer.source, &writer.archive, &writer.checkpoint_dir);
    Ok(())
}

/// The checkpoint is already durable, so unreadable history must not fail it or block
/// live ingestion. A failed trace deletes nothing and the next checkpoint retries.
fn collect_garbage(source: Source, archive: &ArchiveStore, checkpoint_dir: &Path) {
    if let Err(error) = archive.collect_garbage(checkpoint_dir) {
        tracing::warn!(
            name: "trainstatus.operations.gc_failed",
            {
                trainstatus.source = source.as_str(),
                error.message = %format_args!("{error:#}"),
            },
            "operations garbage collection failed"
        );
        if let Some(metrics) = crate::telemetry::metrics::metrics() {
            metrics.record_operations_gc_failure(source);
        }
    }
}

/// Duplicate occurrences in one poll: keep the previously assigned vehicle while it
/// still reports; otherwise pick the highest `updated_at`, first row on ties.
pub fn select_poll_run_winner(
    entries: Vec<(TripRun, Vec<super::source::CollectedVisit>)>,
    existing_vehicle_id: Option<&str>,
) -> anyhow::Result<(TripRun, Vec<super::source::CollectedVisit>)> {
    let mut iter = entries.into_iter();
    let first = iter.next().context("empty run batch in poll dedup")?;
    let is_preferred = |entry: &(TripRun, Vec<super::source::CollectedVisit>)| {
        existing_vehicle_id.is_some_and(|vehicle| entry.0.vehicle_id == vehicle)
    };
    let mut best = first;
    let mut best_preferred = is_preferred(&best);
    for candidate in iter {
        let candidate_preferred = is_preferred(&candidate);
        let replace = match (candidate_preferred, best_preferred) {
            (true, false) => true,
            (false, true) => false,
            _ => candidate.0.updated_at > best.0.updated_at,
        };
        if replace {
            best = candidate;
            best_preferred = candidate_preferred;
        }
    }
    Ok(best)
}

fn maybe_archive(
    writer: &mut SourceWriter,
    hot: &RwLock<HotReadState>,
    now: Timestamp,
) -> anyhow::Result<()> {
    let (to_archive, has_stale) = {
        let guard = hot.read().expect("operations hot read lock");
        (
            guard.active.retiring(now),
            guard.active.has_stale_ephemeral(now),
        )
    };
    if to_archive.is_empty() {
        if has_stale {
            hot.write()
                .expect("operations hot write lock")
                .active
                .retire(&[], now);
        }
        return Ok(());
    }
    let run_ids: Vec<_> = to_archive.iter().map(|run| run.passenger.id()).collect();
    let batch = ArchiveBatch {
        source: writer.source,
        runs: to_archive,
    };
    writer.archive.append_batch(batch)?;
    {
        let mut guard = hot.write().expect("operations hot write lock");
        guard.active.retire(&run_ids, now);
        guard.archive = writer.archive.clone();
    }
    Ok(())
}

fn normalize_inputs(
    source: Source,
    trips: Vec<(TripRun, Vec<super::source::CollectedVisit>)>,
    active: &ActiveState,
) -> anyhow::Result<Vec<(TripRun, Vec<super::source::CollectedVisit>)>> {
    let mut seen = HashMap::<RunId, Vec<(TripRun, Vec<super::source::CollectedVisit>)>>::new();
    for (mut trip, stops) in trips {
        trip.created_at = trunc_micros(trip.created_at);
        trip.updated_at = trunc_micros(trip.updated_at);
        trip.route_id = trip.route_id.to_uppercase();
        anyhow::ensure!(trip.data.source() == source, "Run has another source");
        seen.entry(trip.id).or_default().push((trip, stops));
    }
    let mut inputs = Vec::new();
    for (run_id, entries) in seen {
        inputs.push(select_poll_run_winner(entries, active.vehicle_id(&run_id))?);
    }
    inputs.sort_by(|(left, _), (right, _)| {
        left.original_id
            .cmp(&right.original_id)
            .then(left.created_at.cmp(&right.created_at))
            .then(left.direction.cmp(&right.direction))
    });
    Ok(inputs)
}

fn build_retained_geometry(
    source: Source,
    service: &RetainedService,
    index: &NetworkIndex,
    assets: &ShapeAssets,
) -> anyhow::Result<RetainedGeometry> {
    let mut routes = HashMap::new();
    for trip in &service.trips {
        if routes.contains_key(&trip.route_id) {
            continue;
        }
        if let Some(color) = index.route_color(source, &trip.route_id) {
            routes.insert(trip.route_id.clone(), color);
        }
    }
    let mut stops = HashMap::new();
    for visit in &service.stop_times {
        if stops.contains_key(&visit.stop_id) {
            continue;
        }
        if let Some(stop) = index.stop(source, &visit.stop_id) {
            stops.insert(visit.stop_id.clone(), stop);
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
