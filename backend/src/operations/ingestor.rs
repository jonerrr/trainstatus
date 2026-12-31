use super::{
    cold::ArchiveConfig,
    live::LiveSnapshots,
    owner::OperationsOwner,
    source::CollectedSnapshot,
    types::{
        position::VehicleObservation,
        trip::{StopVisit, TripRun},
    },
};
use crate::network::index::{NetworkIndex, NetworkRevision};
use crate::source::Source;
use crate::storage::store::Storage;
use crate::utils::clock::Clock;
use jiff::Timestamp;
use std::sync::Arc;

#[derive(Debug)]
pub struct ProviderPollRejected(pub &'static str);

impl std::fmt::Display for ProviderPollRejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for ProviderPollRejected {}

#[derive(Clone, Copy, Debug, Default)]
pub struct IngestionChanges {
    pub trips: usize,
    pub stop_times: usize,
    pub positions: usize,
    pub resolved_shapes: usize,
}

/// Exactly the current input entities after commit, including stored values when
/// empty shapes or older positions were ignored. Retained historical rows are not
/// added to this snapshot. The pinned revision also drives trajectory derivation.
pub struct SourceSnapshot {
    pub source: Source,
    pub committed_at: Timestamp,
    pub trips: Vec<TripRun>,
    pub stop_times: Vec<StopVisit>,
    pub positions: Vec<VehicleObservation>,
    pub changes: IngestionChanges,
    pub network_revision: Arc<NetworkRevision>,
}

#[derive(Clone)]
pub struct OperationsIngestor {
    owner: Arc<OperationsOwner>,
    pub live_snapshots: LiveSnapshots,
}

impl OperationsIngestor {
    pub fn new(
        storage: Storage,
        live_snapshots: LiveSnapshots,
        network_index: NetworkIndex,
        clock: Clock,
        archive_config: Option<ArchiveConfig>,
    ) -> anyhow::Result<Self> {
        let owner = OperationsOwner::open(
            storage,
            network_index,
            clock,
            Some(live_snapshots.clone()),
            archive_config,
        )?;
        Ok(Self {
            owner,
            live_snapshots,
        })
    }

    pub fn run_archive_maintenance(&self) -> anyhow::Result<usize> {
        self.owner.run_archive_maintenance()
    }

    pub fn run_archive_maintenance_until(
        &self,
        should_stop: impl Fn() -> bool,
    ) -> anyhow::Result<usize> {
        self.owner.run_archive_maintenance_until(should_stop)
    }

    pub fn history(&self) -> super::history::History {
        super::history::History::from_owner(self.owner.clone())
    }

    pub fn unhealthy_flags(&self) -> Arc<[std::sync::atomic::AtomicBool; Source::ALL.len()]> {
        self.owner.unhealthy_flags()
    }

    pub fn fenced_flags(&self) -> Arc<[std::sync::atomic::AtomicBool; Source::ALL.len()]> {
        self.owner.fenced_flags()
    }

    pub async fn ingest(&self, snapshot: CollectedSnapshot) -> anyhow::Result<Arc<SourceSnapshot>> {
        let source = snapshot.source;
        crate::telemetry::operation(
            source,
            crate::telemetry::Operation::RealtimeIngest,
            self.owner.commit_async(snapshot),
        )
        .await
    }
}
