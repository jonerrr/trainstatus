use crate::utils::clock::Clock;
use std::sync::Arc;

use tokio::sync::{Semaphore, mpsc, watch};

use crate::network::{dataset::NetworkDataset, index::NetworkRevision};
use crate::operations::{
    engine::trajectory_worker,
    ingestor::{IngestionChanges, SourceSnapshot},
};
use crate::source::Source;
use crate::trajectory::{service::TrajectoryService, types::HotSnapshot};

fn trajectories() -> (TrajectoryService, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("ops-worker-{}", uuid::Uuid::new_v4()));
    let storage = crate::storage::store::Storage::open(&dir).unwrap();
    let ingestor = crate::operations::ingestor::OperationsIngestor::new(
        storage.clone(),
        crate::operations::live::LiveSnapshots::default(),
        crate::network::index::NetworkIndex::new(),
        Clock::System,
        None,
    )
    .unwrap();
    (
        TrajectoryService::open(ingestor.history(), &storage, Clock::System).unwrap(),
        dir,
    )
}

fn persisted(generation: usize) -> Arc<SourceSnapshot> {
    Arc::new(SourceSnapshot {
        source: Source::NjtBus,
        committed_at: jiff::Timestamp::now(),
        trips: vec![],
        stop_times: vec![],
        positions: vec![],
        changes: IngestionChanges {
            trips: generation,
            ..Default::default()
        },
        network_revision: Arc::new(NetworkRevision::from_dataset(&NetworkDataset::new(
            Source::NjtBus,
        ))),
    })
}

#[tokio::test]
async fn busy_trajectory_worker_collapses_pending_snapshots_without_blocking_sender() {
    let (tx, rx) = watch::channel(None);
    let (started, mut observed) = mpsc::unbounded_channel();
    let release = Arc::new(Semaphore::new(0));
    let (cache, dir) = trajectories();
    let (_stop, stop_rx) = watch::channel(false);
    let task = tokio::spawn(trajectory_worker(Source::NjtBus, rx, cache, stop_rx, {
        let release = release.clone();
        move |snapshot| {
            let started = started.clone();
            let release = release.clone();
            async move {
                started.send(snapshot.changes.trips).unwrap();
                release.acquire().await.unwrap().forget();
                Ok(HotSnapshot::empty(jiff::Timestamp::from_second(0).unwrap()))
            }
        }
    }));
    tx.send(Some(persisted(1))).unwrap();
    assert_eq!(observed.recv().await, Some(1));
    // Sending is synchronous even while derivation holds the first snapshot.
    tx.send(Some(persisted(2))).unwrap();
    tx.send(Some(persisted(3))).unwrap();
    release.add_permits(1);
    assert_eq!(observed.recv().await, Some(3));
    release.add_permits(1);
    drop(tx);
    task.await.unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test(start_paused = true)]
async fn derivation_error_keeps_hot_generation_and_empty_snapshot_clears_it() {
    let (cache, dir) = trajectories();
    let mut previous = HotSnapshot::empty(jiff::Timestamp::from_second(1).unwrap());
    previous.generated_at = jiff::Timestamp::from_second(1).unwrap();
    cache.publish_live(Source::NjtBus, previous).await;
    let (tx, rx) = watch::channel(None);
    let (started, mut observed) = mpsc::unbounded_channel();
    let (_stop, stop_rx) = watch::channel(false);
    let task = tokio::spawn(trajectory_worker(
        Source::NjtBus,
        rx,
        cache.clone(),
        stop_rx,
        move |snapshot| {
            let started = started.clone();
            async move {
                started.send(snapshot.changes.trips).unwrap();
                if snapshot.changes.trips == 1 {
                    anyhow::bail!("failed generation")
                }
                Ok(HotSnapshot::empty(jiff::Timestamp::from_second(0).unwrap()))
            }
        },
    ));
    tx.send(Some(persisted(1))).unwrap();
    assert_eq!(observed.recv().await, Some(1));
    tokio::task::yield_now().await;
    assert_eq!(
        cache
            .snapshot(Source::NjtBus, None)
            .await
            .unwrap()
            .unwrap()
            .generated_at
            .as_second(),
        1
    );
    tx.send(Some(persisted(2))).unwrap();
    assert_eq!(observed.recv().await, Some(2));
    tokio::task::yield_now().await;
    assert!(
        cache
            .snapshot(Source::NjtBus, None)
            .await
            .unwrap()
            .unwrap()
            .plans
            .is_empty()
    );
    drop(tx);
    task.await.unwrap();
    drop(cache);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn trajectory_worker_stops_promptly_when_stop_watch_fires_with_open_live_channel() {
    let dir = std::env::temp_dir().join(format!("ops-shutdown-{}", uuid::Uuid::new_v4()));
    let storage = crate::storage::store::Storage::open(&dir).unwrap();
    let live = crate::operations::live::LiveSnapshots::default();
    let index = crate::network::index::NetworkIndex::new();
    let ingestor = crate::operations::ingestor::OperationsIngestor::new(
        storage.clone(),
        live.clone(),
        index,
        Clock::System,
        None,
    )
    .unwrap();
    let trajectories =
        TrajectoryService::open(ingestor.history(), &storage, Clock::System).unwrap();
    let (stop_tx, stop_rx) = watch::channel(false);
    let rx = live.subscribe(Source::MtaSubway);
    let worker = tokio::spawn(trajectory_worker(
        Source::MtaSubway,
        rx,
        trajectories,
        stop_rx,
        |_| async { Ok(HotSnapshot::empty(jiff::Timestamp::from_second(0).unwrap())) },
    ));

    let started = std::time::Instant::now();
    let _ = stop_tx.send(true);
    tokio::time::timeout(std::time::Duration::from_secs(1), worker)
        .await
        .expect("trajectory_worker must exit on stop signal even while LiveSnapshots stays open")
        .unwrap();
    assert!(started.elapsed() < std::time::Duration::from_secs(1));
    let _ = std::fs::remove_dir_all(&dir);
}
