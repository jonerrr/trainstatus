use super::{MtaBusRealtime, parse_bus_origin_time};
use crate::feed::{
    TripDescriptor, TripUpdate, VehicleDescriptor,
    trip_update::{StopTimeEvent, StopTimeUpdate},
};
use crate::operations::types::trip::{BusStopTimeData, StopScheduleRelationship, StopTimeData};
use chrono::DateTime;

#[test]
fn origin_centiminutes_preserve_minutes_fraction_and_overnight_offset() {
    assert_eq!(
        parse_bus_origin_time("QV_A6-Weekday-SDon-070500_Q45_552"),
        Some(42_300)
    );
    assert_eq!(
        parse_bus_origin_time("QV_A6-Weekday-SDon-070550_Q45_552"),
        Some(42_330)
    );
    assert_eq!(
        parse_bus_origin_time("QV_A6-Weekday-SDon-162000_Q45_552"),
        Some(97_200)
    );
    assert_eq!(parse_bus_origin_time("nonstandard"), None);
    assert_eq!(parse_bus_origin_time("QV_invalid_Q45_552"), None);
}

#[test]
fn process_trip_populates_visit_updated_at_and_schedule_relationships() {
    let observed_at = DateTime::from_timestamp(1_791_340_700, 0).unwrap();
    let stop_update = |seq, rel| StopTimeUpdate {
        stop_sequence: Some(seq),
        stop_id: Some(format!("50000{seq}")),
        arrival: Some(StopTimeEvent {
            time: Some(1_791_340_800 + i64::from(seq) * 60),
            ..Default::default()
        }),
        departure: None,
        schedule_relationship: rel,
        ..Default::default()
    };
    let update = TripUpdate {
        trip: TripDescriptor {
            trip_id: Some("QV_A6-Weekday-SDon-070500_Q45_552".into()),
            route_id: Some("MTA NYCT_Q45".into()),
            direction_id: Some(0),
            start_date: Some("20261006".into()),
            ..Default::default()
        },
        vehicle: Some(VehicleDescriptor {
            id: Some("MTA NYCT_7113".into()),
            ..Default::default()
        }),
        timestamp: Some(observed_at.timestamp() as u64),
        stop_time_update: vec![
            stop_update(1, None),
            stop_update(2, Some(1)),
            stop_update(3, Some(2)),
            stop_update(4, Some(3)),
        ],
        ..Default::default()
    };
    let (trip, visits) = MtaBusRealtime.process_trip(update, None);
    let trip = trip.unwrap();
    assert_eq!(trip.updated_at, observed_at);
    assert_eq!(visits.len(), 4);
    for visit in &visits {
        assert_eq!(visit.updated_at, observed_at);
    }
    assert_eq!(
        visits
            .iter()
            .map(|visit| visit.data.clone())
            .collect::<Vec<_>>(),
        vec![
            StopTimeData::MtaBus(BusStopTimeData {
                schedule_relationship: StopScheduleRelationship::Scheduled,
            }),
            StopTimeData::MtaBus(BusStopTimeData {
                schedule_relationship: StopScheduleRelationship::Skipped,
            }),
            StopTimeData::MtaBus(BusStopTimeData {
                schedule_relationship: StopScheduleRelationship::NoData,
            }),
            StopTimeData::MtaBus(BusStopTimeData {
                schedule_relationship: StopScheduleRelationship::Unscheduled,
            }),
        ]
    );
}
