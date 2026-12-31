use crate::operations::engine::RealtimeEngine;
use crate::operations::ingestor::OperationsIngestor;
use crate::operations::live::LiveSnapshots;
use crate::recording::runtime::CaptureRuntime;
use crate::storage::store::Storage;
use crate::utils::clock::Clock;
use crate::{AppState, alerts, network};
use anyhow::Context;
use axum::{
    body::Body,
    error_handling::HandleError,
    response::{IntoResponse, Response},
    routing::get,
};
use bytes::Bytes;
use http::{StatusCode, header};
use std::{
    convert::Infallible,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tower::{BoxError, Layer, ServiceBuilder, buffer::BufferLayer, limit::RateLimitLayer};
use tower_http::{
    compression::CompressionLayer, normalize_path::NormalizePathLayer, timeout::TimeoutLayer,
};
use utoipa::OpenApi;
use utoipa_axum::router::OpenApiRouter;
use utoipa_scalar::{Scalar, Servable};

/// Production HTTP assembly, shared by the binary and wire verification.
pub fn http_service(
    state: AppState,
    api_prefix: &str,
) -> impl tower::Service<
    axum::extract::Request,
    Response = Response,
    Error = Infallible,
    Future: Send + 'static,
> + Clone
+ Send
+ 'static {
    let api_v1_prefix = crate::config::prefixed_path(api_prefix, "v1");
    let map_prefix = crate::config::prefixed_path(api_prefix, "map");
    let docs_path = crate::config::prefixed_path(api_prefix, "docs");
    let openapi_path = crate::config::prefixed_path(api_prefix, "openapi.json");
    let map_assets = state.map_assets.clone();
    let (router, api) = OpenApiRouter::with_openapi(crate::api::ApiDoc::openapi())
        .nest(&api_v1_prefix, crate::api::router(state.clone()))
        .split_for_parts();
    let openapi_json = Bytes::from(serde_json::to_vec(&api).expect("serialize OpenAPI spec"));
    let app = router
        .merge(Scalar::with_url(docs_path, api))
        .route(
            "/",
            get(|| async {
                Ok::<_, Infallible>(Response::new(Body::from(format!(
                    "Train Status API\nVersion: {}",
                    crate::VERSION
                ))))
            }),
        )
        .route(
            &openapi_path,
            get(move || {
                let openapi_json = openapi_json.clone();
                async move { ([(header::CONTENT_TYPE, "application/json")], openapi_json) }
            }),
        )
        .layer(CompressionLayer::new())
        // Serve PMTiles outside CompressionLayer so HTTP Range responses stay uncompressed.
        .nest(&map_prefix, crate::api::map::router(&map_assets))
        .fallback(handler_404)
        .layer(TimeoutLayer::with_status_code(
            StatusCode::SERVICE_UNAVAILABLE,
            Duration::from_secs(30),
        ))
        .layer(axum::middleware::from_fn(crate::telemetry::http::observe));
    // Apply buffer and rate limit outside the router so one global bucket covers every route and 404.
    let limited = ServiceBuilder::new()
        .layer(BufferLayer::new(1024))
        .layer(RateLimitLayer::new(750, Duration::from_secs(1)))
        .service(app);
    let limited = HandleError::new(limited, |err: BoxError| async move {
        tracing::warn!(error = %err, "HTTP middleware error");
        if err.is::<tower::buffer::error::Closed>()
            || err.is::<tower::buffer::error::ServiceError>()
        {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "Service temporarily unavailable",
            )
        } else {
            (StatusCode::INTERNAL_SERVER_ERROR, "Something went wrong :(")
        }
    });
    let live_path = crate::config::prefixed_path(&api_v1_prefix, "health/live");
    let ready_path = crate::config::prefixed_path(&api_v1_prefix, "health/ready");
    // Serve health probes outside the global rate limiter so queued traffic cannot trip probe timeouts.
    let health = axum::Router::new()
        .route(&live_path, get(crate::api::health::liveness_handler))
        .route(&ready_path, get(crate::api::health::readiness_handler))
        .with_state(state)
        .route_layer(TimeoutLayer::with_status_code(
            StatusCode::SERVICE_UNAVAILABLE,
            Duration::from_secs(5),
        ))
        .route_layer(axum::middleware::from_fn(crate::telemetry::http::observe))
        .fallback_service(limited);
    NormalizePathLayer::trim_trailing_slash().layer(health)
}

