use super::*;
use crate::utils::clock::Clock;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

#[tokio::test]
async fn import_panic_completes_waiters_and_allows_retry() {
    let dir = std::env::temp_dir().join(format!("network-controller-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let storage = crate::storage::store::Storage::open(&dir).unwrap();
    let network = Network::new(
        storage,
        NetworkIndex::new(),
        Clock::System,
        crate::api::dto::catalog::encode,
    )
    .unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let (_stop, stop_rx) = watch::channel(false);
    let collect_calls = calls.clone();
    let collect: StaticCollectFn = Arc::new(move |_inputs, _clock| {
        let collect_calls = collect_calls.clone();
        Box::pin(async move {
            if collect_calls.fetch_add(1, Ordering::SeqCst) == 0 {
                panic!("provider parser panicked");
            }
            anyhow::bail!("next collection reached the adapter")
        })
    });
    let controller = run_with_collectors(
        &network,
        vec![(Source::MtaBus, collect)],
        &Clock::System,
        &CaptureRuntime::disabled(),
        stop_rx,
    )
    .await;
    let first = tokio::time::timeout(
        Duration::from_secs(2),
        controller.force_update(Source::MtaBus),
    )
    .await
    .expect("panic must complete its waiter")
    .unwrap_err();
    assert!(first.to_string().contains("panicked"));
    let retry = tokio::time::timeout(
        Duration::from_secs(2),
        controller.force_update(Source::MtaBus),
    )
    .await
    .expect("retry must not remain queued behind the failed task")
    .unwrap_err();
    assert!(retry.to_string().contains("next collection reached"));
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    controller.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn force_update_during_inflight_ensure_updated_runs_followup_import() {
    let dir = std::env::temp_dir().join(format!(
        "network-controller-followup-{}",
        uuid::Uuid::new_v4()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let storage = crate::storage::store::Storage::open(&dir).unwrap();
    let network = Network::new(
        storage,
        NetworkIndex::new(),
        Clock::System,
        crate::api::dto::catalog::encode,
    )
    .unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let (_stop, stop_rx) = watch::channel(false);
    let collect_calls = calls.clone();
    let collect_started = started.clone();
    let collect_release = release.clone();
    let collect: StaticCollectFn = Arc::new(move |_inputs, _clock| {
        let collect_calls = collect_calls.clone();
        let collect_started = collect_started.clone();
        let collect_release = collect_release.clone();
        Box::pin(async move {
            let n = collect_calls.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                collect_started.notify_one();
                collect_release.notified().await;
                anyhow::bail!("first import finished");
            }
            anyhow::bail!("followup forced import ran")
        })
    });
    let controller = run_with_collectors(
        &network,
        vec![(Source::MtaBus, collect)],
        &Clock::System,
        &CaptureRuntime::disabled(),
        stop_rx,
    )
    .await;

    let ensure_controller = controller.clone();
    let ensure_task =
        tokio::spawn(async move { ensure_controller.ensure_updated(Source::MtaBus).await });
    tokio::time::timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("first import should start");

    let force_controller = controller.clone();
    let force_task =
        tokio::spawn(async move { force_controller.force_update(Source::MtaBus).await });
    tokio::task::yield_now().await;
    release.notify_one();

    let ensure_err = tokio::time::timeout(Duration::from_secs(2), ensure_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert!(ensure_err.to_string().contains("first import finished"));
    let force_err = tokio::time::timeout(Duration::from_secs(2), force_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert!(force_err.to_string().contains("followup forced import ran"));
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    controller.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}
