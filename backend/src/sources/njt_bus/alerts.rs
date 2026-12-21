use super::{NJT_ALERTS_URL, njt_post_future, token_for};
use crate::alerts::{
    gtfs::{GtfsAlertSource, active_periods, collect},
    types::{
        AffectedEntity, AlertCollection, AlertDetails, AlertFormat, AlertSection, AlertTranslation,
    },
};
use crate::feed::{Alert, FeedMessage};
use crate::integrations::gtfs_realtime;
use crate::integrations::provider::Inputs;
use crate::operations::identity::AlertId;
use crate::source::Source;
use crate::sources::AlertsAdapter;
use crate::utils::clock::Clock;
use async_trait::async_trait;
use chrono::{DateTime, Utc};

pub struct NjtBusAlerts;

const ALERTS: &str = "njt_bus_alerts";

#[async_trait]
impl GtfsAlertSource for NjtBusAlerts {
    type Alert = AlertDetails;
    fn source(&self) -> Source {
        Source::NjtBus
    }
    fn collection(&self, alerts: Vec<Self::Alert>) -> AlertCollection {
        AlertCollection::NjtBus(alerts)
    }

    async fn fetch_feeds(&self, inputs: Inputs<'_>) -> anyhow::Result<Vec<FeedMessage>> {
        let token = token_for(inputs).await?;

        gtfs_realtime::fetch_feeds(
            inputs,
            vec![(
                ALERTS,
                njt_post_future(inputs, ALERTS, NJT_ALERTS_URL, token),
            )],
        )
        .await
    }

    fn process_alert(
        &self,
        entity_id: String,
        alert: Alert,
        at: DateTime<Utc>,
    ) -> Option<Self::Alert> {
        // Derive a stable created_at from the first active period start time so repeated
        // runs upsert to the same row on (created_at, original_id, source).
        let first_period_start = alert
            .active_period
            .first()
            .and_then(|ap| ap.start)
            .and_then(|s| DateTime::from_timestamp(s as i64, 0));

        let created_at = first_period_start?;

        let alert_id = AlertId::new(Source::NjtBus, &entity_id, created_at);

        let mut translations = Vec::new();

        // NJT headers contain only the route ID; display the description.
        if let Some(description_text) = &alert.description_text {
            for translation in &description_text.translation {
                translations.push(AlertTranslation {
                    section: AlertSection::Description,
                    format: AlertFormat::Plain,
                    // seems to always be None, but default to "en" just in case
                    language: translation
                        .language
                        .clone()
                        .unwrap_or_else(|| "en".to_string()),
                    text: translation.text.clone(),
                });
            }
        }

        // Only proceed if we have some text to show
        if translations.is_empty() {
            tracing::warn!(
                trainstatus.source = Source::NjtBus.as_str(),
                "NJT Bus alert has no description text translations, skipping"
            );
            return None;
        }

        let active_periods = active_periods(&alert);

        if active_periods.is_empty() {
            return None;
        }

        // TODO: maybe also handle agency_id. from what i've seen its only "NJB"
        let affected_entities: Vec<AffectedEntity> = alert
            .informed_entity
            .iter()
            .filter_map(|entity| {
                let route_id = entity.route_id.clone();
                let stop_id = entity.stop_id.clone();

                // Skip entities with neither route nor stop
                if route_id.is_none() && stop_id.is_none() {
                    return None;
                }

                Some(AffectedEntity {
                    route_id,
                    stop_id,
                    // TODO: maybe set to something other than 0
                    sort_order: 0,
                })
            })
            .collect();

        Some(AlertDetails {
            id: alert_id,
            original_id: entity_id,
            created_at,
            updated_at: at,
            recorded_at: at,
            translations,
            active_periods,
            entities: affected_entities,
        })
    }
}

#[async_trait]
impl AlertsAdapter for NjtBusAlerts {
    fn source(&self) -> Source {
        Source::NjtBus
    }

    async fn collect(
        &self,
        inputs: Inputs<'_>,
        clock: &Clock,
    ) -> anyhow::Result<Option<AlertCollection>> {
        collect(self, inputs, clock).await
    }
}