async fn handler_404() -> impl IntoResponse {
    (StatusCode::NOT_FOUND, "404 not found :(")
}

/// Availability of the local persistence root and owner storage health,
/// independent of provider freshness and capture status.
#[derive(Clone)]
pub struct Readiness {
    storage: Storage,
    network_uncertain: Arc<AtomicBool>,
    alerts_uncertain: Arc<AtomicBool>,
    operations_unhealthy: Arc<[AtomicBool; crate::source::Source::ALL.len()]>,
    operations_fenced: Arc<[AtomicBool; crate::source::Source::ALL.len()]>,
    shutting_down: Arc<AtomicBool>,
}
impl Readiness {
    pub fn new(
        storage: Storage,
        network: &network::store::Network,
        ingestor: &OperationsIngestor,
        alerts: &alerts::store::Alerts,
    ) -> Self {
        Self {
            storage,
            network_uncertain: network.publication_uncertain(),
            alerts_uncertain: alerts.publication_uncertain(),
            operations_unhealthy: ingestor.unhealthy_flags(),
            operations_fenced: ingestor.fenced_flags(),
            shutting_down: Arc::new(AtomicBool::new(false)),
        }
    }
    pub fn mark_shutting_down(&self) {
        self.shutting_down.store(true, Ordering::Release);
    }
    pub async fn check(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.shutting_down.load(Ordering::Acquire),
            "Server is shutting down"
        );
        let root_ok = tokio::fs::metadata(self.storage.root())
            .await
            .is_ok_and(|meta| meta.is_dir());
        anyhow::ensure!(root_ok, "Storage directory is unavailable");
        self.check_unfenced()?;
        anyhow::ensure!(
            self.operations_unhealthy
                .iter()
                .all(|flag| !flag.load(Ordering::Acquire)),
            "Operations storage is unhealthy"
        );
        Ok(())
    }
    /// Fails only for states that need a reopen. Blocked maintenance retries in place.
    fn check_unfenced(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.network_uncertain.load(Ordering::Acquire),
            "Network storage publication is uncertain"
        );
        anyhow::ensure!(
            !self.alerts_uncertain.load(Ordering::Acquire),
            "Alerts storage publication is uncertain"
        );
        for source in crate::source::Source::ALL {
            anyhow::ensure!(
                !self.operations_fenced[source.index()].load(Ordering::Acquire),
                "Operations writer for {source} is fenced"
            );
        }
        Ok(())
    }
}

