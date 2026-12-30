use super::*;
use crate::feed::trip_update::{StopTimeEvent, StopTimeUpdate};
use crate::network::dataset::NetworkDataset;
use crate::network::schedule::{
    ScheduledStopTime, ScheduledTrip, ScheduledTripEntry, TripTemplate,
};
use crate::operations::types::trip::{BusStopTimeData, StopScheduleRelationship, StopTimeData};

fn time(value: &str) -> Timestamp {
    value.parse().unwrap()
}

fn scheduled(date: &str, start: &str, end: &str) -> ScheduledTrip {
    let date = jiff::civil::Date::strptime("%Y%m%d", date).unwrap();
    let origin =
        crate::network::expansion::gtfs_datetime(date, 0, &Source::NjtBus.timezone()).unwrap();
    let elapsed = |value: &str| u32::try_from((time(value) - origin).as_secs()).unwrap();
    ScheduledTrip {
        template: std::sync::Arc::new(TripTemplate {
            trip_id: "overnight".into(),
            route_id: "553".into(),
            headsign: "Atlantic City".into(),
            direction_id: 1,
            start_seconds: elapsed(start),
            stop_times: vec![ScheduledStopTime {
                stop_id: "31717".into(),
                stop_sequence: 1,
                arrival: elapsed(end),
                departure: elapsed(end),
            }],
        }),
        start_date: date,
    }
}

fn revision(trips: Vec<ScheduledTrip>) -> NetworkRevision {
    let mut dataset = NetworkDataset::new(Source::NjtBus);
    dataset.scheduled_trips = trips;
    let mut revision = NetworkRevision::from_dataset(&dataset);
    revision.set_schedules(
        dataset
            .scheduled_trips
            .into_iter()
            .map(|trip| ScheduledTripEntry {
                trip,
                expires_at: time("2026-10-16T00:00:00Z"),
            }),
    );
    revision
}

fn update() -> TripUpdate {
    TripUpdate {
        trip: crate::feed::TripDescriptor {
            trip_id: Some("overnight".into()),
            ..Default::default()
        },
        vehicle: Some(crate::feed::VehicleDescriptor {
            id: Some("17113".into()),
            ..Default::default()
        }),
        ..Default::default()
    }
}

#[test]
fn missing_date_keeps_the_same_run_identity_across_new_york_midnight() {
    let revision = revision(vec![
        scheduled("20261013", "2026-10-14T03:50:00Z", "2026-10-14T04:30:00Z"),
        scheduled("20261014", "2026-10-15T03:50:00Z", "2026-10-15T04:30:00Z"),
    ]);
    let before =
        NjtBusRealtime::process_trip(update(), &revision, Some(time("2026-10-14T03:59:00Z")))
            .0
            .unwrap();
    let after =
        NjtBusRealtime::process_trip(update(), &revision, Some(time("2026-10-14T04:01:00Z")))
            .0
            .unwrap();
    assert_eq!(before.id, after.id);
    assert_eq!(after.created_at, time("2026-10-14T03:50:00Z"));
    assert_eq!(after.route_id, "553");
    assert_eq!(after.direction, 1);
}

#[test]
fn a_gtfs_start_after_24_hours_keeps_its_previous_service_date() {
    let revision = revision(vec![scheduled(
        "20261013",
        "2026-10-14T04:10:00Z",
        "2026-10-14T04:30:00Z",
    )]);
    let mut update = update();
    update.trip.start_time = Some("24:10:00".into());
    let run = NjtBusRealtime::process_trip(update, &revision, Some(time("2026-10-14T04:15:00Z")))
        .0
        .unwrap();
    assert_eq!(run.created_at, time("2026-10-14T04:10:00Z"));
}

#[test]
fn overlapping_service_dates_are_isolated_instead_of_guessing_a_run() {
    let revision = revision(vec![
        scheduled("20261013", "2026-10-14T03:50:00Z", "2026-10-14T04:30:00Z"),
        scheduled("20261014", "2026-10-14T04:20:00Z", "2026-10-14T05:00:00Z"),
    ]);
    let observed = time("2026-10-14T04:25:00Z");
    assert!(
        NjtBusRealtime::process_trip(update(), &revision, Some(observed))
            .0
            .is_none()
    );
    // An explicit provider date still disambiguates the same schedules.
    let mut explicit = update();
    explicit.trip.start_date = Some("20261013".into());
    let run = NjtBusRealtime::process_trip(explicit, &revision, Some(observed))
        .0
        .unwrap();
    assert_eq!(run.created_at, time("2026-10-14T03:50:00Z"));
}

