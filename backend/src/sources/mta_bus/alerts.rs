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

pub struct MtaBusAlerts;

const ALERTS: &str = "mta_bus_alerts";
const ALERTS_URL: &str =
    "https://api-endpoint.mta.info/Dataservice/mtagtfsfeeds/camsys%2Fbus-alerts";

#[async_trait]
impl GtfsAlertSource for MtaBusAlerts {
    type Alert = MtaAlert;
    fn source(&self) -> Source {
        Source::MtaBus
    }
    fn collection(&self, alerts: Vec<Self::Alert>) -> AlertCollection {
        AlertCollection::MtaBus(alerts)
    }

    async fn fetch_feeds(&self, inputs: Inputs<'_>) -> anyhow::Result<Vec<FeedMessage>> {
        gtfs_realtime::fetch_feeds(
            inputs,
            vec![(ALERTS, gtfs_realtime::get_bytes(inputs, ALERTS, ALERTS_URL))],
        )
        .await
    }

    fn parse_route_id(&self, route_id: String) -> Option<String> {
        // X80 causes foreign key constraint errors
        // See: https://groups.google.com/g/mtadeveloperresources/c/ZFnhNRrTlr8/m/K8oNzFrBAgAJ
        if route_id == "X80" {
            None
        } else {
            Some(route_id)
        }
    }

    fn parse_stop_id(&self, stop_id: String) -> Option<String> {
        // Bus stops use their ID as-is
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
impl AlertsAdapter for MtaBusAlerts {
    fn source(&self) -> Source {
        Source::MtaBus
    }

    async fn collect(
        &self,
        inputs: Inputs<'_>,
        clock: &Clock,
    ) -> anyhow::Result<Option<AlertCollection>> {
        collect(self, inputs, clock).await
    }
}
