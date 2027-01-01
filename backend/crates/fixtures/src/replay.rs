use std::{
    collections::{HashMap, VecDeque},
    fs,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use jiff::Timestamp;
use serde::Serialize;
use tokio::{
    net::TcpListener,
    sync::{Notify, watch},
};
use uuid::Uuid;

use super::workload::{self, Decoded, Workload};
use backend::{
    app::{self, LocalApplication},
    config::{DEFAULT_API_PREFIX, MapAssetsConfig},
    network::{
        index::{NetworkIndex, NetworkRevision},
        schedule::{SCHEDULE_RETENTION, ScheduledTripEntry},
        store::Network,
    },
    operations::{
        engine::trajectory_worker, ingestor::ProviderPollRejected, owner::StaticReferenceMissing,
    },
    recording::format::{AttemptOutcome, StaticBinding, StreamKind},
    source::Source,
    storage::store::Storage,
    utils::clock::Clock,
};

pub struct Options {
    pub root: PathBuf,
    pub data_dir: PathBuf,
    pub sources: Vec<Source>,
    pub from: Option<Timestamp>,
    pub to: Option<Timestamp>,
    pub warmup_from: Option<Timestamp>,
    pub paced: bool,
    pub record_timings: bool,
    pub retry_failures: bool,
    pub speed: f64,
    pub serve_addr: Option<String>,
    pub derive_trajectories: bool,
}

pub struct CommitTiming {
    pub at: Timestamp,
    pub elapsed: Duration,
}

#[derive(Default, Serialize)]
pub struct RetrySummary {
    pub recovered: u64,
    pub still_failing: u64,
    pub changed_outcome: u64,
    pub insufficient_context: u64,
}

impl RetrySummary {
    fn record_success(&mut self, empty: bool) {
        if empty {
            self.changed_outcome += 1;
        } else {
            self.recovered += 1;
        }
    }
}

#[derive(Default, Serialize)]
pub struct Report {
    #[serde(skip)]
    pub timings: [Vec<CommitTiming>; Source::ALL.len()],
    pub static_imports: u64,
    pub realtime_applied: u64,
    pub degraded_polls: u64,
    pub alerts_applied: u64,
    pub failed_polls: u64,
    pub cancelled_polls: u64,
    pub missing_static: u64,
    pub rejected_polls: u64,
    pub empty_polls_applied: u64,
    pub changed_trips: u64,
    pub changed_visits: u64,
    pub changed_positions: u64,
    pub retry_outcomes: RetrySummary,
    pub last_realtime_commit_at: Option<Timestamp>,
    pub elapsed_seconds: f64,
    pub measured_seconds: f64,
}

pub async fn replay(options: Options) -> Result<Report> {
    Ok(replay_with_app(options).await?.0)
}

pub struct TrajectoryCommit<'a> {
    pub source: Source,
    pub measured: bool,
    pub snapshot: &'a backend::operations::ingestor::SourceSnapshot,
    pub previous: Option<&'a backend::trajectory::types::HotSnapshot>,
    pub current: &'a backend::trajectory::types::HotSnapshot,
}

pub async fn replay_with_app(options: Options) -> Result<(Report, LocalApplication)> {
    replay_with_trajectories(options, |_| {}).await
}

