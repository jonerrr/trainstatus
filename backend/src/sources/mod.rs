use crate::alerts::store::Alerts;
use crate::integrations::provider::Inputs;
use crate::network::dataset::NetworkDataset;
use crate::source::Source;
use crate::utils::clock::Clock;
use async_trait::async_trait;

pub mod mta_bus;
pub mod mta_subway;
pub mod njt_bus;

#[async_trait]
pub trait AlertsAdapter: Send + Sync {
    fn source(&self) -> Source;

    async fn run(&self, alerts_store: &Alerts, clock: &Clock) -> anyhow::Result<()>;
}

#[async_trait]
pub trait StaticAdapter: Send + Sync {
    fn source(&self) -> Source;

    async fn collect(&self, inputs: Inputs<'_>, clock: &Clock) -> anyhow::Result<NetworkDataset>;
}