/// Owns background lifetimes separately from HTTP read handles.
pub struct Application {
    pub state: AppState,
    network: network::controller::NetworkController,
    capture: CaptureRuntime,
    stop: tokio::sync::watch::Sender<bool>,
    workers: Vec<(&'static str, tokio::task::JoinHandle<()>)>,
    /// One-shot tasks, kept apart because their exit is expected.
    capture_refreshes: Vec<tokio::task::JoinHandle<()>>,
}
impl Application {
    pub fn begin_shutdown(&self) {
        self.state.readiness.mark_shutting_down();
    }
    /// Resolves when only a process restart can restore ingestion.
    pub async fn fatal_error(&self) -> anyhow::Error {
        let mut interval = tokio::time::interval(Duration::from_secs(1));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            if let Err(error) = self.state.readiness.check_unfenced() {
                return error;
            }
            if let Some(source) = self.network.exited_worker() {
                return anyhow::anyhow!("Static network worker for {source} exited unexpectedly");
            }
            if let Some((name, _)) = self.workers.iter().find(|(_, worker)| worker.is_finished()) {
                return anyhow::anyhow!("Background worker '{name}' exited unexpectedly");
            }
        }
    }
    pub async fn shutdown(mut self) {
        self.begin_shutdown();
        let _ = self.stop.send(true);
        const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(20);
        let deadline = tokio::time::Instant::now() + SHUTDOWN_TIMEOUT;
        let workers_deadline = deadline.min(tokio::time::Instant::now() + Duration::from_secs(8));
        let join = async {
            for worker in self
                .workers
                .iter_mut()
                .map(|(_, worker)| worker)
                .chain(&mut self.capture_refreshes)
            {
                let _ = worker.await;
            }
        };
        if tokio::time::timeout_at(workers_deadline, join)
            .await
            .is_err()
        {
            for worker in self
                .workers
                .iter()
                .map(|(_, worker)| worker)
                .chain(&self.capture_refreshes)
            {
                worker.abort();
            }
        }
        self.workers.clear();
        self.capture_refreshes.clear();
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        self.network
            .join(remaining.min(Duration::from_secs(5)))
            .await;
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        self.capture
            .shutdown(remaining.min(Duration::from_secs(5)))
            .await;
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let drop_budget = remaining
            .max(Duration::from_secs(2))
            .min(Duration::from_secs(5));
        // Dropping OperationsOwner joins OS writer threads; keep that off Tokio workers.
        if tokio::time::timeout(drop_budget, tokio::task::spawn_blocking(move || drop(self)))
            .await
            .is_err()
        {
            tracing::warn!(
                name: "trainstatus.shutdown_timeout",
                "dropping application owners timed out"
            );
        }
    }
}
impl Drop for Application {
    fn drop(&mut self) {
        let _ = self.stop.send(true);
        for worker in self
            .workers
            .iter()
            .map(|(_, worker)| worker)
            .chain(&self.capture_refreshes)
        {
            worker.abort();
        }
        self.network.shutdown();
    }
}

/// The actual application owners without provider workers, also used for capture replay.
pub struct LocalApplication {
    pub state: AppState,
    pub ingestor: OperationsIngestor,
    pub network: network::store::Network,
    pub live: LiveSnapshots,
}

impl LocalApplication {
    pub fn open(
        storage: Storage,
        clock: Clock,
        map_assets: crate::config::MapAssetsConfig,
        archive: Option<crate::operations::cold::ArchiveConfig>,
    ) -> anyhow::Result<Self> {
        let live = LiveSnapshots::default();
        let index = network::index::NetworkIndex::new();
        let network = network::store::Network::new(
            storage.clone(),
            index.clone(),
            clock.clone(),
            crate::api::dto::catalog::encode,
        )?;
        let ingestor = OperationsIngestor::new(
            storage.clone(),
            live.clone(),
            index.clone(),
            clock.clone(),
            archive,
        )?;
        let history = ingestor.history();
        let alerts = alerts::store::Alerts::new(storage.clone(), index.clone(), clock.clone())?;
        let trajectories = crate::trajectory::service::TrajectoryService::open(
            history.clone(),
            &storage,
            clock.clone(),
        )?;
        let operations = crate::operations::service::Operations::new(
            history,
            live.clone(),
            index.clone(),
            crate::api::dto::service::ENCODER,
        );
        Ok(Self {
            state: AppState {
                readiness: Readiness::new(storage, &network, &ingestor, &alerts),
                alerts,
                network: network::catalog::CatalogReader::new(index),
                operations,
                trajectories,
                map_assets,
                clock,
                history_budget: Arc::new(tokio::sync::Semaphore::new(2)),
                history_admission: Arc::new(tokio::sync::Semaphore::new(8)),
            },
            ingestor,
            network,
            live,
        })
    }
}

