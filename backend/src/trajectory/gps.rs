//! GPS observations supply present position and velocity estimates before continuity reconciliation.
use super::{
    builder::dedup_equal_time_knots,
    geometry::{ShapeGeometry, projection_candidates},
    interpolation::{bounded_prediction_motion, evaluate_motion},
    types::{GpsFix, TrajectoryKnot, TripSnapshot, VehicleLocations},
};
use crate::geometry::{
    project_point_wgs84_to_epsg, project_wgs84_point_to_epsg, with_wgs84_projectors,
};
use crate::operations::types::position::VehicleObservation;
use crate::source::Source;

pub const MAX_AGE_S: f64 = 120.0;
const HISTORICAL_ANCHOR_MAX_AGE: jiff::SignedDuration = jiff::SignedDuration::from_mins(5);
pub const HISTORY_AGE_S: f64 = 240.0;
pub const MAX_SPEED_MPS: f64 = 30.0;
const BACKWARD_JITTER_M: f64 = 100.0;
const MAX_FIX_SPEED_MPS: f64 = 45.0;
const FIX_SPEED_SLACK_M: f64 = 50.0;
pub const EXTRAPOLATION_S: f64 = 30.0;
pub const EXTRAPOLATION_M: f64 = 300.0;
pub const CORRECTION_BUDGET_S: f64 = 10.0;

pub struct AcceptedFix {
    pub knot: TrajectoryKnot,
    pub vehicle_id: String,
}

/// Precomputed live GPS fix state shared between bus knot generation and GPS compensation.
pub struct LiveFixContext {
    pub fixes: Vec<AcceptedFix>,
    pub anchor: Option<TrajectoryKnot>,
    pub ceiling: Option<f64>,
}

fn project_point(
    trip: &TripSnapshot,
    point: &geo::Point<f64>,
    observed_at: jiff::Timestamp,
    max_age: jiff::SignedDuration,
    geometry: &ShapeGeometry,
    source: Source,
) -> Option<TrajectoryKnot> {
    let age = trip.as_of.duration_since(observed_at);
    if age < jiff::SignedDuration::ZERO || age > max_age {
        return None;
    }
    if !point.x().is_finite()
        || !point.y().is_finite()
        || point.x().abs() > 180.0
        || point.y().abs() > 90.0
    {
        return None;
    }
    let projected =
        project_wgs84_point_to_epsg(point, super::types::source_projected_epsg_code(source))?;
    let candidates = projection_candidates(&projected, geometry);
    let time = observed_at.as_microsecond() as f64 / 1_000_000.0;
    let distance = resolve_candidates(trip, candidates, time)?;
    Some(TrajectoryKnot::new(
        time,
        distance.clamp(0.0, trip.shape_length_m),
    ))
}

pub fn single_anchor(
    trip: &TripSnapshot,
    geometry: &ShapeGeometry,
    source: Source,
) -> Option<TrajectoryKnot> {
    match &trip.locations {
        VehicleLocations::Historical(sample) => sample.as_ref().and_then(|s| {
            project_point(
                trip,
                &s.point,
                s.observed_at,
                HISTORICAL_ANCHOR_MAX_AGE,
                geometry,
                source,
            )
        }),
        VehicleLocations::Live(positions) => {
            let max_age = jiff::SignedDuration::from_secs(MAX_AGE_S as i64);
            positions
                .iter()
                .filter_map(|position| {
                    let geo::Geometry::Point(point) = position.geom.as_ref()?.0 else {
                        return None;
                    };
                    let knot = project_point(
                        trip,
                        &point,
                        position.updated_at,
                        max_age,
                        geometry,
                        source,
                    )?;
                    Some((position.updated_at, knot))
                })
                .max_by_key(|(at, _)| *at)
                .map(|(_, knot)| knot)
        }
    }
}

