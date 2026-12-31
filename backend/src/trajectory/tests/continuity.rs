use crate::trajectory::{
    continuity::reconcile,
    geometry::build_shape_geometry,
    interpolation::{
        bounded_prediction_motion, evaluate_motion, hermite, pchip_motion, validate_motion,
    },
    types::{MotionInterval, Trajectory, TrajectoryConfig, TrajectoryKnot},
};

#[test]
fn shared_polynomials_match_fixed_vectors_at_joins_holds_and_outside_range() {
    #[derive(serde::Deserialize)]
    struct Vectors {
        tolerance: f64,
        motion: Vec<MotionInterval>,
        samples: Vec<[f64; 3]>,
    }
    let vectors: Vectors = serde_json::from_str(include_str!(
        "../../../tests/fixtures/trajectory/motion-vectors.json"
    ))
    .unwrap();
    validate_motion(&vectors.motion).unwrap();
    for [time, distance, speed] in vectors.samples {
        let state = evaluate_motion(&vectors.motion, time);
        assert!((state.s_m - distance).abs() < vectors.tolerance);
        assert!((state.v_mps - speed).abs() < vectors.tolerance);
    }
}
fn plan() -> Trajectory {
    let shape = build_shape_geometry(
        &geo::LineString::from(vec![(-74.0, 40.7), (-73.98, 40.7)]),
        6538,
    )
    .unwrap();
    Trajectory {
        generated_at: 100.0,
        trip_id: "trip".into(),
        route_id: "A".into(),
        color: [0, 0, 0],
        shape: shape.path,
        motion: vec![hermite(100.0, 200.0, 0.0, 500.0, 0.0, 0.0)],
        gps_fix: None,
    }
}
#[test]
fn consecutive_revisions_preserve_same_time_position_and_velocity() {
    let previous = plan();
    let new = vec![hermite(100.0, 250.0, 0.0, 500.0, 0.0, 0.0)];
    let before = evaluate_motion(&previous.motion, 150.0);
    let (motion, stats) = reconcile(new, &previous, &TrajectoryConfig::default(), 150.0);
    assert!(!stats.prev_state_discarded);
    validate_motion(&motion).unwrap();
    let after = evaluate_motion(&motion, 150.0);
    assert!((before.s_m - after.s_m).abs() < 1e-7);
    assert!((before.v_mps - after.v_mps).abs() < 1e-7);
    assert!(after.s_m > evaluate_motion(&previous.motion, 120.0).s_m);

    // A forward GPS-style shift rejoins the target curve by the 10-second correction deadline.
    let shifted = vec![hermite(150.0, 210.0, 290.0, 600.0, 7.5, 0.0)];
    let expected_at_deadline = evaluate_motion(&shifted, 160.0);
    let (bridged, stats) = reconcile(shifted, &previous, &TrajectoryConfig::default(), 150.0);
    assert!(!stats.prev_state_discarded);
    validate_motion(&bridged).unwrap();
    let start = evaluate_motion(&bridged, 150.0);
    assert!((start.s_m - before.s_m).abs() < 1e-7);
    assert!((start.v_mps - before.v_mps).abs() < 1e-7);
    let deadline = evaluate_motion(&bridged, 160.0);
    assert!((deadline.s_m - expected_at_deadline.s_m).abs() < 1e-7);
    assert!((deadline.v_mps - expected_at_deadline.v_mps).abs() < 1e-7);
}
#[test]
fn late_eta_brakes_to_a_hold_without_reversing() {
    let previous = plan();
    let new = vec![hermite(100.0, 300.0, 0.0, 200.0, 0.0, 0.0)];
    let config = TrajectoryConfig {
        max_backward_gap_m: 1000.0,
        ..Default::default()
    };
    let (motion, _) = reconcile(new, &previous, &config, 150.0);
    validate_motion(&motion).unwrap();
    let states: Vec<_> = (150..500)
        .map(|t| evaluate_motion(&motion, t as f64))
        .collect();
    assert!(states.windows(2).all(|w| w[1].s_m >= w[0].s_m - 1e-7));
    assert_eq!(states.last().unwrap().v_mps, 0.0);
}
#[test]
fn delayed_station_arrival_decelerates_and_preserves_downstream_plan() {
    let previous = plan();
    // At t = 150, `previous` is at s = 250m with v = 7.5 m/s.
    // Suppose the station arrival at s = 300m slipped to t = 200 (dt = 50s > 3 * 50 / 7.5 = 20s),
    // followed by departure to s = 600m at t = 260.
    let new = vec![
        hermite(100.0, 200.0, 0.0, 300.0, 0.0, 0.0),
        hermite(200.0, 260.0, 300.0, 600.0, 0.0, 0.0),
    ];
    let config = TrajectoryConfig {
        max_backward_gap_m: 1000.0,
        ..Default::default()
    };
    let (motion, stats) = reconcile(new, &previous, &config, 150.0);
    assert!(!stats.prev_state_discarded);
    validate_motion(&motion).unwrap();
    let at_stop = evaluate_motion(&motion, 190.0);
    assert!((at_stop.s_m - 300.0).abs() < 1e-6);
    assert_eq!(at_stop.v_mps, 0.0);
    let after_depart = evaluate_motion(&motion, 260.0);
    assert!((after_depart.s_m - 600.0).abs() < 1e-6);
}
#[test]
fn sole_anchor_is_a_stationary_plan_and_cubic_validation_checks_interior_velocity() {
    let motion = pchip_motion(&[TrajectoryKnot::new(100.0, 20.0)]).unwrap();
    assert_eq!(evaluate_motion(&motion, 500.0).s_m, 20.0);
    assert_eq!(evaluate_motion(&motion, 500.0).v_mps, 0.0);
    let reversing = MotionInterval {
        t0: 0.0,
        t1: 1.0,
        a: 0.0,
        b: 1.0,
        c: -3.0,
        d: 2.0,
    };
    assert!(!reversing.is_monotonic());
}

