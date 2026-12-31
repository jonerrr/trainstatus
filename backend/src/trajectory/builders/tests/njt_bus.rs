use super::super::super::{
    calculator::compute_trajectory,
    geometry::build_shape_geometry,
    types::{TrajectoryConfig, TrajectoryKnot, TrajectoryStop, VehicleLocations},
};
use super::*;
use crate::network::types::stop::{NjtBusStopData, StopData};
use crate::operations::types::{
    position::{NjtBusPositionData, OccupancyStatus, PositionData, VehicleObservation},
    trip::{BusStopTimeData, StopTimeData},
};
use geo::Point;
fn trip() -> (TripSnapshot, ShapeGeometry) {
    let shape = geo::LineString::from(vec![(-74.0, 40.7), (-73.99, 40.7)]);
    let geometry = build_shape_geometry(&shape, 6538).unwrap();
    let stops = [0.0, 0.5, 1.0]
        .iter()
        .enumerate()
        .map(|(i, f)| TrajectoryStop {
            stop_id: i.to_string(),
            arrival_unix: 1000.0 + i as f64 * 120.0,
            departure_unix: 1020.0 + i as f64 * 120.0,
            stop_distance_m: geometry.length_m * f,
            stop_time_data: StopTimeData::NjtBus(BusStopTimeData::default()),
            stop_data: StopData::NjtBus(NjtBusStopData {
                stop_code: i.to_string(),
            }),
        })
        .collect();
    (
        TripSnapshot {
            started_at: jiff::Timestamp::from_second(900).unwrap(),
            trip_id: crate::operations::identity::RunId::ZERO,
            route_id: "87".into(),
            route_color: "1A2B57".into(),
            direction: 0,
            shape,
            shape_key: "test".into(),
            shape_length_m: geometry.length_m,
            consist_length_m: None,
            consist_car_count: None,
            consist_car_length_m: None,
            stops,
            locations: VehicleLocations::Live(vec![]),
            as_of: jiff::Timestamp::from_second(1060).unwrap(),
        },
        geometry,
    )
}
fn position(trip: &TripSnapshot, at: i64, lon: f64) -> VehicleObservation {
    VehicleObservation {
        vehicle_id: "bus".into(),
        trip_id: Some(trip.trip_id),
        stop_id: Some("1".into()),
        updated_at: jiff::Timestamp::from_second(at).unwrap(),
        geom: Some(geo::Geometry::Point(Point::new(lon, 40.7)).into()),
        data: PositionData::NjtBus(NjtBusPositionData {
            occupancy_status: OccupancyStatus::Empty,
        }),
    }
}
fn knots(t: &TripSnapshot, g: &ShapeGeometry) -> GeneratedKnots {
    NjtBusBuilder.generate_knots(t, g).unwrap()
}
#[test]
fn schedule_fallback_preserves_reported_dwell_and_motion() {
    let (t, g) = trip();
    let k = knots(&t, &g);
    assert_eq!(k.knots.len(), 6);
    assert_eq!(k.knots[1].t_event - k.knots[0].t_event, 20.0);
    assert_eq!(k.knots[0].s_m, k.knots[1].s_m);
    let result = compute_trajectory(
        Source::NjtBus,
        &t,
        None,
        &g,
        &TrajectoryConfig::for_source(Source::NjtBus),
    )
    .unwrap();
    let motion = &result.trajectory.motion;
    assert!(motion.iter().all(|p| p.is_monotonic()));
    assert!(motion.iter().any(|p| p.evaluate(p.t1).s_m > p.a));
}
#[test]
fn gps_uses_observation_time_and_next_stop_ceiling() {
    let (mut t, g) = trip();
    t.locations = VehicleLocations::Live(vec![position(&t, 1050, -73.9975)]);
    let k = knots(&t, &g);
    assert!(k.stats.live_anchor_gap_m.is_some());
    let anchor = k.knots.iter().find(|k| k.t_event == 1050.0).unwrap();
    assert!((anchor.s_m - g.length_m * 0.25).abs() < 1.0);
    assert!(
        k.knots
            .iter()
            .all(|k| k.s_m <= t.stops[1].stop_distance_m + 1.0)
    );
    assert!(k.knots.iter().all(|k| k.t_event <= 1140.0));
}
#[test]
fn stale_future_offroute_and_invalid_gps_fall_back_to_schedule() {
    let (mut t, g) = trip();
    let expected = knots(&t, &g).knots;
    for (time, lon) in [
        (939, -73.9975),
        (1061, -73.9975),
        (1050, -73.0),
        (1050, f64::NAN),
    ] {
        t.locations = VehicleLocations::Live(vec![position(&t, time, lon)]);
        assert_eq!(knots(&t, &g).knots, expected);
    }
}
#[test]
fn newest_usable_fix_wins_and_behind_stop_does_not_truncate() {
    let (mut t, g) = trip();
    t.locations = VehicleLocations::Live(vec![
        position(&t, 1020, -73.9975),
        position(&t, 1050, -73.993),
    ]);
    let k = knots(&t, &g);
    assert!(k.knots.iter().any(|k| k.t_event == 1050.0));
    assert!(k.knots.iter().any(|k| k.s_m == t.shape_length_m));
}
#[test]
fn offroute_recorded_anchor_uses_origin_fallback() {
    let (mut t, g) = trip();
    t.stops.retain(|stop| stop.stop_distance_m > 1.0);
    t.locations = VehicleLocations::Historical(Some(crate::operations::history::GpsSample {
        observed_at: jiff::Timestamp::from_second(1050).unwrap(),
        point: Point::new(-73.0, 40.7),
    }));
    let expected = knots(
        &TripSnapshot {
            locations: VehicleLocations::Historical(None),
            ..t.clone()
        },
        &g,
    )
    .knots;
    assert_eq!(expected[0], TrajectoryKnot::new(900.0, 0.0));
    assert_eq!(knots(&t, &g).knots, expected);
}

#[test]
fn rejects_non_finite_stop_times() {
    let (mut t, g) = trip();
    t.stops[0].arrival_unix = f64::NAN;
    assert!(NjtBusBuilder.generate_knots(&t, &g).is_err());
}
