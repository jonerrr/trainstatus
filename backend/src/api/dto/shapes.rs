use crate::source::Source;
use crate::trajectory::types::TrajectoryShape;
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use utoipa::ToSchema;

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct ShapesResponse {
    pub source: Source,
    /// Shapes keyed by content hash; missing keys are omitted.
    pub shapes: BTreeMap<String, EncodedShape>,
}

/// Delta-encoded quantized shape geometry for compact transfer and fast parsing.
#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct EncodedShape {
    /// Delta-encoded WGS84 coordinates in `1e-7` degree units:
    /// `[lon0, lat0, lon1 - lon0, lat1 - lat0, ...]`.
    pub coords_e7: Vec<i64>,
    /// Delta-encoded cumulative EPSG:6538 distances in millimeters, parallel to coordinate pairs:
    /// `[d0, d1 - d0, d2 - d1, ...]`.
    pub distances_mm: Vec<u64>,
}

impl From<&TrajectoryShape> for EncodedShape {
    fn from(shape: &TrajectoryShape) -> Self {
        let mut coords_e7 = Vec::with_capacity(shape.positions.len() * 2);
        let mut prev_lon = 0_i64;
        let mut prev_lat = 0_i64;
        for &[lon, lat] in &shape.positions {
            let lon_e7 = (lon * 1e7).round() as i64;
            let lat_e7 = (lat * 1e7).round() as i64;
            coords_e7.push(lon_e7 - prev_lon);
            coords_e7.push(lat_e7 - prev_lat);
            prev_lon = lon_e7;
            prev_lat = lat_e7;
        }
        let mut distances_mm = Vec::with_capacity(shape.distances_m.len());
        let mut prev_mm = 0_u64;
        for &d in &shape.distances_m {
            let mm = (d * 1e3).round().max(0.0) as u64;
            let delta = mm.saturating_sub(prev_mm);
            distances_mm.push(delta);
            prev_mm = prev_mm.saturating_add(delta);
        }
        Self {
            coords_e7,
            distances_mm,
        }
    }
}

pub fn encode_shape(shape: &TrajectoryShape) -> anyhow::Result<Bytes> {
    Ok(Bytes::from(serde_json::to_vec(&EncodedShape::from(shape))?))
}

/// Splice cached per-shape JSON blocks into the response envelope without re-decoding.
pub fn encode_shapes_response(
    source: Source,
    shapes: &BTreeMap<String, Bytes>,
) -> anyhow::Result<Bytes> {
    let estimated = 48
        + shapes
            .iter()
            .map(|(k, v)| k.len() + v.len() + 4)
            .sum::<usize>();
    let mut body = Vec::with_capacity(estimated);
    body.extend_from_slice(b"{\"source\":");
    serde_json::to_writer(&mut body, &source)?;
    body.extend_from_slice(b",\"shapes\":{");
    for (idx, (key, block)) in shapes.iter().enumerate() {
        if idx > 0 {
            body.push(b',');
        }
        serde_json::to_writer(&mut body, key)?;
        body.push(b':');
        body.extend_from_slice(block);
    }
    body.extend_from_slice(b"}}");
    Ok(Bytes::from(body))
}
