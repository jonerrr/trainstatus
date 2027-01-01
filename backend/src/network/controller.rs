use super::{
    dataset::NetworkDataset,
    index::NetworkIndex,
    store::{Network, StaticValidationFailed},
};
use crate::config::ProviderConfig;
use crate::recording::{
    format::{FailureStage, StreamKind},
    runtime::{AttemptHandle, CaptureRuntime},
};
use crate::source::Source;
use crate::telemetry::{Operation, operation, operation_error_type};
use crate::utils::clock::Clock;
use futures::future::BoxFuture;
use std::{collections::HashMap, sync::Arc};
use tokio::sync::{mpsc, oneshot, watch};
use tracing::{error, info};
use uuid::Uuid;

pub type StaticCollectFn = Arc<
    dyn for<'a> Fn(&'a AttemptHandle, &'a Clock) -> BoxFuture<'a, anyhow::Result<NetworkDataset>>
        + Send
        + Sync,
>;

type ResponseSender = oneshot::Sender<anyhow::Result<()>>;

/// A command sent to the static engine
pub enum UpdateRequest {
    /// Ensure data is up to date, returns immediately if no update needed
    EnsureUpdated { respond_to: ResponseSender },
    /// Force an import regardless of staleness (e.g., after a missing static reference)
    ForceUpdate { respond_to: ResponseSender },
    /// Best-effort refresh triggered by capture startup; must not block or fail `EnsureUpdated`
    /// while a fresh restored revision already exists.
    RefreshForCapture { respond_to: ResponseSender },
}

type WorkerList = Vec<(Source, tokio::task::JoinHandle<()>)>;

/// The controller injected into Realtime/API state
#[derive(Clone)]
pub struct NetworkController {
    senders: Arc<HashMap<Source, mpsc::Sender<UpdateRequest>>>,
    network_index: NetworkIndex,
    workers: Arc<std::sync::Mutex<WorkerList>>,
}

impl NetworkController {
    pub fn shutdown(&self) {
        let workers = self.workers.lock().unwrap();
        for (_, worker) in workers.iter() {
            worker.abort();
        }
    }

    pub fn exited_worker(&self) -> Option<Source> {
        let workers = self.workers.lock().unwrap();
        workers
            .iter()
            .find_map(|(source, worker)| worker.is_finished().then_some(*source))
    }

    pub async fn join(&self, timeout: std::time::Duration) {
        let mut workers = std::mem::take(&mut *self.workers.lock().unwrap());
        let join = async {
            for (_, worker) in &mut workers {
                let _ = worker.await;
            }
        };
        if tokio::time::timeout(timeout, join).await.is_err() {
            for (_, worker) in &workers {
                worker.abort();
            }
        }
    }

    pub fn network_index(&self) -> NetworkIndex {
        self.network_index.clone()
    }

    /// Ensures static data is up to date. Returns immediately if no update is needed,
    /// or waits for an ongoing/new update to complete if data is stale.
    pub async fn ensure_updated(&self, source: Source) -> anyhow::Result<()> {
        self.send_request(source, |tx| UpdateRequest::EnsureUpdated { respond_to: tx })
            .await
    }

    /// Forces a re-import of static data regardless of staleness.
    pub async fn force_update(&self, source: Source) -> anyhow::Result<()> {
        self.send_request(source, |tx| UpdateRequest::ForceUpdate { respond_to: tx })
            .await
    }

    /// Requests a capture-initiated background refresh that does not gate fresh live polls.
    pub async fn request_capture_refresh(&self, source: Source) -> anyhow::Result<()> {
        self.send_request(source, |tx| UpdateRequest::RefreshForCapture {
            respond_to: tx,
        })
        .await
    }

    async fn send_request(
        &self,
        source: Source,
        make_req: impl FnOnce(ResponseSender) -> UpdateRequest,
    ) -> anyhow::Result<()> {
        let sender = self
            .senders
            .get(&source)
            .ok_or_else(|| anyhow::anyhow!("No static adapter found for {:?}", source))?;

        let (tx, rx) = oneshot::channel();

        sender
            .send(make_req(tx))
            .await
            .map_err(|_| anyhow::anyhow!("Static engine receiver dropped"))?;

        rx.await?
    }
}

