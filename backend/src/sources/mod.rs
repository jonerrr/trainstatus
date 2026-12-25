use std::sync::Arc;

use crate::alerts::{gtfs, types::AlertCollection};
use crate::integrations::provider::Inputs;
use crate::network::{dataset::NetworkDataset, index::NetworkRevision};
use crate::operations::source::CollectedSnapshot;
use crate::source::Source;
use crate::utils::clock::Clock;

pub mod mta_bus;
pub mod mta_subway;
pub mod njt_bus;

pub async fn collect_realtime(
    source: Source,
    inputs: Inputs<'_>,
    revision: Arc<NetworkRevision>,
) -> anyhow::Result<CollectedSnapshot> {
    match source {
        Source::MtaSubway => mta_subway::realtime::collect(inputs, revision).await,
        Source::MtaBus => mta_bus::realtime::collect(inputs, revision).await,
        Source::NjtBus => njt_bus::realtime::collect(inputs, revision).await,
    }
}

pub async fn collect_alerts(
    source: Source,
    inputs: Inputs<'_>,
    clock: &Clock,
) -> anyhow::Result<Option<AlertCollection>> {
    match source {
        Source::MtaSubway => {
            gtfs::collect(&mta_subway::alerts::MtaSubwayAlerts, inputs, clock).await
        }
        Source::MtaBus => gtfs::collect(&mta_bus::alerts::MtaBusAlerts, inputs, clock).await,
        Source::NjtBus => gtfs::collect(&njt_bus::alerts::NjtBusAlerts, inputs, clock).await,
    }
}

pub async fn collect_static(
    source: Source,
    inputs: Inputs<'_>,
    clock: &Clock,
) -> anyhow::Result<NetworkDataset> {
    match source {
        Source::MtaSubway => mta_subway::static_data::collect(inputs).await,
        Source::MtaBus => mta_bus::static_data::collect(inputs).await,
        Source::NjtBus => njt_bus::static_data::collect(inputs, clock).await,
    }
}
