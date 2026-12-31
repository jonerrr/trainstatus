//! Real-recording trajectory quality and live-vs-historical parity audit.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    path::PathBuf,
    str::FromStr,
    time::Instant,
};

use anyhow::{Context, Result, ensure};
use backend::{
    geometry::{project_point_wgs84_to_epsg, project_wgs84_point_to_epsg, with_wgs84_projectors},
    operations::{
        identity::RunId,
        ingestor::SourceSnapshot,
        types::{position::VehicleObservation, trip::StopVisit},
    },
    source::Source,
    trajectory::{
        cache::TrajectoryCache,
        calculator::compute_trajectory,
        interpolation::evaluate_motion,
        snapshot::snapshot_from_persisted_trip,
        types::{HotSnapshot, Trajectory, TrajectoryConfig, source_projected_epsg_code},
    },
};
use geo::Point;
use jiff::{SignedDuration, Timestamp};
use serde::Serialize;
use uuid::Uuid;

use super::{
    replay::{self, Options as ReplayOptions},
    window::Window,
};

const TOP_EXAMPLES: usize = 10;
const STALL_SAMPLE_STEP_S: f64 = 5.0;
const MAX_INTERVAL_WINDOW_S: f64 = 60.0;
const BACKWARD_JUMP_THRESHOLD_M: f64 = -1.0;
const FORWARD_TELEPORT_THRESHOLD_M: f64 = 5.0;
const VELOCITY_JUMP_THRESHOLD_MPS: f64 = 1.0;
const SPEED_CAP_TOLERANCE_MPS: f64 = 0.05;
const GPS_MAX_AGE_S: f64 = 120.0;

pub struct Options {
    pub root: PathBuf,
    pub sources: Vec<Source>,
    pub from: Option<Timestamp>,
    pub warmup: SignedDuration,
    pub duration: SignedDuration,
    pub historical_samples: usize,
}

#[derive(Serialize)]
pub struct Report {
    pub warmup_from: Timestamp,
    pub from: Timestamp,
    pub to: Timestamp,
    pub elapsed_seconds: f64,
    pub sources: BTreeMap<String, SourceReport>,
}

#[derive(Serialize)]
pub struct SourceReport {
    pub polls_measured: u64,
    pub coverage: CoverageReport,
    pub continuity: ContinuityReport,
    pub physics: PhysicsReport,
    pub gps_agreement: GpsReport,
    pub live_vs_historical: LiveHistoricalReport,
}

#[derive(Serialize)]
pub struct CoverageReport {
    pub committed_trip_polls: u64,
    pub derived_trip_polls: u64,
    pub derived_ratio: f64,
    pub failure_reasons: BTreeMap<String, u64>,
    pub failure_examples: Vec<TripReasonExample>,
    pub mid_run_dropouts: u64,
    pub dropout_examples: Vec<TripReasonExample>,
    pub shape_switches: u64,
    pub shape_switch_examples: Vec<ShapeSwitchExample>,
}

#[derive(Serialize)]
pub struct ContinuityReport {
    pub same_shape_pairs: u64,
    pub abs_delta_m: Option<DistributionSummary>,
    pub backward_jumps_over_1m: u64,
    pub backward_jump_m: Option<DistributionSummary>,
    pub backward_jump_examples: Vec<JumpExample>,
    pub forward_teleports_over_5m: u64,
    pub forward_teleport_m: Option<DistributionSummary>,
    pub forward_teleport_examples: Vec<JumpExample>,
    pub velocity_jumps_over_1mps: u64,
    pub velocity_jump_mps: Option<DistributionSummary>,
    pub shape_switch_euclidean_m: Option<DistributionSummary>,
    pub shape_switch_jump_examples: Vec<ShapeSwitchJumpExample>,
}

#[derive(Serialize)]
pub struct PhysicsReport {
    pub intervals_checked: u64,
    pub non_monotonic_intervals: u64,
    pub speed_cap_mps: f64,
    pub speed_cap_violations: u64,
    pub bus_over_20_mps: Option<u64>,
    pub speed_violation_examples: Vec<SpeedExample>,
    pub stalls_over_60s: u64,
    pub stalls_over_120s: u64,
    pub stalls_over_300s: u64,
    pub longest_stall_examples: Vec<StallExample>,
}

#[derive(Serialize)]
pub struct GpsReport {
    pub observations_checked: u64,
    pub euclidean_m: Option<DistributionSummary>,
    pub cross_track_m: Option<DistributionSummary>,
    pub cross_track_over_50m: u64,
    pub cross_track_over_100m: u64,
    pub cross_track_over_250m: u64,
    pub cross_track_over_500m: u64,
    pub cross_track_examples: Vec<GpsExample>,
    pub along_track_m: Option<DistributionSummary>,
    pub along_track_over_50m: u64,
    pub along_track_over_100m: u64,
    pub along_track_over_250m: u64,
    pub along_track_over_500m: u64,
    pub along_track_examples: Vec<GpsExample>,
}

#[derive(Serialize)]
pub struct LiveHistoricalReport {
    pub samples: usize,
    pub shared_trips: u64,
    pub live_only_trips: u64,
    pub live_only_not_in_window: u64,
    pub live_only_failed_derivation: u64,
    pub historical_only_trips: u64,
    pub same_shape_trips: u64,
    pub shape_mismatch_trips: u64,
    pub along_delta_m: Option<DistributionSummary>,
    pub euclidean_m: Option<DistributionSummary>,
    pub euclidean_over_10m: u64,
    pub euclidean_over_50m: u64,
    pub euclidean_over_100m: u64,
    pub euclidean_over_500m: u64,
    pub divergence_examples: Vec<LiveHistoricalExample>,
    pub live_only_examples: Vec<TripReasonExample>,
}

