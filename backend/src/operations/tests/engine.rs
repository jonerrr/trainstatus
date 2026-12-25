use crate::network::{
    controller,
    dataset::NetworkDataset,
    index::{NetworkIndex, TripPattern},
    types::route::{Route, RouteData},
    types::stop::{NjtBusStopData, Stop, StopData},
};
use crate::operations::{
    engine::RealtimeEngine,
    ingestor::OperationsIngestor,
    live::LiveSnapshots,
    source::CollectedSnapshot,
    types::trip::{NjtBusData, TripData, TripRun},
};
use crate::source::Source;
use crate::storage::store::Storage;
use crate::trajectory::service::TrajectoryService;
use crate::utils::clock::Clock;
use std::sync::Arc;

fn literal_snapshot(revision: Arc<crate::network::index::NetworkRevision>) -> CollectedSnapshot {
    let now = jiff::Timestamp::now();
    let service_date = now.to_zoned_datetime(jiff::tz::TimeZone::UTC).date();
    let key = crate::operations::identity::RunId::scheduled_bus(
        Source::NjtBus,
        "literal-trip",
        service_date,
    );
    CollectedSnapshot {
        source: Source::NjtBus,
        network_revision: Some(revision),
        renormalize: None,
        trips: vec![(
            TripRun {
                id: key,
                original_id: "literal-trip".into(),
                vehicle_id: "bus".into(),
                route_id: "A".into(),
                shape_ids: vec![],
                direction: 0,
                created_at: now,
                updated_at: now,
                partition_date: now.to_zoned_datetime(jiff::tz::TimeZone::UTC).date(),
                data: TripData::NjtBus(NjtBusData {
                    deviation: None,
                    headsign: "Terminal".into(),
                }),
            },
            vec![],
        )],
        positions: vec![],
    }
}

fn literal_dataset() -> NetworkDataset {
    let mut dataset = NetworkDataset::new(Source::NjtBus);
    dataset.routes.push(Route {
        id: "A".into(),
        long_name: "Route A".into(),
        short_name: "A".into(),
        color: "FFFFFF".into(),
        text_color: "000000".into(),
        data: RouteData::NjtBus,
    });
    dataset.stops.push(Stop {
        id: "STOP".into(),
        name: "Terminal".into(),
        geom: geo::Point::new(-74.0, 40.7).into(),
        nearby_stops: vec![],
        routes: vec![],
        data: StopData::NjtBus(NjtBusStopData {
            stop_code: "1".into(),
        }),
    });
    dataset.trip_patterns.insert(
        "literal-trip".into(),
        TripPattern {
            route_id: "A".into(),
            direction: 0,
            shape_id: None,
        },
    );
    dataset
}

fn temp_storage() -> Storage {
    let dir = std::env::temp_dir().join(format!("ops-engine-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    Storage::open(&dir).unwrap()
}

#[tokio::test]
async fn successful_collection_publishes_snapshot() {
    let storage = temp_storage();
    let live = LiveSnapshots::default();
    let index = NetworkIndex::new();
    let network =
        crate::network::store::Network::new(storage.clone(), index.clone(), Clock::System).unwrap();
    let (_stop, stop_rx) = tokio::sync::watch::channel(false);
    let capture = crate::recording::runtime::CaptureRuntime::disabled();
    let static_collect: controller::StaticCollectFn =
        Arc::new(|_inputs, _clock| Box::pin(async { Ok(literal_dataset()) }));
    let controller = controller::run_with_collectors(
        &network,
        vec![(Source::NjtBus, static_collect)],
        &Clock::System,
        &capture,
        stop_rx,
    )
    .await;
    let ingestor = OperationsIngestor::new(
        storage.clone(),
        live.clone(),
        controller.network_index(),
        Clock::System,
    )
    .unwrap();
    let trajectories = TrajectoryService::open(ingestor.history(), &storage).unwrap();
    let engine = RealtimeEngine::new(ingestor, controller, trajectories, capture);
    let snapshot = engine
        .collect_once_with(Source::NjtBus, |_inputs, revision| {
            Box::pin(async move { Ok(literal_snapshot(revision)) })
        })
        .await
        .unwrap();
    assert_eq!(snapshot.trips[0].original_id, "literal-trip");
    assert!(live.get(Source::NjtBus).is_some());
}
