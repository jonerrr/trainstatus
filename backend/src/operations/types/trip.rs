use anyhow::bail;
use chrono::{DateTime, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Utc};
use chrono_tz::America::New_York;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use tracing::warn;
use utoipa::ToSchema;

use crate::operations::identity::RunId;

#[derive(Clone, Serialize, PartialEq, Debug, Deserialize)]
pub struct TripRun<I = RunId> {
    pub id: I,
    /// Original trip identifier from the data source
    pub original_id: String,
    pub vehicle_id: String,
    pub route_id: String,
    pub shape_ids: Vec<String>,
    /// For the MTA subway, 1 is northbound, 3 is southbound.
    /// For the MTA buses, the direction is 0 or 1, but it corresponds to which stops the bus serves, not cardinality. You can determine this by looking at the `RouteStop` data for the stops the trip serves.
    pub direction: i16,
    /// Provider run start, including its service-date offset. Never the polling time.
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    /// Eastern service date assigned on first acceptance; drives archive head placement.
    pub partition_date: NaiveDate,
    pub data: TripData,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Debug, ToSchema)]
pub struct Consist {
    pub car_count: i32,
    pub car_length_feet: i32,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Debug, ToSchema)]
pub struct ConsistCar {
    pub number: String,
    #[serde(rename = "type")]
    pub car_type: Option<String>,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Debug, ToSchema)]
pub struct MtaSubwayTripData {
    pub consist: Option<Consist>,
    pub consist_cars: Vec<ConsistCar>,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Debug, ToSchema)]
pub struct MtaBusData {
    /// Deviation from the schedule in seconds.
    /// A negative value means the bus is ahead of schedule and a positive value means the bus is behind schedule.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deviation: Option<i32>,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Debug, ToSchema)]
pub struct NjtBusData {
    /// Deviation from the schedule in seconds.
    /// A negative value means the bus is ahead of schedule and a positive value means the bus is behind schedule.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deviation: Option<i32>,
    pub headsign: String,
}

/// TripRun data changes based on the `Source`
#[derive(Clone, Serialize, Deserialize, PartialEq, Debug, ToSchema)]
#[serde(tag = "source", rename_all = "snake_case")]
pub enum TripData {
    MtaBus(MtaBusData),
    MtaSubway(MtaSubwayTripData),
    NjtBus(NjtBusData),
}

impl<I> TripRun<I> {
    // when daylight savings time changes, this will error so we need to handle that
    // im not sure if its correct to choose earliest time or latest time
    pub fn created_at(start_date: NaiveDate, start_time: NaiveTime) -> Option<DateTime<Utc>> {
        let local_time = NaiveDateTime::new(start_date, start_time);

        let dt = match New_York.from_local_datetime(&local_time) {
            chrono::LocalResult::Single(dt) => dt,
            chrono::LocalResult::Ambiguous(dt1, _dt2) => dt1, // Choose the earliest time
            chrono::LocalResult::None => {
                warn!(
                    "Failed to convert local time to datetime: {} {}",
                    start_date, start_time
                );
                return None;
            }
        }
        .with_timezone(&Utc);

        Some(dt)
    }
}

#[derive(Debug, PartialEq, Clone, Serialize, Deserialize, Hash, Eq)]
pub struct StopVisit<I = RunId> {
    pub trip_id: I,
    /// Visit order within the trip. Provider GTFS-RT `stop_sequence` when present,
    /// otherwise recovered from a unique scheduled occurrence. A repeated stop
    /// is a separate visit.
    pub stop_sequence: i32,
    pub stop_id: String,
    pub arrival: DateTime<Utc>,
    pub departure: DateTime<Utc>,
    /// Feed timestamp when this stop visit was last seen in the provider update.
    pub updated_at: DateTime<Utc>,
    pub data: StopTimeData,
}

/// Stop-level status reported by MTA Helium subway feeds.
#[derive(Debug, PartialEq, Eq, Hash, Clone)]
pub enum SubwayStopStatus {
    EnRoute,
    Arriving,
    AtStation,
    Departed,
    PresumedDeparted,
    Other(String),
}

impl SubwayStopStatus {
    /// Normalizes a provider stop-status string into a compact enum variant.
    pub fn from_provider(raw: &str) -> Self {
        match raw {
            "EN_ROUTE" => Self::EnRoute,
            "ARRIVING" => Self::Arriving,
            "AT_STATION" | "AT_STOP" => Self::AtStation,
            "DEPARTED" => Self::Departed,
            "PRESUMED_DEPARTED" => Self::PresumedDeparted,
            _ => Self::Other(raw.to_owned()),
        }
    }

    /// Returns the provider status string representation.
    pub fn as_str(&self) -> &str {
        match self {
            Self::EnRoute => "EN_ROUTE",
            Self::Arriving => "ARRIVING",
            Self::AtStation => "AT_STATION",
            Self::Departed => "DEPARTED",
            Self::PresumedDeparted => "PRESUMED_DEPARTED",
            Self::Other(other) => other.as_str(),
        }
    }