pub async fn run(
    network: &Network,
    clock: &Clock,
    capture: &CaptureRuntime,
    providers: Arc<ProviderConfig>,
    stop: watch::Receiver<bool>,
) -> NetworkController {
    let collectors = Source::ALL
        .into_iter()
        .map(|source| {
            let providers = providers.clone();
            let collect: StaticCollectFn = Arc::new(move |handle, clock| {
                let providers = providers.clone();
                Box::pin(async move {
                    crate::sources::collect_static(source, handle.inputs(&providers), clock).await
                })
            });
            (source, collect)
        })
        .collect();
    run_with_collectors(network, collectors, clock, capture, stop).await
}

pub async fn run_with_collectors(
    network: &Network,
    collectors: Vec<(Source, StaticCollectFn)>,
    clock: &Clock,
    capture: &CaptureRuntime,
    stop: watch::Receiver<bool>,
) -> NetworkController {
    let network_index = network.network_index();
    let mut senders = HashMap::new();
    let mut tasks = Vec::new();

    for (source, collect) in collectors {
        let (tx, rx) = mpsc::channel::<UpdateRequest>(100);
        senders.insert(source, tx);

        let network = network.clone();
        let clock = clock.clone();
        let capture = capture.clone();
        let stop = stop.clone();

        tasks.push((
            source,
            tokio::spawn(async move {
                run_source_handler(network, source, collect, rx, clock, capture, stop).await;
            }),
        ));
    }

    NetworkController {
        senders: Arc::new(senders),
        network_index,
        workers: Arc::new(std::sync::Mutex::new(tasks)),
    }
}

async fn import_with_capture(
    source: Source,
    collect: &StaticCollectFn,
    network: &Network,
    clock: &Clock,
    capture: &CaptureRuntime,
) -> anyhow::Result<()> {
    let handle = capture.begin_attempt(source, StreamKind::Static, None);
    let dataset = match collect(&handle, clock).await {
        Ok(dataset) => dataset,
        Err(error) => {
            handle.finish_err(None);
            return Err(error);
        }
    };
    if dataset.source != source {
        handle.finish_err(Some(FailureStage::Validate));
        anyhow::bail!("Static adapter returned another source");
    }
    let expanded_at = dataset.schedule_expanded_at;
    let revision_id = Uuid::now_v7();
    network
        .persist_revision(dataset, revision_id, None, move |result| match result {
            Ok(imported_at) => handle.finish_static_success(
                revision_id,
                imported_at,
                expanded_at.unwrap_or(imported_at),
            ),
            Err(error) => handle.finish_err(Some(if error.is::<StaticValidationFailed>() {
                FailureStage::Validate
            } else {
                FailureStage::Persist
            })),
        })
        .await
}

