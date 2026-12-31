use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::trip::SubwayStopStatus;
use crate::geometry::Geom;
use crate::operations::identity::RunId;

/// Collection and committed observations share the same [`RunId`] links.
/// A report can contain status without coordinates, so it is an observation rather
/// than necessarily a geographic position.
/// Latest accepted report for a vehicle, optionally linked to a run.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct VehicleObservation<I = RunId> {
    pub vehicle_id: String,
    pub trip_id: Option<I>,
    pub stop_id: Option<String>,
    pub updated_at: Timestamp,
    pub data: PositionData,
    pub geom: Option<Geom>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MtaSubwayPositionData {
    pub assigned: bool,
    pub status: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MtaBusPositionData {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bearing: Option<f32>,
    pub passengers: Option<i32>,
    pub capacity: Option<i32>,
    pub status: Option<String>,
    pub phase: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NjtBusPositionData {
    pub occupancy_status: OccupancyStatus,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "source", rename_all = "snake_case")]
pub enum PositionData {
    MtaSubway(MtaSubwayPositionData),
    MtaBus(MtaBusPositionData),
    NjtBus(NjtBusPositionData),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub enum OccupancyStatus {
    #[default]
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
impl OccupancyStatus {
    pub fn from_provider(value: i32) -> Self {
        match value {
            0 => Self::Empty,
            1 => Self::ManySeatsAvailable,
            2 => Self::FewSeatsAvailable,
            3 => Self::StandingRoomOnly,
            4 => Self::CrushedStandingRoomOnly,
            5 => Self::Full,
            6 => Self::NotAcceptingPassengers,
            8 => Self::NotBoardable,
            _ => Self::NoDataAvailable,
        }
    }

    /// Encodes the occupancy variant into a compact byte (`0..=8`).
    pub fn to_u8(self) -> u8 {
        match self {
            Self::Empty => 0,
            Self::ManySeatsAvailable => 1,
            Self::FewSeatsAvailable => 2,
            Self::StandingRoomOnly => 3,
            Self::CrushedStandingRoomOnly => 4,
            Self::Full => 5,
            Self::NotAcceptingPassengers => 6,
            Self::NoDataAvailable => 7,
            Self::NotBoardable => 8,
        }
    }

    /// Decodes a compact byte (`0..=8`) into `OccupancyStatus`.
    pub fn from_u8(value: u8) -> anyhow::Result<Self> {
        match value {
            0 => Ok(Self::Empty),
            1 => Ok(Self::ManySeatsAvailable),
            2 => Ok(Self::FewSeatsAvailable),
            3 => Ok(Self::StandingRoomOnly),
            4 => Ok(Self::CrushedStandingRoomOnly),
            5 => Ok(Self::Full),
            6 => Ok(Self::NotAcceptingPassengers),
            7 => Ok(Self::NoDataAvailable),
            8 => Ok(Self::NotBoardable),
            other => anyhow::bail!("invalid occupancy status code {other}"),
        }
    }
}

/// Historical MTA Bus telemetry retained per observation sample.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MtaBusSampleData {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deviation: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bearing: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub passengers: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capacity: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
}

/// Historical NJT Bus telemetry retained per observation sample.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NjtBusSampleData {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deviation: Option<i32>,
    pub occupancy_status: OccupancyStatus,
}

/// Historical MTA Subway telemetry retained per observation sample.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MtaSubwaySampleData {
    pub assigned: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<SubwayStopStatus>,
}

/// Source-typed historical vehicle telemetry sample payload.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "source", rename_all = "snake_case")]
pub enum SampleData {
    MtaBus(MtaBusSampleData),
    MtaSubway(MtaSubwaySampleData),
    NjtBus(NjtBusSampleData),
}

impl SampleData {
    /// Returns the transit source owning this sample payload.
    pub fn source(&self) -> crate::source::Source {
        match self {
            Self::MtaBus(_) => crate::source::Source::MtaBus,
            Self::MtaSubway(_) => crate::source::Source::MtaSubway,
            Self::NjtBus(_) => crate::source::Source::NjtBus,
        }
    }
}

impl<I> VehicleObservation<I> {
    pub fn with_trip_id<J>(self, trip_id: Option<J>) -> VehicleObservation<J> {
        VehicleObservation {
            vehicle_id: self.vehicle_id,
            trip_id,
            stop_id: self.stop_id,
            updated_at: self.updated_at,
            data: self.data,
            geom: self.geom,
        }
    }
}

impl PositionData {
    /// Source encoded by the payload. Ingestion validates it at the public
    /// collection boundary, where adapters and callers can construct mixed data.
    /// Encoding this relationship in every run/visit/observation type would require
    /// a second set of generic payload types throughout the provider interfaces.
    pub fn source(&self) -> crate::source::Source {
        match self {
            Self::MtaSubway(_) => crate::source::Source::MtaSubway,
            Self::MtaBus(_) => crate::source::Source::MtaBus,
            Self::NjtBus(_) => crate::source::Source::NjtBus,
        }
    }
}
