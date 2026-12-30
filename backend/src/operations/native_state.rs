//! Source-specialized active runs and observations.

use jiff::{SignedDuration, Timestamp, civil::Date};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use super::archive::ArchivedRun;
use super::identity::RunId;
use super::native_types::{MtaBus, MtaSubway, NjtBus, Observation, Run, SourceSpec};
use super::samples::{SampleSeries, SampleStore, SourceSampleSeries};
use super::types::trip::{StopVisit, TripRun};
use crate::source::Source;

pub struct State<S: SourceSpec> {
    pub runs: HashMap<RunId, Run<S>>,
    pub positions: HashMap<String, Observation<S>>,
    pub samples: HashMap<RunId, Arc<SampleSeries<S>>>,
    pub sample_store: SampleStore,
}

pub struct HotWindow {
    pub trips: Vec<TripRun>,
    pub stop_times: Vec<StopVisit>,
    pub series: Vec<(RunId, SourceSampleSeries)>,
    pub resident: HashSet<RunId>,
}

impl<S: SourceSpec> State<S> {
    fn new(sample_store: SampleStore) -> Self {
        Self {
            runs: HashMap::new(),
            positions: HashMap::new(),
            samples: HashMap::new(),
            sample_store,
        }
    }

    fn series(&self, id: &RunId) -> Option<SourceSampleSeries> {
        self.samples.get(id).cloned().map(S::series_into_edge)
    }

    fn window(&self, at: Timestamp, routes: Option<&[String]>) -> HotWindow {
        let end = at + SignedDuration::from_hours(4);
        let mut window = HotWindow {
            trips: Vec::new(),
            stop_times: Vec::new(),
            series: Vec::new(),
            // Even a filtered-out hot run supersedes every archived version.
            resident: HashSet::with_capacity(self.runs.len()),
        };
        for run in self.runs.values() {
            window.resident.insert(run.id);
            if routes.is_some_and(|ids| !ids.contains(&run.metadata.route_id))
                || !run
                    .bounds
                    .is_some_and(|b| b.max_call >= at && b.min_call <= end)
                || !run.visits.values().any(|visit| {
                    (at..=end).contains(&visit.arrival) || (at..=end).contains(&visit.departure)
                })
            {
                continue;
            }
            window.trips.push(run.passenger_trip());
            window.stop_times.extend(run.stop_times());
            if let Some(samples) = self.samples.get(&run.id) {
                window
                    .series
                    .push((run.id, S::series_into_edge(Arc::clone(samples))));
            }
        }
        window
    }

    pub fn archive_run(&self, run: &Run<S>) -> ArchivedRun {
        let (min_call, max_call) = run
            .bounds
            .map_or((Timestamp::MIN, Timestamp::MIN), |bounds| {
                (bounds.min_call, bounds.max_call)
            });
        ArchivedRun {
            trip: run.to_trip(),
            visits: run.stop_times().collect(),
            samples: S::series_into_edge(self.samples.get(&run.id).cloned().unwrap_or_default()),
            shapes: run.geometry.bindings().to_vec(),
            min_call,
            max_call,
        }
    }

    fn retiring(&self, now: Timestamp) -> Vec<ArchivedRun> {
        let cutoff = now - SignedDuration::from_hours(2);
        self.runs
            .values()
            .filter(|run| {
                run.metadata.updated_at <= cutoff
                    && run.bounds.is_none_or(|bounds| bounds.max_departure <= now)
            })
            .map(|run| self.archive_run(run))
            .collect()
    }

    fn retire(&mut self, ids: &[RunId], now: Timestamp) {
        for id in ids {
            self.runs.remove(id);
            self.samples.remove(id);
        }
        let cutoff = now - SignedDuration::from_hours(2);
        self.positions.retain(|_, position| {
            position.updated_at >= cutoff
                || position
                    .run
                    .is_some_and(|run| self.runs.contains_key(&run.id))
        });
        let cutoff_us = cutoff.as_microsecond();
        let referenced_by_position: HashSet<RunId> = self
            .positions
            .values()
            .filter_map(|p| p.run.map(|r| r.id))
            .collect();
        self.samples.retain(|id, series| {
            self.runs.contains_key(id)
                || referenced_by_position.contains(id)
                || series.latest_us().is_some_and(|t| t >= cutoff_us)
        });
    }

    fn has_stale_ephemeral(&self, now: Timestamp) -> bool {
        let cutoff = now - SignedDuration::from_hours(2);
        let cutoff_us = cutoff.as_microsecond();
        if self.positions.values().any(|position| {
            position.updated_at < cutoff
                && !position
                    .run
                    .is_some_and(|run| self.runs.contains_key(&run.id))
        }) {
            return true;
        }
        self.samples.iter().any(|(id, series)| {
            !self.runs.contains_key(id)
                && series.latest_us().is_none_or(|t| t < cutoff_us)
                && !self
                    .positions
                    .values()
                    .any(|p| p.updated_at >= cutoff && p.run.is_some_and(|r| r.id == *id))
        })
    }
}

pub enum ActiveState {
    MtaBus(State<MtaBus>),
    MtaSubway(State<MtaSubway>),
    NjtBus(State<NjtBus>),
}

impl ActiveState {
    pub fn new(source: Source, store: SampleStore) -> Self {
        match source {
            Source::MtaBus => Self::MtaBus(State::new(store)),
            Source::MtaSubway => Self::MtaSubway(State::new(store)),
            Source::NjtBus => Self::NjtBus(State::new(store)),
        }
    }

    pub fn source(&self) -> Source {
        match self {
            Self::MtaBus(_) => Source::MtaBus,
            Self::MtaSubway(_) => Source::MtaSubway,
            Self::NjtBus(_) => Source::NjtBus,
        }
    }

    pub fn sample_store(&self) -> &SampleStore {
        with_source!(ActiveState, self, |state| &state.sample_store)
    }

    pub fn partition_date(&self, id: &RunId) -> Option<Date> {
        with_source!(ActiveState, self, |state| state
            .runs
            .get(id)
            .map(|run| run.metadata.partition_date))
    }

    pub fn active_dates(&self) -> HashSet<Date> {
        with_source!(ActiveState, self, |state| state
            .runs
            .values()
            .map(|run| run.metadata.partition_date)
            .collect())
    }

    pub fn has_date(&self, date: Date) -> bool {
        with_source!(ActiveState, self, |state| state
            .runs
            .values()
            .any(|run| run.metadata.partition_date == date))
    }

    pub fn window(&self, at: Timestamp, routes: Option<&[String]>) -> HotWindow {
        with_source!(ActiveState, self, |state| state.window(at, routes))
    }

    pub fn series(&self, id: &RunId) -> Option<SourceSampleSeries> {
        with_source!(ActiveState, self, |state| state.series(id))
    }

    pub fn retiring(&self, now: Timestamp) -> Vec<ArchivedRun> {
        with_source!(ActiveState, self, |state| state.retiring(now))
    }

    pub fn retire(&mut self, ids: &[RunId], now: Timestamp) {
        with_source!(ActiveState, self, |state| state.retire(ids, now))
    }

    pub fn has_stale_ephemeral(&self, now: Timestamp) -> bool {
        with_source!(ActiveState, self, |state| state.has_stale_ephemeral(now))
    }
}
