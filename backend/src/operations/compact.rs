//! Compact persistence encoding for source payloads.

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::types::position::{
    MtaBusSampleData, MtaSubwaySampleData, NjtBusSampleData, OccupancyStatus,
};
use super::types::trip::{
    BusStopTimeData, MtaSubwayStopTimeData, StopScheduleRelationship, SubwayStopStatus,
};

pub trait Compact: Sized {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error>;
    fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error>;
}

pub fn serialize<T: Compact, S: Serializer>(value: &T, serializer: S) -> Result<S::Ok, S::Error> {
    Compact::serialize(value, serializer)
}

pub fn deserialize<'de, T: Compact, D: Deserializer<'de>>(deserializer: D) -> Result<T, D::Error> {
    T::deserialize(deserializer)
}

impl Compact for MtaBusSampleData {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        Serialize::serialize(self, serializer)
    }
    fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Deserialize::deserialize(deserializer)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "NjtBusSampleData")]
struct NjtSample {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    deviation: Option<i32>,
    #[serde(with = "occupancy")]
    occupancy_status: OccupancyStatus,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "MtaSubwaySampleData")]
struct SubwaySample {
    assigned: bool,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "optional_status"
    )]
    status: Option<SubwayStopStatus>,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "MtaSubwayStopTimeData")]
struct SubwayVisit {
    #[serde(with = "status")]
    status: SubwayStopStatus,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    platform_edges: Vec<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "BusStopTimeData", transparent)]
struct BusVisit {
    #[serde(with = "relationship")]
    schedule_relationship: StopScheduleRelationship,
}

macro_rules! compact_remote {
    ($ty:ty, $remote:ident) => {
        impl Compact for $ty {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                $remote::serialize(self, serializer)
            }
            fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                $remote::deserialize(deserializer)
            }
        }
    };
}
compact_remote!(NjtBusSampleData, NjtSample);
compact_remote!(MtaSubwaySampleData, SubwaySample);
compact_remote!(MtaSubwayStopTimeData, SubwayVisit);
compact_remote!(BusStopTimeData, BusVisit);

mod occupancy {
    use super::OccupancyStatus;
    use serde::{Deserialize, Deserializer, Serializer};
    pub fn serialize<S: Serializer>(
        value: &OccupancyStatus,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_u8(value.to_u8())
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<OccupancyStatus, D::Error> {
        OccupancyStatus::from_u8(u8::deserialize(deserializer)?).map_err(serde::de::Error::custom)
    }
}

mod relationship {
    use super::StopScheduleRelationship;
    use serde::{Deserialize, Deserializer, Serializer};
    pub fn serialize<S: Serializer>(
        value: &StopScheduleRelationship,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_u8(value.to_u8())
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<StopScheduleRelationship, D::Error> {
        StopScheduleRelationship::from_u8(u8::deserialize(deserializer)?)
            .map_err(serde::de::Error::custom)
    }
}

mod status {
    use super::SubwayStopStatus;
    use serde::{Deserializer, Serializer};
    pub fn serialize<S: Serializer>(
        value: &SubwayStopStatus,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match value.to_code() {
            Ok(code) => serializer.serialize_u8(code),
            Err(other) => serializer.serialize_str(other),
        }
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<SubwayStopStatus, D::Error> {
        struct Visitor;
        impl serde::de::Visitor<'_> for Visitor {
            type Value = SubwayStopStatus;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a subway status code or string")
            }
            fn visit_u64<E: serde::de::Error>(self, value: u64) -> Result<Self::Value, E> {
                let code = u8::try_from(value).map_err(E::custom)?;
                SubwayStopStatus::from_code(code).map_err(E::custom)
            }
            fn visit_i64<E: serde::de::Error>(self, value: i64) -> Result<Self::Value, E> {
                let code = u8::try_from(value).map_err(E::custom)?;
                SubwayStopStatus::from_code(code).map_err(E::custom)
            }
            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Ok(SubwayStopStatus::from_provider(value))
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

mod optional_status {
    use super::SubwayStopStatus;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    #[derive(Serialize, Deserialize)]
    struct Encoded(#[serde(with = "super::status")] SubwayStopStatus);
    pub fn serialize<S: Serializer>(
        value: &Option<SubwayStopStatus>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        value
            .as_ref()
            .map(|v| Encoded(v.clone()))
            .serialize(serializer)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<SubwayStopStatus>, D::Error> {
        Option::<Encoded>::deserialize(deserializer).map(|value| value.map(|v| v.0))
    }
}

#[cfg(test)]
#[path = "tests/compact.rs"]
mod tests;
