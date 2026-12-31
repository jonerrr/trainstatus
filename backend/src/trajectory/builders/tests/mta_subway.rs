use crate::operations::identity::RunId;
use geo::{Coord, LineString};
use jiff::Timestamp;

use super::super::super::{
    geometry::{ShapeGeometry, build_shape_geometry},
    interpolation::hermite,
    platform::select_platform,
    render_units::{build_trip_render, source_render_config},
    tests::distance_to_coord,
    types::{GeneratedKnots, Trajectory, VehicleLocations, source_projected_epsg_code},
};
use super::*;
use crate::geometry::Geom;
use crate::network::types::stop::{
    CarMarker, EgressPoint, EgressType, MtaSubwayStopData, PlatformDirection, PlatformEdge,
    StopData, VerticalDirection,
};
use crate::operations::types::{
    position::{MtaSubwayPositionData, PositionData, VehicleObservation},
    trip::{MtaSubwayStopTimeData, StopTimeData, SubwayStopStatus},
};
use crate::source::Source;

#[test]
fn match_platform_edge_picks_best_candidate() {
    let edges = vec![
        platform_edge(
            "fallback",
            600.0,
            vec![car_marker(300.0, 50.0, PlatformDirection::North)],
        ),
        platform_edge(
            "exact",
            600.0,
            vec![car_marker(480.0, 120.0, PlatformDirection::North)],
        ),
    ];

    let matched = select_platform(&edges, 1, 146.304).unwrap();
    // The exact consist marker is at 120 feet, rather than the fallback's 50 feet.
    assert!((matched.position_m - 36.576).abs() < 1e-6);
}

#[test]
fn build_trip_render_records_subway_car_count_and_length() {
    let (trip, shape_geom) = trip_with_anchor("EN_ROUTE", vec![], 220.0);
    let trajectory = Trajectory {
        generated_at: 100.0,
        trip_id: trip.trip_id.to_string(),
        route_id: trip.route_id.clone(),
        color: [0, 57, 166],
        shape: shape_geom.path.clone(),
        motion: vec![hermite(100.0, 120.0, 220.0, 260.0, 0.0, 0.0)],
        gps_fix: None,
    };

    let render = build_trip_render(Source::MtaSubway, &trip, &trajectory);
    let config = source_render_config(Source::MtaSubway);

    assert!(config.expand_consists);
    assert_eq!(render.unit_count, 8);
    assert_eq!(render.render_unit_count(), 8);
    assert_eq!(render.length_m, 18.288);
    assert_eq!(render.trajectory.trip_id, trip.trip_id.to_string());
}

#[test]
fn at_stop_anchor_is_projected_and_keeps_monotone_path() {
    let (trip, shape_geom) = trip_with_anchor(
        "AT_STOP",
        vec![stop(
            "STOP1",
            160.0,
            300.0,
            vec!["platform-a"],
            vec![platform_edge(
                "platform-a",
                328.084,
                vec![car_marker(480.0, 164.042, PlatformDirection::North)],
            )],
        )],
        300.0,
    );

    let builder = MtaSubwayBuilder;
    let generated = builder.generate_knots(&trip, &shape_geom).expect("knots");

    assert!(
        generated
            .knots
            .iter()
            .any(|k| (k.t_event - 100.0).abs() < 1e-6)
    );

    for i in 1..generated.knots.len() {
        assert!(generated.knots[i].s_m + 1e-6 >= generated.knots[i - 1].s_m);
    }
}

#[test]
fn overlapping_station_profiles_stay_monotone_with_anchor() {
    let (trip, shape_geom) = trip_with_anchor(
        "EN_ROUTE",
        vec![
            stop(
                "STOP1",
                150.0,
                350.0,
                vec!["platform-a"],
                vec![platform_edge(
                    "platform-a",
                    328.084,
                    vec![car_marker(480.0, 164.042, PlatformDirection::North)],
                )],
            ),
            stop(
                "STOP2",
                180.0,
                380.0,
                vec!["platform-b"],
                vec![platform_edge(
                    "platform-b",
                    328.084,
                    vec![car_marker(480.0, 164.042, PlatformDirection::North)],
                )],
            ),
        ],
        300.0,
    );

    let builder = MtaSubwayBuilder;
    let generated = builder.generate_knots(&trip, &shape_geom).expect("knots");
    assert!(generated.stats.backtracking_knots_removed > 0);

    assert!(generated.knots.windows(2).all(|w| w[1].s_m >= w[0].s_m));
}

#[test]
fn trajectory_platform_selection_respects_pinned_marker_data() {
    let (mut trip, shape) = trip_with_anchor(
        "EN_ROUTE",
        vec![stop(
            "STOP1",
            200.0,
            500.0,
            vec!["same-edge"],
            vec![platform_edge(
                "same-edge",
                600.0,
                vec![car_marker(480.0, 100.0, PlatformDirection::North)],
            )],
        )],
        0.0,
    );
    trip.locations = VehicleLocations::Live(vec![]);
    let builder = MtaSubwayBuilder;
    let first = builder.generate_knots(&trip, &shape).unwrap();
    if let StopData::MtaSubway(data) = &mut trip.stops[0].stop_data {
        data.platform_edges[0].car_markers[0].position_ft = 200.0;
    }
    let second = builder.generate_knots(&trip, &shape).unwrap();
    let marker =
        |knots: &GeneratedKnots| knots.knots.iter().find(|k| k.t_event == 200.0).unwrap().s_m;
    assert!(
        (marker(&second) - marker(&first) - 30.48).abs() < 0.01,
        "same platform ID with another revision's marker must recompute its match"
    );
}

