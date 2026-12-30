use crate::network::types::stop::StopData;
use crate::source::Source;

use super::super::builder::{
    NEXT_STOP_CEILING_TOLERANCE_M, collapse_backtracking_knots_with_stats, dedup_equal_time_knots,
    retain_anchor_consistent_knots,
};
use super::super::geometry::ShapeGeometry;
use super::super::gps::{LiveFixContext, live_fix_context};
use super::super::types::{GeneratedKnots, KnotGenerationStats, TrajectoryKnot, TripSnapshot};

#[derive(Default)]
pub struct MtaBusBuilder;

pub fn generate_bus_knots_with_context(
    source: Source,
    trip: &TripSnapshot,
    geometry: &ShapeGeometry,
    allow_origin_fallback: bool,
) -> anyhow::Result<(GeneratedKnots, LiveFixContext)> {
    let mut knots = Vec::with_capacity(trip.stops.len() * 2 + 2);
    for stop in &trip.stops {
        match source {
            Source::MtaBus => anyhow::ensure!(
                matches!(stop.stop_data, StopData::MtaBus(_)),
                "MtaBusBuilder: expected MtaBus stop data for stop {}",
                stop.stop_id
            ),
            Source::NjtBus => anyhow::ensure!(
                matches!(stop.stop_data, StopData::NjtBus(_)),
                "NJT stop data mismatch"
            ),
            Source::MtaSubway => anyhow::bail!("expected bus source"),
        }
        anyhow::ensure!(
            stop.arrival_unix.is_finite()
                && stop.departure_unix.is_finite()
                && stop.stop_distance_m.is_finite(),
            "Non-finite bus stop knot"
        );
        if source == Source::NjtBus {
            anyhow::ensure!(
                stop.departure_unix >= stop.arrival_unix,
                "NJT departure precedes arrival"
            );
        }
        let distance = stop.stop_distance_m.clamp(0.0, trip.shape_length_m);
        let t_arrive = stop.arrival_unix;
        let t_depart = stop.departure_unix.max(t_arrive);
        knots.push(TrajectoryKnot::new(t_arrive, distance));
        if t_depart > t_arrive {
            knots.push(TrajectoryKnot::new(t_depart, distance));
        }
    }

    knots.sort_by(|a, b| {
        a.t_event
            .total_cmp(&b.t_event)
            .then(a.s_m.total_cmp(&b.s_m))
    });

    let mut stats = KnotGenerationStats::default();
    let fix_ctx = live_fix_context(trip, geometry, source);
    if let Some(anchor) = fix_ctx.anchor {
        stats.live_anchor_gap_m = knots.first().map(|k| (anchor.s_m - k.s_m).abs());
        let original_len = knots.len();
        retain_anchor_consistent_knots(&mut knots, &anchor);
        stats.pre_anchor_knots_dropped = original_len.saturating_sub(knots.len()) as u32;
        if let Some(ceiling) = fix_ctx.ceiling
            && ceiling > anchor.s_m
        {
            knots.retain(|k| k.s_m <= ceiling + NEXT_STOP_CEILING_TOLERANCE_M);
        }
        knots.push(anchor);
        knots.sort_by(|a, b| {
            a.t_event
                .total_cmp(&b.t_event)
                .then(a.s_m.total_cmp(&b.s_m))
        });
    } else if allow_origin_fallback && trip.recorded_anchor.is_none() {
        let started = trip.started_at.as_microsecond() as f64 / 1e6;
        if let Some(first) = knots.first()
            && first.s_m > 1.0
            && first.t_event > started
        {
            // NJT can publish predictions without GPS. Its whole-pattern
            // origin and scheduled run start supply the missing incoming leg.
            knots.push(TrajectoryKnot::new(started, 0.0));
            knots.sort_by(|a, b| {
                a.t_event
                    .total_cmp(&b.t_event)
                    .then(a.s_m.total_cmp(&b.s_m))
            });
        }
    }

    let unique = dedup_equal_time_knots(knots);
    let (knots, backtracking_knots_removed) = collapse_backtracking_knots_with_stats(&unique);
    stats.backtracking_knots_removed = backtracking_knots_removed;

    Ok((GeneratedKnots { knots, stats }, fix_ctx))
}

impl MtaBusBuilder {
    pub fn generate_knots(
        &self,
        trip: &TripSnapshot,
        shape_geom: &ShapeGeometry,
    ) -> anyhow::Result<GeneratedKnots> {
        Ok(generate_bus_knots_with_context(Source::MtaBus, trip, shape_geom, false)?.0)
    }
}

#[cfg(test)]
#[path = "tests/mta_bus.rs"]
mod tests;