pub fn live_fix_context(
    trip: &TripSnapshot,
    geometry: &ShapeGeometry,
    source: Source,
) -> LiveFixContext {
    if matches!(trip.locations, VehicleLocations::Historical(_)) {
        return LiveFixContext {
            fixes: Vec::new(),
            anchor: single_anchor(trip, geometry, source),
            ceiling: None,
        };
    }
    let fixes = accepted_fixes(trip, geometry, source);
    let now = trip.as_of.as_microsecond() as f64 / 1e6;
    let anchor = fixes
        .last()
        .filter(|p| now - p.knot.t_event <= MAX_AGE_S)
        .map(|p| p.knot);
    let ceiling = anchor.and_then(|knot| next_stop_ceiling(trip, knot));
    LiveFixContext {
        fixes,
        anchor,
        ceiling,
    }
}

pub fn accepted_fixes(
    trip: &TripSnapshot,
    geometry: &ShapeGeometry,
    source: Source,
) -> Vec<AcceptedFix> {
    let VehicleLocations::Live(positions) = &trip.locations else {
        return Vec::new();
    };
    with_wgs84_projectors(6538, |proj_wgs84, proj_target| {
        let now = trip.as_of.as_microsecond() as f64 / 1e6;
        let mut reports: Vec<&VehicleObservation> = positions
            .iter()
            .filter(|p| p.data.source() == source && p.geom.is_some())
            .collect();
        reports.sort_by_key(|p| p.updated_at);
        reports.dedup_by_key(|p| p.updated_at);
        let mut accepted: Vec<AcceptedFix> = Vec::new();
        for report in reports {
            let time = report.updated_at.as_microsecond() as f64 / 1e6;
            if !(0.0..=HISTORY_AGE_S).contains(&(now - time)) {
                continue;
            }
            let Some(geo::Geometry::Point(point)) = report.geom.as_ref().map(|g| &g.0) else {
                continue;
            };
            if !point.x().is_finite()
                || !point.y().is_finite()
                || point.x().abs() > 180.0
                || point.y().abs() > 90.0
            {
                continue;
            }
            let Some(point) = project_point_wgs84_to_epsg(point, proj_wgs84, proj_target) else {
                continue;
            };
            let mut candidates = projection_candidates(&point, geometry);
            let prev_same_vehicle = accepted
                .last()
                .filter(|p| p.vehicle_id == report.vehicle_id)
                .map(|prev| (prev.knot.t_event, prev.knot.s_m));
            let is_consistent = |distance: f64, prev_t: f64, prev_s: f64| {
                let dt = time - prev_t;
                distance + BACKWARD_JITTER_M >= prev_s
                    && distance - prev_s <= MAX_FIX_SPEED_MPS * dt + FIX_SPEED_SLACK_M
            };
            if candidates.len() > 1
                && let Some((prev_t, prev_s)) = prev_same_vehicle
                && candidates
                    .iter()
                    .any(|c| is_consistent(c.0, prev_t, prev_s))
            {
                candidates.retain(|c| is_consistent(c.0, prev_t, prev_s));
            }
            // Use an unambiguous, time-consistent visit occurrence to exclude other
            // loop branches. Never use the first matching stop ID as an occurrence.
            if candidates.len() > 1 {
                let upcoming: Vec<_> = trip
                    .stops
                    .iter()
                    .filter(|s| {
                        Some(s.stop_id.as_str()) == report.stop_id.as_deref()
                            && s.departure_unix >= time
                    })
                    .collect();
                if upcoming.len() == 1 {
                    let ceiling = upcoming[0].stop_distance_m;
                    if candidates.iter().any(|c| c.0 <= ceiling + 5.0) {
                        candidates.retain(|c| c.0 <= ceiling + 5.0);
                    }
                }
            }
            let Some(raw_distance) = resolve_candidates(trip, candidates, time) else {
                continue;
            };
            let distance = match prev_same_vehicle {
                Some((prev_t, prev_s)) if is_consistent(raw_distance, prev_t, prev_s) => {
                    raw_distance.max(prev_s)
                }
                Some(_) => {
                    accepted.clear();
                    raw_distance
                }
                None => raw_distance,
            };
            accepted.push(AcceptedFix {
                knot: TrajectoryKnot::new(time, distance),
                vehicle_id: report.vehicle_id.clone(),
            });
        }
        accepted
    })
    .unwrap_or_default()
}