#[test]
fn live_and_historical_anchors_share_observation_time_and_cross_track_filter() {
    let (mut live, shape) = trip_with_anchor(
        "EN_ROUTE",
        vec![stop(
            "STOP1",
            200.0,
            500.0,
            vec!["platform-a"],
            vec![platform_edge(
                "platform-a",
                328.084,
                vec![car_marker(480.0, 164.042, PlatformDirection::North)],
            )],
        )],
        300.0,
    );
    live.as_of = ts(130);
    let VehicleLocations::Live(ref positions) = live.locations else {
        panic!("expected live locations");
    };
    let Some(geo::Geometry::Point(point)) = positions[0].geom.as_ref().map(|g| &g.0) else {
        panic!("expected point");
    };
    let mut historical = live.clone();
    historical.locations =
        VehicleLocations::Historical(Some(crate::operations::history::GpsSample {
            observed_at: ts(100),
            point: *point,
        }));
    let builder = MtaSubwayBuilder;
    let live_knots = builder.generate_knots(&live, &shape).unwrap().knots;
    let historical_knots = builder.generate_knots(&historical, &shape).unwrap().knots;
    assert_eq!(live_knots, historical_knots);
    assert!(live_knots.iter().any(|k| (k.t_event - 100.0).abs() < 1e-6));

    // Points more than 100 m off the shape are rejected on both paths.
    let mut offroute_live = live.clone();
    let offroute_point = geo::Point::new(-73.985, 40.76);
    if let VehicleLocations::Live(positions) = &mut offroute_live.locations {
        positions[0].geom = Some(Geom(geo::Geometry::Point(offroute_point)));
    }
    let mut offroute_hist = historical.clone();
    offroute_hist.locations =
        VehicleLocations::Historical(Some(crate::operations::history::GpsSample {
            observed_at: ts(100),
            point: offroute_point,
        }));
    let mut no_anchor = live;
    no_anchor.locations = VehicleLocations::Live(vec![]);
    let fallback = builder.generate_knots(&no_anchor, &shape).unwrap().knots;
    assert_eq!(
        builder
            .generate_knots(&offroute_live, &shape)
            .unwrap()
            .knots,
        fallback
    );
    assert_eq!(
        builder
            .generate_knots(&offroute_hist, &shape)
            .unwrap()
            .knots,
        fallback
    );
}

fn trip_with_anchor(
    status: &str,
    stops: Vec<TrajectoryStop>,
    anchor_distance_m: f64,
) -> (TripSnapshot, ShapeGeometry) {
    let line = LineString::new(vec![
        Coord {
            x: -73.991,
            y: 40.750,
        },
        Coord {
            x: -73.979,
            y: 40.750,
        },
    ]);
    let shape_geom =
        build_shape_geometry(&line, source_projected_epsg_code(Source::MtaSubway)).unwrap();
    let anchor_coord = distance_to_coord(
        anchor_distance_m,
        &shape_geom.wgs84_line,
        &shape_geom.cum_dist,
    )
    .unwrap();
    let anchor_position = VehicleObservation {
        vehicle_id: "train-1".into(),
        trip_id: Some(RunId::ZERO),
        stop_id: None,
        updated_at: ts(100),
        data: PositionData::MtaSubway(MtaSubwayPositionData {
            assigned: true,
            status: Some(status.to_string()),
        }),
        geom: Some(Geom(geo::Geometry::Point(geo::Point::new(
            anchor_coord.x,
            anchor_coord.y,
        )))),
    };

    let trip = TripSnapshot {
        started_at: ts(0),
        trip_id: RunId::ZERO,
        route_id: "A".into(),
        route_color: "#0039A6".into(),
        direction: 1,
        shape: line,
        shape_key: "shape".into(),
        shape_length_m: shape_geom.length_m,
        consist_length_m: Some(146.304),
        consist_car_count: Some(8),
        consist_car_length_m: Some(18.288),
        stops,
        locations: VehicleLocations::Live(vec![anchor_position]),
        as_of: ts(100),
    };

    (trip, shape_geom)
}

fn stop(
    stop_id: &str,
    arrival_unix: f64,
    stop_distance_m: f64,
    hinted_platform_edges: Vec<&str>,
    platform_edges: Vec<PlatformEdge>,
) -> TrajectoryStop {
    TrajectoryStop {
        stop_id: stop_id.into(),
        arrival_unix,
        departure_unix: arrival_unix,
        stop_distance_m,
        stop_time_data: StopTimeData::MtaSubway(MtaSubwayStopTimeData {
            status: SubwayStopStatus::EnRoute,
            platform_edges: hinted_platform_edges
                .into_iter()
                .map(|id| id.to_string())
                .collect(),
        }),
        stop_data: StopData::MtaSubway(MtaSubwayStopData {
            gtfs_stop_id: stop_id.into(),
            station_group_id: "group".into(),
            bubble_id: "bubble".into(),
            platform_edges,
            line: "A".into(),
            is_major: true,
            north_headsign: "Uptown".into(),
            south_headsign: "Downtown".into(),
        }),
    }
}

fn platform_edge(id: &str, length_ft: f32, car_markers: Vec<CarMarker>) -> PlatformEdge {
    PlatformEdge {
        id: id.into(),
        length_ft,
        car_markers,
        egress_points: vec![EgressPoint {
            street_exits: vec![],
            transfer_paths: vec![],
            id: 1,
            egress_type: EgressType::Staircase,
            position_ft: 0.0,
            vertical_direction: VerticalDirection::Up,
        }],
    }
}

fn car_marker(consist_length_ft: f32, position_ft: f32, direction: PlatformDirection) -> CarMarker {
    CarMarker {
        marked_as: "10".into(),
        is_opto: false,
        consist_length_ft: Some(consist_length_ft),
        position_ft,
        direction,
    }
}

fn ts(unix: i64) -> Timestamp {
    Timestamp::from_second(unix).unwrap()
}
