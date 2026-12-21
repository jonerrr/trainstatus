use crate::alerts::{
    gtfs::{GtfsAlertSource, collect, mta_alert},
    types::{AlertCollection, MtaAlert},
};
use crate::feed::{Alert, FeedMessage};
use crate::integrations::gtfs_realtime;
use crate::integrations::provider::Inputs;
use crate::source::Source;
use crate::sources::AlertsAdapter;
use crate::utils::clock::Clock;
use async_trait::async_trait;

// TODO: get alerts from helium api since this doesn't have the right stop ids
// OR switch back to use gtfs stop id for everything
pub struct MtaSubwayAlerts;

const ALERTS: &str = "mta_subway_alerts";
const ALERTS_URL: &str =
    "https://api-endpoint.mta.info/Dataservice/mtagtfsfeeds/camsys%2Fsubway-alerts";

#[async_trait]
impl GtfsAlertSource for MtaSubwayAlerts {
    type Alert = MtaAlert;
    fn source(&self) -> Source {
        Source::MtaSubway
    }
    fn collection(&self, alerts: Vec<Self::Alert>) -> AlertCollection {
        AlertCollection::MtaSubway(alerts)
    }

    async fn fetch_feeds(&self, inputs: Inputs<'_>) -> anyhow::Result<Vec<FeedMessage>> {
        gtfs_realtime::fetch_feeds(
            inputs,
            vec![(ALERTS, gtfs_realtime::get_bytes(inputs, ALERTS, ALERTS_URL))],
        )
        .await
    }

    fn parse_route_id(&self, route_id: String) -> Option<String> {
        // Convert SIR express ("SS") to "SI"
        if route_id == "SS" {
            Some("SI".to_string())
        } else {
            Some(route_id)
        }
    }

    fn parse_stop_id(&self, stop_id: String) -> Option<String> {
        // Subway stop IDs - remove trailing N/S direction indicator
        let mut stop_id = stop_id;
        if stop_id.ends_with('N') || stop_id.ends_with('S') {
            stop_id.pop();
        }

        Some(stop_id)
    }

    fn process_alert(
        &self,
        entity_id: String,
        alert: Alert,
        at: chrono::DateTime<chrono::Utc>,
    ) -> Option<Self::Alert> {
        mta_alert(self, entity_id, alert, at)
    }
}

#[async_trait]
impl AlertsAdapter for MtaSubwayAlerts {
    fn source(&self) -> Source {
        Source::MtaSubway
    }

    async fn collect(
        &self,
        inputs: Inputs<'_>,
        clock: &Clock,
    ) -> anyhow::Result<Option<AlertCollection>> {
        collect(self, inputs, clock).await
    }
}
