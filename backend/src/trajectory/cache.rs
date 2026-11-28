use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use moka::future::Cache;

use crate::operations::history::HistoryOverloaded;
use crate::source::Source;

use super::geometry::{ShapeGeometry, build_shape_geometry};
use super::types::{HotSnapshot, source_projected_epsg_code};

#[derive(Debug, Clone, Hash, PartialEq, Eq)]
pub struct ShapeKey {
    pub source: Source,
    pub shape_key: String,
}

#[derive(Debug, Clone)]
pub struct PlatformMatch {
    pub position_m: f64,
    pub platform_edge_length_m: f64,
}

#[derive(Debug, Clone, Hash, PartialEq, Eq)]
pub struct HistKey {
    pub source: Source,
    pub at_unix: i64,
}

pub struct TrajectoryCache {
    hot: crate::utils::source_snapshot::SourceSnapshot<HotSnapshot>,
    historical: Cache<HistKey, Arc<HotSnapshot>>,
    shape_geom: Cache<ShapeKey, Arc<ShapeGeometry>>,
}

impl TrajectoryCache {
    pub fn new() -> Self {
        Self {
            // One entry per source, replaced when derivation finishes. A TTL
            // here drops every vehicle if a collection cycle runs long, while
            // LiveSnapshots keeps serving the last committed generation.
            hot: crate::utils::source_snapshot::SourceSnapshot::new(),
            historical: Cache::builder()
                .max_capacity(500)
                .time_to_live(Duration::from_secs(3600))
                .build(),
            shape_geom: Cache::builder()
                .max_capacity(10_000)
                .time_to_live(Duration::from_secs(48 * 3600))
                .build(),
        }
    }

    pub async fn get_hot(&self, source: Source) -> Option<Arc<HotSnapshot>> {
        self.hot.get(source)
    }

    pub async fn set_hot(&self, source: Source, snapshot: HotSnapshot) {
        self.hot.replace(source, snapshot);
    }

    /// Coalesces same-timestamp loads and retains only successful snapshots.
    pub async fn get_historical_with(
        &self,
        source: Source,
        at: DateTime<Utc>,
        init: impl std::future::Future<Output = anyhow::Result<Arc<HotSnapshot>>>,
    ) -> anyhow::Result<Arc<HotSnapshot>> {
        let key = HistKey {
            source,
            at_unix: at.timestamp(),
        };
        self.historical
            .try_get_with(key, init)
            .await
            .map_err(|error| {
                // Keep the typed overload error; `anyhow!` would flatten it to a string.
                if error.downcast_ref::<HistoryOverloaded>().is_some() {
                    anyhow::Error::new(HistoryOverloaded)
                } else {
                    anyhow::anyhow!(error)
                }
            })
    }

    pub async fn get_shape_by_key(
        &self,
        source: Source,
        shape_key: &str,
    ) -> Option<Arc<ShapeGeometry>> {
        let key = ShapeKey {
            source,
            shape_key: shape_key.to_owned(),
        };
        self.shape_geom.get(&key).await
    }

    pub async fn get_shape_geometry(
        &self,
        source: Source,
        shape_key: &str,
        line: &geo::LineString<f64>,
    ) -> Option<Arc<ShapeGeometry>> {
        let key = ShapeKey {
            source,
            shape_key: shape_key.to_string(),
        };
        if let Some(g) = self.shape_geom.get(&key).await {
            return Some(g);
        }
        let epsg = source_projected_epsg_code(source);
        let geom = build_shape_geometry(line, epsg)?;
        let arc = Arc::new(geom);
        self.shape_geom.insert(key, arc.clone()).await;
        Some(arc)
    }
}

impl Default for TrajectoryCache {
    fn default() -> Self {
        Self::new()
    }
}
