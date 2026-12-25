//! Ingestion replay benchmark on local storage.

use super::{BenchRoot, fixture_root, memory_kib};
use anyhow::{Context, Result};
use backend::{
    app::LocalApplication,
    config::MapAssetsConfig,
    fixtures::{self, FixtureKind},
    network::dataset::NetworkDataset,
    operations::{
        identity::{RunId, RunRef, service_date},
        source::CollectedSnapshot,
        types::position::{MtaBusPositionData, PositionData, VehicleObservation},
    },
    source::Source,
    sources::mta_bus::{realtime::MtaBusRealtime, static_data},
    storage::store::Storage,
    utils::clock::Clock,
};
use serde_json::{Value, json};
use std::{
    sync::{Arc, Mutex},
    time::Instant,
};

fn mta_bus_dataset() -> Result<NetworkDataset> {
    let root = fixture_root();
    let manifest =
        fixtures::load_manifest_for(&root, Source::MtaBus, FixtureKind::Static, "basic")?;
    let infrastructure = fixtures::read_json_payload(&root, &manifest, "infrastructure")?;
    let oba = fixtures::read_json_payload(&root, &manifest, "oba")?;
    static_data::build_static_dataset_from_fixtures(infrastructure, oba)
}

pub async fn run() -> Result<Value> {
    let bench_root = BenchRoot::new("ingestion")?;
    let root = fixture_root();
    let manifest =
        fixtures::load_manifest_for(&root, Source::MtaBus, FixtureKind::Realtime, "basic")?;
    let feed = fixtures::read_gtfs_realtime_payload(&root, &manifest, "trip_updates")?;
    let fixture = MtaBusRealtime.build_snapshot(vec![feed], vec![]);
    let template = fixture
        .trips
        .into_iter()
        .find(|(_trip, stops)| stops.len() >= 17)
        .context("fixture trip with at least 17 stops")?;

    let anchor_at = template.0.updated_at;
    let clock = Clock::Recorded(Arc::new(Mutex::new(anchor_at)));
    let local = LocalApplication::open(
        Storage::open(bench_root.path())?,
        clock,
        MapAssetsConfig::default(),
        None,
    )?;
    let dataset = mta_bus_dataset()?;
    let anchor_stop = dataset
        .stops
        .iter()
        .find(|stop| stop.id == template.1[0].stop_id)
        .unwrap_or(&dataset.stops[0]);
    let anchor_point = match &anchor_stop.geom.0 {
        geo::Geometry::Point(point) => *point,
        _ => geo::Point::new(-73.98, 40.75),
    };
    local.network.persist(dataset).await?;
    let revision = local.network.network_index().get(Source::MtaBus);

    // Warm up once so the initial checkpoint (when last_checkpoint_at is None)
    // does not skew initial_ms against replay_ms.
    let mut warmup_trip = template.0.clone();
    warmup_trip.id = RunId::arbitrary("bench-warmup");
    warmup_trip.original_id = "bench-warmup-trip".into();
    warmup_trip.partition_date = service_date(Source::MtaBus, warmup_trip.created_at);
    let warmup_stops = template
        .1
        .iter()
        .take(1)
        .cloned()
        .map(|mut s| {
            s.trip_id = warmup_trip.id;
            s
        })
        .collect();
    let bootstrap_started = Instant::now();
    local
        .ingestor
        .ingest(CollectedSnapshot {
            source: Source::MtaBus,
            network_revision: revision.clone(),
            renormalize: None,
            trips: vec![(warmup_trip, warmup_stops)],
            positions: vec![],
        })
        .await?;
    let bootstrap_checkpoint_ms = bootstrap_started.elapsed().as_secs_f64() * 1000.0;

    let mut trips = Vec::with_capacity(200);
    let mut positions = Vec::with_capacity(200);
    for n in 0..200 {
        let mut trip = template.0.clone();
        trip.id = RunId::arbitrary(&format!("bench-{n}"));
        trip.original_id = format!("bench-trip-{n}");
        trip.vehicle_id = format!("bench-veh-{n}");
        trip.partition_date = service_date(Source::MtaBus, trip.created_at);
        let stops = template
            .1
            .iter()
            .take(17)
            .cloned()
            .map(|mut s| {
                s.trip_id = trip.id;
                s
            })
            .collect();
        positions.push(VehicleObservation {
            vehicle_id: trip.vehicle_id.clone(),
            trip_id: Some(RunRef::from(&trip)),
            stop_id: Some(template.1[0].stop_id.clone()),
            updated_at: anchor_at,
            geom: Some(geo::Geometry::Point(anchor_point).into()),
            data: PositionData::MtaBus(MtaBusPositionData {
                bearing: 180.0,
                passengers: Some(12),
                capacity: Some(45),
                status: Some("default".into()),
                phase: Some("IN_PROGRESS".into()),
            }),
        });
        trips.push((trip, stops));
    }
    let input = CollectedSnapshot {
        source: Source::MtaBus,
        network_revision: revision,
        renormalize: None,
        trips,
        positions,
    };

    let initial_started = Instant::now();
    let first = local.ingestor.ingest(input.clone()).await?;
    let initial_ms = initial_started.elapsed().as_secs_f64() * 1000.0;

    let replay_started = Instant::now();
    let replay = local.ingestor.ingest(input).await?;
    let replay_ms = replay_started.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(replay.changes.stop_times, 0);

    Ok(json!({
        "workload": "ingestion",
        "bootstrap_checkpoint_ms": bootstrap_checkpoint_ms,
        "initial_ms": initial_ms,
        "replay_ms": replay_ms,
        "trips": first.trips.len(),
        "stop_times": first.stop_times.len(),
        "positions": first.positions.len(),
        "initial_changes": {
            "trips": first.changes.trips,
            "stop_times": first.changes.stop_times,
            "positions": first.changes.positions,
            "resolved_shapes": first.changes.resolved_shapes,
        },
        "replay_changes": {
            "trips": replay.changes.trips,
            "stop_times": replay.changes.stop_times,
            "positions": replay.changes.positions,
            "resolved_shapes": replay.changes.resolved_shapes,
        },
        "peak_rss_kib": memory_kib("VmHWM:"),
    }))
}
