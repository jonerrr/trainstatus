use super::types::{Trajectory, TripRender, TripSnapshot};
use crate::source::Source;
use std::sync::Arc;

const DEFAULT_SUBWAY_CAR_LENGTH_M: f32 = 18.288;
const DEFAULT_BUS_LENGTH_M: f32 = 12.0;

#[derive(Clone, Copy)]
pub struct SourceRenderConfig {
    pub expand_consists: bool,
    pub default_length_m: f32,
}

pub fn source_render_config(source: Source) -> SourceRenderConfig {
    match source {
        Source::MtaSubway => SourceRenderConfig {
            expand_consists: true,
            default_length_m: DEFAULT_SUBWAY_CAR_LENGTH_M,
        },
        _ => SourceRenderConfig {
            expand_consists: false,
            default_length_m: DEFAULT_BUS_LENGTH_M,
        },
    }
}

pub fn build_trip_render(
    source: Source,
    trip: &TripSnapshot,
    trajectory: &Trajectory,
) -> TripRender {
    let config = source_render_config(source);
    let expanded = config.expand_consists
        && trip.consist_car_count.is_some_and(|n| n > 0)
        && trip.consist_car_length_m.is_some();
    let unit_count = if expanded {
        u16::try_from(trip.consist_car_count.unwrap()).unwrap_or(1)
    } else {
        0
    };
    let length_m = trip
        .consist_car_length_m
        .or_else(|| trip.consist_length_m.map(|l| l as f32))
        .unwrap_or(config.default_length_m);
    TripRender {
        trip_id: trip.trip_id.to_string(),
        route_id: trip.route_id.clone(),
        color: trajectory.color,
        unit_count,
        length_m,
        trajectory: Arc::new(trajectory.clone()),
    }
}
