use crate::source::Source;
use crate::trajectory::types::HotSnapshot;
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use utoipa::ToSchema;

/// Columnar trip-level motion plans for map rendering. Shape polylines live in `/shapes/{source}`.
#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct Trajectories {
    pub source: Source,
    /// Successful source commit time in Unix seconds. Absent for retained history.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<i64>,
    /// Requested historical time in Unix seconds. Absent for live reads.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub at: Option<i64>,
    /// Route ID dictionary; `trips.route` values index into it.
    pub routes: Vec<String>,
    /// RGB route colors parallel to `routes`.
    #[schema(value_type = Vec<(u8, u8, u8)>)]
    pub route_colors: Vec<[u8; 3]>,
    /// Shape content-hash dictionary; `trips.shape` values index into it.
    pub shapes: Vec<String>,
    pub trips: TrajectoryTrips,
    pub motion: TrajectoryMotion,
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema, Default)]
pub struct TrajectoryTrips {
    pub id: Vec<String>,
    /// Index into `routes`.
    pub route: Vec<u32>,
    /// Index into `shapes`.
    pub shape: Vec<u32>,
    /// Expanded car count for rail consists; `0` means one unexpanded vehicle at offset `0`.
    pub unit_count: Vec<u16>,
    /// Vehicle (or single railcar) length in meters.
    pub length_m: Vec<f32>,
    /// CSR offsets into `motion` columns; length is `id.len() + 1`.
    pub motion_offsets: Vec<u32>,
}

/// Flattened cubic motion intervals `s = a + b*u + c*u^2 + d*u^3`, `u = (t - t0)/(t1 - t0)`.
#[derive(Clone, Debug, Serialize, Deserialize, ToSchema, Default)]
pub struct TrajectoryMotion {
    /// Whole-second Unix timestamp subtracted from `t0` and `t1`.
    pub base_time: f64,
    pub t0: Vec<f64>,
    pub t1: Vec<f64>,
    pub a: Vec<f64>,
    pub b: Vec<f64>,
    pub c: Vec<f64>,
    pub d: Vec<f64>,
}

pub fn encode_live_trajectories(
    source: Source,
    snapshot: &HotSnapshot,
) -> anyhow::Result<(Bytes, String)> {
    if let Some(cached) = snapshot.encoded.get() {
        return Ok(cached.clone());
    }
    let bytes = encode_bytes(source, None, snapshot)?;
    let etag = blake3::hash(&bytes).to_hex().to_string();
    Ok(snapshot.encoded.get_or_init(|| (bytes, etag)).clone())
}

pub fn encode_historical_trajectories(
    source: Source,
    at: i64,
    snapshot: &HotSnapshot,
) -> anyhow::Result<Bytes> {
    encode_bytes(source, Some(at), snapshot)
}

fn encode_bytes(source: Source, at: Option<i64>, snapshot: &HotSnapshot) -> anyhow::Result<Bytes> {
    let mut routes = Vec::new();
    let mut route_colors = Vec::new();
    let mut route_indexes: HashMap<&str, u32> = HashMap::new();
    let mut shapes = Vec::new();
    let mut shape_indexes: HashMap<&str, u32> = HashMap::new();

    let min_t0 = snapshot
        .trips
        .iter()
        .flat_map(|trip| trip.trajectory.motion.iter())
        .map(|interval| interval.t0)
        .fold(f64::INFINITY, f64::min);
    let base_time = if min_t0.is_finite() {
        min_t0.floor()
    } else {
        0.0
    };

    let trip_count = snapshot.trips.len();
    let interval_count: usize = snapshot
        .trips
        .iter()
        .map(|trip| trip.trajectory.motion.len())
        .sum();
    let mut trips = TrajectoryTrips {
        id: Vec::with_capacity(trip_count),
        route: Vec::with_capacity(trip_count),
        shape: Vec::with_capacity(trip_count),
        unit_count: Vec::with_capacity(trip_count),
        length_m: Vec::with_capacity(trip_count),
        motion_offsets: Vec::with_capacity(trip_count + 1),
    };
    trips.motion_offsets.push(0);

    let mut motion = TrajectoryMotion {
        base_time,
        t0: Vec::with_capacity(interval_count),
        t1: Vec::with_capacity(interval_count),
        a: Vec::with_capacity(interval_count),
        b: Vec::with_capacity(interval_count),
        c: Vec::with_capacity(interval_count),
        d: Vec::with_capacity(interval_count),
    };

    for trip in &snapshot.trips {
        let route_idx = *route_indexes
            .entry(trip.route_id.as_str())
            .or_insert_with(|| {
                let idx = routes.len() as u32;
                routes.push(trip.route_id.clone());
                route_colors.push(trip.color);
                idx
            });
        let shape_key = trip.trajectory.shape.key.as_str();
        let shape_idx = *shape_indexes.entry(shape_key).or_insert_with(|| {
            let idx = shapes.len() as u32;
            shapes.push(shape_key.to_owned());
            idx
        });

        trips.id.push(trip.trip_id.clone());
        trips.route.push(route_idx);
        trips.shape.push(shape_idx);
        trips.unit_count.push(trip.unit_count);
        trips.length_m.push(super::round_e2_f32(trip.length_m));

        for interval in &trip.trajectory.motion {
            let t0 = super::round_e3(interval.t0 - base_time);
            let mut t1 = super::round_e3(interval.t1 - base_time);
            if t1 <= t0 {
                t1 = super::round_e3(t0 + 0.001);
            }
            motion.t0.push(t0);
            motion.t1.push(t1);
            motion.a.push(super::round_e2(interval.a));
            motion.b.push(super::round_e2(interval.b));
            motion.c.push(super::round_e2(interval.c));
            motion.d.push(super::round_e2(interval.d));
        }
        trips.motion_offsets.push(motion.t0.len() as u32);
    }

    let payload = Trajectories {
        source,
        updated_at: at
            .is_none()
            .then(|| snapshot.committed_at.map(|t| t.as_second()))
            .flatten(),
        at,
        routes,
        route_colors,
        shapes,
        trips,
        motion,
    };
    Ok(Bytes::from(serde_json::to_vec(&payload)?))
}

#[cfg(test)]
#[path = "tests/trajectories.rs"]
mod tests;
