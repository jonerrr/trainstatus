use std::sync::OnceLock;

use geo::{Coord, Distance, Euclidean, LineString, Point};
use geozero::{GeomProcessor, GeozeroGeometry, error::Result};
use proj4rs::{Proj, transform::transform};
use serde::{Deserialize, Serialize};

static PROJECTORS_6538: OnceLock<Option<(Proj, Proj)>> = OnceLock::new();

fn cached_projectors_6538() -> Option<&'static (Proj, Proj)> {
    PROJECTORS_6538
        .get_or_init(|| {
            let wgs84 = Proj::from_epsg_code(4326).ok()?;
            let target = Proj::from_epsg_code(6538).ok()?;
            Some((wgs84, target))
        })
        .as_ref()
}

pub fn with_wgs84_projectors<T>(epsg_code: u16, f: impl FnOnce(&Proj, &Proj) -> T) -> Option<T> {
    if epsg_code == 6538 {
        let (from, to) = cached_projectors_6538()?;
        Some(f(from, to))
    } else {
        let from = Proj::from_epsg_code(4326).ok()?;
        let to = Proj::from_epsg_code(epsg_code).ok()?;
        Some(f(&from, &to))
    }
}

pub fn project_wgs84_point_to_epsg(point: &Point<f64>, epsg_code: u16) -> Option<Point<f64>> {
    with_wgs84_projectors(epsg_code, |from, to| {
        project_point_wgs84_to_epsg(point, from, to)
    })?
}

pub fn project_point_wgs84_to_epsg(
    point: &Point<f64>,
    from: &Proj,
    to: &Proj,
) -> Option<Point<f64>> {
    let mut projected = Point::new(point.x().to_radians(), point.y().to_radians());
    transform(from, to, &mut projected).ok()?;
    Some(projected)
}

pub fn project_linestring_wgs84_to_epsg(
    line: &LineString<f64>,
    from: &Proj,
    to: &Proj,
) -> Option<LineString<f64>> {
    let mut coords = Vec::with_capacity(line.0.len());
    for coord in &line.0 {
        let point = Point::new(coord.x, coord.y);
        let projected = project_point_wgs84_to_epsg(&point, from, to)?;
        coords.push(Coord {
            x: projected.x(),
            y: projected.y(),
        });
    }
    Some(LineString::new(coords))
}

pub fn cumulative_distances(line: &LineString<f64>) -> Vec<f64> {
    let coords = &line.0;
    let mut cum = Vec::with_capacity(coords.len());
    cum.push(0.0);
    for i in 1..coords.len() {
        let p1 = Point::new(coords[i - 1].x, coords[i - 1].y);
        let p2 = Point::new(coords[i].x, coords[i].y);
        cum.push(cum[i - 1] + Euclidean.distance(&p1, &p2));
    }
    cum
}

pub fn project_point_onto_line(
    point: &Point<f64>,
    line: &LineString<f64>,
    cum_dist: &[f64],
) -> Option<f64> {
    let coords = &line.0;
    if coords.len() < 2 {
        return None;
    }
    let mut best_dist = f64::INFINITY;
    let mut best_cum_dist = 0.0;
    for i in 0..coords.len() - 1 {
        let a = coords[i];
        let b = coords[i + 1];
        let ax = point.x() - a.x;
        let ay = point.y() - a.y;
        let bx = b.x - a.x;
        let by = b.y - a.y;
        let dot = ax * bx + ay * by;
        let len_sq = bx * bx + by * by;
        let t = if len_sq < 1e-12 {
            0.0
        } else {
            (dot / len_sq).clamp(0.0, 1.0)
        };
        let proj = Coord {
            x: a.x + t * bx,
            y: a.y + t * by,
        };
        let dist = Euclidean.distance(point, &Point::new(proj.x, proj.y));
        if dist < best_dist {
            best_dist = dist;
            let seg_len = cum_dist[i + 1] - cum_dist[i];
            best_cum_dist = cum_dist[i] + t * seg_len;
        }
    }
    best_dist.is_finite().then_some(best_cum_dist)
}

pub fn geom_to_linestring(geom: &Geom) -> Option<LineString<f64>> {
    match &geom.0 {
        geo::Geometry::LineString(ls) => Some(ls.clone()),
        _ => None,
    }
}

pub fn dedup_consecutive_coords(mut coords: Vec<Coord<f64>>) -> Vec<Coord<f64>> {
    coords.dedup();
    coords
}

pub fn projected_linestring_metrics(
    line: &LineString<f64>,
    epsg_code: u16,
) -> Option<(LineString<f64>, Vec<f64>, f64)> {
    let projected_line = with_wgs84_projectors(epsg_code, |from, to| {
        project_linestring_wgs84_to_epsg(line, from, to)
    })??;
    let cum_dist = cumulative_distances(&projected_line);
    let length_m = *cum_dist.last().unwrap_or(&0.0);
    (length_m > 0.0 && length_m.is_finite()).then_some((projected_line, cum_dist, length_m))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Geom(pub geo::Geometry<f64>);

// Implement GeozeroGeometry (delegate to inner)
impl GeozeroGeometry for Geom {
    fn process_geom<P: GeomProcessor>(&self, processor: &mut P) -> Result<()> {
        self.0.process_geom(processor)
    }
    fn dims(&self) -> geozero::CoordDimensions {
        self.0.dims()
    }
    fn srid(&self) -> Option<i32> {
        // should always be 4326 for our use case
        self.0.srid()
    }
}

impl<T> From<T> for Geom
where
    T: Into<geo::Geometry<f64>>,
{
    fn from(x: T) -> Self {
        Geom(x.into())
    }
}

impl Geom {
    /// Cache weight follows decoded allocations, not the compressed representation.
    pub fn allocated_bytes(&self) -> usize {
        std::mem::size_of_val(self) + geometry_heap_bytes(&self.0)
    }
}

fn line_heap_bytes(line: &geo::LineString<f64>) -> usize {
    line.0.capacity() * std::mem::size_of::<geo::Coord<f64>>()
}

fn polygon_heap_bytes(polygon: &geo::Polygon<f64>) -> usize {
    line_heap_bytes(polygon.exterior())
        + polygon.interiors().len() * 2 * std::mem::size_of::<geo::LineString<f64>>()
        + polygon
            .interiors()
            .iter()
            .map(line_heap_bytes)
            .sum::<usize>()
}

fn geometry_heap_bytes(geometry: &geo::Geometry<f64>) -> usize {
    match geometry {
        geo::Geometry::LineString(line) => line_heap_bytes(line),
        geo::Geometry::Polygon(polygon) => polygon_heap_bytes(polygon),
        geo::Geometry::MultiPoint(points) => {
            points.0.capacity() * std::mem::size_of::<geo::Point<f64>>()
        }
        geo::Geometry::MultiLineString(lines) => {
            lines.0.capacity() * std::mem::size_of::<geo::LineString<f64>>()
                + lines.0.iter().map(line_heap_bytes).sum::<usize>()
        }
        geo::Geometry::MultiPolygon(polygons) => {
            polygons.0.capacity() * std::mem::size_of::<geo::Polygon<f64>>()
                + polygons.0.iter().map(polygon_heap_bytes).sum::<usize>()
        }
        geo::Geometry::GeometryCollection(collection) => {
            collection.0.capacity() * std::mem::size_of::<geo::Geometry<f64>>()
                + collection.0.iter().map(geometry_heap_bytes).sum::<usize>()
        }
        geo::Geometry::Point(_)
        | geo::Geometry::Line(_)
        | geo::Geometry::Rect(_)
        | geo::Geometry::Triangle(_) => 0,
    }
}
