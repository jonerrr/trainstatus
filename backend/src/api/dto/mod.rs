use serde::Serialize;
use utoipa::ToSchema;

pub mod alerts;
pub mod catalog;
pub mod samples;
pub mod service;
pub mod shapes;
pub mod trajectories;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
pub enum OccupancyStatus {
    Empty,
    ManySeatsAvailable,
    FewSeatsAvailable,
    StandingRoomOnly,
    CrushedStandingRoomOnly,
    Full,
    NotAcceptingPassengers,
    NoDataAvailable,
    NotBoardable,
}

impl From<crate::operations::types::position::OccupancyStatus> for OccupancyStatus {
    fn from(value: crate::operations::types::position::OccupancyStatus) -> Self {
        match value {
            crate::operations::types::position::OccupancyStatus::Empty => Self::Empty,
            crate::operations::types::position::OccupancyStatus::ManySeatsAvailable => {
                Self::ManySeatsAvailable
            }
            crate::operations::types::position::OccupancyStatus::FewSeatsAvailable => {
                Self::FewSeatsAvailable
            }
            crate::operations::types::position::OccupancyStatus::StandingRoomOnly => {
                Self::StandingRoomOnly
            }
            crate::operations::types::position::OccupancyStatus::CrushedStandingRoomOnly => {
                Self::CrushedStandingRoomOnly
            }
            crate::operations::types::position::OccupancyStatus::Full => Self::Full,
            crate::operations::types::position::OccupancyStatus::NotAcceptingPassengers => {
                Self::NotAcceptingPassengers
            }
            crate::operations::types::position::OccupancyStatus::NoDataAvailable => {
                Self::NoDataAvailable
            }
            crate::operations::types::position::OccupancyStatus::NotBoardable => Self::NotBoardable,
        }
    }
}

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
