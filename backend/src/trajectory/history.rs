use std::collections::HashMap;
use std::sync::Arc;

use jiff::Timestamp;

use super::{
    cache::TrajectoryCache,
    geometry::ShapeGeometry,
    snapshot::{GeometryInputs, snapshot_from_geometry},
    types::{TripSnapshot, VehicleLocations},
};
use crate::operations::history::RetainedTrajectories;
use crate::source::Source;

/// Load retained inputs for the same snapshot builder and trajectory calculator
/// used by live derivation. History supplies GPS anchors instead of current status.
pub fn historical_inputs(
    retained: RetainedTrajectories,
    cache: &TrajectoryCache,
    source: Source,
    at: Timestamp,
) -> Vec<(TripSnapshot, Arc<ShapeGeometry>)> {
    let Some(network) = retained.network else {
        return vec![];
    };
    let mut visits: HashMap<_, Vec<_>> = HashMap::new();
    for visit in retained.service.stop_times {
        visits.entry(visit.trip_id).or_default().push(visit);
    }
    let mut anchors = retained.anchors;
    let mut inputs = Vec::new();
    for trip in retained.service.trips {
        let Some(color) = network.routes.get(&trip.route_id) else {
            continue;
        };
        let geometry = GeometryInputs {
            source,
            route_color: color,
            stops: &network.stops,
            shapes: &network.shapes,
        };
        match snapshot_from_geometry(
            &trip,
            visits.remove(&trip.id).unwrap_or_default(),
            VehicleLocations::Historical(anchors.remove(&trip.id)),
            &geometry,
            cache,
            at,
        ) {
            Ok((input, shape_geom)) => {
                inputs.push((input, shape_geom));
            }
            Err(error) => {
                tracing::debug!(
                    {
                        trainstatus.source = source.as_str(),
                        trainstatus.trip.id = %trip.id,
                        error.message = %format_args!("{error:#}"),
                    },
                    "Skipping invalid historical trajectory input"
                );
            }
        }
    }
    inputs
}