pub async fn replay_with_trajectories(
    options: Options,
    mut on_trajectory: impl FnMut(TrajectoryCommit<'_>),
) -> Result<(Report, LocalApplication)> {
    ensure!(
        options.speed.is_finite() && options.speed > 0.0,
        "--speed must be a finite positive number"
    );
    if options.warmup_from.is_some() {
        ensure!(
            options
                .warmup_from
                .zip(options.from)
                .is_some_and(|(a, b)| a <= b),
            "warm-up must begin at or before --from"
        );
    }
    if let Some((from, to)) = options.from.zip(options.to) {
        ensure!(from < to, "--from must precede --to");
    }
    let start = options.warmup_from.or(options.from);
    let mut workload = Workload::open(&options.root, &options.sources, start, options.to)?;
    let mut next = workload.next_poll()?;
    let first_at = next
        .as_ref()
        .context("no sealed polls fall inside the requested range")?
        .attempt
        .event_at();

    // Replaying into a directory with existing state would change the workload.
    fs::create_dir(&options.data_dir).with_context(|| {
        format!(
            "create new replay data directory {}",
            options.data_dir.display()
        )
    })?;
    let time = Arc::new(Mutex::new(start.unwrap_or(first_at)));
    let clock = Clock::Recorded(time.clone());
    let local = LocalApplication::open(
        Storage::open(&options.data_dir)?,
        clock.clone(),
        MapAssetsConfig::default(),
        None,
    )?;

    let mut traj_workers = Vec::new();
    let (http_stop, http_stop_rx) = watch::channel(false);
    let http_task = if let Some(addr) = &options.serve_addr {
        for &source in &options.sources {
            let rx = local.ingestor.live_snapshots.subscribe(source);
            let deriver = local.state.trajectories.clone();
            traj_workers.push(tokio::spawn(trajectory_worker(
                source,
                rx,
                local.state.trajectories.clone(),
                http_stop_rx.clone(),
                move |snapshot| {
                    let deriver = deriver.clone();
                    async move { deriver.derive(snapshot).await }
                },
            )));
        }
        let listener = TcpListener::bind(addr)
            .await
            .with_context(|| format!("bind replay API listener on {addr}"))?;
        let service = app::http_service(local.state.clone(), DEFAULT_API_PREFIX);
        let mut stop_rx = http_stop_rx;
        Some(tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                axum::ServiceExt::<axum::extract::Request>::into_make_service(service),
            )
            .with_graceful_shutdown(async move {
                let _ = stop_rx.wait_for(|v| *v).await;
            })
            .await;
        }))
    } else {
        None
    };
    let stop_requested = Arc::new(AtomicBool::new(false));
    let stop_notify = Arc::new(Notify::new());
    let ctrl_c_task = if http_task.is_some() {
        let flag = stop_requested.clone();
        let notify = stop_notify.clone();
        Some(tokio::spawn(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                flag.store(true, Ordering::Release);
                notify.notify_waiters();
            }
        }))
    } else {
        None
    };
    let derive_inline = options.derive_trajectories && options.serve_addr.is_none();

    let started = Instant::now();
    let mut measured_start = None;
    let mut report = Report::default();
    let mut last_at: Option<Timestamp> = None;
    let index = local.network.network_index();
    let mut recent_revisions: [VecDeque<(Uuid, Arc<NetworkRevision>)>; Source::ALL.len()] =
        Default::default();
    let mut retry_scratches: HashMap<(Source, Uuid), RetryScratch> = HashMap::new();
    let mut warmup = Report::default();
    while let Some(recorded) = next {
        if stop_requested.load(Ordering::Acquire) {
            break;
        }
        let source = recorded.source;
        let at = recorded.attempt.event_at();
        let measured = options.from.is_none_or(|from| at >= from);
        if options.paced
            && let Some(last) = last_at
            && let Ok(delay) = std::time::Duration::try_from(at.duration_since(last))
        {
            let scaled = Duration::from_secs_f64(delay.as_secs_f64() / options.speed);
            if http_task.is_some() {
                let notified = stop_notify.notified();
                if stop_requested.load(Ordering::Acquire) {
                    break;
                }
                tokio::select! {
                    biased;
                    _ = notified => break,
                    _ = tokio::time::sleep(scaled) => {}
                }
            } else {
                tokio::time::sleep(scaled).await;
            }
        }
        last_at = Some(at);
        let counts = if measured {
            measured_start.get_or_insert_with(Instant::now);
            &mut report
        } else {
            &mut warmup
        };
        if let Some(binding) = &recorded.static_update
            && index
                .get(source)
                .is_none_or(|revision| revision.revision_id != binding.revision_id)
        {
            if let Some(prev) = index.get(source) {
                remember_revision(&mut recent_revisions[source.index()], prev);
            }
            hydrate_static(&local, &options.root, source, binding).await?;
            if let Some(updated) = index.get(source) {
                remember_revision(&mut recent_revisions[source.index()], updated);
            }
            counts.static_imports += 1;
        }
        let is_retry = options.retry_failures && recorded.attempt.outcome == AttemptOutcome::Failed;
        let mut isolated_key = None;
        let revision = if recorded.attempt.kind == StreamKind::Realtime
            && (is_retry
                || matches!(
                    recorded.attempt.outcome,
                    AttemptOutcome::Success | AttemptOutcome::Empty | AttemptOutcome::Degraded
                ))
            && let Some(binding) = &recorded.attempt.static_binding
            && !recorded.attempt.baseline_missing
        {
            let current = index.get(source);
            if current
                .as_ref()
                .is_some_and(|revision| revision.revision_id == binding.revision_id)
            {
                current
            } else if current.is_none() && is_retry {
                hydrate_static(&local, &options.root, source, binding).await?;
                if let Some(updated) = index.get(source) {
                    remember_revision(&mut recent_revisions[source.index()], updated);
                }
                counts.static_imports += 1;
                index.get(source)
            } else if is_retry {
                let key = (source, binding.revision_id);
                if let std::collections::hash_map::Entry::Vacant(entry) = retry_scratches.entry(key)
                {
                    let scratch = ScratchDir::new("retry-rt")?;
                    let scratch_time = Arc::new(Mutex::new(at));
                    let scratch_clock = Clock::Recorded(scratch_time.clone());
                    let scratch_app = LocalApplication::open(
                        Storage::open(&scratch.0)?,
                        scratch_clock,
                        MapAssetsConfig::default(),
                        None,
                    )?;
                    hydrate_static(&scratch_app, &options.root, source, binding).await?;
                    entry.insert(RetryScratch {
                        _dir: scratch,
                        clock: scratch_time,
                        app: scratch_app,
                    });
                }
                isolated_key = Some(key);
                retry_scratches.get(&key).and_then(|scratch| {
                    *scratch.clock.lock().unwrap() = at;
                    scratch.app.network.network_index().get(source)
                })
            } else {
                Some(
                    match recent_revisions[source.index()]
                        .iter()
                        .find(|(id, _)| *id == binding.revision_id)
                        .map(|(_, revision)| revision.clone())
                    {
                        Some(cached) => cached,
                        None => {
                            let loaded =
                                load_pinned_revision(&options.root, source, binding).await?;
                            remember_revision(
                                &mut recent_revisions[source.index()],
                                loaded.clone(),
                            );
                            loaded
                        }
                    },
                )
            }
        } else {
            None
        };
        *time.lock().unwrap() = at;
        match recorded
            .decode(&options.root, revision, &clock, is_retry)
            .await?
        {
            Decoded::Failed => counts.failed_polls += 1,
            Decoded::Cancelled => counts.cancelled_polls += 1,
            Decoded::MissingStatic => counts.missing_static += 1,
            Decoded::NoChange => {
                if is_retry {
                    counts.retry_outcomes.changed_outcome += 1;
                }
            }
            Decoded::InsufficientContext => {
                counts.failed_polls += 1;
                counts.retry_outcomes.insufficient_context += 1;
            }
            Decoded::Rejected(error) if is_retry => {
                counts.failed_polls += 1;
                counts.retry_outcomes.still_failing += 1;
                eprintln!(
                    "{source} {} retry at {at} still failing: {error:#}",
                    recorded.attempt.kind
                );
            }
            Decoded::StaticCandidate(dataset) => {
                let scratch = ScratchDir::new("retry-static")?;
                let scratch_clock = Clock::Recorded(Arc::new(Mutex::new(at)));
                let result = match Network::new(
                    Storage::open(&scratch.0)?,
                    NetworkIndex::default(),
                    scratch_clock,
                    backend::api::dto::catalog::encode,
                ) {
                    Ok(network) => network.persist(dataset).await,
                    Err(error) => Err(error),
                };
                match result {
                    Ok(_) => counts.retry_outcomes.recovered += 1,
                    Err(error) => {
                        counts.failed_polls += 1;
                        counts.retry_outcomes.still_failing += 1;
                        eprintln!("{source} static retry at {at} still failing: {error:#}");
                    }
                }
            }
            Decoded::Rejected(error) => counts.reject(source, recorded.attempt.kind, at, &error),
            Decoded::Alerts(alerts) => {
                let saved = local.state.alerts.save_all(alerts).await?;
                counts.alerts_applied += 1;
                counts.empty_polls_applied += u64::from(saved == 0);
                if recorded.attempt.outcome == AttemptOutcome::Degraded {
                    counts.degraded_polls += 1;
                }
                if is_retry {
                    counts.retry_outcomes.record_success(saved == 0);
                }
            }
            Decoded::Realtime(snapshot) => {
                let isolated = isolated_key.is_some();
                let target = isolated_key
                    .as_ref()
                    .and_then(|key| retry_scratches.get(key))
                    .map_or(&local, |scratch| &scratch.app);
                let started = (!isolated && measured && options.record_timings).then(Instant::now);
                if recorded.attempt.outcome == AttemptOutcome::Degraded {
                    counts.degraded_polls += 1;
                }
                match target.ingestor.ingest(snapshot).await {
                    Ok(committed) => {
                        let empty = committed.trips.is_empty() && committed.positions.is_empty();
                        if is_retry {
                            counts.retry_outcomes.record_success(empty);
                        }
                        if !isolated {
                            if let Some(started) = started {
                                counts.timings[source.index()].push(CommitTiming {
                                    at,
                                    elapsed: started.elapsed(),
                                });
                            }
                            counts.realtime_applied += 1;
                            counts.empty_polls_applied += u64::from(empty);
                            counts.last_realtime_commit_at = Some(committed.committed_at);
                            counts.changed_trips += committed.changes.trips as u64;
                            counts.changed_visits += committed.changes.stop_times as u64;
                            counts.changed_positions += committed.changes.positions as u64;
                            if derive_inline {
                                let previous = local.state.trajectories.live_snapshot(source).await;
                                let hot =
                                    local.state.trajectories.derive(committed.clone()).await?;
                                on_trajectory(TrajectoryCommit {
                                    source,
                                    measured,
                                    snapshot: &committed,
                                    previous: previous.as_deref(),
                                    current: &hot,
                                });
                                local.state.trajectories.publish_live(source, hot).await;
                            }
                        }
                    }
                    Err(error)
                        if error.is::<StaticReferenceMissing>()
                            || error.is::<ProviderPollRejected>() =>
                    {
                        if is_retry {
                            counts.failed_polls += 1;
                            counts.retry_outcomes.still_failing += 1;
                            eprintln!("{source} realtime retry at {at} rejected: {error:#}");
                        } else {
                            counts.reject(source, StreamKind::Realtime, at, &error);
                        }
                    }
                    Err(error) => return Err(error),
                }
            }
        }
        next = workload.next_poll()?;
    }
    if let Some(task) = ctrl_c_task {
        task.abort();
    }
    drop(retry_scratches);
    let finished = Instant::now();
    report.elapsed_seconds = finished.duration_since(started).as_secs_f64();
    if let Some(start) = measured_start {
        report.measured_seconds = finished.duration_since(start).as_secs_f64();
    }
    let _ = http_stop.send(true);
    if let Some(task) = http_task {
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
    }
    for worker in traj_workers {
        worker.abort();
    }
    Ok((report, local))
}

