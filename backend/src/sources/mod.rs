use std::sync::Arc;

use crate::alerts::types::AlertCollection;
use crate::integrations::provider::Inputs;
use crate::network::dataset::NetworkDataset;
use crate::operations::source::RealtimeSource;
use crate::source::Source;
use crate::utils::clock::Clock;
use async_trait::async_trait;

pub mod mta_bus;
pub mod mta_subway;
pub mod njt_bus;

#[async_trait]
pub trait AlertsAdapter: Send + Sync {
    fn source(&self) -> Source;

    async fn collect(
        &self,
        inputs: Inputs<'_>,
        clock: &Clock,
    ) -> anyhow::Result<Option<AlertCollection>>;
}

#[async_trait]
pub trait StaticAdapter: Send + Sync {
    fn source(&self) -> Source;

    async fn collect(&self, inputs: Inputs<'_>, clock: &Clock) -> anyhow::Result<NetworkDataset>;
}

pub fn realtime_adapter(source: Source) -> Arc<dyn RealtimeSource> {
    match source {
        Source::MtaSubway => Arc::new(mta_subway::realtime::MtaSubwayRealtime),
        Source::MtaBus => Arc::new(mta_bus::realtime::MtaBusRealtime),
        Source::NjtBus => Arc::new(njt_bus::realtime::NjtBusRealtime),
    }
}

pub fn alerts_adapter(source: Source) -> Arc<dyn AlertsAdapter> {
    match source {
        Source::MtaSubway => Arc::new(mta_subway::alerts::MtaSubwayAlerts),
        Source::MtaBus => Arc::new(mta_bus::alerts::MtaBusAlerts),
        Source::NjtBus => Arc::new(njt_bus::alerts::NjtBusAlerts),
    }
}

pub fn static_adapter(source: Source) -> Arc<dyn StaticAdapter> {
    match source {
        Source::MtaSubway => Arc::new(mta_subway::static_data::MtaSubwayStatic),
        Source::MtaBus => Arc::new(mta_bus::static_data::MtaBusStatic),
        Source::NjtBus => Arc::new(njt_bus::static_data::NjtBusStatic),
    }
}

pub fn all_realtime() -> Vec<Arc<dyn RealtimeSource>> {
    Source::ALL.into_iter().map(realtime_adapter).collect()
}

pub fn all_alerts() -> Vec<Arc<dyn AlertsAdapter>> {
    Source::ALL.into_iter().map(alerts_adapter).collect()
}

pub fn all_static() -> Vec<Arc<dyn StaticAdapter>> {
    Source::ALL.into_iter().map(static_adapter).collect()
}