pub async fn build(config: crate::config::AppConfig) -> anyhow::Result<Application> {
    let capture = CaptureRuntime::start(config.capture);
    crate::telemetry::metrics::register_capture(capture.telemetry());
    let providers = Arc::new(config.providers);
    let clock = Clock::System;
    let has_archive = config.archive.is_some();
    let local = LocalApplication::open(
        Storage::open(&config.data_dir).context("Failed to open local transit storage")?,
        clock.clone(),
        config.map_assets,
        config.archive,
    )?;
    let (stop, stop_rx) = tokio::sync::watch::channel(false);
    let network_index = local.network.network_index();
    crate::telemetry::metrics::register_state(local.live.clone(), network_index.clone());
    let static_controller = network::controller::run(
        &local.network,
        &clock,
        &capture,
        providers.clone(),
        stop_rx.clone(),
    )
    .await;
    let mut workers = Vec::new();
    let mut capture_refreshes = Vec::new();
    if capture.is_active() {
        for source in crate::source::Source::ALL {
            if let Some(revision) = network_index.get(source)
                && !capture
                    .reconnect_restored(source, revision.revision_id)
                    .await
            {
                let controller = static_controller.clone();
                let mut stop = stop_rx.clone();
                capture_refreshes.push(tokio::spawn(async move {
                    tokio::select! {
                        biased;
                        _ = stop.wait_for(|v| *v) => {},
                        result = controller.request_capture_refresh(source) => {
                            if let Err(error) = result {
                                tracing::warn!(
                                    name: "trainstatus.capture.baseline_refresh_failed",
                                    {
                                        trainstatus.source = source.as_str(),
                                        error = %format_args!("{error:#}"),
                                    },
                                    "failed to refresh missing capture baseline for restored revision"
                                );
                            }
                        }
                    }
                }));
            }
        }
    }
    if has_archive {
        let ingestor = local.ingestor.clone();
        let mut stop = stop_rx.clone();
        workers.push((
            "archive_maintenance",
            tokio::spawn(async move {
                let mut interval = tokio::time::interval(Duration::from_secs(3600));
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    tokio::select! {
                        biased;
                        _ = stop.wait_for(|v| *v) => break,
                        _ = interval.tick() => {}
                    }
                    let ingestor = ingestor.clone();
                    let stop_check = stop.clone();
                    match tokio::task::spawn_blocking(move || {
                        ingestor.run_archive_maintenance_until(|| *stop_check.borrow())
                    })
                    .await
                    {
                        Ok(Ok(moved)) => {
                            if moved > 0 {
                                tracing::info!(
                                    name: "trainstatus.archive.maintenance",
                                    moved,
                                    "cold archive maintenance finished"
                                );
                            }
                        }
                        Ok(Err(error)) => {
                            tracing::warn!(
                                name: "trainstatus.archive.maintenance_failed",
                                error = %format_args!("{error:#}"),
                                "cold archive maintenance failed"
                            );
                        }
                        Err(error) => {
                            tracing::warn!(
                                name: "trainstatus.archive.maintenance_failed",
                                error = %error,
                                "cold archive maintenance task failed"
                            );
                        }
                    }
                }
            }),
        ));
    }
    workers.extend(
        RealtimeEngine::new(
            local.ingestor,
            static_controller.clone(),
            local.state.trajectories.clone(),
            capture.clone(),
            providers.clone(),
        )
        .run(stop_rx.clone())
        .await
        .into_iter()
        .map(|worker| ("realtime", worker)),
    );
    workers.extend(
        alerts::worker::run(
            &local.state.alerts,
            &clock,
            &network_index,
            &capture,
            providers,
            stop_rx,
        )
        .await
        .into_iter()
        .map(|worker| ("alerts", worker)),
    );
    Ok(Application {
        network: static_controller,
        capture,
        stop,
        workers,
        capture_refreshes,
        state: local.state,
    })
}

#[cfg(test)]
#[path = "tests/supervision.rs"]
mod tests;
