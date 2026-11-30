use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Instant,
};

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use serde::Serialize;

use super::{
    FixtureKind,
    recording::{
        Poll, PollOutcome,
        spool::{self, PollReader},
    },
};
use crate::{
    alerts::gtfs,
    app::LocalApplication,
    integrations::provider::Inputs,
    operations::{ingestor::ProviderPollRejected, owner::StaticReferenceMissing},
    source::Source,
    sources::{mta_bus, mta_subway, njt_bus},
    storage::store::Storage,
    utils::clock::Clock,
};

pub struct Options {
    pub root: PathBuf,
    pub data_dir: PathBuf,
    pub sources: Vec<Source>,
    pub from: Option<DateTime<Utc>>,
    pub to: Option<DateTime<Utc>>,
    pub warmup_from: Option<DateTime<Utc>>,
    pub paced: bool,
}

#[derive(Default, Serialize)]
pub struct Report {
    pub static_imports: u64,
    pub realtime_applied: u64,
    pub alerts_applied: u64,
    pub failed_polls: u64,
    pub cancelled_polls: u64,
    pub missing_static: u64,
    pub rejected_polls: u64,
    pub empty_polls_applied: u64,
    pub changed_trips: u64,
    pub changed_visits: u64,
    pub changed_positions: u64,
    pub last_realtime_commit_at: Option<DateTime<Utc>>,
    pub elapsed_seconds: f64,
}

struct Input {
    source: Source,
    reader: PollReader,
    next: Option<Poll>,
    static_id: Option<String>,
}