fn remember_revision(
    recent: &mut VecDeque<(Uuid, Arc<NetworkRevision>)>,
    revision: Arc<NetworkRevision>,
) {
    recent.retain(|(id, _)| *id != revision.revision_id);
    recent.push_back((revision.revision_id, revision));
    while recent.len() > 2 {
        recent.pop_front();
    }
}

async fn hydrate_static(
    local: &LocalApplication,
    root: &std::path::Path,
    source: Source,
    binding: &StaticBinding,
) -> Result<()> {
    let dataset = workload::decode_static(root, source, binding).await?;
    local
        .network
        .persist_revision(
            dataset,
            binding.revision_id,
            Some(binding.imported_at),
            |_| {},
        )
        .await
}

/// A binding outside the selected window can supply its own schedules. Retained
/// schedules from earlier imports still require those imports in the warm-up.
async fn load_pinned_revision(
    root: &std::path::Path,
    source: Source,
    binding: &StaticBinding,
) -> Result<Arc<NetworkRevision>> {
    let dataset = workload::decode_static(root, source, binding).await?;
    dataset.validate()?;
    let expires_at = binding.imported_at + SCHEDULE_RETENTION;
    let schedules = dataset
        .scheduled_trips
        .iter()
        .cloned()
        .map(|trip| ScheduledTripEntry { trip, expires_at });
    let mut revision = NetworkRevision::from_dataset_with_schedules(&dataset, schedules);
    revision.revision_id = binding.revision_id;
    revision.imported_at = binding.imported_at;
    Ok(Arc::new(revision))
}

struct RetryScratch {
    _dir: ScratchDir,
    clock: Arc<Mutex<Timestamp>>,
    app: LocalApplication,
}

struct ScratchDir(PathBuf);

impl ScratchDir {
    fn new(label: &str) -> Result<Self> {
        let path = std::env::temp_dir().join(format!("trainstatus-{label}-{}", Uuid::now_v7()));
        fs::create_dir(&path).with_context(|| format!("create scratch dir {}", path.display()))?;
        Ok(Self(path))
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl Report {
    fn reject(&mut self, source: Source, kind: StreamKind, at: Timestamp, error: &anyhow::Error) {
        eprintln!("{source} {kind} replay at {at} rejected: {error:#}");
        self.rejected_polls += 1;
    }
}
