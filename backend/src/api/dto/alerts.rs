use crate::alerts::types::{Alert, AlertData, AlertFormat, AlertId, AlertSection};
use crate::source::Source;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct AlertsResponse {
    pub source: Source,
    /// Requested historical time in Unix seconds. Absent for live reads.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub at: Option<i64>,
    pub alerts: Vec<ApiAlert>,
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct AlertText {
    pub text: String,
    /// True when `text` contains HTML markup rather than plain text. Omitted when false.
    #[serde(default, skip_serializing_if = "super::is_false")]
    pub html: bool,
}

/// Flattened alert representation for passenger display.
#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct ApiAlert {
    pub id: AlertId,
    /// Provider-supplied alert category when available.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alert_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub header: Option<AlertText>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<AlertText>,
    /// Unix timestamp in seconds.
    pub updated_at: i64,
    /// Unix timestamp in seconds. Absent without declared periods or while any period has no end.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_time: Option<i64>,
    /// Entities affected by alert, ordered by ascending `sort_order`.
    pub entities: Vec<ApiAlertEntity>,
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct ApiAlertEntity {
    /// Affected route ID
    #[schema(example = "A")]
    pub route_id: String,
    /// The priority of the alert for the entity in ascending order
    pub sort_order: i32,
    /// Affected stop ID
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_id: Option<String>,
}

fn select_text(alert: &Alert, section: AlertSection) -> Option<AlertText> {
    alert
        .translations
        .iter()
        .filter(|t| t.section == section)
        .min_by_key(|t| (t.language != "en", t.format != AlertFormat::Html))
        .map(|t| AlertText {
            text: t.text.clone(),
            html: t.format == AlertFormat::Html,
        })
}

impl From<&Alert> for ApiAlert {
    fn from(alert: &Alert) -> Self {
        let mut entities: Vec<_> = alert
            .entities
            .iter()
            .filter_map(|entity| {
                Some(ApiAlertEntity {
                    route_id: entity.route_id.clone()?,
                    sort_order: entity.sort_order,
                    stop_id: entity.stop_id.clone(),
                })
            })
            .collect();
        entities.sort_by_key(|entity| entity.sort_order);
        let alert_type = match &alert.data {
            AlertData::MtaSubway(data) | AlertData::MtaBus(data) if !data.alert_type.is_empty() => {
                Some(data.alert_type.clone())
            }
            _ => None,
        };
        Self {
            id: alert.id,
            alert_type,
            header: select_text(alert, AlertSection::Header),
            description: select_text(alert, AlertSection::Description),
            updated_at: alert.updated_at.as_second(),
            end_time: if alert.active_periods.iter().any(|p| p.end_time.is_none()) {
                None
            } else {
                alert
                    .active_periods
                    .iter()
                    .filter_map(|p| p.end_time)
                    .max()
                    .map(|end| end.as_second())
            },
            entities,
        }
    }
}
