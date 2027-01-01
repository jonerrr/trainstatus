use super::*;
use crate::source::Source;
use std::path::PathBuf;
use tokio::task::JoinHandle;

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn supervised() -> (TempDir, Application, OperationsIngestor) {
    let dir = TempDir(
        std::env::temp_dir().join(format!("trainstatus-supervision-{}", uuid::Uuid::new_v4())),
    );
    let local = LocalApplication::open(
        Storage::open(&dir.0).unwrap(),
        Clock::System,
        crate::config::MapAssetsConfig::default(),
        None,
    )
    .unwrap();
    let (stop, stop_rx) = tokio::sync::watch::channel(false);
    let capture = CaptureRuntime::disabled();
    let collect: network::controller::StaticCollectFn =
        Arc::new(|_, _| Box::pin(async { anyhow::bail!("unused") }));
    let network = network::controller::run_with_collectors(
        &local.network,
        vec![(Source::NjtBus, collect)],
        &Clock::System,
        &capture,
        stop_rx,
    )
    .await;
    let application = Application {
        state: local.state,
        network,
        capture,
        stop,
        workers: Vec::new(),
        capture_refreshes: vec![finished().await],
    };
    (dir, application, local.ingestor)
}

async fn finished() -> JoinHandle<()> {
    let handle = tokio::spawn(async {});
    while !handle.is_finished() {
        tokio::task::yield_now().await;
    }
    handle
}

async fn fatal_error(application: &Application) -> Option<String> {
    tokio::time::timeout(Duration::from_secs(10), application.fatal_error())
        .await
        .ok()
        .map(|error| error.to_string())
}

#[tokio::test(start_paused = true)]
async fn fenced_storage_is_fatal_but_blocked_maintenance_is_not() {
    let (_dir, application, ingestor) = supervised().await;
    let index = Source::NjtBus.index();

    ingestor.unhealthy_flags()[index].store(true, Ordering::Release);
    assert!(application.state.readiness.check().await.is_err());
    assert_eq!(fatal_error(&application).await, None);

    ingestor.fenced_flags()[index].store(true, Ordering::Release);
    assert_eq!(
        fatal_error(&application).await.as_deref(),
        Some("Operations writer for njt_bus is fenced")
    );

    ingestor.fenced_flags()[index].store(false, Ordering::Release);
    application
        .state
        .alerts
        .publication_uncertain()
        .store(true, Ordering::Release);
    assert_eq!(
        fatal_error(&application).await.as_deref(),
        Some("Alerts storage publication is uncertain")
    );
    application.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn exited_long_running_worker_is_fatal() {
    let (_dir, mut application, _) = supervised().await;
    assert_eq!(fatal_error(&application).await, None);
    application.workers.push(("realtime", finished().await));
    assert_eq!(
        fatal_error(&application).await.as_deref(),
        Some("Background worker 'realtime' exited unexpectedly")
    );
    application.shutdown().await;

    let (_dir, application, _) = supervised().await;
    application.network.shutdown();
    assert_eq!(
        fatal_error(&application).await.as_deref(),
        Some("Static network worker for njt_bus exited unexpectedly")
    );
    application.shutdown().await;
}
