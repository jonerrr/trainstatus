pub mod alerts;
pub mod catalog;
pub mod samples;
pub mod service;
pub mod shapes;
pub mod trajectories;

pub fn round_e7(value: f64) -> f64 {
    (value * 1e7).round() / 1e7
}
