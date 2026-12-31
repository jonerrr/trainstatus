use geo::{LineString, Point};

use crate::geometry::{dedup_consecutive_coords, projected_linestring_metrics};
use crate::utils::color::FALLBACK_ROUTE_COLOR_RGB;

/// Cached projected geometry for a trip shape.
#[derive(Clone)]
pub struct ShapeGeometry {
    pub wgs84_line: LineString<f64>,
    pub projected_line: LineString<f64>,
    pub cum_dist: Vec<f64>,
    pub length_m: f64,
    pub path: std::sync::Arc<super::types::TrajectoryShape>,
}

impl ShapeGeometry {
    pub fn approx_bytes(&self) -> u32 {
        let bytes = size_of::<Self>()
            .saturating_add(self.wgs84_line.0.capacity() * size_of::<geo::Coord<f64>>())
            .saturating_add(self.projected_line.0.capacity() * size_of::<geo::Coord<f64>>())
            .saturating_add(self.cum_dist.capacity() * size_of::<f64>())
            .saturating_add(size_of::<super::types::TrajectoryShape>())
            .saturating_add(self.path.key.capacity())
            .saturating_add(self.path.positions.capacity() * size_of::<[f64; 2]>())
            .saturating_add(self.path.distances_m.capacity() * size_of::<f64>());
        bytes.clamp(1, u32::MAX as usize) as u32
    }
}

pub fn shape_key_from_line(line: &LineString<f64>) -> String {
    let mut hasher = blake3::Hasher::new();
    for c in &line.0 {
        hasher.update(&c.x.to_bits().to_le_bytes());
        hasher.update(&c.y.to_bits().to_le_bytes());
    }
    hasher.finalize().to_hex().to_string()
}

pub fn build_shape_geometry(line: &LineString<f64>, epsg_code: u16) -> Option<ShapeGeometry> {
    let deduped = LineString::new(dedup_consecutive_coords(line.0.clone()));
    let (projected_line, cum_dist, length_m) = projected_linestring_metrics(&deduped, epsg_code)?;
    Some(ShapeGeometry {
        path: std::sync::Arc::new(super::types::TrajectoryShape {
            key: shape_key_from_line(&deduped),
            positions: deduped.0.iter().map(|c| [c.x, c.y]).collect(),
            distances_m: cum_dist.clone(),
        }),
        wgs84_line: deduped,
        projected_line,
        cum_dist,
        length_m,
    })
}

pub fn parse_color(hex: &str) -> [u8; 3] {
    let hex = hex.trim().strip_prefix('#').unwrap_or(hex.trim());
    if hex.len() == 6 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        let r = u8::from_str_radix(&hex[0..2], 16).unwrap_or(FALLBACK_ROUTE_COLOR_RGB[0]);
        let g = u8::from_str_radix(&hex[2..4], 16).unwrap_or(FALLBACK_ROUTE_COLOR_RGB[1]);
        let b = u8::from_str_radix(&hex[4..6], 16).unwrap_or(FALLBACK_ROUTE_COLOR_RGB[2]);
        [r, g, b]
    } else {
        FALLBACK_ROUTE_COLOR_RGB
    }
}

/// All nearby directed projections, deduplicated at shared vertices. Retaining
/// alternatives is essential at loops and parallel legs.
pub fn projection_candidates(point: &Point<f64>, geometry: &ShapeGeometry) -> Vec<(f64, f64)> {
    let mut candidates = Vec::new();
    for (i, pair) in geometry.projected_line.0.windows(2).enumerate() {
        let dx = pair[1].x - pair[0].x;
        let dy = pair[1].y - pair[0].y;
        let len2 = dx * dx + dy * dy;
        if len2 <= 1e-12 {
            continue;
        }
        let u =
            (((point.x() - pair[0].x) * dx + (point.y() - pair[0].y) * dy) / len2).clamp(0.0, 1.0);
        let error = (point.x() - pair[0].x - u * dx).hypot(point.y() - pair[0].y - u * dy);
        if error <= 100.0 {
            candidates.push((
                geometry.cum_dist[i] + u * (geometry.cum_dist[i + 1] - geometry.cum_dist[i]),
                error,
                i,
            ));
        }
    }
    let best = candidates.iter().map(|c| c.1).fold(f64::INFINITY, f64::min);
    candidates.retain(|c| c.1 <= best + 5.0);
    candidates.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut branches: Vec<((f64, f64), usize, f64)> = Vec::new();
    for (distance, error, segment) in candidates {
        if let Some((best, last_segment, last_distance)) = branches.last_mut()
            && segment == *last_segment + 1
            && distance - *last_distance <= 5.0
        {
            if error < best.1 {
                *best = (distance, error);
            }
            *last_segment = segment;
            *last_distance = distance;
        } else {
            branches.push(((distance, error), segment, distance));
        }
    }
    branches.into_iter().map(|(best, _, _)| best).collect()
}

