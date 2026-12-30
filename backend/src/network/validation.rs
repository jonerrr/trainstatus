use crate::network::dataset::NetworkDataset;
use std::collections::{BTreeSet, HashMap, HashSet};

use geo::{CoordsIter, Geometry};
use tracing::{debug, info, warn};

use crate::network::types::route::RouteData;
use crate::network::types::stop::RouteStop;
use crate::source::Source;

#[derive(Debug, Clone)]
pub struct ImportReport {
    pub source: Source,
    pub route_count: usize,
    pub stop_count: usize,
    pub route_stop_count: usize,
    pub shape_count: usize,
    pub duplicate_route_ids: Vec<String>,
    pub duplicate_stop_ids: Vec<String>,
    pub duplicate_shape_ids: Vec<String>,
    pub duplicate_route_stops: Vec<(String, String)>,
    pub missing_route_references: Vec<String>,
    pub missing_stop_references: Vec<String>,
    pub orphaned_stops: Vec<String>,
    pub invalid_geometries: Vec<String>,
    pub missing_shape_references: Vec<String>,
}

impl Default for ImportReport {
    fn default() -> Self {
        Self {
            source: Source::MtaSubway,
            route_count: 0,
            stop_count: 0,
            route_stop_count: 0,
            shape_count: 0,
            duplicate_route_ids: Vec::new(),
            duplicate_stop_ids: Vec::new(),
            duplicate_shape_ids: Vec::new(),
            duplicate_route_stops: Vec::new(),
            missing_route_references: Vec::new(),
            missing_stop_references: Vec::new(),
            orphaned_stops: Vec::new(),
            invalid_geometries: Vec::new(),
            missing_shape_references: Vec::new(),
        }
    }
}

impl NetworkDataset {
    pub fn validate(&self) -> anyhow::Result<ImportReport> {
        let dataset = self;
        let mut report = ImportReport {
            source: dataset.source,
            route_count: dataset.routes.len(),
            stop_count: dataset.stops.len(),
            route_stop_count: dataset.route_stops.len(),
            shape_count: dataset.shapes.len(),
            ..Default::default()
        };

        if dataset.routes.is_empty() {
            anyhow::bail!("static import for {} produced no routes", dataset.source);
        }
        if dataset.stops.is_empty() {
            anyhow::bail!("static import for {} produced no stops", dataset.source);
        }

        report.duplicate_route_ids = duplicate_normalized_ids(
            dataset.routes.iter().map(|route| route.id.as_str()),
            "routes",
        );
        report.duplicate_stop_ids =
            duplicate_normalized_ids(dataset.stops.iter().map(|stop| stop.id.as_str()), "stops");
        report.duplicate_shape_ids = dataset
            .shapes
            .iter()
            .fold(
                (HashSet::new(), BTreeSet::new()),
                |(mut seen, mut dupes), shape| {
                    if !seen.insert(shape.id.as_str()) {
                        dupes.insert(format!("shapes:{}", shape.id));
                    }
                    (seen, dupes)
                },
            )
            .1
            .into_iter()
            .collect();
        // TODO: should we be uppercasing here? we shouldnt be doing normalization here
        let route_ids = dataset
            .routes
            .iter()
            .map(|route| route.id.to_uppercase())
            .collect::<HashSet<_>>();
        let stop_ids = dataset
            .stops
            .iter()
            .map(|stop| stop.id.to_uppercase())
            .collect::<HashSet<_>>();
        let shape_ids = dataset
            .shapes
            .iter()
            .map(|shape| shape.id.as_str())
            .collect::<HashSet<_>>();

        report.missing_route_references =
            missing_route_references(&dataset.route_stops, &route_ids);
        report.missing_stop_references = missing_stop_references(&dataset.route_stops, &stop_ids);
        report.orphaned_stops = orphaned_stops(&stop_ids, &dataset.route_stops);
        report.invalid_geometries = invalid_geometries(dataset);
        report.missing_shape_references = missing_shape_references(dataset, &shape_ids);

        // Check the same keys that persistence writes, including case folding.
        // Providers must collapse directional entries before returning a dataset.
        let mut seen = HashSet::new();
        report.duplicate_route_stops = dataset
            .route_stops
            .iter()
            .map(|rs| (rs.route_id.to_uppercase(), rs.stop_id.to_uppercase()))
            .filter(|key| !seen.insert(key.clone()))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();

        let mut errors = Vec::new();
        if !report.duplicate_route_stops.is_empty() {
            errors.push(format!(
                "duplicate route-stop memberships after normalization: {:?}",
                report.duplicate_route_stops
            ));
        }
        if !report.duplicate_route_ids.is_empty() {
            errors.push(format!(
                "duplicate route ids after normalization: {:?}",
                report.duplicate_route_ids
            ));
        }
        if !report.duplicate_stop_ids.is_empty() {
            errors.push(format!(
                "duplicate stop ids after normalization: {:?}",
                report.duplicate_stop_ids
            ));
        }
        if !report.duplicate_shape_ids.is_empty() {
            errors.push(format!(
                "duplicate shape ids after normalization: {:?}",
                report.duplicate_shape_ids
            ));
        }
        if !report.missing_route_references.is_empty() {
            errors.push(format!(
                "route_stops reference missing routes: {:?}",
                report.missing_route_references
            ));
        }
        if !report.missing_stop_references.is_empty() {
            errors.push(format!(
                "route_stops reference missing stops: {:?}",
                report.missing_stop_references
            ));
        }
        if !report.invalid_geometries.is_empty() {
            errors.push(format!(
                "invalid geometries: {:?}",
                report.invalid_geometries
            ));
        }
        if !errors.is_empty() {
            anyhow::bail!(
                "static import validation failed for {}: {}",
                dataset.source,
                errors.join("; ")
            );
        }

        Ok(report)
    }
}

