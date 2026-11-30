use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use chrono::{DateTime, Utc};

use super::{
    cache::TrajectoryCache,
    calculator::{TrajectoryCalculator, compute_trajectory_async},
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

/// Owns live publication and historical derivation behind one read interface.
#[derive(Clone)]
pub struct TrajectoryService {
    cache: Arc<TrajectoryCache>,
    calculator: Arc<TrajectoryCalculator>,
    history: History,
    deriver: TrajectoryDeriver,
    shape_root: PathBuf,
}
impl TrajectoryService {
    pub fn open(history: History, storage: &Storage) -> anyhow::Result<Self> {
        let cache = Arc::new(TrajectoryCache::new());
        let calculator = Arc::new(TrajectoryCalculator::new());
        Ok(Self {
            history,
            deriver: TrajectoryDeriver::new(calculator.clone(), cache.clone()),
            cache,
            calculator,
            shape_root: storage.directory("trajectory")?,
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
    pub async fn snapshot(
        &self,
        source: Source,
        at: Option<DateTime<Utc>>,
    ) -> anyhow::Result<Option<Arc<HotSnapshot>>> {
        let Some(at) = at else {
            return Ok(self.cache.get_hot(source).await);
        };
        Ok(Some(
            self.cache
                .get_historical_with(source, at, self.derive_historical(source, at))
                .await?,
        ))
    }

    pub async fn shapes(
        &self,
        source: Source,
        keys: &[String],
    ) -> anyhow::Result<BTreeMap<String, Arc<TrajectoryShape>>> {
        let mut found = BTreeMap::new();
        let mut missing = Vec::new();
        for key in keys {
            if let Some(geom) = self.cache.get_shape_by_key(source, key).await {
                found.insert(key.clone(), geom.path.clone());
            } else {
                missing.push(key.as_str());
            }
        }
        if !missing.is_empty()
            && let Some(hot) = self.cache.get_hot(source).await
        {
            for trip in &hot.trips {
                let shape = &trip.trajectory.shape;
                if missing.contains(&shape.key.as_str()) {
                    found
                        .entry(shape.key.clone())
                        .or_insert_with(|| shape.clone());
                }
            }
        }
        let missing: Vec<_> = missing
            .into_iter()
            .filter(|key| !found.contains_key(*key))
            .map(str::to_owned)
            .collect();
        if !missing.is_empty() {
            let root = self.shape_root.clone();
            found.extend(
                tokio::task::spawn_blocking(move || shape_store::load(&root, source, missing))
                    .await??,
            );
        }
        Ok(found)
    }

    async fn derive_historical(
        &self,
        source: Source,
        at: DateTime<Utc>,
    ) -> anyhow::Result<Arc<HotSnapshot>> {
        let inputs = load_historical_inputs(&self.history, &self.cache, source, at).await?;
        let config = TrajectoryConfig::for_source(source);
        let engine = self.calculator.clone();
        let cache = self.cache.clone();
        let futures: Vec<_> = inputs
            .into_iter()
            .map(|snapshot| {
                let engine = engine.clone();
                let cache = cache.clone();
                async move {
                    let computed = match compute_trajectory_async(
                        &engine, source, &snapshot, None, &cache, &config,
                    )
                    .await
                    {
                        Ok(computed) => computed,
                        Err(error) => {
                            tracing::warn!(
                                {
                                    trainstatus.source = source.as_str(),
                                    trainstatus.trip.id = %snapshot.trip_id,
                                    error.message = %format_args!("{error:#}"),
                                },
                                "Historical trajectory calculation failed"
                            );
                            return None;
                        }
                    };
                    Some(build_trip_render(source, &snapshot, &computed.trajectory))
                }
            })
            .collect();

        let trips: Vec<_> = futures::future::join_all(futures)
            .await
            .into_iter()
            .flatten()
            .collect();

        let snapshot = Arc::new(HotSnapshot::historical_from(trips));
        let root = self.shape_root.clone();
        let retained = snapshot.clone();
        tokio::task::spawn_blocking(move || shape_store::retain(&root, source, &retained))
            .await??;
        Ok(snapshot)
    }
}