/// Resolve the entire visit chain, allowing equal distances for colocated stops.
/// Chains may skip stops that fit no traversal, so one stray projection cannot
/// erase the rest; only chains placing the most stops count. A projection is
/// published only if all such directed traversals agree.
pub fn ordered_stop_distances(candidates: &[Vec<(f64, f64)>], ids: &[String]) -> Vec<Option<f64>> {
    let active: Vec<_> = candidates
        .iter()
        .enumerate()
        .filter(|(_, c)| !c.is_empty())
        .map(|(i, _)| i)
        .collect();
    let compatible =
        |i: usize, a: f64, j: usize, b: f64| b >= a && (ids[i] != ids[j] || b > a + 1.0);
    // Most stops placed by a chain that ends (forward) or starts (backward) at each candidate.
    let mut forward: Vec<Vec<usize>> = Vec::with_capacity(active.len());
    for (row, &j) in active.iter().enumerate() {
        let counts = candidates[j]
            .iter()
            .map(|cb| {
                1 + (0..row)
                    .flat_map(|prev| {
                        let i = active[prev];
                        candidates[i]
                            .iter()
                            .zip(&forward[prev])
                            .filter(move |(ca, _)| compatible(i, ca.0, j, cb.0))
                            .map(|(_, count)| *count)
                    })
                    .max()
                    .unwrap_or(0)
            })
            .collect();
        forward.push(counts);
    }
    let mut backward: Vec<Vec<usize>> = vec![Vec::new(); active.len()];
    for row in (0..active.len()).rev() {
        let i = active[row];
        backward[row] = candidates[i]
            .iter()
            .map(|ca| {
                1 + (row + 1..active.len())
                    .flat_map(|next| {
                        let j = active[next];
                        candidates[j]
                            .iter()
                            .zip(&backward[next])
                            .filter(move |(cb, _)| compatible(i, ca.0, j, cb.0))
                            .map(|(_, count)| *count)
                    })
                    .max()
                    .unwrap_or(0)
            })
            .collect();
    }
    let best = forward
        .iter()
        .zip(&backward)
        .flat_map(|(f, b)| f.iter().zip(b).map(|(f, b)| f + b - 1))
        .max()
        .unwrap_or(0);
    // Every maximal chain places exactly one stop at each rank, so a stop that
    // alone owns some rank is placed by all of them.
    let mut rank_owner: Vec<Option<Option<usize>>> = vec![None; best + 1];
    for (row, (f, b)) in forward.iter().zip(&backward).enumerate() {
        for (f, b) in f.iter().zip(b) {
            if f + b - 1 == best {
                let owner = &mut rank_owner[*f];
                *owner = match owner {
                    None => Some(Some(row)),
                    Some(Some(existing)) if *existing == row => Some(Some(row)),
                    _ => Some(None),
                };
            }
        }
    }
    let mut out = vec![None; candidates.len()];
    for (row, &index) in active.iter().enumerate() {
        if !rank_owner.contains(&Some(Some(row))) {
            continue;
        }
        let viable: Vec<_> = candidates[index]
            .iter()
            .enumerate()
            .filter(|(i, _)| forward[row][*i] + backward[row][*i] - 1 == best)
            .map(|(_, c)| c.0)
            .collect();
        if let (Some(first), Some(last)) = (viable.first(), viable.last())
            && last - first < 1.0
        {
            out[index] = Some(*first);
        }
    }
    out
}
