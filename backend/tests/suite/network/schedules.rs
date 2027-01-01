use crate::support::{TestContext, fixtures::fixed_time, njt_bus_dataset, test_owners};
use backend::network::schedule::{ScheduledTrip, TripTemplate};
use backend::source::Source;
use backend::utils::clock::Clock;

fn scheduled_trip() -> ScheduledTrip {
    ScheduledTrip {
        template: std::sync::Arc::new(TripTemplate {
            trip_id: "schedule-restart".into(),
            route_id: "87".into(),
            headsign: "Journal Square".into(),
            direction_id: 1,
            start_seconds: u32::try_from(
                (fixed_time()
                    - backend::network::expansion::gtfs_datetime(
                        jiff::civil::date(2026, 5, 28),
                        0,
                        &Source::NjtBus.timezone(),
                    )
                    .unwrap())
                .as_secs(),
            )
            .unwrap(),
            stop_times: vec![],
        }),
        start_date: jiff::civil::date(2026, 5, 28),
    }
}

#[tokio::test]
async fn schedules_restore_after_restart_and_empty_import_replaces_them() {
    let ctx = TestContext::new();
    let storage = ctx.storage();
    let stores = test_owners(storage.clone(), Clock::System);
    let mut dataset = njt_bus_dataset();
    dataset.scheduled_trips = vec![scheduled_trip()];
    stores.network.persist(dataset.clone()).await.unwrap();
    let restarted = test_owners(storage.clone(), Clock::System);
    let revision = restarted
        .network
        .network_index()
        .get(Source::NjtBus)
        .unwrap();
    let original_expiry = stores
        .network
        .network_index()
        .get(Source::NjtBus)
        .unwrap()
        .scheduled_trips["schedule-restart"]["20260528"]
        .expires_at;
    assert_eq!(
        revision.scheduled_trips["schedule-restart"]["20260528"].expires_at, original_expiry,
        "restart preserves the exact absolute TTL"
    );
    let trip = revision
        .scheduled_trip("schedule-restart", "20260528", fixed_time())
        .unwrap();
    assert_eq!(trip.template.headsign, "Journal Square");
    assert_eq!(trip.template.direction_id, 1);
    assert_eq!(
        trip.start_time(&Source::NjtBus.timezone()),
        Some(fixed_time())
    );
    assert!(
        revision
            .scheduled_trip("schedule-restart", "20260529", fixed_time())
            .is_none()
    );
    dataset.scheduled_trips.clear();
    stores.network.persist(dataset).await.unwrap();
    let empty = test_owners(storage, Clock::System)
        .network
        .network_index()
        .get(Source::NjtBus)
        .unwrap();
    assert!(empty.scheduled_trips.is_empty());
    assert_eq!(
        revision
            .scheduled_trip("schedule-restart", "20260528", fixed_time())
            .unwrap()
            .template
            .headsign,
        "Journal Square",
        "pinned earlier revision keeps its schedules"
    );
}

#[tokio::test]
async fn rollover_retains_previous_service_day_while_importing_new_dates() {
    let ctx = TestContext::new();
    let storage = ctx.storage();
    let stores = test_owners(storage.clone(), Clock::System);
    let mut dataset = njt_bus_dataset();
    let trip = scheduled_trip();
    let mut tomorrow = trip.clone();
    tomorrow.start_date = jiff::civil::date(2026, 5, 29);
    dataset.scheduled_trips = vec![trip, tomorrow.clone()];
    stores.network.persist(dataset.clone()).await.unwrap();
    std::sync::Arc::make_mut(&mut tomorrow.template).headsign = "Updated next day".into();
    let mut next_day = tomorrow.clone();
    next_day.start_date = jiff::civil::date(2026, 5, 30);
    dataset.scheduled_trips = vec![tomorrow, next_day];
    stores.network.persist(dataset).await.unwrap();
    let published = stores.network.network_index().get(Source::NjtBus).unwrap();
    assert_eq!(
        published
            .scheduled_trip("schedule-restart", "20260528", fixed_time())
            .unwrap()
            .template
            .headsign,
        "Journal Square"
    );
    assert_eq!(
        published
            .scheduled_trip("schedule-restart", "20260529", fixed_time())
            .unwrap()
            .template
            .headsign,
        "Updated next day"
    );
    let restored = test_owners(storage, Clock::System)
        .network
        .network_index()
        .get(Source::NjtBus)
        .unwrap();
    assert!(std::sync::Arc::ptr_eq(
        &restored.scheduled_trips["schedule-restart"]["20260529"]
            .trip
            .template,
        &restored.scheduled_trips["schedule-restart"]["20260530"]
            .trip
            .template,
    ));
    assert_eq!(
        restored
            .scheduled_trip("schedule-restart", "20260528", fixed_time())
            .unwrap()
            .start_time(&Source::NjtBus.timezone()),
        Some(fixed_time())
    );
}
