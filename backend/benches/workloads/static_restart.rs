//! Full captured NJT static schedule import and restart memory benchmark.

use super::{BenchRoot, fixture_root, memory_kib};
use anyhow::{Context, Result, ensure};
use backend::{
    app::LocalApplication,
    config::MapAssetsConfig,
    network::{dataset::NetworkDataset, expansion::expand_gtfs},
    source::Source,
    sources::njt_bus::{
        patterns::PatternFeature,
        static_data::{build_static_dataset_from_patterns, prepare_schedule_template},
    },
    storage::store::Storage,
    utils::clock::Clock,
};
use gtfs_structures::{Gtfs, GtfsReader};
use jiff::Timestamp;
use serde_json::{Value, json};
use std::{collections::HashSet, fs, time::Instant};

fn rss_kib() -> u64 {
    memory_kib("VmRSS:")
}

fn shift_service_dates(dataset: &mut NetworkDataset, days: i64) {
    let offset = jiff::ToSpan::days(days);
    for trip in &mut dataset.scheduled_trips {
        trip.start_date = trip.start_date.checked_add(offset).expect("valid date");
    }
}

pub async fn run() -> Result<Value> {
    let root = fixture_root().join("njt_bus/static/basic/raw");
    let start = Instant::now();
    let gtfs = GtfsReader::default()
        .read_shapes(false)
        .raw()
        .read_from_reader(fs::File::open(root.join("gtfs.zip"))?)
        .and_then(Gtfs::try_from)?;
    let features: Vec<PatternFeature> =
        serde_json::from_slice(&fs::read(root.join("operating_patterns.json"))?)?;
    let mut dataset = build_static_dataset_from_patterns(&gtfs, features).dataset;
    let captured_at = Timestamp::from_second(1_791_340_688).context("capture timestamp")?;
    dataset.scheduled_trips =
        expand_gtfs(&gtfs, captured_at, &Source::NjtBus.timezone(), |template| {
            prepare_schedule_template(template, &dataset.stop_remap);
        });
    let expanded = dataset.scheduled_trips.len();
    ensure!(
        expanded > 0,
        "capture service calendar must cover the explicit capture date"
    );
    let build_ms = start.elapsed().as_secs_f64() * 1000.0;
    let build_rss_kib = rss_kib();
    drop(gtfs);

    // First import models yesterday/today, then roll into today/tomorrow while
    // the old revision is pinned. This includes retained overnight schedules.
    shift_service_dates(&mut dataset, -1);
    let mut retained_keys: HashSet<_> = dataset
        .scheduled_trips
        .iter()
        .map(|trip| (trip.template.trip_id.clone(), trip.start_date))
        .collect();
    let bench_root = BenchRoot::new("static-restart")?;
    let storage = Storage::open(bench_root.path())?;
    let local = LocalApplication::open(
        storage.clone(),
        Clock::System,
        MapAssetsConfig::default(),
        None,
    )?;
    let retained_dataset = dataset.clone();

    let start = Instant::now();
    local.network.persist(dataset).await?;
    let import_ms = start.elapsed().as_secs_f64() * 1000.0;

    let mut dataset = retained_dataset;
    let old = local
        .network
        .network_index()
        .get(Source::NjtBus)
        .context("initial NJT revision")?;
    shift_service_dates(&mut dataset, 1);
    let replaced_dates: HashSet<_> = dataset
        .scheduled_trips
        .iter()
        .map(|trip| trip.start_date)
        .collect();
    retained_keys.retain(|(_, date)| !replaced_dates.contains(date));
    retained_keys.extend(
        dataset
            .scheduled_trips
            .iter()
            .map(|trip| (trip.template.trip_id.clone(), trip.start_date)),
    );
    let restored_expected = retained_keys.len();
    drop(retained_keys);

    // Re-import while a worker pins the previous revision to measure overlap.
    local.network.persist(dataset).await?;
    let overlap_rss_kib = rss_kib();
    drop(old);
    let steady_rss_kib = rss_kib();
    drop(local);
    drop(storage);

    let start = Instant::now();
    let storage = Storage::open(bench_root.path())?;
    let restart = LocalApplication::open(storage, Clock::System, MapAssetsConfig::default(), None)?;
    let restart_ms = start.elapsed().as_secs_f64() * 1000.0;
    let restored = restart
        .network
        .network_index()
        .get(Source::NjtBus)
        .context("restored NJT revision")?;
    let restored_count: usize = restored
        .scheduled_trips
        .values()
        .map(|dates| dates.len())
        .sum();
    assert_eq!(restored_count, restored_expected);

    Ok(json!({
        "workload": "static_restart",
        "expanded": expanded,
        "retained_total": restored_count,
        "build_ms": build_ms,
        "import_ms": import_ms,
        "restart_ms": restart_ms,
        "build_rss_kib": build_rss_kib,
        "overlap_rss_kib": overlap_rss_kib,
        "steady_rss_kib": steady_rss_kib,
        "restart_rss_kib": rss_kib(),
        "peak_rss_kib": memory_kib("VmHWM:"),
    }))
}
