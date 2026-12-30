use crate::network::{
    dataset::NetworkDataset,
    index::{NetworkIndex, TripPattern},
    store::Network,
    types::{
        route::{Route, RouteData},
        stop::{NjtBusStopData, Stop, StopData},
    },
};
use crate::operations::{
    identity::{RunId, service_date},
    ingestor::OperationsIngestor,
    live::LiveSnapshots,
    source::CollectedSnapshot,
    types::{
        position::{MtaSubwayPositionData, PositionData, VehicleObservation},
        trip::{BusStopTimeData, NjtBusData, StopTimeData, StopVisit, TripData, TripRun},
    },
};
use crate::source::Source;
use crate::storage::store::Storage;
use crate::utils::clock::Clock;
use jiff::{SignedDuration, Timestamp};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use uuid::Uuid;

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("ops-ingestor-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn fixed_clock(at: Timestamp) -> Clock {
    Clock::Recorded(Arc::new(Mutex::new(at)))
}

async fn setup(at: Timestamp) -> (TempDir, Network, OperationsIngestor, LiveSnapshots, Clock) {
    let dir = TempDir::new();
    let storage = Storage::open(&dir.0).unwrap();
    let index = NetworkIndex::new();
    let live = LiveSnapshots::default();
    let clock = fixed_clock(at);
    let network = Network::new(
        storage.clone(),
        index.clone(),
        clock.clone(),
        crate::api::dto::catalog::encode,
    )
    .unwrap();
    let mut dataset = NetworkDataset::new(Source::NjtBus);
    dataset.routes.push(Route {
        id: "R1".into(),
        long_name: "Route 1".into(),
        short_name: "R1".into(),
        color: "FFFFFF".into(),
        text_color: "000000".into(),
        data: RouteData::NjtBus,
    });
    dataset.stops.push(Stop {
        id: "S1".into(),
        name: "Stop 1".into(),
        geom: geo::Point::new(-74.0, 40.7).into(),
        nearby_stops: vec![],
        routes: vec![],
        data: StopData::NjtBus(NjtBusStopData {
            stop_code: "1".into(),
        }),
    });
    for name in ["trip-1", "trip-2", "trip-3"] {
        dataset.trip_patterns.insert(
            name.into(),
            TripPattern {
                route_id: "R1".into(),
                direction: 0,
                shape_id: None,
            },
        );
    }
    network.persist(dataset).await.unwrap();
    let ingestor =
        OperationsIngestor::new(storage, live.clone(), index, clock.clone(), None).unwrap();
    (dir, network, ingestor, live, clock)
}

fn snapshot_with(label: &str, route_id: &str, at: Timestamp) -> CollectedSnapshot {
    let service_date = service_date(Source::NjtBus, at);
    let id = RunId::scheduled_bus(Source::NjtBus, label, service_date);
    let trip = TripRun {
        id,
        original_id: label.into(),
        vehicle_id: format!("veh-{label}"),
        route_id: route_id.into(),
        shape_ids: vec![],
        direction: 0,
        created_at: at,
        updated_at: at,
        partition_date: service_date,
        data: TripData::NjtBus(NjtBusData {
            deviation: None,
            headsign: "Terminal".into(),
        }),
    };
    let visit = StopVisit {
        trip_id: id,
        stop_sequence: 1,
        stop_id: "S1".into(),
        arrival: at + SignedDuration::from_mins(5),
        departure: at + SignedDuration::from_mins(6),
        updated_at: at,
        data: StopTimeData::NjtBus(BusStopTimeData::default()),
    };
    CollectedSnapshot {
        source: Source::NjtBus,
        network_revision: None,
        renormalize: None,
        trips: vec![(trip, vec![visit])],
        positions: vec![],
    }
}

fn empty_snapshot() -> CollectedSnapshot {
    CollectedSnapshot {
        source: Source::NjtBus,
        network_revision: None,
        renormalize: None,
        trips: vec![],
        positions: vec![],
    }
}

