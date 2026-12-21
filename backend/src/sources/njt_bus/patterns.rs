//! Exact GTFS shape_id -> NJT GIS operating-pattern geometry.
use std::collections::{BTreeMap, HashMap, HashSet};

use anyhow::{Context, ensure};
use geo::{Coord, LineString, Point};
use serde::{Deserialize, Serialize};

use crate::integrations::provider::{Input, Inputs};
use crate::network::index::TripPattern;
use crate::network::types::shape::Shape;
use crate::source::Source;
use crate::trajectory::geometry::build_shape_geometry;
use crate::trajectory::geometry::project_point_onto_line;
use crate::trajectory::geometry::project_wgs84_point_to_epsg;
use crate::utils::normalization::normalize_id;

pub const PATTERN_URL: &str = "https://services6.arcgis.com/M0t0HPE53pFK525U/arcgis/rest/services/Bus_Operating_Patterns_of_NJ_Transit/FeatureServer/7/query";
const PAGE_SIZE: usize = 1000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PatternFeature {
    pub attributes: PatternAttributes,
    pub geometry: Option<PatternGeometry>,
}

impl PatternFeature {
    fn pattern_id(&self) -> Option<String> {
        self.attributes
            .bus_pattern
            .as_deref()
            .map(normalize_id)
            .filter(|id| !id.is_empty())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub struct PatternAttributes {
    pub objectid: u64,
    pub bus_pattern: Option<String>,
    pub route_dir: Option<String>,
    pub line: Option<f64>,
    pub id: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PatternGeometry {
    pub paths: Vec<Vec<[f64; 2]>>,
}

#[derive(Deserialize)]
struct PatternPage {
    #[serde(default)]
    features: Vec<PatternFeature>,
    #[serde(default, rename = "exceededTransferLimit")]
    exceeded_transfer_limit: bool,
    error: Option<serde_json::Value>,
}

fn validate_page(previous: &mut Option<u64>, page: &PatternPage) -> anyhow::Result<()> {
    ensure!(page.error.is_none(), "ArcGIS error: {:?}", page.error);
    ensure!(
        !page.exceeded_transfer_limit || !page.features.is_empty(),
        "ArcGIS pagination made no progress"
    );
    for feature in &page.features {
        ensure!(
            previous.is_none_or(|id| feature.attributes.objectid > id),
            "ArcGIS returned duplicate or unordered object IDs"
        );
        *previous = Some(feature.attributes.objectid);
    }
    Ok(())
}

pub async fn fetch_patterns(inputs: Inputs<'_>) -> anyhow::Result<Vec<PatternFeature>> {
    let mut features = Vec::new();
    fetch_pages(inputs, |page| features.extend(page)).await?;
    Ok(features)
}

async fn fetch_pages(
    inputs: Inputs<'_>,
    mut consume: impl FnMut(Vec<PatternFeature>),
) -> anyhow::Result<()> {
    let client = (!inputs.is_replay())
        .then(|| {
            reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(60))
                .build()
        })
        .transpose()?;
    let mut count = 0;
    let mut previous = None;
    loop {
        let offset = count.to_string();
        let page = inputs
            .json(Input::keyed("operating_patterns", &offset), || {
                client
                    .as_ref()
                    .expect("live ArcGIS request requires a client")
                    .get(PATTERN_URL)
                    .query(&[
                        ("where", "1=1".to_owned()),
                        (
                            "outFields",
                            "OBJECTID,BUS_PATTERN,ROUTE_DIR,LINE,ID".to_owned(),
                        ),
                        ("outSR", "4326".to_owned()),
                        ("f", "json".to_owned()),
                        ("orderByFields", "OBJECTID ASC".to_owned()),
                        ("resultRecordCount", PAGE_SIZE.to_string()),
                        ("resultOffset", offset.clone()),
                    ])
            })
            .await?;
        validate_page(&mut previous, &page)?;
        count += page.features.len();
        consume(page.features);
        if !page.exceeded_transfer_limit {
            break;
        }
    }
    ensure!(count > 0, "ArcGIS returned no NJT operating patterns");
    Ok(())
}

/// Multipart lines may be reordered/reversed only at identical endpoints.
/// A branch or disconnected component is not an animation path.
fn connected_line(geometry: &PatternGeometry) -> anyhow::Result<LineString> {
    let mut parts: Vec<Vec<Coord>> = Vec::new();
    for path in &geometry.paths {
        ensure!(
            path.iter().all(|[x, y]| x.is_finite()
                && y.is_finite()
                && (-180.0..=180.0).contains(x)
                && (-90.0..=90.0).contains(y)),
            "invalid WGS84 coordinates"
        );
        let mut points: Vec<_> = path.iter().map(|[x, y]| Coord { x: *x, y: *y }).collect();
        points.dedup();
        ensure!(points.len() >= 2, "degenerate path");
        parts.push(points);
    }
    ensure!(!parts.is_empty(), "empty geometry");
    let mut line = parts.remove(0);
    while !parts.is_empty() {
        let mut candidates = Vec::new();
        for (index, part) in parts.iter().enumerate() {
            for prepend in [false, true] {
                let end = if prepend { line.first() } else { line.last() };
                if end == part.first() {
                    candidates.push((index, prepend, prepend));
                }
                if end == part.last() {
                    candidates.push((index, prepend, !prepend));
                }
            }
        }
        // TODO: analyze the disconnected multipart geometry since theres ~600 of them.
        // We might be able to salvage some of them
        // Joining either end is fine, but multiple choices at the same endpoint imply a branch.
        ensure!(!candidates.is_empty(), "disconnected multipart geometry");
        for prepend in [false, true] {
            ensure!(
                candidates.iter().filter(|c| c.1 == prepend).count() <= 1,
                "ambiguous multipart branch"
            );
        }
        let (index, prepend, reverse) = candidates[0];
        let mut part = parts.remove(index);
        if reverse {
            part.reverse();
        }
        if prepend {
            part.pop();
            part.extend(line);
            line = part;
        } else {
            line.extend(part.into_iter().skip(1));
        }
    }
    let line = LineString::new(line);
    ensure!(
        build_shape_geometry(&line, 6538).is_some(),
        "zero-length geometry"
    );
    Ok(line)
}

/// Determine travel orientation from ordered raw GTFS stops (before gate collapse).
fn orient_line(
    mut line: LineString,
    trips: &[&gtfs_structures::Trip],
) -> anyhow::Result<LineString> {
    let geometry = build_shape_geometry(&line, 6538).context("invalid projected geometry")?;
    let mut orientations = HashSet::new();
    let mut seen_sequences = HashSet::new();
    for trip in trips {
        let mut stops: Vec<_> = trip.stop_times.iter().collect();
        stops.sort_by_key(|st| st.stop_sequence);
        let ids: Vec<_> = stops.iter().map(|st| st.stop.id.as_str()).collect();
        if !seen_sequences.insert(ids) {
            continue;
        }
        let distances: Vec<_> = stops
            .iter()
            .filter_map(|st| {
                let point = Point::new(st.stop.longitude?, st.stop.latitude?);
                let p = project_wgs84_point_to_epsg(&point, 6538)?;
                project_point_onto_line(&p, &geometry.projected_line, &geometry.cum_dist)
            })
            .collect();
        ensure!(distances.len() >= 2, "insufficient stops for orientation");
        // Small nearest-point jitter is harmless; large reversals indicate an ambiguous loop/branch.
        let forward = distances.windows(2).all(|w| w[1] + 100.0 >= w[0]);
        let backward = distances.windows(2).all(|w| w[0] + 100.0 >= w[1]);
        let net = distances.last().unwrap() - distances[0];
        ensure!(net.abs() > 1.0, "ambiguous stop ordering");
        let reverse = net < 0.0;
        ensure!(
            if reverse { backward } else { forward },
            "backtracking stop ordering"
        );
        orientations.insert(reverse);
    }
    ensure!(orientations.len() == 1, "inconsistent trip orientations");
    if orientations.contains(&true) {
        line.0.reverse();
    }
    Ok(line)
}

pub struct PatternDataset {
    pub shapes: Vec<Shape>,
    pub trips: HashMap<String, TripPattern>,
}

pub fn build_patterns(
    gtfs: &gtfs_structures::Gtfs,
    features: Vec<PatternFeature>,
) -> PatternDataset {
    let mut by_pattern: BTreeMap<String, Vec<PatternFeature>> = BTreeMap::new();
    for feature in features {
        if let Some(id) = feature.pattern_id() {
            by_pattern.entry(id).or_default().push(feature);
        }
    }
    let mut gtfs_patterns: BTreeMap<String, Vec<&gtfs_structures::Trip>> = BTreeMap::new();
    for trip in gtfs.trips.values() {
        if let Some(id) = &trip.shape_id {
            gtfs_patterns
                .entry(normalize_id(id))
                .or_default()
                .push(trip);
        }
    }
    let mut shapes = Vec::new();
    // Retain metadata even for unmatched geometry so realtime trips can still
    // appear in lists when the feed omits route/direction and the dated cache misses.
    let mut trips: HashMap<_, _> = gtfs
        .trips
        .values()
        .map(|trip| {
            (
                trip.id.clone(),
                TripPattern {
                    route_id: normalize_id(&trip.route_id),
                    direction: trip.direction_id.map(|d| d as i16).unwrap_or(0),
                    shape_id: None,
                },
            )
        })
        .collect();
    let mut rejected = 0;
    let mut rejection_reasons: BTreeMap<String, usize> = BTreeMap::new();
    for (id, pattern_trips) in gtfs_patterns {
        let result = (|| -> anyhow::Result<Shape> {
            let features = by_pattern.get(&id).context("pattern absent from ArcGIS")?;
            ensure!(features.len() == 1, "duplicate pattern ID");
            let f = &features[0];
            let direction = match f
                .attributes
                .route_dir
                .as_deref()
                .and_then(|s| s.chars().last())
            {
                Some('O') => 0,
                Some('I') => 1,
                _ => anyhow::bail!("unknown operating direction"),
            };
            ensure!(
                pattern_trips
                    .iter()
                    .all(|t| t.direction_id.is_some_and(|d| d as i16 == direction)),
                "GTFS/ArcGIS direction mismatch"
            );
            let line = connected_line(f.geometry.as_ref().context("missing geometry")?)?;
            let line = orient_line(line, &pattern_trips)?;
            Ok(Shape {
                id: id.clone(),
                source: Source::NjtBus,
                geom: geo::Geometry::LineString(line).into(),
            })
        })();
        match result {
            Ok(shape) => {
                for trip in pattern_trips {
                    trips.insert(
                        trip.id.clone(),
                        TripPattern {
                            route_id: normalize_id(&trip.route_id),
                            direction: trip.direction_id.unwrap() as i16,
                            shape_id: Some(id.clone()),
                        },
                    );
                }
                shapes.push(shape);
            }
            Err(error) => {
                rejected += 1;
                *rejection_reasons.entry(error.to_string()).or_default() += 1;
                tracing::debug!(
                    trainstatus.source = Source::NjtBus.as_str(),
                    pattern = %id,
                    error.message = %format_args!("{error:#}"),
                    "Rejected NJT operating pattern"
                );
            }
        }
    }
    tracing::info!(
        trainstatus.source = Source::NjtBus.as_str(),
        valid_patterns = shapes.len(),
        rejected_patterns = rejected,
        rejection_reasons = ?rejection_reasons,
        matched_trips = trips.values().filter(|trip| trip.shape_id.is_some()).count(),
        unmatched_trips = trips.values().filter(|trip| trip.shape_id.is_none()).count(),
        "NJT pattern matching complete"
    );
    PatternDataset { shapes, trips }
}

#[cfg(test)]
#[path = "tests/patterns.rs"]
mod tests;