    /// Returns the compact byte code for known variants, or the raw string for `Other`.
    pub fn to_code(&self) -> Result<u8, &str> {
        match self {
            Self::EnRoute => Ok(0),
            Self::Arriving => Ok(1),
            Self::AtStation => Ok(2),
            Self::Departed => Ok(3),
            Self::PresumedDeparted => Ok(4),
            Self::Other(other) => Err(other.as_str()),
        }
    }

    /// Decodes a compact byte code into a known `SubwayStopStatus` variant.
    pub fn from_code(code: u8) -> anyhow::Result<Self> {
        match code {
            0 => Ok(Self::EnRoute),
            1 => Ok(Self::Arriving),
            2 => Ok(Self::AtStation),
            3 => Ok(Self::Departed),
            4 => Ok(Self::PresumedDeparted),
            other => bail!("invalid subway stop status code {other}"),
        }
    }
}

impl Serialize for SubwayStopStatus {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for SubwayStopStatus {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer).map(|value| SubwayStopStatus::from_provider(&value))
    }
}

/// GTFS-Realtime `StopTimeUpdate.ScheduleRelationship`.
#[derive(Debug, Default, PartialEq, Eq, Hash, Clone, Copy, Serialize, Deserialize, ToSchema)]
#[repr(u8)]
pub enum StopScheduleRelationship {
    #[default]
    Scheduled = 0,
    Skipped = 1,
    NoData = 2,
    Unscheduled = 3,
}

impl StopScheduleRelationship {
    /// Normalizes a GTFS-RT `StopTimeUpdate.schedule_relationship` integer.
    pub fn from_provider(value: Option<i32>) -> Self {
        match value {
            Some(1) => Self::Skipped,
            Some(2) => Self::NoData,
            Some(3) => Self::Unscheduled,
            _ => Self::Scheduled,
        }
    }

    /// Returns the compact discriminant byte (`0..=3`).
    pub fn to_u8(self) -> u8 {
        self as u8
    }

    /// Decodes a compact discriminant byte (`0..=3`).
    pub fn from_u8(value: u8) -> anyhow::Result<Self> {
        match value {
            0 => Ok(Self::Scheduled),
            1 => Ok(Self::Skipped),
            2 => Ok(Self::NoData),
            3 => Ok(Self::Unscheduled),
            other => bail!("invalid stop schedule relationship code {other}"),
        }
    }
}

/// Bus stop-time metadata represented by its schedule relationship.
#[derive(Debug, Default, PartialEq, Eq, Hash, Clone, Copy, Serialize, Deserialize)]
#[serde(transparent)]
pub struct BusStopTimeData {
    pub schedule_relationship: StopScheduleRelationship,
}

#[derive(Debug, PartialEq, Clone, Serialize, Deserialize, Hash, Eq)]
pub struct MtaSubwayStopTimeData {
    pub status: SubwayStopStatus,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub platform_edges: Vec<String>,
}

#[derive(Debug, PartialEq, Clone, Serialize, Deserialize, Hash, Eq)]
#[serde(tag = "source", rename_all = "snake_case")]
pub enum StopTimeData {
    MtaSubway(MtaSubwayStopTimeData),
    MtaBus(BusStopTimeData),
    NjtBus(BusStopTimeData),
}

impl<I> TripRun<I> {
    pub fn with_id<J>(self, id: J) -> TripRun<J> {
        TripRun {
            id,
            original_id: self.original_id,
            vehicle_id: self.vehicle_id,
            route_id: self.route_id,
            shape_ids: self.shape_ids,
            direction: self.direction,
            created_at: self.created_at,
            updated_at: self.updated_at,
            partition_date: self.partition_date,
            data: self.data,
        }
    }
}

impl<I> StopVisit<I> {
    pub fn with_trip_id<J>(self, trip_id: J) -> StopVisit<J> {
        StopVisit {
            trip_id,
            stop_sequence: self.stop_sequence,
            stop_id: self.stop_id,
            arrival: self.arrival,
            departure: self.departure,
            updated_at: self.updated_at,
            data: self.data,
        }
    }
}

impl TripData {
    pub fn source(&self) -> crate::source::Source {
        match self {
            Self::MtaSubway(_) => crate::source::Source::MtaSubway,
            Self::MtaBus(_) => crate::source::Source::MtaBus,
            Self::NjtBus(_) => crate::source::Source::NjtBus,
        }
    }
}

impl StopTimeData {
    pub fn source(&self) -> crate::source::Source {
        match self {
            Self::MtaSubway(_) => crate::source::Source::MtaSubway,
            Self::MtaBus(_) => crate::source::Source::MtaBus,
            Self::NjtBus(_) => crate::source::Source::NjtBus,
        }
    }
}
