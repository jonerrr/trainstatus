//! Multi-day retention, archival, and schedule-expiry benchmark using a controlled clock.

use super::{BenchRoot, fixture_root, memory_kib, process_write_bytes, storage_breakdown};
use anyhow::{Context, Result, ensure};
use backend::{
    app::LocalApplication,
    config::MapAssetsConfig,
    fixtures::{self, FixtureKind},
    network::{dataset::NetworkDataset, expansion::expand_gtfs},
    operations::{
        identity::{RunId, service_date},
        source::CollectedSnapshot,
        types::trip::{StopVisit, TripRun},
    },
    source::Source,
    sources::{
        mta_bus::{realtime::MtaBusRealtime, static_data as mta_bus_static},
        njt_bus::{
            patterns::PatternFeature,
            static_data::{build_static_dataset_from_patterns, prepare_schedule_template},
        },
    },
    storage::store::Storage,
    utils::clock::Clock,
};
use gtfs_structures::{Gtfs, GtfsReader};
use jiff::{SignedDuration, Timestamp};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    fs,
    sync::{Arc, Mutex},
    time::Instant,
};

fn mta_bus_dataset() -> Result<NetworkDataset> {
    let root = fixture_root();
    let manifest =
        fixtures::load_manifest_for(&root, Source::MtaBus, FixtureKind::Static, "basic")?;
    let infrastructure = fixtures::read_json_payload(&root, &manifest, "infrastructure")?;
    let oba = fixtures::read_json_payload(&root, &manifest, "oba")?;
    mta_bus_static::build_static_dataset_from_fixtures(infrastructure, oba)
}

fn njt_dataset_at(at: Timestamp) -> Result<NetworkDataset> {
    let root = fixture_root().join("njt_bus/static/basic/raw");
    let gtfs = GtfsReader::default()
        .read_shapes(false)
        .raw()
        .read_from_reader(fs::File::open(root.join("gtfs.zip"))?)
        .and_then(Gtfs::try_from)?;
    let features: Vec<PatternFeature> =
        serde_json::from_slice(&fs::read(root.join("operating_patterns.json"))?)?;
    let mut dataset = build_static_dataset_from_patterns(&gtfs, features).dataset;
    dataset.scheduled_trips = expand_gtfs(&gtfs, at, &Source::NjtBus.timezone(), |template| {
        prepare_schedule_template(template, &dataset.stop_remap);
    });
    Ok(dataset)
}

fn build_batch(
    template: &(TripRun, Vec<StopVisit>),
    label: &str,
    count: usize,
    at: Timestamp,
    revision: Option<Arc<backend::network::index::NetworkRevision>>,
) -> CollectedSnapshot {
    let partition_date = service_date(Source::MtaBus, at);
    let trips = (0..count)
        .map(|n| {
            let mut trip = template.0.clone();
            trip.id = RunId::arbitrary(&format!("{label}-{n}"));
            trip.original_id = format!("{label}-trip-{n}");
            trip.partition_date = partition_date;
            trip.created_at = at;
            trip.updated_at = at;
            let stops = template
                .1
                .iter()
                .take(12)
                .enumerate()
                .map(|(i, s)| {
                    let mut stop = s.clone();
                    stop.trip_id = trip.id;
                    let ts = at + SignedDuration::from_mins(i as i64 * 2);
                    stop.arrival = ts;
                    stop.departure = ts;
                    stop
                })
                .collect();
            (trip, stops)
        })
        .collect();
    CollectedSnapshot {
        source: Source::MtaBus,
        network_revision: revision,
        renormalize: None,
        trips,
        positions: vec![],
    }
}

