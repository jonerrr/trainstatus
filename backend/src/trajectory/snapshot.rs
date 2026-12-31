use std::sync::Arc;

use super::{
    cache::TrajectoryCache,
    geometry::{ShapeGeometry, shape_key_from_line},
    types::{TrajectoryStop, TripSnapshot, VehicleLocations},
};
use crate::geometry::{
    dedup_consecutive_coords, geom_to_linestring, project_point_wgs84_to_epsg,
    with_wgs84_projectors,
};
use crate::network::index::NetworkRevision;
use crate::operations::types::{
    position::VehicleObservation,
    trip::{StopVisit, TripData, TripRun},
};
use crate::source::Source;
use anyhow::{Context, ensure};
use geo::{Coord, Distance, Euclidean, LineString};
use jiff::Timestamp;

/// A borrowed geometry view can come from a live revision or retained inputs.
pub struct GeometryInputs<'a> {
    pub source: Source,
    pub historical: bool,
    pub route_color: &'a str,
    pub stops: &'a std::collections::HashMap<String, crate::network::index::IndexedStop>,
    pub shapes: &'a crate::network::shape_index::ShapeIndex,
}

fn connected(a: Coord<f64>, b: Coord<f64>) -> bool {
    a == b
}

/// Helium static segment IDs encode a directed station leg (for example 76-75
/// or 254-255). Geometry endpoints at the
/// same station need not coincide, so identity, not a distance cutoff, determines
/// whether consecutive provider segments belong to one ordered path.
fn subway_leg_stations(id: &str) -> Option<(&str, &str)> {
    let provider_id = id.split_once('@').map_or(id, |(provider, _)| provider);
    let (from, to) = provider_id.split_once('-')?;
    (!from.is_empty()
        && !to.is_empty()
        && from.bytes().all(|c| c.is_ascii_digit())
        && to.bytes().all(|c| c.is_ascii_digit()))
    .then_some((from, to))
}

fn append_segment(coords: &mut Vec<Coord<f64>>, segment: Vec<Coord<f64>>) {
    // One shared node is a junction; distinct endpoints preserve real station gaps.
    let shared = coords.last() == segment.first();
    coords.extend(segment.into_iter().skip(usize::from(shared)));
}

