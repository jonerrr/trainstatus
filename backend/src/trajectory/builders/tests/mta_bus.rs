use super::super::super::{
    geometry::build_shape_geometry,
    interpolation::{evaluate_motion, pchip_motion},
    types::{TrajectoryStop, VehicleLocations},
};
use super::*;
use crate::network::types::stop::{CompassDirection, MtaBusStopData};
use crate::operations::types::{
    position::{MtaBusPositionData, PositionData, VehicleObservation},
    trip::{BusStopTimeData, StopTimeData},
};
use geo::LineString;

fn make_stop(stop_id: &str, arrival_unix: f64, stop_distance_m: f64) -> TrajectoryStop {
    TrajectoryStop {
        stop_id: stop_id.to_string(),
        arrival_unix,
        departure_unix: arrival_unix, // same in the feed
        stop_distance_m,
        stop_time_data: StopTimeData::MtaBus(BusStopTimeData::default()),
        stop_data: StopData::MtaBus(MtaBusStopData {
            bearing: None,
            is_boardable: true,
            direction: CompassDirection::Unknown,
        }),
    }
}

fn make_trip(stops: Vec<TrajectoryStop>, shape_length_m: f64) -> TripSnapshot {
    let coords: Vec<geo::Coord<f64>> = vec![
        geo::Coord { x: -74.0, y: 40.7 },
        geo::Coord { x: -73.9, y: 40.8 },
    ];
    TripSnapshot {
        started_at: jiff::Timestamp::from_second(900).unwrap(),
        trip_id: crate::operations::identity::RunId::ZERO,
        route_id: "M15".to_string(),
        route_color: "FF0000".to_string(),
        direction: 0,
        shape: LineString::new(coords),
        shape_key: "test".to_string(),
        shape_length_m,
        consist_length_m: None,
        consist_car_count: None,
        consist_car_length_m: None,
        stops,
        locations: VehicleLocations::Live(vec![]),
        as_of: jiff::Timestamp::now(),
    }
}

#[test]
fn dwell_knots_preserve_stationary_plateau() {
    let stops = vec![make_stop("A", 1000.0, 200.0), make_stop("B", 1120.0, 400.0)];
    let mut trip = make_trip(stops, 500.0);
    trip.stops[0].departure_unix += 15.0;
    let shape_geom = build_shape_geometry(&trip.shape, 6538).unwrap();
    let result = MtaBusBuilder.generate_knots(&trip, &shape_geom).unwrap();

    let motion = pchip_motion(&result.knots).unwrap();
    for t in [1005.0, 1014.9] {
        let state = evaluate_motion(&motion, t);
        assert_eq!(state.s_m, 200.0);
        assert_eq!(state.v_mps, 0.0);
    }
    assert!(evaluate_motion(&motion, 1020.0).s_m > 200.0);
}

#[test]
fn stop_beyond_shape_length_clamps_to_shape_end() {
    let shape_length = 500.0;
    let stops = vec![make_stop("A", 1000.0, shape_length + 25.0)];
    let trip = make_trip(stops, shape_length);
    let shape_geom = build_shape_geometry(&trip.shape, 6538).unwrap();
    let result = MtaBusBuilder.generate_knots(&trip, &shape_geom).unwrap();

    assert!(!result.knots.is_empty());
    for (i, k) in result.knots.iter().enumerate() {
        assert!(
            k.t_event.is_finite() && k.s_m.is_finite(),
            "knot {i} must be finite: t_event={}, s_m={}",
            k.t_event,
            k.s_m
        );
        assert_eq!(k.s_m, shape_length);
    }
}

fn make_position(stop_id: &str, lon: f64, lat: f64) -> VehicleObservation {
    VehicleObservation {
        vehicle_id: "v1".to_string(),
        trip_id: None,
        stop_id: Some(stop_id.to_string()),
        updated_at: jiff::Timestamp::now(),
        data: PositionData::MtaBus(MtaBusPositionData {
            bearing: 0.0,
            passengers: None,
            capacity: None,
            status: None,
            phase: None,
        }),
        geom: Some(geo::Geometry::Point(geo::Point::new(lon, lat)).into()),
    }
}

#[test]
fn does_not_overshoot_reported_next_stop() {
    // Bus is near the start of the shape and the live feed says its next stop
    // is A (s≈100). Downstream stops B/C carry optimistic (early) predicted
    // arrivals that would otherwise let PCHIP race the marker past A. The
    // reported-next-stop clamp must trim every knot beyond A.
    let now = jiff::Timestamp::now().as_second() as f64;
    let stops = vec![
        make_stop("A", now + 20.0, 100.0),
        make_stop("B", now + 25.0, 300.0), // absurdly early -> would overshoot
        make_stop("C", now + 30.0, 500.0),
    ];
    let mut trip = make_trip(stops, 600.0);
    trip.as_of = jiff::Timestamp::now();
    // Project near the very start of the shape (well behind stop A).
    let mut fix = make_position("A", -74.0, 40.7);
    fix.updated_at = trip.as_of;
    trip.locations = VehicleLocations::Live(vec![fix]);

    let builder = MtaBusBuilder;
    let shape_geom = build_shape_geometry(&trip.shape, 6538).unwrap();

    let result = builder.generate_knots(&trip, &shape_geom).unwrap();

    let max_s = result
        .knots
        .iter()
        .map(|k| k.s_m)
        .fold(f64::NEG_INFINITY, f64::max);
    assert!(
        max_s <= 100.0 + NEXT_STOP_CEILING_TOLERANCE_M + 1e-6,
        "no knot should sit past reported next stop A (s=100); got max s_m={max_s}"
    );
}

#[test]
fn live_anchor_is_kept_when_the_next_stop_is_already_late() {
    // Stop A was due a minute ago, but the bus is still at the start of the
    // shape. Keeping that past, spatially-ahead knot sorts it before the GPS
    // fix, and collapse then discards the fix as backtracking.
    let now = jiff::Timestamp::now().as_second() as f64;
    let stops = vec![
        make_stop("A", now - 60.0, 100.0),
        make_stop("B", now + 180.0, 400.0),
    ];
    let mut trip = make_trip(stops, 600.0);
    trip.as_of = jiff::Timestamp::now();
    let mut fix = make_position("B", -74.0, 40.7);
    fix.updated_at = trip.as_of;
    let anchor_t = fix.updated_at.as_microsecond() as f64 / 1e6;
    trip.locations = VehicleLocations::Live(vec![fix]);

    let builder = MtaBusBuilder;
    let shape_geom = build_shape_geometry(&trip.shape, 6538).unwrap();
    let result = builder.generate_knots(&trip, &shape_geom).unwrap();

    let anchor = result
        .knots
        .iter()
        .find(|knot| (knot.t_event - anchor_t).abs() < 1e-3);
    assert!(anchor.is_some(), "GPS anchor dropped: {:?}", result.knots);
    assert!(
        anchor.unwrap().s_m < 50.0,
        "anchor should stay on the live fix, got s_m={}",
        anchor.unwrap().s_m
    );
}
