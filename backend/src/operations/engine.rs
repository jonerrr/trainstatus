use std::{future::Future, sync::Arc};

use tokio::{sync::watch, time::sleep};
use tracing::{Span, error, info, warn};

use super::{
    ingestor::{OperationsIngestor, ProviderPollRejected, SourceSnapshot},
    owner::StaticReferenceMissing,
    source::{CollectedSnapshot, RealtimeSource},
};
use crate::integrations::provider::Inputs;
use crate::network::{controller::NetworkController, index::NetworkRevision};
use crate::recording::{
    format::{FailureStage, StreamKind},
    runtime::CaptureRuntime,
};
use crate::source::Source;
use crate::telemetry::{Operation, metrics::metrics, operation, operation_error_type};
use crate::trajectory::{service::TrajectoryService, types::HotSnapshot};

/// Each source collects and commits independently of its newest-value trajectory
/// worker. A busy worker retains its current generation and only the latest
/// pending generation; no snapshot queue or separate trajectory timer is needed.
#[derive(Clone)]
pub struct RealtimeEngine {
    ingestor: OperationsIngestor,
    static_controller: NetworkController,
    trajectories: TrajectoryService,
    capture: CaptureRuntime,
}

impl RealtimeEngine {
    pub fn new(
        ingestor: OperationsIngestor,
        static_controller: NetworkController,
        trajectories: TrajectoryService,
        capture: CaptureRuntime,
    ) -> Self {
        Self {
            ingestor,
            static_controller,
            trajectories,
            capture,
        }
    }

    pub async fn run(
        &self,
        sources: Vec<Arc<dyn RealtimeSource>>,
        stop: watch::Receiver<bool>,
    ) -> Vec<tokio::task::JoinHandle<()>> {
        let mut workers = Vec::new();
        for adapter in sources {
            let source = adapter.source();
            let rx = self.ingestor.live_snapshots.subscribe(source);
            let deriver = self.trajectories.clone();
            workers.push(tokio::spawn(trajectory_worker(
                source,
                rx,
                self.trajectories.clone(),
                move |snapshot| {
                    let deriver = deriver.clone();
                    async move { deriver.derive(snapshot).await }
                },
            )));
            workers.push(tokio::spawn(
                self.clone().collect_source(adapter, stop.clone()),
            ));
        }
        workers
    }

    pub async fn collect_source(
        self,
        source: Arc<dyn RealtimeSource>,
        mut stop: watch::Receiver<bool>,
    ) {
        loop {
            tokio::select! {
                biased;
                _ = stop.wait_for(|stop| *stop) => return,
                _ = self.collect_once(source.as_ref()) => {}
            }
            tokio::select! {
                biased;
                _ = stop.wait_for(|stop| *stop) => return,
                _ = sleep(Source::REALTIME_INTERVAL) => {}
            }
        }
    }

    pub async fn collect_once(
        &self,
        source: &dyn RealtimeSource,
    ) -> anyhow::Result<Arc<SourceSnapshot>> {
        let source_id = source.source();
        operation(source_id, Operation::RealtimePoll, async {
            let result = self.collect_once_body(source, source_id).await;
            if let Err(error) = &result {
                error!(
                    name = "trainstatus.realtime.failed",
                    error.message = %format_args!("{error:#}"),
                    error.type = %operation_error_type(error),
                    "realtime poll failed"
                );
            }
            result
        })
        .await
    }

    async fn collect_once_body(
        &self,
        source: &dyn RealtimeSource,
        source_id: Source,
    ) -> anyhow::Result<Arc<SourceSnapshot>> {
        self.static_controller.ensure_updated(source_id).await?;
        let revision = self
            .static_controller
            .network_index()
            .get(source_id)
            .ok_or_else(|| anyhow::anyhow!("Network unavailable"))?;
        let handle =
            self.capture
                .begin_attempt(source_id, StreamKind::Realtime, Some(revision.revision_id));
        let mut snapshot = match collect_snapshot(source, handle.inputs(), revision.clone()).await {
            Ok(snapshot) => snapshot,
            Err(error) => {
                handle.finish_err(None);
                return Err(error);
            }
        };
        snapshot.network_revision = Some(revision);
        let (result, handle) = match self.ingestor.ingest(snapshot.clone()).await {
            Err(error) if error.is::<StaticReferenceMissing>() => {
                let recovery = handle.finish_static_recovery_initial();
                warn!(
                    name = "trainstatus.realtime.static_recovery",
                    "missing static data; forcing static import before retry"
                );
                if let Some(metrics) = metrics() {
                    metrics.static_recovery.add(1, metrics.attrs(source_id));
                }
                self.static_controller.force_update(source_id).await?;
                let revision = self
                    .static_controller
                    .network_index()
                    .get(source_id)
                    .ok_or_else(|| anyhow::anyhow!("Network unavailable after refresh"))?;
                let retry_handle =
                    self.capture
                        .begin_retry_attempt(source_id, revision.revision_id, recovery);
                let snapshot = match snapshot.renormalize.as_ref() {
                    Some(normalize) => match normalize(revision) {
                        Ok(snapshot) => snapshot,
                        Err(error) => {
                            retry_handle.finish_err(Some(FailureStage::Normalize));
                            return Err(error);
                        }
                    },
                    None => CollectedSnapshot {
                        network_revision: Some(revision),
                        ..snapshot
                    },
                };
                (self.ingestor.ingest(snapshot).await, retry_handle)
            }
            result => (result, handle),
        };
        match &result {
            Ok(committed) => {
                handle.finish_success(committed.trips.is_empty() && committed.positions.is_empty())
            }
            Err(error) => {
                let stage =
                    if error.is::<StaticReferenceMissing>() || error.is::<ProviderPollRejected>() {
                        FailureStage::Validate
                    } else {
                        FailureStage::Persist
                    };
                handle.finish_err(Some(stage));
            }
        }
        result
    }
}

pub async fn collect_snapshot(
    source: &dyn RealtimeSource,
    inputs: Inputs<'_>,
    revision: Arc<NetworkRevision>,
) -> anyhow::Result<CollectedSnapshot> {
    operation(
        source.source(),
        Operation::RealtimeCollect,
        source.collect(inputs, revision),
    )
    .await
}

/// The closure is the derivation operation, not an adapter abstraction. Keeping
/// scheduling independent from CPU work permits deterministic paused-time tests.
pub async fn trajectory_worker<F, Fut>(
    source: Source,
    mut rx: watch::Receiver<Option<Arc<SourceSnapshot>>>,
    trajectories: TrajectoryService,
    derive: F,
) where
    F: Fn(Arc<SourceSnapshot>) -> Fut,
    Fut: Future<Output = anyhow::Result<HotSnapshot>>,
{
    while rx.changed().await.is_ok() {
        let snapshot = { rx.borrow_and_update().clone() };
        let Some(snapshot) = snapshot else {
            continue;
        };
        let committed_at = snapshot.committed_at.timestamp_micros();
        let _ = operation(source, Operation::TrajectoryRefresh, async {
            Span::current().record("trainstatus.snapshot.committed_at", committed_at);
            match derive(snapshot).await {
                Ok(hot) => {
                    trajectories.publish_live(source, hot).await;
                    info!(
                        name = "trainstatus.trajectory.completed",
                        "trajectory refresh completed"
                    );
                    Ok(())
                }
                Err(error) => {
                    error!(
                        name = "trainstatus.trajectory.failed",
                        error.message = %format_args!("{error:#}"),
                        error.type = %operation_error_type(&error),
                        "trajectory refresh failed"
                    );
                    Err(error)
                }
            }
        })
        .await;
    }
}
