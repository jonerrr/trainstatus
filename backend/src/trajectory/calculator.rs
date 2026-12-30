use crate::source::Source;

use super::builder::{dedup_equal_time_knots, validate_knots};
use super::builders::{mta_bus::generate_bus_knots_with_context, mta_subway::MtaSubwayBuilder};
use super::continuity;
use super::geometry::{ShapeGeometry, parse_color};
use super::types::{ComputedTrajectory, Trajectory, TrajectoryConfig, TripSnapshot};

#[derive(Default, Clone, Copy)]
pub struct TrajectoryCalculator;

impl TrajectoryCalculator {
    pub fn new() -> Self {
        Self
    }
}

pub fn compute_trajectory(
    source: Source,
    trip: &TripSnapshot,
    previous: Option<&Trajectory>,
    shape_geom: &ShapeGeometry,
    config: &TrajectoryConfig,
) -> anyhow::Result<ComputedTrajectory> {
    let (generated, live_ctx) = match source {
        Source::MtaSubway => (MtaSubwayBuilder.generate_knots(trip, shape_geom)?, None),
        Source::MtaBus => {
            let (generated, ctx) =
                generate_bus_knots_with_context(source, trip, shape_geom, false)?;
            (generated, Some(ctx))
        }
        Source::NjtBus => {
            let (generated, ctx) = generate_bus_knots_with_context(source, trip, shape_geom, true)?;
            (generated, Some(ctx))
        }
    };
    let t_now = trip.as_of.as_microsecond() as f64 / 1e6;
    let mut knots = generated.knots;
    let gps_fix = if source != Source::MtaSubway {
        super::gps::compensate(
            trip,
            shape_geom,
            source,
            &mut knots,
            previous,
            live_ctx.as_ref(),
        )
    } else {
        None
    };
    knots.sort_by(|a, b| {
        a.t_event
            .total_cmp(&b.t_event)
            .then(a.s_m.total_cmp(&b.s_m))
    });
    let knots = dedup_equal_time_knots(knots);
    validate_knots(&knots)?;
    let mut motion = super::interpolation::bounded_prediction_motion(
        &knots,
        config.max_speed_mps,
        gps_fix.as_ref().map(|_| t_now),
    )?;
    let mut continuity_stats = continuity::ContinuityStats::default();
    if trip.recorded_anchor.is_none()
        && let Some(previous) = previous.filter(|p| p.shape.key == shape_geom.path.key)
    {
        (motion, continuity_stats) = continuity::reconcile(motion, previous, config, t_now);
    }
    continuity_stats.live_anchor_gap_m = generated.stats.live_anchor_gap_m;
    continuity_stats.pre_anchor_knots_dropped = generated.stats.pre_anchor_knots_dropped;
    continuity_stats.backtracking_knots_removed = generated.stats.backtracking_knots_removed;
    super::interpolation::validate_motion(&motion)?;
    let trajectory = Trajectory {
        generated_at: t_now,
        trip_id: trip.trip_id.to_string(),
        route_id: trip.route_id.clone(),
        color: parse_color(&trip.route_color),
        shape: shape_geom.path.clone(),
        motion,
        gps_fix,
    };

    Ok(ComputedTrajectory {
        trajectory,
        continuity_stats,
    })
}
