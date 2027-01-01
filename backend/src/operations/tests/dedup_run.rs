use crate::operations::identity::RunId;
use crate::operations::owner::select_poll_run_winner;
use crate::operations::source::CollectedVisit;
use crate::operations::types::trip::{NjtBusData, TripData, TripRun};
use crate::source::Source;
use jiff::{Timestamp, civil::Date};

fn trip(
    id: RunId,
    updated_at: jiff::Timestamp,
    vehicle: &str,
    partition: Date,
) -> (TripRun, Vec<CollectedVisit>) {
    (
        TripRun {
            id,
            original_id: "dup".into(),
            vehicle_id: vehicle.into(),
            route_id: "1".into(),
            shape_ids: vec![],
            direction: 0,
            created_at: updated_at,
            updated_at,
            partition_date: partition,
            data: TripData::NjtBus(NjtBusData {
                deviation: None,
                headsign: "A".into(),
            }),
        },
        vec![CollectedVisit {
            trip_id: id,
            stop_id: "STOP1".into(),
            stop_sequence: 1,
            arrival: updated_at,
            departure: updated_at,
            platform_edges: Vec::new(),
        }],
    )
}

#[test]
fn duplicate_run_id_picks_latest_updated_at_first_wins_on_tie() {
    let id = RunId::scheduled_bus(
        Source::NjtBus,
        "dup",
        Timestamp::now()
            .to_zoned_datetime(jiff::tz::TimeZone::UTC)
            .date(),
    );
    let day = jiff::civil::date(2026, 3, 1);
    let older = jiff::tz::TimeZone::UTC
        .to_timestamp(jiff::civil::date(2026, 3, 1).at(10, 0, 0, 0))
        .unwrap();
    let newer = older + jiff::SignedDuration::from_mins(5);

    let winner = select_poll_run_winner(
        vec![
            trip(id, older, "first-on-tie", day),
            trip(id, older, "second-on-tie", day),
            trip(id, newer, "newer", day),
        ],
        None,
    )
    .unwrap();
    assert_eq!(winner.0.vehicle_id, "newer");

    let winner = select_poll_run_winner(
        vec![
            trip(id, older, "first-on-tie", day),
            trip(id, older, "second-on-tie", day),
        ],
        None,
    )
    .unwrap();
    assert_eq!(winner.0.vehicle_id, "first-on-tie");

    // Sticky vehicle stays selected while it still reports even if another bus is newer.
    let sticky = select_poll_run_winner(
        vec![trip(id, older, "bus-a", day), trip(id, newer, "bus-b", day)],
        Some("bus-a"),
    )
    .unwrap();
    assert_eq!(sticky.0.vehicle_id, "bus-a");

    // When the sticky vehicle stops reporting, the newest remaining bus takes over.
    let failover = select_poll_run_winner(
        vec![trip(id, older, "bus-c", day), trip(id, newer, "bus-b", day)],
        Some("bus-a"),
    )
    .unwrap();
    assert_eq!(failover.0.vehicle_id, "bus-b");
}

#[test]
fn vehicle_matching_requires_one_distinct_compatible_run_in_either_order() {
    use crate::integrations::gtfs_realtime::link_scheduled_bus_positions;
    use crate::operations::identity::RunRef;
    use crate::operations::types::position::{
        NjtBusPositionData, PositionData, VehicleObservation,
    };
    let at = Timestamp::from_second(1_700_000_000).unwrap();
    let day = jiff::civil::date(2026, 3, 1);
    let next = day.tomorrow().unwrap();
    let first = trip(
        RunId::scheduled_bus(Source::NjtBus, "dup", day),
        at,
        "bus",
        day,
    );
    let second = trip(
        RunId::scheduled_bus(Source::NjtBus, "dup", next),
        at,
        "bus",
        next,
    );
    let expected = Some(RunRef::from(&first.0));
    let resolve = |rows: &[_], hint| {
        let mut positions = [VehicleObservation {
            vehicle_id: "bus".into(),
            trip_id: None,
            stop_id: None,
            updated_at: at,
            geom: None,
            data: PositionData::NjtBus(NjtBusPositionData {
                occupancy_status: Default::default(),
            }),
        }];
        link_scheduled_bus_positions(rows, &mut positions, vec![hint]);
        positions[0].trip_id
    };
    let mut rows = vec![first.clone(), first];
    assert_eq!(resolve(&rows, None), expected);
    assert_eq!(resolve(&rows, Some(("dup".into(), Some(next)))), None);
    rows.push(second);
    for _ in 0..2 {
        assert_eq!(resolve(&rows, None), None);
        assert_eq!(resolve(&rows, Some(("dup".into(), None))), None);
        assert_eq!(resolve(&rows, Some(("dup".into(), Some(day)))), expected);
        assert_eq!(resolve(&rows, Some(("other".into(), Some(day)))), None);
        rows.reverse();
    }
}