async fn run_source_handler(
    network: Network,
    source: Source,
    collect: StaticCollectFn,
    mut rx: mpsc::Receiver<UpdateRequest>,
    clock: Clock,
    capture: CaptureRuntime,
    mut stop: watch::Receiver<bool>,
) {
    let refresh_interval = source.static_refresh_interval();
    let mut pending_waiters: Vec<ResponseSender> = Vec::new();
    let mut followup_force_waiters: Vec<ResponseSender> = Vec::new();
    let mut imports = tokio::task::JoinSet::new();
    let mut active_capture_only = false;
    let mut in_flight_forced = false;
    let spawn_import = |imports: &mut tokio::task::JoinSet<anyhow::Result<()>>,
                        network: &Network,
                        collect: &StaticCollectFn,
                        clock: &Clock,
                        capture: &CaptureRuntime| {
        let network = network.clone();
        let collect = collect.clone();
        let clock = clock.clone();
        let capture = capture.clone();
        imports.spawn(async move {
            operation(source, Operation::StaticImport, async move {
                let result =
                    import_with_capture(source, &collect, &network, &clock, &capture).await;
                match &result {
                    Ok(()) => info!(
                        name: "trainstatus.static.completed",
                        "static import completed"
                    ),
                    Err(error) => error!(
                        name: "trainstatus.static.failed",
                        {
                            error.message = %format_args!("{error:#}"),
                            error.type = %operation_error_type(error),
                        },
                        "static import failed"
                    ),
                }
                result
            })
            .await
        });
    };
    loop {
        let stop_future = async {
            let _ = stop.wait_for(|v| *v).await;
        };
        tokio::select! {
            _ = stop_future => {
                // Drain any in-flight import so persist_revision finishes cleanly before
                // shutdown tears down CaptureRuntime; NetworkController::join enforces timeout.
                while imports.join_next().await.is_some() {}
                break;
            }
            Some(result) = imports.join_next(), if !imports.is_empty() => {
                active_capture_only = false;
                in_flight_forced = false;
                let result = result.unwrap_or_else(|error| Err(error.into()));
                for waiter in pending_waiters.drain(..) {
                    let response = result.as_ref().map(|_| ()).map_err(|error| anyhow::anyhow!("{error:#}"));
                    let _ = waiter.send(response);
                }
                if !followup_force_waiters.is_empty() {
                    if let Err(error) = network.ensure_publication_certain() {
                        for waiter in followup_force_waiters.drain(..) {
                            let _ = waiter.send(Err(anyhow::anyhow!("{error:#}")));
                        }
                    } else {
                        pending_waiters.append(&mut followup_force_waiters);
                        in_flight_forced = true;
                        spawn_import(&mut imports, &network, &collect, &clock, &capture);
                    }
                }
            }
            request = rx.recv() => {
                let Some(request) = request else { break };
                let (waiter, force, capture_only) = match request {
                    UpdateRequest::EnsureUpdated { respond_to } => (respond_to, false, false),
                    UpdateRequest::ForceUpdate { respond_to } => (respond_to, true, false),
                    UpdateRequest::RefreshForCapture { respond_to } => (respond_to, true, true),
                };
                if let Err(error) = network.ensure_publication_certain() {
                    let _ = waiter.send(Err(error));
                    continue;
                }
                if !imports.is_empty() {
                    if force && !capture_only && !in_flight_forced {
                        followup_force_waiters.push(waiter);
                        continue;
                    }
                    if !force && active_capture_only {
                        match network.needs_import(source, refresh_interval).await {
                            Ok(false) => { let _ = waiter.send(Ok(())); continue; }
                            Err(error) => { let _ = waiter.send(Err(error)); continue; }
                            Ok(true) => {}
                        }
                    }
                    if !capture_only {
                        active_capture_only = false;
                    }
                    pending_waiters.push(waiter);
                    continue;
                }
                if !force {
                    match network.needs_import(source, refresh_interval).await {
                        Ok(false) => { let _ = waiter.send(Ok(())); continue; }
                        Err(error) => { let _ = waiter.send(Err(error)); continue; }
                        Ok(true) => {}
                    }
                }
                active_capture_only = capture_only;
                in_flight_forced = force && !capture_only;
                pending_waiters.push(waiter);
                while let Ok(request) = rx.try_recv() {
                    match request {
                        UpdateRequest::EnsureUpdated { respond_to } => {
                            if active_capture_only {
                                match network.needs_import(source, refresh_interval).await {
                                    Ok(false) => { let _ = respond_to.send(Ok(())); }
                                    Err(error) => { let _ = respond_to.send(Err(error)); }
                                    Ok(true) => {
                                        active_capture_only = false;
                                        pending_waiters.push(respond_to);
                                    }
                                }
                            } else {
                                active_capture_only = false;
                                pending_waiters.push(respond_to);
                            }
                        }
                        UpdateRequest::ForceUpdate { respond_to } => {
                            active_capture_only = false;
                            in_flight_forced = true;
                            pending_waiters.push(respond_to);
                        }
                        UpdateRequest::RefreshForCapture { respond_to } => {
                            pending_waiters.push(respond_to);
                        }
                    }
                }
                spawn_import(&mut imports, &network, &collect, &clock, &capture);
            }
        }
    }
}

#[cfg(test)]
#[path = "tests/controller.rs"]
mod tests;
