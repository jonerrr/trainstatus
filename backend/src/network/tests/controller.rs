use super::*;
use crate::integrations::provider::Inputs;
use crate::utils::clock::Clock;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

struct FailingAdapter(Arc<AtomicUsize>);
#[async_trait::async_trait]
impl StaticAdapter for FailingAdapter {
    fn source(&self) -> Source {
        Source::MtaBus
    }
    async fn collect(
        &self,
        _inputs: Inputs<'_>,
        _clock: &Clock,
    ) -> anyhow::Result<crate::network::dataset::NetworkDataset> {
        if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
            panic!("provider parser panicked");
        }
        anyhow::bail!("next collection reached the adapter")
    }
}

#[tokio::test]
async fn import_panic_completes_waiters_and_allows_retry() {
    let dir = std::env::temp_dir().join(format!("network-controller-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let storage = crate::storage::store::Storage::open(&dir).unwrap();
    let network = Network::new(storage, NetworkIndex::new(), Clock::System).unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let (_stop, stop_rx) = watch::channel(false);
    let controller = run(
        &network,
        vec![Arc::new(FailingAdapter(calls.clone()))],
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
