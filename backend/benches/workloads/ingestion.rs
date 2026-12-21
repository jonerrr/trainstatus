//! Ingestion replay benchmark on local storage.

use super::{BenchRoot, fixture_root, memory_kib};
use anyhow::{Context, Result};
use backend::{
    app::LocalApplication,
    fixtures::{self, FixtureKind},
    network::dataset::NetworkDataset,
    operations::{
        identity::{RunId, eastern_service_date},
        source::CollectedSnapshot,
    },
    source::Source,
    sources::mta_bus::{realtime::MtaBusRealtime, static_data},
    storage::store::Storage,
    utils::clock::Clock,
};
use serde_json::{Value, json};
use std::time::Instant;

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
    let local = LocalApplication::open(Storage::open(bench_root.path())?, Clock::System)?;
    local.network.persist(mta_bus_dataset()?).await?;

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

    let trips: Vec<_> = (0..200)
        .map(|n| {
            let mut trip = template.0.clone();
            trip.id = RunId::arbitrary(&format!("bench-{n}"));
            trip.original_id = format!("bench-trip-{n}");
            trip.partition_date = eastern_service_date(trip.created_at);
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
            (trip, stops)
        })
        .collect();
    let input = CollectedSnapshot {
        source: Source::MtaBus,
        network_revision: local.network.network_index().get(Source::MtaBus),
        renormalize: None,
        trips,
        positions: vec![],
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
        "initial_ms": initial_ms,
        "replay_ms": replay_ms,
        "trips": first.trips.len(),
        "stop_times": first.stop_times.len(),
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
