use super::{Trajectories, encode_live_trajectories};
use crate::source::Source;
use crate::trajectory::{
    geometry::build_shape_geometry,
    interpolation::hermite,
    types::{HotSnapshot, Trajectory, TripRender},
};
use std::sync::{Arc, OnceLock};

#[test]
fn encodes_empty_snapshot_with_expected_schema_shape() {
    let hot = HotSnapshot::empty(jiff::Timestamp::from_second(1_780_000_000).unwrap());
    let (bytes, etag) = encode_live_trajectories(Source::MtaBus, &hot).unwrap();
    assert!(!etag.is_empty());
    let decoded: Trajectories = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(decoded.source, Source::MtaBus);
    assert!(decoded.updated_at.is_none());
    assert!(decoded.at.is_none());
    assert!(decoded.trips.id.is_empty());
    assert_eq!(decoded.trips.motion_offsets, vec![0]);
    assert_eq!(decoded.motion.base_time, 0.0);
}

#[test]
fn shares_dictionaries_preserves_motion_precision_and_caches_live_bytes() {
    let shape = build_shape_geometry(
        &geo::LineString::from(vec![(-74.0, 40.7), (-73.99, 40.7), (-73.99, 40.71)]),
        6538,
    )
    .unwrap()
    .path;
    let interval = hermite(
        1_780_000_100.125,
        1_780_000_200.125,
        50.123456789,
        500.987654321,
        0.0,
        0.0,
    );
    let plan = Arc::new(Trajectory {
        generated_at: 100.0,
        trip_id: "trip-1".into(),
        route_id: "A".into(),
        color: [255, 0, 0],
        shape: shape.clone(),
        motion: vec![interval],
        gps_fix: None,
    });
    let hot = HotSnapshot {
        generated_at: jiff::Timestamp::now(),
        committed_at: Some(jiff::Timestamp::from_second(1_780_000_000).unwrap()),
        trips: vec![
            TripRender {
                trip_id: "trip-1".into(),
                route_id: "A".into(),
                color: [255, 0, 0],
                unit_count: 8,
                length_m: 18.288,
                trajectory: plan.clone(),
            },
            TripRender {
                trip_id: "trip-2".into(),
                route_id: "A".into(),
                color: [255, 0, 0],
                unit_count: 8,
                length_m: 18.288,
                trajectory: plan,
            },
        ],
        plans: Default::default(),
        gps_history: Default::default(),
        encoded: Arc::new(OnceLock::new()),
    };

    let (first_bytes, first_etag) = encode_live_trajectories(Source::MtaSubway, &hot).unwrap();
    let (second_bytes, second_etag) = encode_live_trajectories(Source::MtaSubway, &hot).unwrap();
    assert_eq!(first_etag, second_etag);
    assert_eq!(first_bytes.as_ptr(), second_bytes.as_ptr());

    let decoded: Trajectories = serde_json::from_slice(&first_bytes).unwrap();
    assert_eq!(decoded.updated_at, Some(1_780_000_000));
    assert_eq!(decoded.routes, vec!["A"]);
    assert_eq!(decoded.route_colors, vec![[255, 0, 0]]);
    assert_eq!(decoded.shapes, vec![shape.key.clone()]);
    assert_eq!(decoded.trips.id, vec!["trip-1", "trip-2"]);
    assert_eq!(decoded.trips.route, vec![0, 0]);
    assert_eq!(decoded.trips.shape, vec![0, 0]);
    assert_eq!(decoded.trips.unit_count, vec![8, 8]);
    assert_eq!(decoded.trips.motion_offsets, vec![0, 1, 2]);
    assert_eq!(decoded.motion.base_time, 1_780_000_100.0);
    assert!(((decoded.motion.base_time + decoded.motion.t0[0]) - interval.t0).abs() <= 1e-3);
    assert!(((decoded.motion.base_time + decoded.motion.t1[0]) - interval.t1).abs() <= 1e-3);
    assert!(decoded.motion.t1[0] > decoded.motion.t0[0]);
    assert!((decoded.motion.a[0] - interval.a).abs() <= 1e-2);
    assert!((decoded.motion.b[0] - interval.b).abs() <= 1e-2);
    assert!((decoded.motion.c[0] - interval.c).abs() <= 1e-2);
    assert!((decoded.motion.d[0] - interval.d).abs() <= 1e-2);
}
