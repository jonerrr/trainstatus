use std::{
    future::Future,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tokio::{
    sync::{Mutex as AsyncMutex, mpsc, oneshot, watch},
    task::JoinSet,
    time::Instant,
};
use uuid::Uuid;

use crate::{
    alerts::gtfs::GtfsAlertSource,
    fixtures::FixtureKind,
    integrations::provider::{Capture, CapturedResponse, Inputs},
    operations::source::CollectedSnapshot,
    source::Source,
    sources::{mta_bus, mta_subway, njt_bus},
    utils::clock::Clock,
};

pub mod spool;

#[derive(Debug, Copy, Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PollOutcome {
    Success,
    Empty,
    Failed,
    Cancelled,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Poll {
    pub kind: FixtureKind,
    pub sequence: u64,
    pub scheduled_at: DateTime<Utc>,
    pub started_at: DateTime<Utc>,
    pub completed_at: DateTime<Utc>,
    pub outcome: PollOutcome,
    pub static_id: Option<String>,
    pub static_activated_at: Option<DateTime<Utc>>,
    pub responses: Vec<CapturedResponse>,
}

impl Poll {
    pub fn event_at(&self) -> DateTime<Utc> {
        self.static_activated_at.unwrap_or(self.completed_at)
    }

    fn activates_static(&self) -> bool {
        self.kind == FixtureKind::Static && self.outcome == PollOutcome::Success
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Record {
    SessionStarted {
        id: Uuid,
        at: DateTime<Utc>,
    },
    SessionEnded {
        id: Uuid,
        at: DateTime<Utc>,
    },
    Skipped {
        kind: FixtureKind,
        first_at: DateTime<Utc>,
        next_at: DateTime<Utc>,
        slots: u64,
    },
    Poll(Poll),
}

pub struct Options {
    pub root: PathBuf,
    pub sources: Vec<Source>,
    pub max_bytes: u64,
    pub duration: Option<Duration>,
}

struct WriteRequest {
    source: Source,
    record: Record,
    saved: oneshot::Sender<()>,
}

struct Writer {
    requests: mpsc::UnboundedSender<WriteRequest>,
    static_store: spool::StaticStore,
    // Timestamp and queue each poll in one step across the concurrent collectors.
    append_lock: Mutex<()>,
}

impl Writer {
    async fn stage_static(&self, source: Source, mut poll: Poll) -> Result<Poll> {
        let store = self.static_store.clone();
        tokio::task::spawn_blocking(move || {
            store.stage(source, &mut poll)?;
            Ok(poll)
        })
        .await?
    }

    fn queue(
        &self,
        source: Source,
        record: impl FnOnce(DateTime<Utc>) -> Record,
    ) -> Result<oneshot::Receiver<()>> {
        let (saved, result) = oneshot::channel();
        let _guard = self.append_lock.lock().unwrap();
        self.requests
            .send(WriteRequest {
                source,
                record: record(Utc::now()),
                saved,
            })
            .map_err(|_| anyhow::anyhow!("recording writer stopped"))?;
        Ok(result)
    }

    fn queue_poll(
        &self,
        source: Source,
        mut poll: Poll,
    ) -> Result<(PollOutcome, oneshot::Receiver<()>)> {
        let outcome = poll.outcome;
        let saved = self.queue(source, |at| {
            if poll.activates_static() {
                poll.static_activated_at = Some(at);
            } else {
                poll.completed_at = at;
            }
            Record::Poll(poll)
        })?;
        Ok((outcome, saved))
    }

    async fn append(
        &self,
        source: Source,
        record: impl FnOnce(DateTime<Utc>) -> Record,
    ) -> Result<()> {
        self.queue(source, record)?
            .await
            .context("recording write failed")
    }
}

pub async fn record(options: Options, shutdown: impl Future<Output = ()>) -> Result<()> {
    anyhow::ensure!(
        !options.sources.is_empty(),
        "select at least one recording source"
    );
    let mut spool = spool::Spool::open(&options.root, options.max_bytes)?;
    let session = Uuid::now_v7();
    let started_at = Utc::now();
    for &source in &options.sources {
        spool.append(
            source,
            Record::SessionStarted {
                id: session,
                at: started_at,
            },
        )?;
    }

    // Each collector waits for its write before submitting another request.
    let (requests, mut pending) = mpsc::unbounded_channel();
    let writer = Arc::new(Writer {
        requests,
        static_store: spool.static_store(),
        append_lock: Mutex::new(()),
    });
    let mut disk = tokio::task::spawn_blocking(move || -> Result<_> {
        while let Some(request) = pending.blocking_recv() {
            spool.append(request.source, request.record)?;
            let _ = request.saved.send(());
        }
        Ok(spool)
    });
    let (stop, stopped) = watch::channel(false);
    let mut workers = JoinSet::new();
    for &source in &options.sources {
        let realtime_gate = Arc::new(AsyncMutex::new(()));
        for (kind, interval) in [
            (FixtureKind::Realtime, Source::REALTIME_INTERVAL),
            (FixtureKind::Alerts, Source::ALERTS_INTERVAL),
            (FixtureKind::Static, source.static_refresh_interval()),
        ] {
            workers.spawn(record_stream(
                source,
                kind,
                interval,
                writer.clone(),
                realtime_gate.clone(),
                stopped.clone(),
            ));
        }
    }

    let duration = async {
        match options.duration {
            Some(duration) => tokio::time::sleep(duration).await,
            None => std::future::pending().await,
        }
    };
    let mut worker_error = tokio::select! {
        _ = shutdown => None,
        _ = duration => None,
        worker = workers.join_next() => Some(match worker {
            Some(Ok(Err(error))) => error,
            Some(Err(error)) => anyhow::Error::new(error).context("recording worker panicked"),
            _ => anyhow::anyhow!("recording worker stopped early"),
        }),
        failed = &mut disk => {
            failed??;
            anyhow::bail!("recording writer stopped early");
        }
    };

    stop.send_replace(true);
    while let Some(result) = workers.join_next().await {
        if let Err(error) = result
            .context("recording worker panicked")
            .and_then(|result| result)
        {
            worker_error.get_or_insert(error);
        }
    }
    if worker_error.is_none() {
        for &source in &options.sources {
            if let Err(error) = writer
                .append(source, |at| Record::SessionEnded { id: session, at })
                .await
            {
                worker_error = Some(error);
                break;
            }
        }
    }
    drop(writer);
    let mut spool = disk.await??;
    spool.finish()?;
    if let Some(error) = worker_error {
        return Err(error);
    }
    Ok(())
}

async fn record_stream(
    source: Source,
    kind: FixtureKind,
    interval: Duration,
    writer: Arc<Writer>,
    realtime_gate: Arc<AsyncMutex<()>>,
    mut stop: watch::Receiver<bool>,
) -> Result<()> {
    let mut due = Instant::now();
    let mut scheduled_at = Utc::now();
    let mut earliest = due;
    let mut sequence = 0;
    let mut failures = 0u32;

    loop {
        tokio::select! {
            biased;
            _ = stop.wait_for(|stop| *stop) => return Ok(()),
            _ = tokio::time::sleep_until(due.max(earliest)) => {},
        }
        if !matches!(kind, FixtureKind::Static) {
            let elapsed = Instant::now().saturating_duration_since(due);
            let slots = elapsed.as_secs() / interval.as_secs();
            if slots > 0 {
                let skipped = Duration::from_secs(interval.as_secs() * slots);
                let next_at = scheduled_at + skipped;
                writer
                    .append(source, |_| Record::Skipped {
                        kind,
                        first_at: scheduled_at,
                        next_at,
                        slots,
                    })
                    .await?;
                scheduled_at = next_at;
                due += skipped;
            }
        }

        let collect = async {
            let started_at = Utc::now();
            let capture = Capture::default();
            let outcome = tokio::select! {
                biased;
                _ = stop.wait_for(|stop| *stop) => PollOutcome::Cancelled,
                result = fetch_poll(source, kind, Inputs::Record(&capture)) => match result {
                    Ok(true) => PollOutcome::Empty,
                    Ok(false) => PollOutcome::Success,
                    Err(_) => PollOutcome::Failed,
                },
            };
            Poll {
                kind,
                sequence,
                scheduled_at,
                started_at,
                completed_at: Utc::now(),
                outcome,
                static_id: None,
                static_activated_at: None,
                responses: capture.into_responses(),
            }
        };
        // The gate keeps an activation out of the interval between a realtime
        // fetch starting and its poll entering the append queue.
        let (outcome, saved) = match kind {
            FixtureKind::Realtime => {
                let _guard = realtime_gate.lock().await;
                writer.queue_poll(source, collect.await)?
            }
            FixtureKind::Static => {
                let poll = collect.await;
                if poll.activates_static() {
                    let staged = writer.stage_static(source, poll).await?;
                    let _guard = realtime_gate.lock().await;
                    writer.queue_poll(source, staged)?
                } else {
                    writer.queue_poll(source, poll)?
                }
            }
            FixtureKind::Alerts => writer.queue_poll(source, collect.await)?,
        };
        saved.await.context("recording write failed")?;
        if outcome == PollOutcome::Cancelled {
            return Ok(());
        }
        match (outcome, failures) {
            (PollOutcome::Failed, 0) => eprintln!("{source} {kind} capture failed, retrying"),
            (PollOutcome::Success | PollOutcome::Empty, 1..) => {
                eprintln!("{source} {kind} capture recovered");
            }
            _ => {}
        }

        sequence += 1;
        failures = if outcome == PollOutcome::Failed {
            failures.saturating_add(1)
        } else {
            0
        };
        if kind == FixtureKind::Static {
            let delay = if failures == 0 {
                interval
            } else {
                Duration::from_secs(60 << failures.saturating_sub(1).min(5))
            };
            due = Instant::now() + delay;
            scheduled_at = Utc::now() + delay;
        } else {
            due += interval;
            scheduled_at += interval;
            earliest = if failures == 0 {
                due
            } else {
                Instant::now() + interval * (1 << failures.saturating_sub(1).min(2))
            };
        }
    }
}

async fn fetch_poll(source: Source, kind: FixtureKind, inputs: Inputs<'_>) -> Result<bool> {
    match (kind, source) {
        (FixtureKind::Realtime, Source::MtaSubway) => {
            Ok(snapshot_empty(mta_subway::realtime::collect(inputs).await?))
        }
        (FixtureKind::Realtime, Source::MtaBus) => Ok(snapshot_empty(
            mta_bus::realtime::MtaBusRealtime
                .collect_inputs(inputs)
                .await?,
        )),
        (FixtureKind::Realtime, Source::NjtBus) => {
            // NJT schedule matching requires a published revision. The recorder stops at decoded feeds.
            Ok(njt_bus::realtime::NjtBusRealtime
                .fetch_feeds(inputs)
                .await?
                .iter()
                .all(|feed| feed.entity.is_empty()))
        }
        (FixtureKind::Alerts, Source::MtaSubway) => {
            alerts_empty(&mta_subway::alerts::MtaSubwayAlerts, inputs).await
        }
        (FixtureKind::Alerts, Source::MtaBus) => {
            alerts_empty(&mta_bus::alerts::MtaBusAlerts, inputs).await
        }
        (FixtureKind::Alerts, Source::NjtBus) => {
            alerts_empty(&njt_bus::alerts::NjtBusAlerts, inputs).await
        }
        (FixtureKind::Static, source) => {
            super::collect_static(source, inputs, &Clock::System)
                .await?
                .validate()?;
            Ok(false)
        }
    }
}

fn snapshot_empty(snapshot: CollectedSnapshot) -> bool {
    snapshot.trips.is_empty() && snapshot.positions.is_empty()
}

async fn alerts_empty(adapter: &impl GtfsAlertSource, inputs: Inputs<'_>) -> Result<bool> {
    Ok(adapter
        .fetch_feeds(inputs)
        .await?
        .iter()
        .all(|feed| feed.entity.is_empty()))
}