#[test]
fn parse_color_handles_multibyte_utf8_without_panicking() {
    assert_eq!(
        crate::trajectory::geometry::parse_color("#ééé"),
        crate::utils::color::FALLBACK_ROUTE_COLOR_RGB
    );
    assert_eq!(
        crate::trajectory::geometry::parse_color("🚀ab"),
        crate::utils::color::FALLBACK_ROUTE_COLOR_RGB
    );
    assert_eq!(
        crate::trajectory::geometry::parse_color("#1a2b3c"),
        [0x1a, 0x2b, 0x3c]
    );
}

#[test]
fn build_shape_geometry_deduplicates_consecutive_vertices_for_corner_consolidation() {
    let line = geo::LineString::from(vec![
        (-74.0, 40.7),
        (-73.999, 40.7),
        (-73.999, 40.7),
        (-73.999, 40.701),
    ]);
    let geom = build_shape_geometry(&line, 6538).unwrap();
    assert_eq!(geom.wgs84_line.0.len(), 3);
    assert_eq!(geom.projected_line.0.len(), 3);
    let corner = geo::Point::new(geom.projected_line.0[1].x, geom.projected_line.0[1].y);
    let branches = crate::trajectory::geometry::projection_candidates(&corner, &geom);
    assert_eq!(branches.len(), 1);
}

#[test]
fn braking_near_shape_end_holds_cleanly_without_overshoot_or_spike() {
    let shape = build_shape_geometry(
        &geo::LineString::from(vec![(-74.0, 40.7), (-73.999, 40.7)]),
        6538,
    )
    .unwrap();
    let end = shape.length_m;
    let previous = Trajectory {
        generated_at: 100.0,
        trip_id: "trip".into(),
        route_id: "A".into(),
        color: [0, 0, 0],
        shape: shape.path,
        // Moving fast right at shape_end so remaining braking distance is negligible.
        motion: vec![hermite(100.0, 120.0, end - 50.0, end, 10.0, 10.0)],
        gps_fix: None,
    };
    let delayed = vec![hermite(100.0, 200.0, 0.0, end - 10.0, 0.0, 0.0)];
    let config = TrajectoryConfig {
        max_backward_gap_m: 1000.0,
        ..Default::default()
    };
    let (motion, _) = reconcile(delayed, &previous, &config, 120.0);
    validate_motion(&motion).unwrap();
    assert!(motion.iter().all(|m| m.max_speed_mps() <= 30.0));
}

#[test]
fn bounded_prediction_motion_handles_small_spacings_at_unix_epoch_timestamps() {
    let t0 = 1_798_639_603.0;
    let max_speed = 25.0;
    for ds in [0.02, 0.04, 0.07, 0.50] {
        let knots = [
            TrajectoryKnot::new(t0, 0.0),
            TrajectoryKnot::new(t0 + 1e-4, ds),
        ];
        let motion = bounded_prediction_motion(&knots, max_speed, None).unwrap();
        validate_motion(&motion).unwrap();
        assert!(
            motion.iter().all(|m| m.max_speed_mps() <= max_speed + 1e-6),
            "ds={ds}: exceeded speed cap"
        );
    }
}