#[derive(Serialize)]
pub struct DistributionSummary {
    pub count: usize,
    pub mean: f64,
    pub p50: f64,
    pub p90: f64,
    pub p95: f64,
    pub p99: f64,
    pub max: f64,
}

#[derive(Clone, Serialize)]
pub struct TripReasonExample {
    pub trip_id: String,
    pub original_id: String,
    pub route_id: String,
    pub at: Timestamp,
    pub reason: String,
}

#[derive(Clone, Serialize)]
pub struct ShapeSwitchExample {
    pub trip_id: String,
    pub original_id: String,
    pub route_id: String,
    pub at: Timestamp,
    pub prev_shape: String,
    pub curr_shape: String,
}

#[derive(Clone, Serialize)]
pub struct JumpExample {
    pub trip_id: String,
    pub original_id: String,
    pub route_id: String,
    pub at: Timestamp,
    pub prev_s_m: f64,
    pub curr_s_m: f64,
    pub delta_m: f64,
    pub has_gps_fix: bool,
}

#[derive(Clone, Serialize)]
pub struct ShapeSwitchJumpExample {
    pub trip_id: String,
    pub original_id: String,
    pub route_id: String,
    pub at: Timestamp,
    pub euclidean_m: f64,
    pub prev_shape: String,
    pub curr_shape: String,
}

#[derive(Clone, Serialize)]
pub struct SpeedExample {
    pub trip_id: String,
    pub original_id: String,
    pub route_id: String,
    pub at: Timestamp,
    pub max_speed_mps: f64,
    pub cap_mps: f64,
}

#[derive(Clone, Serialize)]
pub struct StallExample {
    pub trip_id: String,
    pub original_id: String,
    pub route_id: String,
    pub start_at: Timestamp,
    pub end_at: Timestamp,
    pub duration_s: f64,
    pub s_m: f64,
    pub shape_length_m: f64,
}

#[derive(Clone, Serialize)]
pub struct GpsExample {
    pub trip_id: String,
    pub original_id: String,
    pub route_id: String,
    pub at: Timestamp,
    pub observed_at: Timestamp,
    pub cross_track_m: f64,
    pub along_track_m: f64,
    pub euclidean_m: f64,
    pub s_gps_m: f64,
    pub s_traj_m: f64,
}

#[derive(Clone, Serialize)]
pub struct LiveHistoricalExample {
    pub trip_id: String,
    pub original_id: String,
    pub route_id: String,
    pub at: Timestamp,
    pub same_shape: bool,
    pub euclidean_m: f64,
    pub along_delta_m: Option<f64>,
    pub live_s_m: f64,
    pub hist_s_m: f64,
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Result<Self> {
        let path = std::env::temp_dir().join(format!("trainstatus-{label}-{}", Uuid::now_v7()));
        fs::create_dir(&path).with_context(|| format!("create temp dir {}", path.display()))?;
        Ok(Self(path))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct TopExamples<T> {
    limit: usize,
    items: Vec<(f64, T)>,
}

impl<T> TopExamples<T> {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            items: Vec::new(),
        }
    }

    fn push(&mut self, score: f64, value: T) {
        if !score.is_finite() {
            return;
        }
        if self.items.len() == self.limit && self.items.last().is_some_and(|(s, _)| score <= *s) {
            return;
        }
        self.items.push((score, value));
        self.items.sort_by(|a, b| b.0.total_cmp(&a.0));
        self.items.truncate(self.limit);
    }

    fn into_vec(self) -> Vec<T> {
        self.items.into_iter().map(|(_, v)| v).collect()
    }
}

#[derive(Default)]
struct Distribution {
    values: Vec<f64>,
}

impl Distribution {
    fn push(&mut self, value: f64) {
        if value.is_finite() {
            self.values.push(value);
        }
    }

    fn summary(mut self) -> Option<DistributionSummary> {
        if self.values.is_empty() {
            return None;
        }
        self.values.sort_by(f64::total_cmp);
        let len = self.values.len();
        let sum: f64 = self.values.iter().sum();
        let pct = |p: usize| self.values[(len * p).div_ceil(100).saturating_sub(1).min(len - 1)];
        Some(DistributionSummary {
            count: len,
            mean: round2(sum / len as f64),
            p50: round2(pct(50)),
            p90: round2(pct(90)),
            p95: round2(pct(95)),
            p99: round2(pct(99)),
            max: round2(self.values[len - 1]),
        })
    }
}

struct ProjectedShape {
    coords: Vec<(f64, f64)>,
    distances_m: Vec<f64>,
    length_m: f64,
}

impl ProjectedShape {
    fn from_trajectory(source: Source, traj: &Trajectory) -> Option<Self> {
        let epsg = source_projected_epsg_code(source);
        let coords = with_wgs84_projectors(epsg, |from, to| {
            let mut out = Vec::with_capacity(traj.shape.positions.len());
            for &[lon, lat] in &traj.shape.positions {
                let p = project_point_wgs84_to_epsg(&Point::new(lon, lat), from, to)?;
                out.push((p.x(), p.y()));
            }
            Some(out)
        })??;
        if coords.len() < 2 || coords.len() != traj.shape.distances_m.len() {
            return None;
        }
        let length_m = *traj.shape.distances_m.last()?;
        Some(Self {
            coords,
            distances_m: traj.shape.distances_m.clone(),
            length_m,
        })
    }

