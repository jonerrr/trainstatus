use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use backend::{
    network::{
        catalog::CatalogResponse,
        controller,
        dataset::NetworkDataset,
        index::{NetworkIndex, NetworkRevision},
        store::Network,
        types::{
            route::{MtaBusRouteData, Route, RouteData},
            stop::{CompassDirection, MtaBusStopData, Stop, StopData},
        },
    },
    recording::runtime::CaptureRuntime,
    source::Source,
    storage::store::Storage,
    utils::clock::Clock,
};
use bytes::Bytes;
use tokio::sync::{Notify, watch};

use super::TempDir;

#[test]
fn cross_source_with_stops_preserves_revision_id_and_imported_at() {
    let dataset = NetworkDataset::new(Source::MtaBus);
    let rev = NetworkRevision::from_dataset(&dataset);
    let catalog = CatalogResponse {
        body: Bytes::from_static(b"{}"),
        etag: "new-etag".into(),
    };
    let updated = rev.with_stops(vec![], catalog);
    assert_eq!(updated.revision_id, rev.revision_id);
    assert_eq!(updated.imported_at, rev.imported_at);
}

#[tokio::test]
async fn capture_only_refresh_does_not_block_or_fail_fresh_ensure_updated() {
    let dir = TempDir::new("capture-refresh");
    let storage = Storage::open(&dir.0).unwrap();
    let index = NetworkIndex::new();
    let network = Network::new(
        storage,
        index,
        Clock::System,
        backend::api::dto::catalog::encode,
    )
    .unwrap();
    let mut dataset = NetworkDataset::new(Source::MtaBus);
    dataset.routes.push(Route {
        id: "B1".into(),
        long_name: "B1".into(),
        short_name: "B1".into(),
        color: "000000".into(),
        text_color: "FFFFFF".into(),
        data: RouteData::MtaBus(MtaBusRouteData {
            sort_key: 0,
            service_types: vec![],
            borough: None,
            name_prefix: "B".into(),
            name_number: 1,
            name_suffix: None,
            directions: vec![],
            shape_ids: vec![],
        }),
    });
    dataset.stops.push(Stop {
        id: "1".into(),
        name: "Stop".into(),
        geom: geo::Point::new(-73.9, 40.7).into(),
        nearby_stops: vec![],
        routes: vec![],
        data: StopData::MtaBus(MtaBusStopData {
            bearing: None,
            is_boardable: true,
            direction: CompassDirection::Unknown,
        }),
    });
    network.persist(dataset).await.unwrap();

    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let calls = Arc::new(AtomicUsize::new(0));
    let (_stop, stop_rx) = watch::channel(false);
    let collect_started = started.clone();
    let collect_release = release.clone();
    let collect_calls = calls.clone();
    let collect: controller::StaticCollectFn = Arc::new(move |_inputs, _clock| {
        let collect_started = collect_started.clone();
        let collect_release = collect_release.clone();
        let collect_calls = collect_calls.clone();
        Box::pin(async move {
            collect_calls.fetch_add(1, Ordering::SeqCst);
            collect_started.notify_waiters();
            collect_release.notified().await;
            anyhow::bail!("background capture refresh failed")
        })
    });
    let controller = controller::run_with_collectors(
        &network,
        vec![(Source::MtaBus, collect)],
        &Clock::System,
        &CaptureRuntime::disabled(),
        stop_rx,
    )
    .await;

    let bg = {
        let controller = controller.clone();
        tokio::spawn(async move { controller.request_capture_refresh(Source::MtaBus).await })
    };
    started.notified().await;

    // While the capture-initiated refresh is blocked, ensure_updated must return Ok immediately.
    tokio::time::timeout(
        Duration::from_secs(1),
        controller.ensure_updated(Source::MtaBus),
    )
    .await
    .expect("ensure_updated must not block on capture-only refresh")
    .expect("ensure_updated must succeed using fresh restored revision");

    release.notify_waiters();
    assert!(bg.await.unwrap().is_err());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    controller.shutdown();
}