pub async fn replay(options: Options) -> Result<Report> {
    ensure!(
        options.root.join("v1").is_dir(),
        "recording spool is missing"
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
    let mut inputs = Vec::new();
    for &source in &options.sources {
        let mut reader = PollReader::open(&options.root, source, start, options.to)?;
        let next = reader.next_poll()?;
        inputs.push(Input {
            source,
            reader,
            next,
            static_id: None,
        });
    }
    let first_at = inputs
        .iter()
        .filter_map(|input| input.next.as_ref().map(Poll::event_at))
        .min()
        .context("no sealed polls fall inside the requested range")?;

    // Replaying into a directory with existing state would change the workload.
    std::fs::create_dir(&options.data_dir).with_context(|| {
        format!(
            "create new replay data directory {}",
            options.data_dir.display()
        )
    })?;
    let time = Arc::new(Mutex::new(start.unwrap_or(first_at)));
    let clock = Clock::Recorded(time.clone());
    let local = LocalApplication::open(Storage::open(&options.data_dir)?, clock.clone())?;
    let started = Instant::now();
    let mut report = Report::default();
    let mut last_at: Option<DateTime<Utc>> = None;
    while let Some(input) = inputs
        .iter_mut()
        .filter(|input| input.next.is_some())
        .min_by_key(|input| {
            (
                input.next.as_ref().unwrap().event_at(),
                input.source.index(),
            )
        })
    {
        let poll = input.next.take().unwrap();
        let at = poll.event_at();
        let measured = options.from.is_none_or(|from| at >= from);
        let mut warmup = Report::default();
        let counts = if measured { &mut report } else { &mut warmup };
        if options.paced
            && let Some(last) = last_at
            && let Ok(delay) = (at - last).to_std()
        {
            tokio::time::sleep(delay).await;
        }
        last_at = Some(at);
        *time.lock().unwrap() = at;
        input
            .apply(poll, &local, &options.root, &clock, counts)
            .await?;
        input.next = input.reader.next_poll()?;
    }
    report.elapsed_seconds = started.elapsed().as_secs_f64();
    Ok(report)
}

impl Input {
    async fn apply(
        &mut self,
        poll: Poll,
        local: &LocalApplication,
        root: &Path,
        clock: &Clock,
        counts: &mut Report,
    ) -> Result<()> {
        let at = poll.event_at();
        match poll.outcome {
            PollOutcome::Failed => {
                counts.failed_polls += 1;
                return Ok(());
            }
            PollOutcome::Cancelled => {
                counts.cancelled_polls += 1;
                return Ok(());
            }
            PollOutcome::Success | PollOutcome::Empty => {}
        }
        let refreshing = poll.kind == FixtureKind::Static;
        ensure!(
            !refreshing || poll.static_id.is_some(),
            "successful static poll lacks a capture ID"
        );
        if let Some(id) = poll.static_id
            && (refreshing || self.static_id.as_ref() != Some(&id))
        {
            import_static(local, root, self.source, &id, clock).await?;
            self.static_id = Some(id);
            counts.static_imports += 1;
        }
        if refreshing {
            return Ok(());
        }
        let provider = Inputs::Replay(&poll.responses);
        if poll.kind == FixtureKind::Alerts {
            let alerts = match self.source {
                Source::MtaSubway => {
                    gtfs::collect(&mta_subway::alerts::MtaSubwayAlerts, provider, clock).await
                }
                Source::MtaBus => {
                    gtfs::collect(&mta_bus::alerts::MtaBusAlerts, provider, clock).await
                }
                Source::NjtBus => {
                    gtfs::collect(&njt_bus::alerts::NjtBusAlerts, provider, clock).await
                }
            };
            match alerts {
                Ok(Some(alerts)) => {
                    let saved = local.state.alerts.save_all(alerts).await?;
                    counts.alerts_applied += 1;
                    counts.empty_polls_applied += u64::from(saved == 0);
                }
                Ok(None) => {}
                Err(error) => counts.reject(self.source, poll.kind, at, &error),
            }
            return Ok(());
        }

        if self.static_id.is_none() {
            counts.missing_static += 1;
            return Ok(());
        }
        let revision = local
            .network
            .network_index()
            .get(self.source)
            .context("static import did not publish a revision")?;
        let snapshot = match self.source {
            Source::MtaSubway => mta_subway::realtime::collect(provider).await,
            Source::MtaBus => {
                mta_bus::realtime::MtaBusRealtime
                    .collect_inputs(provider)
                    .await
            }
            Source::NjtBus => {
                njt_bus::realtime::NjtBusRealtime
                    .collect_inputs(provider, revision.clone())
                    .await
            }
        };
        let mut snapshot = match snapshot {
            Ok(snapshot) => snapshot,
            Err(error) => {
                counts.reject(self.source, poll.kind, at, &error);
                return Ok(());
            }
        };
        snapshot.network_revision = Some(revision);
        let committed = match local.ingestor.ingest(snapshot).await {
            Ok(committed) => committed,
            Err(error)
                if error.is::<StaticReferenceMissing>() || error.is::<ProviderPollRejected>() =>
            {
                counts.reject(self.source, poll.kind, at, &error);
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        counts.realtime_applied += 1;
        counts.empty_polls_applied +=
            u64::from(committed.trips.is_empty() && committed.positions.is_empty());
        counts.last_realtime_commit_at = Some(committed.committed_at);
        counts.changed_trips += committed.changes.trips as u64;
        counts.changed_visits += committed.changes.stop_times as u64;
        counts.changed_positions += committed.changes.positions as u64;
        Ok(())
    }
}

impl Report {
    fn reject(
        &mut self,
        source: Source,
        kind: FixtureKind,
        at: DateTime<Utc>,
        error: &anyhow::Error,
    ) {
        eprintln!("{source} {kind} replay at {at} rejected: {error:#}");
        self.rejected_polls += 1;
    }
}

async fn import_static(
    local: &LocalApplication,
    root: &Path,
    source: Source,
    id: &str,
    clock: &Clock,
) -> Result<()> {
    let root = root.to_owned();
    let id_owned = id.to_owned();
    let responses =
        tokio::task::spawn_blocking(move || spool::load_static(&root, source, &id_owned)).await??;
    let dataset = super::collect_static(source, Inputs::Replay(&responses), clock)
        .await
        .with_context(|| format!("decode {source} static revision {id}"))?;
    local.network.persist(dataset).await
}