    fn point_at(&self, s_m: f64) -> (f64, f64) {
        let s = s_m.clamp(0.0, self.length_m);
        let idx = self
            .distances_m
            .partition_point(|&d| d <= s)
            .clamp(1, self.coords.len() - 1);
        let d0 = self.distances_m[idx - 1];
        let d1 = self.distances_m[idx];
        let (x0, y0) = self.coords[idx - 1];
        let (x1, y1) = self.coords[idx];
        let span = d1 - d0;
        let u = if span > 1e-9 {
            ((s - d0) / span).clamp(0.0, 1.0)
        } else {
            0.0
        };
        (x0 + u * (x1 - x0), y0 + u * (y1 - y0))
    }

    fn closest_point(&self, px: f64, py: f64) -> (f64, f64) {
        let mut best_dist_sq = f64::INFINITY;
        let mut best_s = 0.0;
        for i in 0..self.coords.len() - 1 {
            let (ax, ay) = self.coords[i];
            let (bx, by) = self.coords[i + 1];
            let dx = bx - ax;
            let dy = by - ay;
            let len_sq = dx * dx + dy * dy;
            let u = if len_sq > 1e-12 {
                (((px - ax) * dx + (py - ay) * dy) / len_sq).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let cx = ax + u * dx;
            let cy = ay + u * dy;
            let dist_sq = (px - cx) * (px - cx) + (py - cy) * (py - cy);
            if dist_sq < best_dist_sq {
                best_dist_sq = dist_sq;
                let s0 = self.distances_m[i];
                let s1 = self.distances_m[i + 1];
                best_s = s0 + u * (s1 - s0);
            }
        }
        (best_dist_sq.sqrt(), best_s)
    }
}

#[derive(Clone)]
struct TripMeta {
    original_id: String,
    route_id: String,
}

struct ActiveStall {
    meta: TripMeta,
    start_s: f64,
    start_at: f64,
    last_at: f64,
    shape_length_m: f64,
}

struct SampledLiveTrip {
    meta: TripMeta,
    shape_key: String,
    s_m: f64,
    xy: Option<(f64, f64)>,
}

struct SampledLiveSnapshot {
    at: Timestamp,
    trips: HashMap<RunId, SampledLiveTrip>,
}

struct SourceAudit {
    source: Source,
    config: TrajectoryConfig,
    polls_measured: u64,
    meta: HashMap<RunId, TripMeta>,
    shapes: HashMap<String, ProjectedShape>,
    diag_cache: TrajectoryCache,
    // Coverage
    committed_trip_polls: u64,
    derived_trip_polls: u64,
    failure_reasons: BTreeMap<String, u64>,
    failure_examples: Vec<TripReasonExample>,
    mid_run_dropouts: u64,
    dropout_examples: Vec<TripReasonExample>,
    shape_switches: u64,
    shape_switch_examples: Vec<ShapeSwitchExample>,
    // Continuity
    same_shape_pairs: u64,
    abs_delta_m: Distribution,
    backward_jumps_over_1m: u64,
    backward_jump_m: Distribution,
    backward_jump_examples: TopExamples<JumpExample>,
    forward_teleports_over_5m: u64,
    forward_teleport_m: Distribution,
    forward_teleport_examples: TopExamples<JumpExample>,
    velocity_jumps_over_1mps: u64,
    velocity_jump_mps: Distribution,
    shape_switch_euclidean_m: Distribution,
    shape_switch_jump_examples: TopExamples<ShapeSwitchJumpExample>,
    // Physics
    intervals_checked: u64,
    non_monotonic_intervals: u64,
    speed_cap_violations: u64,
    bus_over_20_mps: u64,
    speed_violation_examples: TopExamples<SpeedExample>,
    active_stalls: HashMap<RunId, ActiveStall>,
    stalls_over_60s: u64,
    stalls_over_120s: u64,
    stalls_over_300s: u64,
    longest_stall_examples: TopExamples<StallExample>,
    // GPS
    observations_checked: u64,
    gps_euclidean_m: Distribution,
    gps_cross_track_m: Distribution,
    gps_cross_track_over_50m: u64,
    gps_cross_track_over_100m: u64,
    gps_cross_track_over_250m: u64,
    gps_cross_track_over_500m: u64,
    gps_cross_track_examples: TopExamples<GpsExample>,
    gps_along_track_m: Distribution,
    gps_along_track_over_50m: u64,
    gps_along_track_over_100m: u64,
    gps_along_track_over_250m: u64,
    gps_along_track_over_500m: u64,
    gps_along_track_examples: TopExamples<GpsExample>,
    // Historical sampling
    sample_interval_s: f64,
    next_sample_s: f64,
    samples_target: usize,
    sampled_live: Vec<SampledLiveSnapshot>,
}

impl SourceAudit {
    fn new(source: Source, window: &Window, historical_samples: usize) -> Self {
        let duration_s = window.to.duration_since(window.from).as_secs_f64();
        let sample_interval_s = if historical_samples > 0 {
            duration_s / historical_samples as f64
        } else {
            f64::INFINITY
        };
        let next_sample_s = if historical_samples > 0 {
            window.from.as_second() as f64 + sample_interval_s * 0.5
        } else {
            f64::INFINITY
        };
        Self {
            source,
            config: TrajectoryConfig::for_source(source),
            polls_measured: 0,
            meta: HashMap::new(),
            shapes: HashMap::new(),
            diag_cache: TrajectoryCache::new(),
            committed_trip_polls: 0,
            derived_trip_polls: 0,
            failure_reasons: BTreeMap::new(),
            failure_examples: Vec::new(),
            mid_run_dropouts: 0,
            dropout_examples: Vec::new(),
            shape_switches: 0,
            shape_switch_examples: Vec::new(),
            same_shape_pairs: 0,
            abs_delta_m: Distribution::default(),
            backward_jumps_over_1m: 0,
            backward_jump_m: Distribution::default(),
            backward_jump_examples: TopExamples::new(TOP_EXAMPLES),
            forward_teleports_over_5m: 0,
            forward_teleport_m: Distribution::default(),
            forward_teleport_examples: TopExamples::new(TOP_EXAMPLES),
            velocity_jumps_over_1mps: 0,
            velocity_jump_mps: Distribution::default(),
            shape_switch_euclidean_m: Distribution::default(),
            shape_switch_jump_examples: TopExamples::new(TOP_EXAMPLES),
            intervals_checked: 0,
            non_monotonic_intervals: 0,
            speed_cap_violations: 0,
            bus_over_20_mps: 0,
            speed_violation_examples: TopExamples::new(TOP_EXAMPLES),
            active_stalls: HashMap::new(),
            stalls_over_60s: 0,
            stalls_over_120s: 0,
            stalls_over_300s: 0,
            longest_stall_examples: TopExamples::new(TOP_EXAMPLES),
            observations_checked: 0,
            gps_euclidean_m: Distribution::default(),
            gps_cross_track_m: Distribution::default(),
            gps_cross_track_over_50m: 0,
            gps_cross_track_over_100m: 0,
            gps_cross_track_over_250m: 0,
            gps_cross_track_over_500m: 0,
            gps_cross_track_examples: TopExamples::new(TOP_EXAMPLES),
            gps_along_track_m: Distribution::default(),
            gps_along_track_over_50m: 0,
            gps_along_track_over_100m: 0,
            gps_along_track_over_250m: 0,
            gps_along_track_over_500m: 0,
            gps_along_track_examples: TopExamples::new(TOP_EXAMPLES),
            sample_interval_s,
            next_sample_s,
            samples_target: historical_samples,
            sampled_live: Vec::new(),
        }
    }

