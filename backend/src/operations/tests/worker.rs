use std::{sync::Arc, time::Duration};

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
    )
    .unwrap();
    (
        TrajectoryService::open(ingestor.history(), &storage).unwrap(),
        dir,
    )
}

fn persisted(generation: usize) -> Arc<SourceSnapshot> {
    Arc::new(SourceSnapshot {
        source: Source::NjtBus,
        committed_at: chrono::Utc::now(),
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

#[tokio::test(start_paused = true)]
async fn busy_trajectory_worker_collapses_pending_snapshots_without_blocking_sender() {
    let (tx, rx) = watch::channel(None);
    let (started, mut observed) = mpsc::unbounded_channel();
    let release = Arc::new(Semaphore::new(0));
    let (cache, dir) = trajectories();
    let task = tokio::spawn(trajectory_worker(Source::NjtBus, rx, cache, {
        let release = release.clone();
        move |snapshot| {
            let started = started.clone();
            let release = release.clone();
            async move {
                started.send(snapshot.changes.trips).unwrap();
                release.acquire().await.unwrap().forget();
                Ok(HotSnapshot::empty())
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
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_secs(300)).await;
    tokio::task::yield_now().await;
    assert!(
        observed.try_recv().is_err(),
        "there must be no independent trajectory timer"
    );
    drop(tx);
    task.await.unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test(start_paused = true)]
async fn derivation_error_keeps_hot_generation_and_empty_snapshot_clears_it() {
    let (cache, dir) = trajectories();
    let mut previous = HotSnapshot::empty();
    previous.generated_at = chrono::DateTime::from_timestamp(1, 0).unwrap();
    cache.publish_live(Source::NjtBus, previous).await;
    let (tx, rx) = watch::channel(None);
    let (started, mut observed) = mpsc::unbounded_channel();
    let task = tokio::spawn(trajectory_worker(
        Source::NjtBus,
        rx,
        cache.clone(),
        move |snapshot| {
            let started = started.clone();
            async move {
                started.send(snapshot.changes.trips).unwrap();
                if snapshot.changes.trips == 1 {
                    anyhow::bail!("failed generation")
                }
                Ok(HotSnapshot::empty())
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
            .timestamp(),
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