/// Feed subway shape IDs are ordered station-to-station segments. Topological
/// chains preserve the provider's geometry order, bridging station junction gaps.
/// Shapes without station identity can only join at exact shared endpoints and
/// are oriented there. Bus IDs refer to one resolved whole-route shape.
fn trip_shape(trip: &TripRun, revision: &GeometryInputs<'_>) -> anyhow::Result<LineString<f64>> {
    ensure!(!trip.shape_ids.is_empty(), "TripRun has no resolved shape");
    if revision.source != Source::MtaSubway {
        ensure!(
            trip.shape_ids.len() == 1,
            "Bus trip must have one resolved whole-route shape"
        );
    }
    let mut segments = trip
        .shape_ids
        .iter()
        .map(|id| {
            let shape = revision.shapes.get(id)?.context("Missing accepted shape")?;
            let line = geom_to_linestring(&shape).context("Shape is not a LineString")?;
            ensure!(
                line.0.len() >= 2 && line.0.iter().all(|c| c.x.is_finite() && c.y.is_finite()),
                "Invalid shape coordinates"
            );
            Ok(line.0)
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    if revision.source == Source::MtaSubway
        && let Some(stations) = trip
            .shape_ids
            .iter()
            .map(|id| subway_leg_stations(id))
            .collect::<Option<Vec<_>>>()
    {
        ensure!(
            stations.windows(2).all(|legs| legs[0].1 == legs[1].0),
            "Disconnected shape topology"
        );
        let mut coords = Vec::new();
        for segment in segments {
            append_segment(&mut coords, segment);
        }
        return Ok(LineString::new(dedup_consecutive_coords(coords)));
    }
    if segments.len() > 1 {
        let first = &segments[0];
        let next = &segments[1];
        if !connected(*first.last().unwrap(), next[0])
            && !connected(*first.last().unwrap(), *next.last().unwrap())
        {
            ensure!(
                connected(first[0], next[0]) || connected(first[0], *next.last().unwrap()),
                "Disconnected shape segments"
            );
            segments[0].reverse();
        }
    }
    let mut coords = segments.remove(0);
    for mut segment in segments {
        let end = *coords.last().unwrap();
        if !connected(end, segment[0]) {
            ensure!(
                connected(end, *segment.last().unwrap()),
                "Disconnected shape segments"
            );
            segment.reverse();
        }
        append_segment(&mut coords, segment);
    }
    Ok(LineString::new(dedup_consecutive_coords(coords)))
}

/// Build inputs entirely from a committed source snapshot and its pinned static
/// revision. Stop projection uses the same meter-based geometry as interpolation.
pub fn snapshot_from_persisted_trip(
    trip: &TripRun,
    stop_times: Vec<StopVisit>,
    positions: Vec<VehicleObservation>,
    revision: &NetworkRevision,
    cache: &TrajectoryCache,
    as_of: Timestamp,
) -> anyhow::Result<(TripSnapshot, Arc<ShapeGeometry>)> {
    let inputs = GeometryInputs {
        source: revision.source,
        historical: false,
        route_color: &revision
            .routes
            .get(&trip.route_id)
            .context("Missing static route")?
            .color,
        stops: &revision.stops,
        shapes: &revision.shapes,
    };
    snapshot_from_geometry(
        trip,
        stop_times,
        VehicleLocations::Live(positions),
        &inputs,
        cache,
        as_of,
    )
}

pub fn snapshot_from_geometry(
    trip: &TripRun,
    mut stop_times: Vec<StopVisit>,
    locations: VehicleLocations,
    revision: &GeometryInputs<'_>,
    cache: &TrajectoryCache,
    as_of: Timestamp,
) -> anyhow::Result<(TripSnapshot, Arc<ShapeGeometry>)> {
    let shape = trip_shape(trip, revision)?;
    let shape_key = shape_key_from_line(&shape);
    let geometry = cache
        .get_shape_geometry(revision.source, &shape_key, &shape)
        .context("Shape projection failed")?;
    ensure!(
        geometry.length_m.is_finite() && geometry.length_m > 0.0,
        "Invalid projected shape length"
    );
    stop_times.sort_by_key(|s| s.stop_sequence);
    let epsg = super::types::source_projected_epsg_code(revision.source);
    let (candidates, ids, stop_records) = with_wgs84_projectors(epsg, |proj_wgs84, proj_target| {
        let mut candidates = Vec::with_capacity(stop_times.len());
        let mut ids = Vec::with_capacity(stop_times.len());
        let mut stop_records = Vec::with_capacity(stop_times.len());
        for stop_time in stop_times {
            ensure!(stop_time.trip_id == trip.id, "Stop belongs to another trip");
            let stop = revision
                .stops
                .get(&stop_time.stop_id)
                .context("Missing static stop")?;
            let geo::Geometry::Point(point) = stop.geom.0 else {
                anyhow::bail!("Stop geometry is not a point");
            };
            ensure!(
                point.x().is_finite() && point.y().is_finite(),
                "Non-finite stop point"
            );
            let projected = project_point_wgs84_to_epsg(&point, proj_wgs84, proj_target)
                .context("Stop projection failed")?;
            if revision.historical {
                ensure!(
                    Euclidean.distance(&projected, &geometry.projected_line) <= 500.0,
                    "Retained stop location is incompatible with the run shape"
                );
            }
            candidates.push(super::geometry::projection_candidates(
                &projected, &geometry,
            ));
            ids.push(stop_time.stop_id.clone());
            stop_records.push((stop_time, &stop.data));
        }
        Ok::<_, anyhow::Error>((candidates, ids, stop_records))
    })
    .context("Stop projector initialization failed")??;
    let distances = super::geometry::ordered_stop_distances(&candidates, &ids);
    let mut stops = Vec::with_capacity(stop_records.len());
    for ((stop_time, stop_data), distance) in stop_records.into_iter().zip(distances) {
        let Some(distance) = distance else {
            continue;
        };
        stops.push(TrajectoryStop {
            stop_id: stop_time.stop_id,
            arrival_unix: stop_time.arrival.as_second() as f64,
            departure_unix: stop_time.departure.as_second() as f64,
            stop_distance_m: distance,
            stop_time_data: stop_time.data,
            stop_data: stop_data.clone(),
        });
    }
    if let VehicleLocations::Live(positions) = &locations {
        for position in positions {
            if let Some(geom) = &position.geom {
                let geo::Geometry::Point(point) = geom.0 else {
                    anyhow::bail!("Position geometry is not a point");
                };
                ensure!(
                    point.x().is_finite() && point.y().is_finite(),
                    "Non-finite position point"
                );
            }
        }
    }
    let consist = match &trip.data {
        TripData::MtaSubway(data) => data
            .consist
            .as_ref()
            .filter(|c| c.car_count > 0 && c.car_length_feet > 0),
        _ => None,
    };
    Ok((
        TripSnapshot {
            started_at: trip.created_at,
            trip_id: trip.id,
            route_id: trip.route_id.clone(),
            route_color: revision.route_color.into(),
            direction: trip.direction,
            shape,
            shape_key,
            shape_length_m: geometry.length_m,
            consist_length_m: consist
                .map(|c| c.car_count as f64 * c.car_length_feet as f64 * 0.3048),
            consist_car_count: consist.map(|c| c.car_count as i16),
            consist_car_length_m: consist.map(|c| c.car_length_feet as f32 * 0.3048),
            stops,
            locations,
            as_of,
        },
        geometry,
    ))
}