    fn projected_shape(&mut self, traj: &Trajectory) -> Option<&ProjectedShape> {
        let key = &traj.shape.key;
        if !self.shapes.contains_key(key)
            && let Some(projected) = ProjectedShape::from_trajectory(self.source, traj)
        {
            self.shapes.insert(key.clone(), projected);
        }
        self.shapes.get(key)
    }

    fn close_stall(&mut self, id: RunId) {
        if let Some(stall) = self.active_stalls.remove(&id) {
            let duration_s = stall.last_at - stall.start_at;
            if duration_s >= 60.0 {
                self.stalls_over_60s += 1;
            }
            if duration_s >= 120.0 {
                self.stalls_over_120s += 1;
            }
            if duration_s >= 300.0 {
                self.stalls_over_300s += 1;
            }
            if duration_s >= 60.0
                && let (Ok(start_at), Ok(end_at)) = (
                    Timestamp::from_second(stall.start_at.round() as i64),
                    Timestamp::from_second(stall.last_at.round() as i64),
                )
            {
                self.longest_stall_examples.push(
                    duration_s,
                    StallExample {
                        trip_id: id.to_string(),
                        original_id: stall.meta.original_id,
                        route_id: stall.meta.route_id,
                        start_at,
                        end_at,
                        duration_s: round2(duration_s),
                        s_m: round2(stall.start_s),
                        shape_length_m: round2(stall.shape_length_m),
                    },
                );
            }
        }
    }

