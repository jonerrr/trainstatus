use jiff::Timestamp;
use std::path::PathBuf;

use crate::{
    operations::{
        archive::ArchivedRun,
        history::GpsSample,
        identity::RunId,
        native_state::{ActiveState, State},
        native_types::{MtaSubway, NjtBus, Observation, Run, RunSample, ShapeBinding, SourceSpec},
        samples::{PointE7, SampleSeries, SampleStore, SourceSampleSeries},
        types::{
            position::{
                MtaSubwaySampleData, NjtBusSampleData, OccupancyStatus, VehicleObservation,
            },
            trip::{StopVisit, TripRun},
        },
    },
    source::Source,
    storage::blocks::BlockStore,
};

pub struct TempStore {
    pub root: PathBuf,
    pub blocks: BlockStore,
}

impl TempStore {
    pub fn new() -> Self {
        let root = std::env::temp_dir().join(format!("ops-native-{}", uuid::Uuid::new_v4()));
        let blocks = BlockStore::open(root.join("blocks")).unwrap();
        Self { root, blocks }
    }

    pub fn active(&self, source: Source) -> ActiveState {
        ActiveState::new(source, SampleStore::from_blocks(self.blocks.clone()))
    }
}

impl Drop for TempStore {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

pub fn njt_sample(sample: GpsSample) -> RunSample<NjtBus> {
    RunSample {
        observed_at: sample.observed_at,
        point: PointE7::from_point(sample.point),
        vehicle_id: "fixture-bus".into(),
        stop_id: None,
        data: NjtBusSampleData {
            deviation: None,
            occupancy_status: OccupancyStatus::Empty,
        },
    }
}

pub fn njt_series(
    store: &SampleStore,
    observations: impl IntoIterator<Item = GpsSample>,
) -> SourceSampleSeries {
    let id = RunId::arbitrary("fixture-gps-series");
    let observations: Vec<_> = observations
        .into_iter()
        .map(|sample| (id, njt_sample(sample)))
        .collect();
    let seals = store.prepare_seals(|_| None, &observations).unwrap();
    let mut series = SampleSeries::<NjtBus>::default();
    for (_, observation) in observations {
        series.insert(observation);
    }
    for seal in seals {
        store.apply_seal(&mut series, seal);
    }
    SourceSampleSeries::NjtBus(series.into())
}

pub fn subway_series(
    store: &SampleStore,
    observations: impl IntoIterator<Item = GpsSample>,
) -> SampleSeries<MtaSubway> {
    let id = RunId::arbitrary("fixture-subway-series");
    let observations: Vec<_> = observations
        .into_iter()
        .map(|sample| {
            (
                id,
                RunSample {
                    observed_at: sample.observed_at,
                    point: PointE7::from_point(sample.point),
                    vehicle_id: "fixture-train".into(),
                    stop_id: None,
                    data: MtaSubwaySampleData {
                        assigned: true,
                        status: None,
                    },
                },
            )
        })
        .collect();
    let seals = store.prepare_seals(|_| None, &observations).unwrap();
    let mut series = SampleSeries::<MtaSubway>::default();
    for (_, observation) in observations {
        series.insert(observation);
    }
    for seal in seals {
        store.apply_seal(&mut series, seal);
    }
    series
}

impl ActiveState {
    pub fn get_trip(&self, id: &RunId) -> Option<TripRun> {
        with_source!(ActiveState, self, |state| state
            .runs
            .get(id)
            .map(Run::to_trip))
    }

    pub fn visits(&self, id: &RunId) -> Vec<StopVisit> {
        with_source!(ActiveState, self, |state| state.runs[id]
            .stop_times()
            .collect())
    }

    pub fn positions(&self) -> Vec<VehicleObservation> {
        with_source!(ActiveState, self, |state| state
            .positions
            .values()
            .cloned()
            .map(Observation::into_edge)
            .collect())
    }

    pub fn shapes_for(&self, id: &RunId) -> Option<&[ShapeBinding]> {
        with_source!(ActiveState, self, |state| state
            .runs
            .get(id)
            .map(|r| r.geometry.bindings()))
    }

    pub fn max_departure(&self, id: &RunId) -> Option<Timestamp> {
        with_source!(ActiveState, self, |state| state
            .runs
            .get(id)?
            .bounds
            .map(|b| b.max_departure))
    }

    pub fn seed_run(&mut self, archived: &ArchivedRun) {
        fn seed<S: SourceSpec>(state: &mut State<S>, archived: &ArchivedRun) {
            let run = S::run_from_passenger(&archived.passenger).unwrap();
            let series = S::series_from_edge(archived.samples.clone()).unwrap();
            state.sample_store.track_series(&series);
            state.samples.insert(run.id, series);
            state.runs.insert(run.id, run);
        }
        with_source!(ActiveState, self, |state| seed(state, archived))
    }
}
