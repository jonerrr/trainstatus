pub mod alerts;
pub mod catalog;
pub mod samples;
pub mod service;
pub mod shapes;
pub mod trajectories;

pub fn round_e7(value: f64) -> f64 {
    (value * 1e7).round() / 1e7
}

pub fn round_e3(value: f64) -> f64 {
    (value * 1e3).round() / 1e3
}

pub fn round_e2(value: f64) -> f64 {
    (value * 1e2).round() / 1e2
}

pub fn round_e2_f32(value: f32) -> f32 {
    (value * 100.0).round() / 100.0
}

pub fn round_e1_f32(value: f32) -> f32 {
    (value * 10.0).round() / 10.0
}

pub fn is_false(value: &bool) -> bool {
    !*value
}
