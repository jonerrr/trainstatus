use super::super::{
    geometry::ShapeGeometry,
    types::{GeneratedKnots, TripSnapshot},
};
use super::mta_bus::generate_bus_knots_with_context;
use crate::source::Source;

#[derive(Default)]
pub struct NjtBusBuilder;

impl NjtBusBuilder {
    pub fn generate_knots(
        &self,
        trip: &TripSnapshot,
        geometry: &ShapeGeometry,
    ) -> anyhow::Result<GeneratedKnots> {
        Ok(generate_bus_knots_with_context(Source::NjtBus, trip, geometry, true)?.0)
    }
}

#[cfg(test)]
#[path = "tests/njt_bus.rs"]
mod tests;