pub fn next_stop_ceiling(trip: &TripSnapshot, anchor: TrajectoryKnot) -> Option<f64> {
    let VehicleLocations::Live(positions) = &trip.locations else {
        return None;
    };
    let report = positions
        .iter()
        .filter(|p| {
            p.geom.is_some()
                && (p.updated_at.as_microsecond() as f64 / 1e6 - anchor.t_event).abs() < 1e-6
        })
        .max_by_key(|p| p.updated_at)?;
    if trip.as_of.as_microsecond() as f64 / 1e6 - anchor.t_event > 30.0 {
        return None;
    }
    let id = report.stop_id.as_deref()?;
    let visits: Vec<_> = trip
        .stops
        .iter()
        .filter(|s| {
            s.stop_id == id
                && s.stop_distance_m > anchor.s_m + 1.0
                && s.departure_unix >= anchor.t_event - 30.0
        })
        .collect();
    (visits.len() == 1).then(|| visits[0].stop_distance_m)
}

/// Derive a bounded present estimate from distinct observations. Duplicate fixes
/// contribute no velocity; prediction-only motion is used when no pair exists.
pub fn compensate(
    trip: &TripSnapshot,
    geometry: &ShapeGeometry,
    source: Source,
    knots: &mut Vec<TrajectoryKnot>,
    previous: Option<&super::types::Trajectory>,
    precomputed: Option<&LiveFixContext>,
) -> Option<GpsFix> {
    if matches!(trip.locations, VehicleLocations::Historical(_)) {
        return None;
    }
    let owned_fixes;
    let (fixes, precomputed_ceiling) = match precomputed {
        Some(ctx) => (ctx.fixes.as_slice(), Some(ctx.ceiling)),
        None => {
            owned_fixes = accepted_fixes(trip, geometry, source);
            (owned_fixes.as_slice(), None)
        }
    };
    let now = trip.as_of.as_microsecond() as f64 / 1e6;
    let fix = fixes.last().filter(|p| now - p.knot.t_event <= MAX_AGE_S)?;
    let accepted_at = previous
        .and_then(|p| p.gps_fix.as_ref())
        .filter(|f| f.observed_at == fix.knot.t_event && f.vehicle_id == fix.vehicle_id)
        .map(|f| f.accepted_at)
        .unwrap_or(now);
    let mut used_history = false;
    if fixes.len() >= 2 {
        let prev = &fixes[fixes.len() - 2];
        let dt = fix.knot.t_event - prev.knot.t_event;
        if dt > 0.0 && prev.vehicle_id == fix.vehicle_id {
            used_history = true;
            let speed = ((fix.knot.s_m - prev.knot.s_m) / dt).clamp(0.0, MAX_SPEED_MPS);
            let age = (now - fix.knot.t_event).max(0.0);
            // A normal report interval plus its observed delivery age is not a
            // data outage. Cruise through that window, then decay to rest.
            let accepted_age = (accepted_at - fix.knot.t_event).max(0.0);
            let horizon = (2.0 * dt + accepted_age).clamp(EXTRAPOLATION_S, MAX_AGE_S);
            let cruise = (dt + accepted_age).min(horizon - 10.0);
            let budget = (speed * horizon).clamp(EXTRAPOLATION_M, 1000.0);
            let travel = |elapsed: f64| {
                let elapsed = elapsed.clamp(0.0, horizon);
                let decaying = (elapsed - cruise).max(0.0);
                (speed
                    * (elapsed.min(cruise) + decaying
                        - decaying * decaying / (2.0 * (horizon - cruise))))
                    .min(budget)
            };
            let ceiling = precomputed_ceiling.unwrap_or_else(|| next_stop_ceiling(trip, fix.knot));
            // Supported predictions may stop extrapolation sooner, but an old
            // report behind a newer GPS fix cannot pull the estimate backwards.
            let dwell_ceiling = trip
                .stops
                .iter()
                .find(|s| {
                    s.stop_distance_m >= fix.knot.s_m
                        && s.arrival_unix <= now
                        && s.departure_unix >= now
                })
                .map(|s| s.stop_distance_m);
            let clamp_to_ceilings = |mut s: f64| {
                if let Some(c) = ceiling {
                    s = s.min(c);
                }
                if let Some(c) = dwell_ceiling {
                    s = s.min(c);
                }
                s
            };
            let advance = travel(age);
            let distance = clamp_to_ceilings((fix.knot.s_m + advance).min(geometry.length_m));
            let estimate = TrajectoryKnot::new(now, distance);
            super::builder::retain_anchor_consistent_knots(knots, &estimate);
            knots.push(estimate);
            if age < horizon {
                let cruise_end =
                    clamp_to_ceilings((fix.knot.s_m + travel(cruise)).min(geometry.length_m));
                let terminal =
                    clamp_to_ceilings((fix.knot.s_m + travel(horizon)).min(geometry.length_m));
                knots.retain(|k| k.t_event < fix.knot.t_event + horizon && k.s_m <= terminal);
                // Schedule knots that disagree with a synthetic point would make
                // distance decrease around it, e.g. a stop inside the cruise window
                // that the schedule reaches only after the cruise ends.
                let mut push_synthetic = |point: TrajectoryKnot| {
                    knots.retain(|k| {
                        !(k.t_event < point.t_event && k.s_m > point.s_m
                            || k.t_event > point.t_event && k.s_m < point.s_m)
                    });
                    knots.push(point);
                };
                if age < cruise {
                    push_synthetic(TrajectoryKnot::new(fix.knot.t_event + cruise, cruise_end));
                }
                push_synthetic(TrajectoryKnot::new(fix.knot.t_event + horizon, terminal));
                // Observed movement supplies the incoming slope. No synthetic
                // previous target is blended into the accepted GPS estimate.
                if prev.knot.s_m <= fix.knot.s_m {
                    knots.retain(|k| k.t_event >= now);
                    knots.push(prev.knot);
                    knots.push(fix.knot);
                }
            }
            if age >= horizon {
                knots.retain(|k| k.t_event <= now);
                knots.push(TrajectoryKnot::new(now + 300.0, distance));
            }
        }
    }
    if !used_history {
        // With no speed history, use predictions only for a short bounded
        // interval. A sole fix with no predictions remains stationary.
        knots.sort_by(|a, b| {
            a.t_event
                .total_cmp(&b.t_event)
                .then(a.s_m.total_cmp(&b.s_m))
        });
        let deduped = dedup_equal_time_knots(std::mem::take(knots));
        *knots = deduped;
        let motion = bounded_prediction_motion(knots, MAX_SPEED_MPS, Some(now)).ok()?;
        let horizon = fix.knot.t_event + EXTRAPOLATION_S;
        let end = evaluate_motion(&motion, horizon)
            .s_m
            .min(fix.knot.s_m + EXTRAPOLATION_M)
            .min(geometry.length_m);
        if now < horizon {
            knots.retain(|k| k.t_event < horizon && k.s_m <= end);
            knots.push(TrajectoryKnot::new(horizon, end));
        } else {
            *knots = vec![TrajectoryKnot::new(now, end)];
        }
    }
    Some(GpsFix {
        vehicle_id: fix.vehicle_id.clone(),
        observed_at: fix.knot.t_event,
        distance_m: fix.knot.s_m,
        accepted_at,
    })
}

/// Predictions can disambiguate traversal, but do not invalidate an otherwise
/// unambiguous GPS fix merely because a provider's ETA is wrong.
pub fn resolve_candidates(
    trip: &TripSnapshot,
    mut candidates: Vec<(f64, f64)>,
    time: f64,
) -> Option<f64> {
    if candidates.len() > 1 {
        let behind = trip
            .stops
            .iter()
            .filter(|s| s.departure_unix < time)
            .map(|s| s.stop_distance_m)
            .max_by(f64::total_cmp);
        let ahead = trip
            .stops
            .iter()
            .filter(|s| s.arrival_unix >= time)
            .map(|s| s.stop_distance_m)
            .min_by(f64::total_cmp);
        candidates.retain(|c| {
            behind.is_none_or(|s| c.0 + 5.0 >= s) && ahead.is_none_or(|s| c.0 <= s + 5.0)
        });
    }
    (candidates.len() == 1).then(|| candidates[0].0)
}

#[cfg(test)]
#[path = "tests/gps.rs"]
mod tests;