    fn observe_commit(
        &mut self,
        measured: bool,
        committed: &SourceSnapshot,
        prev_hot: Option<&HotSnapshot>,
        hot: &HotSnapshot,
    ) {
        let curr_meta: HashMap<RunId, TripMeta> = committed
            .trips
            .iter()
            .map(|trip| {
                (
                    trip.id,
                    TripMeta {
                        original_id: trip.original_id.clone(),
                        route_id: trip.route_id.clone(),
                    },
                )
            })
            .collect();

        if !measured {
            self.meta = curr_meta;
            return;
        }

        self.polls_measured += 1;
        let at = committed.committed_at;
        let t_now = at.as_microsecond() as f64 / 1e6;

        // Pre-index visits and positions only when needed for failure diagnosis / GPS checks.
        let mut visits_by_trip: Option<HashMap<RunId, Vec<&StopVisit>>> = None;
        let mut pos_by_trip: HashMap<RunId, &VehicleObservation> = HashMap::new();
        for pos in &committed.positions {
            if pos.geom.is_some()
                && let Some(trip_id) = pos.trip_id
            {
                pos_by_trip
                    .entry(trip_id)
                    .and_modify(|existing| {
                        if pos.updated_at > existing.updated_at {
                            *existing = pos;
                        }
                    })
                    .or_insert(pos);
            }
        }

        // 1. Coverage & dropouts
        self.committed_trip_polls += committed.trips.len() as u64;
        for trip in &committed.trips {
            if hot.plans.contains_key(&trip.id) {
                self.derived_trip_polls += 1;
                continue;
            }
            let reason = if trip.shape_ids.is_empty() {
                "no_resolved_shape".to_owned()
            } else {
                let visits = visits_by_trip.get_or_insert_with(|| {
                    let mut map: HashMap<RunId, Vec<&StopVisit>> = HashMap::new();
                    for visit in &committed.stop_times {
                        map.entry(visit.trip_id).or_default().push(visit);
                    }
                    map
                });
                let trip_visits = visits.get(&trip.id).map(Vec::as_slice).unwrap_or(&[]);
                if trip_visits.is_empty() {
                    "no_visits".to_owned()
                } else {
                    let owned_visits: Vec<StopVisit> =
                        trip_visits.iter().copied().cloned().collect();
                    let owned_pos = pos_by_trip
                        .get(&trip.id)
                        .map(|p| vec![(*p).clone()])
                        .unwrap_or_default();
                    match snapshot_from_persisted_trip(
                        trip,
                        owned_visits,
                        owned_pos,
                        &committed.network_revision,
                        &self.diag_cache,
                        at,
                    ) {
                        Err(err) => err.to_string(),
                        Ok((input, shape_geom)) => {
                            match compute_trajectory(
                                self.source,
                                &input,
                                None,
                                &shape_geom,
                                &self.config,
                            ) {
                                Ok(_) => "dropped_with_history_or_unknown".to_owned(),
                                Err(err) => err.to_string(),
                            }
                        }
                    }
                }
            };
            *self.failure_reasons.entry(reason.clone()).or_default() += 1;
            if self.failure_examples.len() < TOP_EXAMPLES {
                self.failure_examples.push(TripReasonExample {
                    trip_id: trip.id.to_string(),
                    original_id: trip.original_id.clone(),
                    route_id: trip.route_id.clone(),
                    at,
                    reason: reason.clone(),
                });
            }
            if prev_hot.is_some_and(|prev| prev.plans.contains_key(&trip.id)) {
                self.mid_run_dropouts += 1;
                if self.dropout_examples.len() < TOP_EXAMPLES {
                    self.dropout_examples.push(TripReasonExample {
                        trip_id: trip.id.to_string(),
                        original_id: trip.original_id.clone(),
                        route_id: trip.route_id.clone(),
                        at,
                        reason,
                    });
                }
            }
        }

        // 2. Continuity & 3. Physics
        if let Some(prev) = prev_hot {
            let prev_t = prev.generated_at.as_microsecond() as f64 / 1e6;
            let interval_end = t_now.min(prev_t + MAX_INTERVAL_WINDOW_S);
            let mut active_ids = HashSet::with_capacity(prev.plans.len());

            for (&id, prev_traj) in &prev.plans {
                active_ids.insert(id);
                let meta = curr_meta
                    .get(&id)
                    .or_else(|| self.meta.get(&id))
                    .cloned()
                    .unwrap_or_else(|| TripMeta {
                        original_id: String::new(),
                        route_id: prev_traj.route_id.clone(),
                    });

                // Physics over [prev_t, interval_end]
                if interval_end > prev_t {
                    for interval in &prev_traj.motion {
                        if interval.t1 <= prev_t || interval.t0 >= interval_end {
                            continue;
                        }
                        self.intervals_checked += 1;
                        if !interval.is_monotonic() {
                            self.non_monotonic_intervals += 1;
                        }
                        let max_speed = interval.max_speed_mps();
                        if max_speed > self.config.max_speed_mps + SPEED_CAP_TOLERANCE_MPS {
                            self.speed_cap_violations += 1;
                            self.speed_violation_examples.push(
                                max_speed,
                                SpeedExample {
                                    trip_id: id.to_string(),
                                    original_id: meta.original_id.clone(),
                                    route_id: meta.route_id.clone(),
                                    at: prev.generated_at,
                                    max_speed_mps: round2(max_speed),
                                    cap_mps: self.config.max_speed_mps,
                                },
                            );
                        }
                        if self.source != Source::MtaSubway && max_speed > 20.0 {
                            self.bus_over_20_mps += 1;
                        }
                    }

                    let shape_len = prev_traj.shape.distances_m.last().copied().unwrap_or(0.0);
                    let mut t = prev_t;
                    while t < interval_end {
                        let state = evaluate_motion(&prev_traj.motion, t);
                        let is_mid_route_stall =
                            state.s_m > 10.0 && state.s_m < shape_len - 10.0 && state.v_mps < 0.1;
                        if is_mid_route_stall {
                            let continue_stall = self
                                .active_stalls
                                .get(&id)
                                .is_some_and(|s| (state.s_m - s.start_s).abs() < 1.0);
                            if continue_stall {
                                self.active_stalls.get_mut(&id).unwrap().last_at = t;
                            } else {
                                self.close_stall(id);
                                self.active_stalls.insert(
                                    id,
                                    ActiveStall {
                                        meta: meta.clone(),
                                        start_s: state.s_m,
                                        start_at: t,
                                        last_at: t,
                                        shape_length_m: shape_len,
                                    },
                                );
                            }
                        } else {
                            self.close_stall(id);
                        }
                        t += STALL_SAMPLE_STEP_S;
                    }
                }

                // Continuity at t_now
                let Some(curr_traj) = hot.plans.get(&id) else {
                    continue;
                };
                let prev_state = evaluate_motion(&prev_traj.motion, t_now);
                let curr_state = evaluate_motion(&curr_traj.motion, t_now);
                if prev_traj.shape.key == curr_traj.shape.key {
                    self.same_shape_pairs += 1;
                    let delta = curr_state.s_m - prev_state.s_m;
                    let vel_delta = (curr_state.v_mps - prev_state.v_mps).abs();
                    self.abs_delta_m.push(delta.abs());
                    if delta < BACKWARD_JUMP_THRESHOLD_M {
                        let mag = -delta;
                        self.backward_jumps_over_1m += 1;
                        self.backward_jump_m.push(mag);
                        self.backward_jump_examples.push(
                            mag,
                            JumpExample {
                                trip_id: id.to_string(),
                                original_id: meta.original_id.clone(),
                                route_id: meta.route_id.clone(),
                                at,
                                prev_s_m: round2(prev_state.s_m),
                                curr_s_m: round2(curr_state.s_m),
                                delta_m: round2(delta),
                                has_gps_fix: curr_traj.gps_fix.is_some(),
                            },
                        );
                    }
                    if delta > FORWARD_TELEPORT_THRESHOLD_M {
                        self.forward_teleports_over_5m += 1;
                        self.forward_teleport_m.push(delta);
                        self.forward_teleport_examples.push(
                            delta,
                            JumpExample {
                                trip_id: id.to_string(),
                                original_id: meta.original_id.clone(),
                                route_id: meta.route_id.clone(),
                                at,
                                prev_s_m: round2(prev_state.s_m),
                                curr_s_m: round2(curr_state.s_m),
                                delta_m: round2(delta),
                                has_gps_fix: curr_traj.gps_fix.is_some(),
                            },
                        );
                    }
                    if vel_delta > VELOCITY_JUMP_THRESHOLD_MPS {
                        self.velocity_jumps_over_1mps += 1;
                        self.velocity_jump_mps.push(vel_delta);
                    }
                } else {
                    self.shape_switches += 1;
                    if self.shape_switch_examples.len() < TOP_EXAMPLES {
                        self.shape_switch_examples.push(ShapeSwitchExample {
                            trip_id: id.to_string(),
                            original_id: meta.original_id.clone(),
                            route_id: meta.route_id.clone(),
                            at,
                            prev_shape: prev_traj.shape.key.clone(),
                            curr_shape: curr_traj.shape.key.clone(),
                        });
                    }
                    let prev_xy = self
                        .projected_shape(prev_traj)
                        .map(|s| s.point_at(prev_state.s_m));
                    let curr_xy = self
                        .projected_shape(curr_traj)
                        .map(|s| s.point_at(curr_state.s_m));
                    if let (Some((x0, y0)), Some((x1, y1))) = (prev_xy, curr_xy) {
                        let dist = (x1 - x0).hypot(y1 - y0);
                        self.shape_switch_euclidean_m.push(dist);
                        self.shape_switch_jump_examples.push(
                            dist,
                            ShapeSwitchJumpExample {
                                trip_id: id.to_string(),
                                original_id: meta.original_id,
                                route_id: meta.route_id,
                                at,
                                euclidean_m: round2(dist),
                                prev_shape: prev_traj.shape.key.clone(),
                                curr_shape: curr_traj.shape.key.clone(),
                            },
                        );
                    }
                }
            }

            let ended: Vec<RunId> = self
                .active_stalls
                .keys()
                .copied()
                .filter(|id| !active_ids.contains(id))
                .collect();
            for id in ended {
                self.close_stall(id);
            }
        }

        // 4. GPS agreement
        let epsg = source_projected_epsg_code(self.source);
        for (&id, pos) in &pos_by_trip {
            let Some(traj) = hot.plans.get(&id) else {
                continue;
            };
            let t_obs = pos.updated_at.as_microsecond() as f64 / 1e6;
            let age = t_now - t_obs;
            if !(0.0..=GPS_MAX_AGE_S).contains(&age) {
                continue;
            }
            let Some(geo::Geometry::Point(point)) = pos.geom.as_ref().map(|g| &g.0) else {
                continue;
            };
            if !point.x().is_finite()
                || !point.y().is_finite()
                || point.x().abs() > 180.0
                || point.y().abs() > 90.0
            {
                continue;
            }
            let Some(proj) = project_wgs84_point_to_epsg(point, epsg) else {
                continue;
            };
            let Some(shape) = self.projected_shape(traj) else {
                continue;
            };
            let (cross_track_m, s_gps) = shape.closest_point(proj.x(), proj.y());
            let s_traj = evaluate_motion(&traj.motion, t_obs).s_m;
            let (tx, ty) = shape.point_at(s_traj);
            let euclidean_m = (proj.x() - tx).hypot(proj.y() - ty);
            let along_track_m = (s_gps - s_traj).abs();

            self.observations_checked += 1;
            self.gps_euclidean_m.push(euclidean_m);
            self.gps_cross_track_m.push(cross_track_m);
            self.gps_along_track_m.push(along_track_m);
            if cross_track_m > 50.0 {
                self.gps_cross_track_over_50m += 1;
            }
            if cross_track_m > 100.0 {
                self.gps_cross_track_over_100m += 1;
            }
            if cross_track_m > 250.0 {
                self.gps_cross_track_over_250m += 1;
            }
            if cross_track_m > 500.0 {
                self.gps_cross_track_over_500m += 1;
            }
            if along_track_m > 50.0 {
                self.gps_along_track_over_50m += 1;
            }
            if along_track_m > 100.0 {
                self.gps_along_track_over_100m += 1;
            }
            if along_track_m > 250.0 {
                self.gps_along_track_over_250m += 1;
            }
            if along_track_m > 500.0 {
                self.gps_along_track_over_500m += 1;
            }
            let meta = curr_meta.get(&id);
            let example = GpsExample {
                trip_id: id.to_string(),
                original_id: meta.map(|m| m.original_id.clone()).unwrap_or_default(),
                route_id: meta
                    .map(|m| m.route_id.clone())
                    .unwrap_or_else(|| traj.route_id.clone()),
                at,
                observed_at: pos.updated_at,
                cross_track_m: round2(cross_track_m),
                along_track_m: round2(along_track_m),
                euclidean_m: round2(euclidean_m),
                s_gps_m: round2(s_gps),
                s_traj_m: round2(s_traj),
            };
            self.gps_cross_track_examples
                .push(cross_track_m, example.clone());
            self.gps_along_track_examples.push(along_track_m, example);
        }

        // 5. Capture live snapshot sample for post-replay historical comparison
        if self.sampled_live.len() < self.samples_target && t_now >= self.next_sample_s {
            let mut trips = HashMap::with_capacity(hot.plans.len());
            for (&id, traj) in &hot.plans {
                let s_m = evaluate_motion(&traj.motion, t_now).s_m;
                let xy = self.projected_shape(traj).map(|s| s.point_at(s_m));
                let meta = curr_meta.get(&id).cloned().unwrap_or_else(|| TripMeta {
                    original_id: String::new(),
                    route_id: traj.route_id.clone(),
                });
                trips.insert(
                    id,
                    SampledLiveTrip {
                        meta,
                        shape_key: traj.shape.key.clone(),
                        s_m,
                        xy,
                    },
                );
            }
            self.sampled_live.push(SampledLiveSnapshot { at, trips });
            self.next_sample_s += self.sample_interval_s;
        }

        self.meta = curr_meta;
    }

