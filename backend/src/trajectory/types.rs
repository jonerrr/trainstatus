use crate::operations::identity::RunId;
use geo::LineString;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::network::types::stop::StopData;
use crate::operations::types::position::VehicleObservation;
use crate::source::Source;

/// A single trajectory knot: (time, distance).
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct TrajectoryKnot {
    pub t_event: f64,
    pub s_m: f64,
}

impl TrajectoryKnot {
    pub fn new(t_event: f64, s_m: f64) -> Self {
        Self { t_event, s_m }
    }
}

/// Physical state at a point in time along the trip shape.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct TrajectoryState {
    pub t_unix: f64,
    pub s_m: f64,
    pub v_mps: f64,
}

/// Normalized cubic: s = a + b*u + c*u² + d*u³, u = (t-t0)/(t1-t0).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct MotionInterval {
    pub t0: f64,
    pub t1: f64,
    pub a: f64,
    pub b: f64,
    pub c: f64,
    pub d: f64,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct TrajectoryShape {
    pub key: String,
    /// WGS84 vertices; distances use EPSG:6538 projected meters.
    pub positions: Vec<[f64; 2]>,
    pub distances_m: Vec<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct GpsFix {
    pub vehicle_id: String,
    pub observed_at: f64,
    pub distance_m: f64,
    /// Unix timestamp when this `(vehicle_id, observed_at)` fix was first accepted.
    pub accepted_at: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Trajectory {
    pub generated_at: f64,
    pub trip_id: String,
    pub route_id: String,
    pub color: [u8; 3],
    pub shape: std::sync::Arc<TrajectoryShape>,
    pub motion: Vec<MotionInterval>,
    pub gps_fix: Option<GpsFix>,
}

/// One trip's renderable trajectory metadata. Clients expand rail consists
/// from `unit_count` and `length_m`, and resolve geometry by `trajectory.shape.key`.
#[derive(Debug, Clone, PartialEq)]
pub struct TripRender {
    pub trip_id: String,
    pub route_id: String,
    pub color: [u8; 3],
    /// Expanded car count for rail consists; `0` means a single unexpanded vehicle at offset 0.
    pub unit_count: u16,
    pub length_m: f32,
    pub trajectory: std::sync::Arc<Trajectory>,
}

impl TripRender {
    pub fn render_unit_count(&self) -> usize {
        usize::from(self.unit_count.max(1))
    }
}

/// Result of `compute_trajectory` including continuity state for the next tick.
#[derive(Debug, Clone)]
pub struct ComputedTrajectory {
    pub trajectory: Trajectory,
    pub continuity_stats: super::continuity::ContinuityStats,
}

#[derive(Clone)]
pub struct TrajectoryStop {
    pub stop_id: String,
    pub arrival_unix: f64,
    pub departure_unix: f64,
    pub stop_distance_m: f64,
    pub platform_edges: Vec<String>,
    pub stop_data: StopData,
}

/// Live observations carry multi-fix telemetry; historical reads carry only a recorded GPS anchor.
#[derive(Clone)]
pub enum VehicleLocations {
    Live(Vec<VehicleObservation>),
    Historical(Option<crate::operations::history::GpsSample>),
}

/// Normalized per-trip input for knot builders and the engine.
#[derive(Clone)]
pub struct TripSnapshot {
    pub started_at: Timestamp,
    pub trip_id: RunId,
    pub route_id: String,
    pub route_color: String,
    pub direction: i16,
    pub shape: LineString<f64>,
    pub shape_key: String,
    pub shape_length_m: f64,
    pub consist_length_m: Option<f64>,
    pub consist_car_count: Option<i16>,
    pub consist_car_length_m: Option<f32>,
    pub stops: Vec<TrajectoryStop>,
    pub locations: VehicleLocations,
    pub as_of: Timestamp,
}

#[derive(Debug, Clone, Copy)]
pub struct TrajectoryConfig {
    pub max_speed_mps: f64,
    pub max_prev_state_age_s: f64,
    pub max_backward_gap_m: f64,
    pub max_forward_jump_m: f64,
}

impl Default for TrajectoryConfig {
    fn default() -> Self {
        Self {
            max_speed_mps: 25.0,
            max_prev_state_age_s: 120.0,
            max_backward_gap_m: 150.0,
            max_forward_jump_m: 1000.0,
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct KnotGenerationStats {
    pub live_anchor_gap_m: Option<f64>,
    pub pre_anchor_knots_dropped: u32,
    pub backtracking_knots_removed: u32,
}

#[derive(Debug, Clone, Default)]
pub struct GeneratedKnots {
    pub knots: Vec<TrajectoryKnot>,
    pub stats: KnotGenerationStats,
}

/// Latest proactive generation per source.
#[derive(Clone)]
pub struct HotSnapshot {
    pub generated_at: Timestamp,
    /// Source commit behind live geometry; absent for startup and historical reads.
    pub committed_at: Option<Timestamp>,
    pub trips: Vec<TripRender>,
    pub plans: std::collections::HashMap<RunId, std::sync::Arc<Trajectory>>,
    pub gps_history: std::collections::HashMap<RunId, Vec<VehicleObservation>>,
    pub encoded: std::sync::Arc<std::sync::OnceLock<(bytes::Bytes, String)>>,
}

impl HotSnapshot {
    pub fn empty(generated_at: Timestamp) -> Self {
        Self {
            generated_at,
            committed_at: None,
            trips: Vec::new(),
            plans: std::collections::HashMap::new(),
            gps_history: std::collections::HashMap::new(),
            encoded: std::sync::Arc::new(std::sync::OnceLock::new()),
        }
    }

    pub fn historical_from(mut trips: Vec<TripRender>, generated_at: Timestamp) -> Self {
        trips.sort_by(|a, b| a.trip_id.cmp(&b.trip_id));
        Self {
            generated_at,
            committed_at: None,
            trips,
            plans: std::collections::HashMap::new(),
            gps_history: std::collections::HashMap::new(),
            encoded: std::sync::Arc::new(std::sync::OnceLock::new()),
        }
    }

    pub fn render_unit_count(&self) -> usize {
        self.trips.iter().map(TripRender::render_unit_count).sum()
    }

    pub fn approx_bytes(&self) -> u32 {
        let mut seen_shapes = std::collections::HashSet::new();
        let mut bytes = size_of::<Self>()
            .saturating_add(self.trips.capacity() * size_of::<TripRender>())
            .saturating_add(
                self.encoded
                    .get()
                    .map_or(0, |(encoded, etag)| encoded.len() + etag.len()),
            );
        for trip in &self.trips {
            let traj = &trip.trajectory;
            bytes = bytes
                .saturating_add(trip.trip_id.capacity())
                .saturating_add(trip.route_id.capacity())
                .saturating_add(size_of::<Trajectory>())
                .saturating_add(traj.trip_id.capacity())
                .saturating_add(traj.route_id.capacity())
                .saturating_add(traj.motion.capacity() * size_of::<MotionInterval>());
            if let Some(fix) = &traj.gps_fix {
                bytes = bytes
                    .saturating_add(size_of::<GpsFix>())
                    .saturating_add(fix.vehicle_id.capacity());
            }
            let shape_ptr = std::sync::Arc::as_ptr(&traj.shape);
            if seen_shapes.insert(shape_ptr) {
                bytes = bytes
                    .saturating_add(size_of::<TrajectoryShape>())
                    .saturating_add(traj.shape.key.capacity())
                    .saturating_add(traj.shape.positions.capacity() * size_of::<[f64; 2]>())
                    .saturating_add(traj.shape.distances_m.capacity() * size_of::<f64>());
            }
        }
        bytes.clamp(1, u32::MAX as usize) as u32
    }
}

impl TrajectoryConfig {
    pub fn for_source(source: Source) -> Self {
        Self {
            max_speed_mps: if source == Source::MtaSubway {
                25.0
            } else {
                30.0
            },
            ..Self::default()
        }
    }
}

pub fn source_projected_epsg_code(source: Source) -> u16 {
    match source {
        Source::MtaBus | Source::MtaSubway | Source::NjtBus => 6538,
    }
}