#[tokio::test]
async fn cancellation_after_dispatch_still_commits_and_publishes() {
    let at = Timestamp::from_second(1_780_000_000).unwrap();
    let (dir, network, ingestor, live, clock) = setup(at).await;
    let mut rx = live.subscribe(Source::NjtBus);

    // Poll once to dispatch the owned task, then drop the caller future before awaiting it.
    let mut fut = Box::pin(ingestor.ingest(snapshot_with("trip-1", "R1", at)));
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    let _ = fut.as_mut().poll(&mut cx);
    drop(fut);

    rx.changed().await.unwrap();
    let published = live.get(Source::NjtBus).unwrap();
    assert_eq!(published.trips.len(), 1);
    assert_eq!(published.trips[0].original_id, "trip-1");

    // Reopen must see the durable commit produced by the dropped caller.
    drop(network);
    drop(ingestor);
    drop(live);
    let storage = Storage::open(&dir.0).unwrap();
    let reopened = OperationsIngestor::new(
        storage,
        LiveSnapshots::default(),
        NetworkIndex::new(),
        clock,
        None,
    )
    .unwrap();
    let history = reopened
        .history()
        .load(Source::NjtBus, at, None)
        .await
        .unwrap();
    assert_eq!(history.trips.len(), 1);
    assert_eq!(history.trips[0].original_id, "trip-1");
    assert_eq!(history.stop_times.len(), 1);
}

#[tokio::test]
async fn failed_commit_preserves_live_and_empty_poll_clears_it() {
    let at = Timestamp::from_second(1_780_000_000).unwrap();
    let (_dir, _network, ingestor, live, _clock) = setup(at).await;

    ingestor
        .ingest(snapshot_with("trip-1", "R1", at))
        .await
        .unwrap();
    assert_eq!(live.get(Source::NjtBus).unwrap().trips.len(), 1);

    // Unknown route fails static reference validation.
    assert!(
        ingestor
            .ingest(snapshot_with("trip-2", "MISSING", at))
            .await
            .is_err()
    );
    assert_eq!(
        live.get(Source::NjtBus).unwrap().trips[0].original_id,
        "trip-1"
    );

    // Mixed-source observation fails before journal write.
    let mut mixed = snapshot_with("trip-3", "R1", at);
    mixed.positions.push(VehicleObservation {
        vehicle_id: "veh-wrong".into(),
        trip_id: None,
        stop_id: Some("S1".into()),
        updated_at: at,
        geom: None,
        data: PositionData::MtaSubway(MtaSubwayPositionData {
            assigned: true,
            status: None,
        }),
    });
    assert!(ingestor.ingest(mixed).await.is_err());
    assert_eq!(
        live.get(Source::NjtBus).unwrap().trips[0].original_id,
        "trip-1"
    );

    // Successful empty collection clears live snapshot membership.
    ingestor.ingest(empty_snapshot()).await.unwrap();
    let cleared = live.get(Source::NjtBus).unwrap();
    assert!(cleared.trips.is_empty());
    assert!(cleared.positions.is_empty());
}

#[tokio::test]
async fn concurrent_same_source_commits_serialize_through_publication() {
    let at = Timestamp::from_second(1_780_000_000).unwrap();
    let (dir, network, ingestor, live, clock) = setup(at).await;

    let mut handles = Vec::new();
    for label in ["trip-1", "trip-2", "trip-3"] {
        let ingestor = ingestor.clone();
        handles.push(tokio::spawn(async move {
            ingestor.ingest(snapshot_with(label, "R1", at)).await
        }));
    }
    let mut last_committed = None;
    for handle in handles {
        let saved = handle.await.unwrap().unwrap();
        last_committed = Some(saved);
    }
    let published = live.get(Source::NjtBus).unwrap();
    assert_eq!(published.trips.len(), 1);
    assert!(last_committed.is_some());

    // Published trip must be present after reopening the durable journal.
    let published_id = published.trips[0].original_id.clone();
    drop(network);
    drop(ingestor);
    drop(live);
    let storage = Storage::open(&dir.0).unwrap();
    let reopened = OperationsIngestor::new(
        storage,
        LiveSnapshots::default(),
        NetworkIndex::new(),
        clock,
        None,
    )
    .unwrap();
    let history = reopened
        .history()
        .load(Source::NjtBus, at, None)
        .await
        .unwrap();
    assert!(
        history
            .trips
            .iter()
            .any(|trip| trip.original_id == published_id)
    );
}