    fn flush_stalls(&mut self) {
        let ids: Vec<RunId> = self.active_stalls.keys().copied().collect();
        for id in ids {
            self.close_stall(id);
        }
    }

    async fn finish(mut self, local: &backend::app::LocalApplication) -> Result<SourceReport> {
        self.flush_stalls();

        let mut shared_trips = 0u64;
        let mut live_only_trips = 0u64;
        let mut live_only_not_in_window = 0u64;
        let mut live_only_failed_derivation = 0u64;
        let mut historical_only_trips = 0u64;
        let mut same_shape_trips = 0u64;
        let mut shape_mismatch_trips = 0u64;
        let mut along_delta_m = Distribution::default();
        let mut euclidean_m = Distribution::default();
        let mut euclidean_over_10m = 0u64;
        let mut euclidean_over_50m = 0u64;
        let mut euclidean_over_100m = 0u64;
        let mut euclidean_over_500m = 0u64;
        let mut divergence_examples = TopExamples::new(TOP_EXAMPLES);
        let mut live_only_examples = Vec::new();

        let samples = std::mem::take(&mut self.sampled_live);
        let sample_count = samples.len();
        for sample in samples {
            let t_at = sample.at.as_microsecond() as f64 / 1e6;
            let hist = local
                .state
                .trajectories
                .historical_snapshot(self.source, sample.at)
                .await?;
            let retained = local
                .ingestor
                .history()
                .load(self.source, sample.at, None)
                .await?;
            let retained_ids: HashSet<RunId> = retained.trips.iter().map(|t| t.id).collect();
            let hist_by_id: HashMap<RunId, &backend::trajectory::types::TripRender> = hist
                .trips
                .iter()
                .filter_map(|render| Some((RunId::from_str(&render.trip_id).ok()?, render)))
                .collect();

            for (&id, live_trip) in &sample.trips {
                let Some(render) = hist_by_id.get(&id) else {
                    live_only_trips += 1;
                    let reason = if retained_ids.contains(&id) {
                        live_only_failed_derivation += 1;
                        "in_window_but_failed_derivation"
                    } else {
                        live_only_not_in_window += 1;
                        "not_in_historical_window"
                    };
                    if live_only_examples.len() < TOP_EXAMPLES {
                        live_only_examples.push(TripReasonExample {
                            trip_id: id.to_string(),
                            original_id: live_trip.meta.original_id.clone(),
                            route_id: live_trip.meta.route_id.clone(),
                            at: sample.at,
                            reason: reason.to_owned(),
                        });
                    }
                    continue;
                };
                shared_trips += 1;
                let hist_traj = &render.trajectory;
                let hist_s = evaluate_motion(&hist_traj.motion, t_at).s_m;
                let same_shape = live_trip.shape_key == hist_traj.shape.key;
                let along_delta = same_shape.then(|| (live_trip.s_m - hist_s).abs());
                if same_shape {
                    same_shape_trips += 1;
                    along_delta_m.push(along_delta.unwrap());
                } else {
                    shape_mismatch_trips += 1;
                }
                let hist_xy = self
                    .projected_shape(hist_traj)
                    .map(|shape| shape.point_at(hist_s));
                if let (Some((lx, ly)), Some((hx, hy))) = (live_trip.xy, hist_xy) {
                    let dist = (lx - hx).hypot(ly - hy);
                    euclidean_m.push(dist);
                    if dist > 10.0 {
                        euclidean_over_10m += 1;
                    }
                    if dist > 50.0 {
                        euclidean_over_50m += 1;
                    }
                    if dist > 100.0 {
                        euclidean_over_100m += 1;
                    }
                    if dist > 500.0 {
                        euclidean_over_500m += 1;
                    }
                    divergence_examples.push(
                        dist,
                        LiveHistoricalExample {
                            trip_id: id.to_string(),
                            original_id: live_trip.meta.original_id.clone(),
                            route_id: live_trip.meta.route_id.clone(),
                            at: sample.at,
                            same_shape,
                            euclidean_m: round2(dist),
                            along_delta_m: along_delta.map(round2),
                            live_s_m: round2(live_trip.s_m),
                            hist_s_m: round2(hist_s),
                        },
                    );
                }
            }

            for &id in hist_by_id.keys() {
                if !sample.trips.contains_key(&id) {
                    historical_only_trips += 1;
                }
            }
        }

        let derived_ratio = if self.committed_trip_polls > 0 {
            round4(self.derived_trip_polls as f64 / self.committed_trip_polls as f64)
        } else {
            0.0
        };
        Ok(SourceReport {
            polls_measured: self.polls_measured,
            coverage: CoverageReport {
                committed_trip_polls: self.committed_trip_polls,
                derived_trip_polls: self.derived_trip_polls,
                derived_ratio,
                failure_reasons: self.failure_reasons,
                failure_examples: self.failure_examples,
                mid_run_dropouts: self.mid_run_dropouts,
                dropout_examples: self.dropout_examples,
                shape_switches: self.shape_switches,
                shape_switch_examples: self.shape_switch_examples,
            },
            continuity: ContinuityReport {
                same_shape_pairs: self.same_shape_pairs,
                abs_delta_m: self.abs_delta_m.summary(),
                backward_jumps_over_1m: self.backward_jumps_over_1m,
                backward_jump_m: self.backward_jump_m.summary(),
                backward_jump_examples: self.backward_jump_examples.into_vec(),
                forward_teleports_over_5m: self.forward_teleports_over_5m,
                forward_teleport_m: self.forward_teleport_m.summary(),
                forward_teleport_examples: self.forward_teleport_examples.into_vec(),
                velocity_jumps_over_1mps: self.velocity_jumps_over_1mps,
                velocity_jump_mps: self.velocity_jump_mps.summary(),
                shape_switch_euclidean_m: self.shape_switch_euclidean_m.summary(),
                shape_switch_jump_examples: self.shape_switch_jump_examples.into_vec(),
            },
            physics: PhysicsReport {
                intervals_checked: self.intervals_checked,
                non_monotonic_intervals: self.non_monotonic_intervals,
                speed_cap_mps: self.config.max_speed_mps,
                speed_cap_violations: self.speed_cap_violations,
                bus_over_20_mps: (self.source != Source::MtaSubway).then_some(self.bus_over_20_mps),
                speed_violation_examples: self.speed_violation_examples.into_vec(),
                stalls_over_60s: self.stalls_over_60s,
                stalls_over_120s: self.stalls_over_120s,
                stalls_over_300s: self.stalls_over_300s,
                longest_stall_examples: self.longest_stall_examples.into_vec(),
            },
            gps_agreement: GpsReport {
                observations_checked: self.observations_checked,
                euclidean_m: self.gps_euclidean_m.summary(),
                cross_track_m: self.gps_cross_track_m.summary(),
                cross_track_over_50m: self.gps_cross_track_over_50m,
                cross_track_over_100m: self.gps_cross_track_over_100m,
                cross_track_over_250m: self.gps_cross_track_over_250m,
                cross_track_over_500m: self.gps_cross_track_over_500m,
                cross_track_examples: self.gps_cross_track_examples.into_vec(),
                along_track_m: self.gps_along_track_m.summary(),
                along_track_over_50m: self.gps_along_track_over_50m,
                along_track_over_100m: self.gps_along_track_over_100m,
                along_track_over_250m: self.gps_along_track_over_250m,
                along_track_over_500m: self.gps_along_track_over_500m,
                along_track_examples: self.gps_along_track_examples.into_vec(),
            },
            live_vs_historical: LiveHistoricalReport {
                samples: sample_count,
                shared_trips,
                live_only_trips,
                live_only_not_in_window,
                live_only_failed_derivation,
                historical_only_trips,
                same_shape_trips,
                shape_mismatch_trips,
                along_delta_m: along_delta_m.summary(),
                euclidean_m: euclidean_m.summary(),
                euclidean_over_10m,
                euclidean_over_50m,
                euclidean_over_100m,
                euclidean_over_500m,
                divergence_examples: divergence_examples.into_vec(),
                live_only_examples,
            },
        })
    }
}

fn round2(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

fn round4(value: f64) -> f64 {
    (value * 10_000.0).round() / 10_000.0
}

pub async fn run(options: Options) -> Result<Report> {
    ensure!(!options.sources.is_empty(), "select at least one source");
    let window = Window::resolve(
        &options.root,
        &options.sources,
        options.from,
        options.warmup,
        options.duration,
    )?;
    let temp = TempDir::new("trajectory-audit")?;
    let data_dir = temp.0.join("replay");
    let mut audits: [Option<SourceAudit>; Source::ALL.len()] = std::array::from_fn(|i| {
        let source = Source::ALL[i];
        options
            .sources
            .contains(&source)
            .then(|| SourceAudit::new(source, &window, options.historical_samples))
    });
    let started = Instant::now();
    let (_, local) = replay::replay_with_trajectories(
        ReplayOptions {
            root: options.root,
            data_dir,
            sources: options.sources.clone(),
            from: Some(window.from),
            to: Some(window.to),
            warmup_from: Some(window.warmup_from),
            paced: false,
            record_timings: false,
            retry_failures: false,
            speed: 1.0,
            serve_addr: None,
            derive_trajectories: true,
        },
        |event| {
            if let Some(audit) = audits[event.source.index()].as_mut() {
                audit.observe_commit(
                    event.measured,
                    event.snapshot,
                    event.previous,
                    event.current,
                );
            }
        },
    )
    .await?;

    let mut sources = BTreeMap::new();
    for source in options.sources {
        if let Some(audit) = audits[source.index()].take() {
            sources.insert(source.as_str().to_owned(), audit.finish(&local).await?);
        }
    }
    drop(local);
    Ok(Report {
        warmup_from: window.warmup_from,
        from: window.from,
        to: window.to,
        elapsed_seconds: round2(started.elapsed().as_secs_f64()),
        sources,
    })
}
