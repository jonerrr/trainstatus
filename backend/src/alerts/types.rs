use jiff::Timestamp;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use utoipa::ToSchema;

use crate::source::Source;

/// Stable identifier for one provider alert occurrence within a source.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug, ToSchema)]
#[schema(value_type = String)]
pub struct AlertId([u8; 32]);

impl AlertId {
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    pub fn to_hex(&self) -> String {
        blake3::Hash::from(self.0).to_hex().to_string()
    }

    pub fn new(source: Source, original_id: &str, created_at: Timestamp) -> Self {
        let mut hash = blake3::Hasher::new();
        hash.update(source.as_str().as_bytes());
        hash.update(&(original_id.len() as u64).to_le_bytes());
        hash.update(original_id.as_bytes());
        hash.update(&created_at.as_microsecond().to_le_bytes());
        Self(*hash.finalize().as_bytes())
    }
}

impl std::fmt::Display for AlertId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(blake3::Hash::from(self.0).to_hex().as_str())
    }
}

impl Serialize for AlertId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if serializer.is_human_readable() {
            serializer.serialize_str(blake3::Hash::from(self.0).to_hex().as_str())
        } else {
            serializer.serialize_bytes(&self.0)
        }
    }
}

impl<'de> Deserialize<'de> for AlertId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct DigestVisitor;
        impl serde::de::Visitor<'_> for DigestVisitor {
            type Value = AlertId;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a 32-byte identifier or 64-character hexadecimal string")
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                let hash = blake3::Hash::from_hex(value).map_err(E::custom)?;
                Ok(AlertId(*hash.as_bytes()))
            }

            fn visit_bytes<E: serde::de::Error>(self, value: &[u8]) -> Result<Self::Value, E> {
                value
                    .try_into()
                    .map(AlertId)
                    .map_err(|_| E::invalid_length(value.len(), &self))
            }
        }
        deserializer.deserialize_any(DigestVisitor)
    }
}

/// Provider-independent alert content, including every owned collection.
#[derive(Debug, Clone)]
pub struct AlertDetails {
    pub id: AlertId,
    pub original_id: String,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    pub recorded_at: Timestamp,
    pub translations: Vec<AlertTranslation>,
    pub active_periods: Vec<ActivePeriod>,
    pub entities: Vec<AffectedEntity>,
}

#[derive(Debug, Clone)]
pub struct MtaAlert {
    pub details: AlertDetails,
    pub data: MtaAlertData,
}

/// A source-discriminated collection ties every payload to its source, even when
/// empty. Both MTA sources share a payload; NJT has no MTA attributes.
#[derive(Debug, Clone)]
pub enum AlertCollection {
    MtaSubway(Vec<MtaAlert>),
    MtaBus(Vec<MtaAlert>),
    NjtBus(Vec<AlertDetails>),
}

/// An owner read pairs the common content with its source-discriminated payload.
#[derive(Debug, Clone)]
pub struct Alert {
    pub details: AlertDetails,
    pub data: AlertData,
}

impl std::ops::Deref for Alert {
    type Target = AlertDetails;
    fn deref(&self) -> &AlertDetails {
        &self.details
    }
}

impl AlertCollection {
    pub fn into_alerts(self) -> (Source, Vec<Alert>) {
        match self {
            Self::MtaSubway(alerts) => (
                Source::MtaSubway,
                alerts
                    .into_iter()
                    .map(|a| Alert {
                        details: a.details,
                        data: AlertData::MtaSubway(a.data),
                    })
                    .collect(),
            ),
            Self::MtaBus(alerts) => (
                Source::MtaBus,
                alerts
                    .into_iter()
                    .map(|a| Alert {
                        details: a.details,
                        data: AlertData::MtaBus(a.data),
                    })
                    .collect(),
            ),
            Self::NjtBus(alerts) => (
                Source::NjtBus,
                alerts
                    .into_iter()
                    .map(|a| Alert {
                        details: a,
                        data: AlertData::NjtBus,
                    })
                    .collect(),
            ),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AlertSection {
    Header,
    Description,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AlertFormat {
    Plain,
    Html,
}

/// Alert translations for different content types
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AlertTranslation {
    pub section: AlertSection,
    pub format: AlertFormat,
    pub language: String,
    pub text: String,
}

// used for mta subway and bus
#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct MtaAlertData {
    pub display_before_active: i32,
    pub alert_type: String,
    /// The id of the planned work this alert was cloned from
    pub clone_id: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
#[serde(tag = "source", rename_all = "snake_case")]
pub enum AlertData {
    MtaSubway(MtaAlertData),
    MtaBus(MtaAlertData),
    NjtBus,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActivePeriod {
    pub start_time: Timestamp,
    pub end_time: Option<Timestamp>,
}

/// Feed-presence history for alerts with no provider-declared `active_period` windows.
///
/// Each window is `[first_seen, ended_at)` where `first_seen` is the first successful collection
/// `recorded_at` and `ended_at` (exclusive) is set only when the alert is missing from a later
/// successful membership snapshot for its source. A reappearance after absence starts a new window.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InferredPresenceWindow {
    pub first_seen: Timestamp,
    pub ended_at: Option<Timestamp>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AffectedEntity {
    pub route_id: Option<String>,
    pub stop_id: Option<String>,
    pub sort_order: i32,
}
