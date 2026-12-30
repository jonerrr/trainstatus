use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use jiff::{SignedDuration, Timestamp};
use moka::future::Cache as AsyncCache;
use moka::sync::Cache as SyncCache;

use crate::operations::history::HistoryOverloaded;
use crate::source::Source;

use super::geometry::{ShapeGeometry, build_shape_geometry};
use super::types::{HotSnapshot, source_projected_epsg_code};

const HISTORICAL_IMMUTABLE_AGE: SignedDuration = SignedDuration::from_hours(6);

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
    historical: AsyncCache<HistKey, Arc<HotSnapshot>>,
    shape_geom: SyncCache<ShapeKey, Arc<ShapeGeometry>>,
    encoded_shapes: SyncCache<ShapeKey, Bytes>,
}

impl TrajectoryCache {
    pub fn new() -> Self {
        Self {
            // One entry per source, replaced when derivation finishes. A TTL
            // here drops every vehicle if a collection cycle runs long, while
            // LiveSnapshots keeps serving the last committed generation.
            hot: crate::utils::source_snapshot::SourceSnapshot::new(),
            historical: AsyncCache::builder()
                .max_capacity(500)
                .time_to_live(Duration::from_secs(3600))
                .build(),
            shape_geom: SyncCache::builder()
                .max_capacity(10_000)
                .time_to_live(Duration::from_secs(48 * 3600))
                .build(),
            encoded_shapes: SyncCache::builder()
                .max_capacity(10_000)
                .time_to_live(Duration::from_secs(48 * 3600))
                .build(),
        }
    }

    pub async fn get_hot(&self, source: Source) -> Option<Arc<HotSnapshot>> {
        self.hot.get(source)
    }

    pub fn get_hot_sync(&self, source: Source) -> Option<Arc<HotSnapshot>> {
        self.hot.get(source)
    }

    pub async fn set_hot(&self, source: Source, snapshot: HotSnapshot) {
        self.hot.replace(source, snapshot);
    }

    pub async fn get_historical_cached(
        &self,
        source: Source,
        at: Timestamp,
        now: Timestamp,
    ) -> Option<Arc<HotSnapshot>> {
        if now.duration_since(at) < HISTORICAL_IMMUTABLE_AGE {
            return None;
        }
        let key = HistKey {
            source,
            at_unix: at.as_second(),
        };
        self.historical.get(&key).await
    }

    /// Coalesces same-timestamp loads and caches only settled historical snapshots
    /// (`at <= now - 6h`). Recent or future queries run directly so late-arriving
    /// data is not pinned behind a 1-hour cache entry.
    pub async fn get_historical_with(
        &self,
        source: Source,
        at: Timestamp,
        now: Timestamp,
        init: impl std::future::Future<Output = anyhow::Result<Arc<HotSnapshot>>>,
    ) -> anyhow::Result<Arc<HotSnapshot>> {
        if now.duration_since(at) < HISTORICAL_IMMUTABLE_AGE {
            return init.await;
        }
        let key = HistKey {
            source,
            at_unix: at.as_second(),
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

    pub fn get_shape_by_key(&self, source: Source, shape_key: &str) -> Option<Arc<ShapeGeometry>> {
        let key = ShapeKey {
            source,
            shape_key: shape_key.to_owned(),
        };
        self.shape_geom.get(&key)
    }

    pub fn get_encoded_shape(&self, source: Source, shape_key: &str) -> Option<Bytes> {
        let key = ShapeKey {
            source,
            shape_key: shape_key.to_owned(),
        };
        self.encoded_shapes.get(&key)
    }

    pub fn insert_encoded_shape(&self, source: Source, shape_key: &str, bytes: Bytes) {
        let key = ShapeKey {
            source,
            shape_key: shape_key.to_owned(),
        };
        self.encoded_shapes.insert(key, bytes);
    }

    pub fn get_shape_geometry(
        &self,
        source: Source,
        shape_key: &str,
        line: &geo::LineString<f64>,
    ) -> Option<Arc<ShapeGeometry>> {
        let key = ShapeKey {
            source,
            shape_key: shape_key.to_string(),
        };
        let epsg = source_projected_epsg_code(source);
        self.shape_geom
            .optionally_get_with(key, || build_shape_geometry(line, epsg).map(Arc::new))
    }
}

impl Default for TrajectoryCache {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn historical_cache_only_caches_settled_timestamps() {
        let cache = TrajectoryCache::new();
        let now = Timestamp::from_second(1_780_000_000).unwrap();
        let settled = now - SignedDuration::from_hours(6);
        let recent = now - SignedDuration::from_hours(5);

        let settled_calls = AtomicUsize::new(0);
        for _ in 0..2 {
            cache
                .get_historical_with(Source::MtaBus, settled, now, async {
                    settled_calls.fetch_add(1, Ordering::SeqCst);
                    Ok(Arc::new(HotSnapshot::empty(settled)))
                })
                .await
                .unwrap();
        }
        assert_eq!(settled_calls.load(Ordering::SeqCst), 1);

        let recent_calls = AtomicUsize::new(0);
        for _ in 0..2 {
            cache
                .get_historical_with(Source::MtaBus, recent, now, async {
                    recent_calls.fetch_add(1, Ordering::SeqCst);
                    Ok(Arc::new(HotSnapshot::empty(recent)))
                })
                .await
                .unwrap();
        }
        assert_eq!(recent_calls.load(Ordering::SeqCst), 2);
    }
}
