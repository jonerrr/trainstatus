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
const HISTORICAL_MAX_BYTES: u64 = 128 * 1024 * 1024;
const SHAPE_GEOM_MAX_BYTES: u64 = 128 * 1024 * 1024;
const ENCODED_SHAPES_MAX_BYTES: u64 = 64 * 1024 * 1024;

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
        Self::with_historical_max_bytes(HISTORICAL_MAX_BYTES)
    }

    pub fn with_historical_max_bytes(max_bytes: u64) -> Self {
        Self {
            // One entry per source, replaced when derivation finishes. A TTL
            // here drops every vehicle if a collection cycle runs long, while
            // LiveSnapshots keeps serving the last committed generation.
            hot: crate::utils::source_snapshot::SourceSnapshot::new(),
            historical: AsyncCache::builder()
                .max_capacity(max_bytes)
                .weigher(|_, snapshot: &Arc<HotSnapshot>| snapshot.approx_bytes())
                .time_to_live(Duration::from_secs(3600))
                .build(),
            shape_geom: SyncCache::builder()
                .max_capacity(SHAPE_GEOM_MAX_BYTES)
                .weigher(|key: &ShapeKey, geom: &Arc<ShapeGeometry>| {
                    (key.shape_key.len() as u32)
                        .saturating_add(geom.approx_bytes())
                        .max(1)
                })
                .time_to_live(Duration::from_secs(48 * 3600))
                .build(),
            encoded_shapes: SyncCache::builder()
                .max_capacity(ENCODED_SHAPES_MAX_BYTES)
                .weigher(|key: &ShapeKey, bytes: &Bytes| {
                    (key.shape_key.len() + bytes.len() + 64).clamp(1, u32::MAX as usize) as u32
                })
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

    #[tokio::test]
    async fn historical_cache_evicts_entries_past_byte_budget() {
        use super::super::types::{MotionInterval, Trajectory, TrajectoryShape, TripRender};

        let make_snapshot = |at: Timestamp, count: usize| {
            let shape = Arc::new(TrajectoryShape {
                key: "shape-key".into(),
                positions: vec![[0.0, 0.0]; 128],
                distances_m: vec![0.0; 128],
            });
            let trips = (0..count)
                .map(|i| {
                    let trajectory = Arc::new(Trajectory {
                        generated_at: at.as_second() as f64,
                        trip_id: format!("trip-{i}"),
                        route_id: "M15".into(),
                        color: [0, 0, 0],
                        shape: Arc::clone(&shape),
                        motion: vec![
                            MotionInterval {
                                t0: 0.0,
                                t1: 1.0,
                                a: 0.0,
                                b: 0.0,
                                c: 0.0,
                                d: 0.0,
                            };
                            32
                        ],
                        gps_fix: None,
                    });
                    TripRender {
                        trip_id: format!("trip-{i}"),
                        route_id: "M15".into(),
                        color: [0, 0, 0],
                        unit_count: 1,
                        length_m: 12.0,
                        trajectory,
                    }
                })
                .collect();
            Arc::new(HotSnapshot::historical_from(trips, at))
        };

        let sample = make_snapshot(Timestamp::from_second(1_780_000_000).unwrap(), 10);
        let entry_bytes = u64::from(sample.approx_bytes());
        let cache = TrajectoryCache::with_historical_max_bytes(entry_bytes * 2);
        let now = Timestamp::from_second(1_780_100_000).unwrap();

        for offset in 0..4 {
            let at = Timestamp::from_second(1_780_000_000 + offset).unwrap();
            cache
                .get_historical_with(Source::MtaBus, at, now, async { Ok(make_snapshot(at, 10)) })
                .await
                .unwrap();
        }
        cache.historical.run_pending_tasks().await;

        assert!(cache.historical.weighted_size() <= entry_bytes * 2);
        assert!(cache.historical.entry_count() < 4);
    }
}
