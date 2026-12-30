use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use bytes::Bytes;
use jiff::Timestamp;

use super::{
    cache::TrajectoryCache,
    calculator::{TrajectoryCalculator, compute_trajectory},
    derive::TrajectoryDeriver,
    history::load_historical_inputs,
    render_units::build_trip_render,
    shape_store,
    types::{HotSnapshot, TrajectoryConfig, TrajectoryShape},
};
use crate::operations::{history::History, ingestor::SourceSnapshot};
use crate::source::Source;
use crate::storage::store::Storage;
use crate::telemetry::metrics::{self, TrajectorySummary};
use crate::utils::clock::Clock;

/// Owns live publication and historical derivation behind one read interface.
#[derive(Clone)]
pub struct TrajectoryService {
    cache: Arc<TrajectoryCache>,
    history: History,
    deriver: TrajectoryDeriver,
    shape_root: PathBuf,
    clock: Clock,
}

impl TrajectoryService {
    pub fn open(history: History, storage: &Storage, clock: Clock) -> anyhow::Result<Self> {
        let cache = Arc::new(TrajectoryCache::new());
        let calculator = Arc::new(TrajectoryCalculator::new());
        Ok(Self {
            history,
            deriver: TrajectoryDeriver::new(calculator, cache.clone()),
            cache,
            shape_root: storage.directory("trajectory")?,
            clock,
        })
    }

    pub async fn derive(&self, snapshot: Arc<SourceSnapshot>) -> anyhow::Result<HotSnapshot> {
        self.deriver.derive(snapshot).await
    }

    pub async fn publish_live(&self, source: Source, snapshot: HotSnapshot) {
        let summary = metrics::metrics().map(|_| TrajectorySummary {
            plans: snapshot.plans.len(),
            render_units: snapshot.render_unit_count(),
            committed_at: snapshot.committed_at,
        });
        self.cache.set_hot(source, snapshot).await;
        if let (Some(metrics), Some(summary)) = (metrics::metrics(), summary) {
            metrics.trajectory_published(source, summary);
        }
    }

    pub async fn live_snapshot(&self, source: Source) -> Option<Arc<HotSnapshot>> {
        self.cache.get_hot(source).await
    }

    pub async fn historical_cached(
        &self,
        source: Source,
        at: Timestamp,
    ) -> Option<Arc<HotSnapshot>> {
        self.cache
            .get_historical_cached(source, at, self.clock.now())
            .await
    }

    pub async fn historical_snapshot(
        &self,
        source: Source,
        at: Timestamp,
    ) -> anyhow::Result<Arc<HotSnapshot>> {
        let now = self.clock.now();
        self.cache
            .get_historical_with(source, at, now, self.derive_historical(source, at, now))
            .await
    }

    pub async fn snapshot(
        &self,
        source: Source,
        at: Option<Timestamp>,
    ) -> anyhow::Result<Option<Arc<HotSnapshot>>> {
        match at {
            None => Ok(self.live_snapshot(source).await),
            Some(at) => Ok(Some(self.historical_snapshot(source, at).await?)),
        }
    }

    pub async fn shapes(
        &self,
        source: Source,
        keys: &[String],
    ) -> anyhow::Result<BTreeMap<String, Arc<TrajectoryShape>>> {
        let mut found = BTreeMap::new();
        let mut missing = HashSet::new();
        for key in keys {
            if let Some(geom) = self.cache.get_shape_by_key(source, key) {
                found.insert(key.clone(), geom.path.clone());
            } else {
                missing.insert(key.as_str());
            }
        }
        if !missing.is_empty()
            && let Some(hot) = self.cache.get_hot(source).await
        {
            for trip in &hot.trips {
                let shape = &trip.trajectory.shape;
                if missing.remove(shape.key.as_str()) {
                    found.insert(shape.key.clone(), shape.clone());
                }
            }
        }
        if !missing.is_empty() {
            let missing: Vec<String> = missing.into_iter().map(str::to_owned).collect();
            let root = self.shape_root.clone();
            found.extend(
                tokio::task::spawn_blocking(move || shape_store::load(&root, source, missing))
                    .await??,
            );
        }
        Ok(found)
    }

    pub async fn encoded_shapes(
        &self,
        source: Source,
        keys: &[String],
        encode: fn(&TrajectoryShape) -> anyhow::Result<Bytes>,
    ) -> anyhow::Result<BTreeMap<String, Bytes>> {
        let mut found = BTreeMap::new();
        let mut missing = Vec::new();
        for key in keys {
            if let Some(bytes) = self.cache.get_encoded_shape(source, key) {
                found.insert(key.clone(), bytes);
            } else {
                missing.push(key.clone());
            }
        }
        if !missing.is_empty() {
            for (key, shape) in self.shapes(source, &missing).await? {
                let bytes = encode(&shape)?;
                self.cache.insert_encoded_shape(source, &key, bytes.clone());
                found.insert(key, bytes);
            }
        }
        Ok(found)
    }

    async fn derive_historical(
        &self,
        source: Source,
        at: Timestamp,
        now: Timestamp,
    ) -> anyhow::Result<Arc<HotSnapshot>> {
        let inputs = load_historical_inputs(&self.history, &self.cache, source, at).await?;
        let root = self.shape_root.clone();
        let snapshot = tokio::task::spawn_blocking(move || -> anyhow::Result<Arc<HotSnapshot>> {
            let config = TrajectoryConfig::for_source(source);
            let mut trips = Vec::with_capacity(inputs.len());
            for (snapshot, shape_geom) in inputs {
                match compute_trajectory(source, &snapshot, None, &shape_geom, &config) {
                    Ok(computed) => {
                        trips.push(build_trip_render(source, &snapshot, &computed.trajectory));
                    }
                    Err(error) => {
                        tracing::warn!(
                            {
                                trainstatus.source = source.as_str(),
                                trainstatus.trip.id = %snapshot.trip_id,
                                error.message = %format_args!("{error:#}"),
                            },
                            "Historical trajectory calculation failed"
                        );
                    }
                }
            }
            let snapshot = Arc::new(HotSnapshot::historical_from(trips, now));
            shape_store::retain(&root, source, &snapshot)?;
            Ok(snapshot)
        })
        .await??;
        Ok(snapshot)
    }
}
