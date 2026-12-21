use crate::integrations::provider::Inputs;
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
    source::{CollectedSnapshot, RealtimeSource},
    types::trip::{NjtBusData, TripData, TripRun},
};
use crate::source::Source;
use crate::sources::StaticAdapter;
use crate::storage::store::Storage;
use crate::trajectory::service::TrajectoryService;
use crate::utils::clock::Clock;
use std::sync::Arc;

struct LiteralSource {
    fail: bool,
}
#[async_trait::async_trait]
impl RealtimeSource for LiteralSource {
    fn source(&self) -> Source {
        Source::NjtBus
    }
    async fn collect(
        &self,
        _inputs: Inputs<'_>,
        revision: Arc<crate::network::index::NetworkRevision>,
    ) -> anyhow::Result<CollectedSnapshot> {
        if self.fail {
            anyhow::bail!("collection failed")
        }
        let now = chrono::Utc::now();
        let service_date = now.date_naive();
        let key = crate::operations::identity::RunId::scheduled_bus(
            Source::NjtBus,
            "literal-trip",
            service_date,
        );
        Ok(CollectedSnapshot {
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
                    partition_date: now.date_naive(),
                    data: TripData::NjtBus(NjtBusData {
                        deviation: None,
                        headsign: "Terminal".into(),
                    }),
                },
                vec![],
            )],
            positions: vec![],
        })
    }
}

struct LiteralStatic;
#[async_trait::async_trait]
impl StaticAdapter for LiteralStatic {
    fn source(&self) -> Source {
        Source::NjtBus
    }
    async fn collect(&self, _inputs: Inputs<'_>, _clock: &Clock) -> anyhow::Result<NetworkDataset> {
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
        Ok(dataset)
    }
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
    let controller = controller::run(
        &network,
        vec![Arc::new(LiteralStatic)],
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
    let source = Arc::new(LiteralSource { fail: false });
    let snapshot = engine.collect_once(source.as_ref()).await.unwrap();
    assert_eq!(snapshot.trips[0].original_id, "literal-trip");
    assert!(live.get(Source::NjtBus).is_some());
}