#[test]
fn capture_clock_controls_expiry_and_update_timestamp_can_supply_it() {
    let observed = time("2026-10-14T04:25:00Z");
    assert!(
        NjtBusRealtime::process_trip(update(), &revision(vec![]), Some(observed))
            .0
            .is_none()
    );
    let mut revision = revision(vec![]);
    revision.set_schedules([ScheduledTripEntry {
        trip: scheduled("20261013", "2026-10-14T03:50:00Z", "2026-10-14T04:30:00Z"),
        expires_at: observed + jiff::SignedDuration::from_secs(1),
    }]);
    let mut active = update();
    active.timestamp = Some(observed.as_second() as u64);
    let run = NjtBusRealtime::process_trip(active, &revision, None)
        .0
        .unwrap();
    assert_eq!(
        run.id,
        RunId::scheduled_bus(Source::NjtBus, "overnight", jiff::civil::date(2026, 10, 13))
    );
    assert_eq!(run.original_id, "overnight");
    assert_eq!(run.vehicle_id, "17113");
    assert_eq!(run.created_at, time("2026-10-14T03:50:00Z"));
    let mut expired = update();
    expired.timestamp = Some((observed + jiff::SignedDuration::from_secs(1)).as_second() as u64);
    assert!(
        NjtBusRealtime::process_trip(expired, &revision, None)
            .0
            .is_none()
    );
}

#[test]
fn missing_observation_and_date_never_invent_a_polling_identity() {
    let revision = revision(vec![scheduled(
        "20261013",
        "2026-10-14T03:50:00Z",
        "2026-10-14T04:30:00Z",
    )]);
    assert!(
        NjtBusRealtime::process_trip(update(), &revision, None)
            .0
            .is_none()
    );
}

#[test]
fn process_trip_populates_visit_updated_at_and_schedule_relationships() {
    let revision = revision(vec![scheduled(
        "20261013",
        "2026-10-14T03:50:00Z",
        "2026-10-14T04:30:00Z",
    )]);
    let observed = time("2026-10-14T03:59:00Z");
    let stop_update = |seq, rel| StopTimeUpdate {
        stop_sequence: Some(seq),
        stop_id: Some("31717".into()),
        arrival: Some(StopTimeEvent {
            time: Some(observed.as_second() + i64::from(seq) * 60),
            ..Default::default()
        }),
        departure: None,
        schedule_relationship: rel,
        ..Default::default()
    };
    let mut update = update();
    update.timestamp = Some(observed.as_second() as u64);
    update.stop_time_update = vec![
        stop_update(1, None),
        stop_update(2, Some(1)),
        stop_update(3, Some(2)),
        stop_update(4, Some(3)),
    ];
    let (trip, visits) = NjtBusRealtime::process_trip(update, &revision, None);
    let trip = trip.unwrap();
    assert_eq!(trip.updated_at, observed);
    assert_eq!(visits.len(), 4);
    for visit in &visits {
        assert_eq!(visit.updated_at, observed);
    }
    assert_eq!(
        visits
            .iter()
            .map(|visit| visit.data.clone())
            .collect::<Vec<_>>(),
        vec![
            StopTimeData::NjtBus(BusStopTimeData {
                schedule_relationship: StopScheduleRelationship::Scheduled,
            }),
            StopTimeData::NjtBus(BusStopTimeData {
                schedule_relationship: StopScheduleRelationship::Skipped,
            }),
            StopTimeData::NjtBus(BusStopTimeData {
                schedule_relationship: StopScheduleRelationship::NoData,
            }),
            StopTimeData::NjtBus(BusStopTimeData {
                schedule_relationship: StopScheduleRelationship::Unscheduled,
            }),
        ]
    );
}

#[test]
fn process_trip_remaps_child_stop_id_before_resolving_visit_sequence() {
    let mut revision = revision(vec![scheduled(
        "20261013",
        "2026-10-14T03:50:00Z",
        "2026-10-14T04:30:00Z",
    )]);
    std::sync::Arc::make_mut(&mut revision.stop_remap).insert("gate-1".into(), "31717".into());
    let observed = time("2026-10-14T03:59:00Z");
    let mut update = update();
    update.timestamp = Some(observed.as_second() as u64);
    update.stop_time_update = vec![StopTimeUpdate {
        stop_sequence: None,
        stop_id: Some("gate-1".into()),
        arrival: Some(StopTimeEvent {
            time: Some(observed.as_second() + 60),
            ..Default::default()
        }),
        departure: None,
        ..Default::default()
    }];
    let (trip, visits) = NjtBusRealtime::process_trip(update, &revision, None);
    assert!(trip.is_some());
    assert_eq!(visits.len(), 1);
    assert_eq!(visits[0].stop_id, "31717");
    assert_eq!(visits[0].stop_sequence, 1);
}

#[test]
fn process_vehicle_falls_back_to_nonempty_label_and_rejects_empty_descriptor() {
    let observed = time("2026-10-14T03:59:00Z");
    let make = |id: Option<&str>, label: Option<&str>| VehiclePosition {
        vehicle: Some(crate::feed::VehicleDescriptor {
            id: id.map(str::to_owned),
            label: label.map(str::to_owned),
            ..Default::default()
        }),
        position: Some(crate::feed::Position {
            latitude: 40.7,
            longitude: -74.0,
            ..Default::default()
        }),
        ..Default::default()
    };
    let label_only = NjtBusRealtime::process_vehicle(make(Some(""), Some("BUS-9")), Some(observed))
        .expect("label fallback should succeed");
    assert_eq!(label_only.vehicle_id, "BUS-9");
    assert!(NjtBusRealtime::process_vehicle(make(Some(""), Some("")), Some(observed)).is_none());
}
