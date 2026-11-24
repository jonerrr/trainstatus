use std::{collections::HashMap, path::PathBuf};

use crate::{
    operations::{
        active::ActiveState,
        history::GpsSample,
        identity::RunId,
        native_types::{MtaSubway, NjtBus, RunSample},
        samples::{PointE7, SampleSeries, SampleStore, SourceSampleSeries},
        types::position::{MtaSubwaySampleData, NjtBusSampleData, OccupancyStatus},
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
    let seals = store
        .prepare_seals(&HashMap::new(), &HashMap::new(), &observations)
        .unwrap();
    let mut series = SampleSeries::<NjtBus>::default();
    for (_, observation) in observations {
        series.insert(observation);
    }
    for seal in seals {
        store.apply_seal(&mut series, seal);
    }
    SourceSampleSeries::NjtBus(series)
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
    let seals = store
        .prepare_seals(&HashMap::new(), &HashMap::new(), &observations)
        .unwrap();
    let mut series = SampleSeries::<MtaSubway>::default();
    for (_, observation) in observations {
        series.insert(observation);
    }
    for seal in seals {
        store.apply_seal(&mut series, seal);
    }
    series
}
