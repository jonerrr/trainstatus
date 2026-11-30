use crate::source::Source;
use crate::trajectory::types::TrajectoryShape;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use utoipa::ToSchema;

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct ShapesResponse {
    pub source: Source,
    /// Shapes keyed by content hash; missing keys are omitted.
    pub shapes: BTreeMap<String, EncodedShape>,
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct EncodedShape {
    /// Flat WGS84 coordinates `[lon0, lat0, lon1, lat1, ...]` rounded to 1e-7 degrees.
    pub coords: Vec<f64>,
    /// Cumulative EPSG:6538 distances in meters, parallel to coordinate pairs.
    pub distances_m: Vec<f64>,
}

impl From<&TrajectoryShape> for EncodedShape {
    fn from(shape: &TrajectoryShape) -> Self {
        let mut coords = Vec::with_capacity(shape.positions.len() * 2);
        for [lon, lat] in &shape.positions {
            coords.push(super::round_e7(*lon));
            coords.push(super::round_e7(*lat));
        }
        let distances_m = shape
            .distances_m
            .iter()
            .map(|d| (d * 1e3).round() / 1e3)
            .collect();
        Self {
            coords,
            distances_m,
        }
    }
}