pub async fn run() -> Result<Value> {
    let bench_root = BenchRoot::new("retention")?;
    let initial_writes = process_write_bytes()?;

    // Controlled clock spanning 3+ days across Eastern midnight and NJT 48h expiry.
    let t0: Timestamp = "2026-10-06T01:00:00Z".parse()?;
    let t1: Timestamp = "2026-10-06T06:00:00Z".parse()?; // +5h, crosses Eastern midnight (04:00Z) and outside [t0, t0+4h]
    let t2: Timestamp = "2026-10-07T06:00:00Z".parse()?; // +29h
    let t3: Timestamp = "2026-10-08T02:00:00Z".parse()?; // +49h, past 48h NJT schedule expiry

    let njt_capture_at = Timestamp::from_second(1_791_340_688).context("capture timestamp")?;
    let mut njt_day0 = njt_dataset_at(njt_capture_at)?;
    for trip in &mut njt_day0.scheduled_trips {
        trip.start_date = t0.to_zoned_datetime(jiff::tz::TimeZone::UTC).date();
    }
    let initial_njt_keys: HashSet<_> = njt_day0
        .scheduled_trips
        .iter()
        .map(|trip| {
            (
                trip.template.trip_id.clone(),
                trip.start_date.strftime("%Y%m%d").to_string(),
            )
        })
        .collect();
    ensure!(
        !initial_njt_keys.is_empty(),
        "retention benchmark requires non-empty NJT schedules"
    );

    let mut njt_day3 = njt_day0.clone();
    for trip in &mut njt_day3.scheduled_trips {
        trip.start_date = t3.to_zoned_datetime(jiff::tz::TimeZone::UTC).date();
    }

    let root = fixture_root();
    let manifest =
        fixtures::load_manifest_for(&root, Source::MtaBus, FixtureKind::Realtime, "basic")?;
    let feed = fixtures::read_gtfs_realtime_payload(&root, &manifest, "trip_updates")?;
    let fixture = MtaBusRealtime.build_snapshot(vec![feed], vec![]);
    let template = fixture
        .trips
        .into_iter()
        .find(|(_trip, stops)| stops.len() >= 12)
        .context("fixture trip with at least 12 stops")?;

    let time = Arc::new(Mutex::new(t0));
    let clock = Clock::Recorded(time.clone());
    let local = LocalApplication::open(
        Storage::open(bench_root.path())?,
        clock.clone(),
        MapAssetsConfig::default(),
        None,
    )?;
    local.network.persist(mta_bus_dataset()?).await?;
    local.network.persist(njt_day0).await?;

    let ingest_started = Instant::now();
    let bus_rev = local.network.network_index().get(Source::MtaBus);
    let batch0 = build_batch(&template, "day0", 40, t0, bus_rev.clone());
    let day0_ids: HashSet<_> = batch0.trips.iter().map(|(trip, _)| trip.id).collect();
    local.ingestor.ingest(batch0).await?;

    // Advance past 2h hot cutoff and Eastern midnight so day0 trips checkpoint and archive.
    *time.lock().unwrap() = t1;
    let batch1 = build_batch(&template, "day1", 40, t1, bus_rev.clone());
    local.ingestor.ingest(batch1).await?;

    *time.lock().unwrap() = t2;
    let batch2 = build_batch(&template, "day2", 40, t2, bus_rev.clone());
    local.ingestor.ingest(batch2).await?;

    // Advance past NJT 48h expiry and persist a fresh schedule revision.
    *time.lock().unwrap() = t3;
    local.network.persist(njt_day3).await?;
    let updated_njt = local
        .network
        .network_index()
        .get(Source::NjtBus)
        .context("updated NJT revision")?;
    let remaining_njt_keys: HashSet<_> = updated_njt
        .scheduled_trips
        .iter()
        .flat_map(|(trip_id, dates)| {
            dates
                .keys()
                .map(move |date| (trip_id.clone(), date.clone()))
        })
        .collect();
    let expired_schedules_dropped = initial_njt_keys
        .iter()
        .filter(|key| !remaining_njt_keys.contains(*key))
        .count();
    ensure!(
        expired_schedules_dropped == initial_njt_keys.len(),
        "expected all expired day0 NJT schedules to drop after 49h (dropped {expired_schedules_dropped}/{})",
        initial_njt_keys.len()
    );

    let batch3 = build_batch(&template, "day3", 25, t3, bus_rev);
    let live_expected_ids: HashSet<_> = batch3.trips.iter().map(|(trip, _)| trip.id).collect();
    let last_committed = local.ingestor.ingest(batch3).await?;
    let live_actual_ids: HashSet<_> = last_committed.trips.iter().map(|trip| trip.id).collect();
    ensure!(
        live_actual_ids == live_expected_ids,
        "live membership does not match latest poll"
    );
    let ingest_ms = ingest_started.elapsed().as_secs_f64() * 1000.0;

    drop(local);
    let breakdown = storage_breakdown(bench_root.path())?;
    let bytes = breakdown.values().sum::<u64>();
    let writes = process_write_bytes()? - initial_writes;

    let reopen_started = Instant::now();
    let reopened = LocalApplication::open(
        Storage::open(bench_root.path())?,
        clock,
        MapAssetsConfig::default(),
        None,
    )?;
    let reopen_ms = reopen_started.elapsed().as_secs_f64() * 1000.0;

    let history = reopened.ingestor.history();
    let query_started = Instant::now();
    let archived_day0 = history.load(Source::MtaBus, t0, None).await?;
    let _day1 = history.load(Source::MtaBus, t1, None).await?;
    let _day2 = history.load(Source::MtaBus, t2, None).await?;
    let day3 = history.load(Source::MtaBus, t3, None).await?;
    let history_query_ms = query_started.elapsed().as_secs_f64() * 1000.0;

    let recovered_day0_ids: HashSet<_> = archived_day0.trips.iter().map(|trip| trip.id).collect();
    ensure!(
        recovered_day0_ids == day0_ids,
        "archived day0 trips did not survive archival and reopen"
    );
    ensure!(
        !archived_day0.stop_times.is_empty(),
        "archived day0 stop visits did not survive archival and reopen"
    );
    let recovered_day3_ids: HashSet<_> = day3.trips.iter().map(|trip| trip.id).collect();
    ensure!(
        recovered_day3_ids == live_expected_ids,
        "latest day3 trips missing after reopen"
    );

    Ok(json!({
        "workload": "retention",
        "ingest_ms": ingest_ms,
        "reopen_ms": reopen_ms,
        "history_query_ms": history_query_ms,
        "archived_trips": archived_day0.trips.len(),
        "expired_schedules_dropped": expired_schedules_dropped,
        "store_bytes": bytes,
        "store_bytes_by_path": breakdown,
        "peak_rss_kib": memory_kib("VmHWM:"),
        "process_write_bytes": writes,
    }))
}