impl ImportReport {
    pub fn log_summary(&self) {
        info!(
            {
                trainstatus.source = self.source.as_str(),
                routes = self.route_count,
                stops = self.stop_count,
                route_stops = self.route_stop_count,
                shapes = self.shape_count,
            },
            "Validated static import"
        );

        if !self.orphaned_stops.is_empty() {
            debug!(
                {
                    trainstatus.source = self.source.as_str(),
                    orphaned_stop_count = self.orphaned_stops.len(),
                },
                "Static import contains orphaned stops"
            );
        }

        if !self.missing_shape_references.is_empty() {
            warn!(
                {
                    trainstatus.source = self.source.as_str(),
                    missing_shape_reference_count = self.missing_shape_references.len(),
                },
                "Static import contains route shape references without matching shape rows"
            );
        }
    }
}

fn duplicate_normalized_ids<'a>(
    ids: impl Iterator<Item = &'a str>,
    label: &'static str,
) -> Vec<String> {
    let mut counts = HashMap::<String, usize>::new();
    for id in ids {
        *counts.entry(id.to_uppercase()).or_default() += 1;
    }

    let duplicates = counts
        .into_iter()
        .filter_map(|(id, count)| (count > 1).then_some(id))
        .collect::<Vec<_>>();

    if !duplicates.is_empty() {
        warn!(
            label,
            duplicate_count = duplicates.len(),
            "Duplicate static ids"
        );
    }

    duplicates
}

fn missing_route_references(route_stops: &[RouteStop], route_ids: &HashSet<String>) -> Vec<String> {
    route_stops
        .iter()
        .filter_map(|rs| {
            let route_id = rs.route_id.to_uppercase();
            (!route_ids.contains(&route_id)).then_some(route_id)
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn missing_stop_references(route_stops: &[RouteStop], stop_ids: &HashSet<String>) -> Vec<String> {
    route_stops
        .iter()
        .filter_map(|rs| {
            let stop_id = rs.stop_id.to_uppercase();
            (!stop_ids.contains(&stop_id)).then_some(stop_id)
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn orphaned_stops(stop_ids: &HashSet<String>, route_stops: &[RouteStop]) -> Vec<String> {
    let referenced = route_stops
        .iter()
        .map(|rs| rs.stop_id.to_uppercase())
        .collect::<HashSet<_>>();

    stop_ids
        .difference(&referenced)
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn invalid_geometries(dataset: &NetworkDataset) -> Vec<String> {
    let mut invalid = Vec::new();

    for stop in &dataset.stops {
        if !is_valid_geometry(&stop.geom.0) {
            invalid.push(format!("stop:{}", stop.id));
        }
    }

    for shape in &dataset.shapes {
        if !is_valid_geometry(&shape.geom.0) {
            invalid.push(format!("shape:{}", shape.id));
        }
    }

    invalid
}

fn is_valid_coord(x: f64, y: f64) -> bool {
    x.is_finite() && y.is_finite() && (-180.0..=180.0).contains(&x) && (-90.0..=90.0).contains(&y)
}

fn is_valid_linestring(line: &geo::LineString<f64>) -> bool {
    line.coords_count() >= 2
        && line
            .coords_iter()
            .all(|coord| is_valid_coord(coord.x, coord.y))
}

fn is_valid_geometry(geometry: &Geometry<f64>) -> bool {
    match geometry {
        Geometry::Point(point) => is_valid_coord(point.x(), point.y()),
        Geometry::LineString(line) => is_valid_linestring(line),
        Geometry::MultiLineString(lines) => {
            !lines.0.is_empty() && lines.0.iter().all(is_valid_linestring)
        }
        other => other
            .coords_iter()
            .all(|coord| is_valid_coord(coord.x, coord.y)),
    }
}

fn missing_shape_references(dataset: &NetworkDataset, shape_ids: &HashSet<&str>) -> Vec<String> {
    dataset
        .routes
        .iter()
        .flat_map(|route| {
            let ids = match &route.data {
                // Only MTA bus publishes route-level shape candidates for trajectory
                // resolution. Subway/NJT bind shapes on the trip alone.
                RouteData::MtaBus(data) => &data.shape_ids,
                _ => return Vec::new(),
            };
            ids.iter()
                .filter_map(|id| {
                    (!shape_ids.contains(id.as_str()))
                        .then_some(format!("route:{} shape:{}", route.id, id))
                })
                .collect::<Vec<_>>()
        })
        .collect()
}
