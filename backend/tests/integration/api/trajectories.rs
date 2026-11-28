use crate::support::fixtures::fixed_time;
use crate::support::geometry::ingest_case;
use crate::support::{app_state, app_state_from_owners};
use axum_test::TestServer;
use backend::api::dto::shapes::ShapesResponse;
use backend::api::dto::trajectories::Trajectories;
use backend::source::Source;

pub async fn assert_trajectory(source: Source, expected_units: usize) {
    let ctx = crate::support::TestContext::new();
    let stores = ingest_case(&ctx, source).await;
    let trip_id = stores.live_snapshots.get(source).unwrap().trips[0]
        .id
        .to_string();
    let state = app_state_from_owners(stores);
    let trajectories = state.trajectories.clone();
    let server = TestServer::new(backend::api::router(state).split_for_parts().0);
    let response = server
        .get(&format!(
            "/trajectories/{source}?at={}",
            fixed_time().timestamp()
        ))
        .await;
    response.assert_status_ok();
    response.assert_header("cache-control", "public, max-age=3600");
    assert_eq!(
        response.headers()[http::header::CONTENT_TYPE],
        "application/json"
    );
    let payload: Trajectories = response.json();
    assert_eq!(payload.source, source);
    assert_eq!(payload.trips.id, vec![trip_id.clone()]);

    let expected_unit_count = if source == Source::MtaSubway {
        expected_units as u16
    } else {
        0
    };
    assert_eq!(payload.trips.unit_count, vec![expected_unit_count]);
    let actual_units: usize = payload
        .trips
        .unit_count
        .iter()
        .map(|&n| usize::from(n.max(1)))
        .sum();
    assert_eq!(actual_units, expected_units, "{source} render units");

    assert_eq!(payload.trips.motion_offsets.len(), 2);
    let interval_count = payload.trips.motion_offsets[1] as usize;
    assert!(interval_count > 0);
    assert_eq!(payload.motion.t0.len(), interval_count);
    assert_eq!(payload.motion.t1.len(), interval_count);
    for i in 0..interval_count {
        let t0 = payload.motion.base_time + payload.motion.t0[i];
        let t1 = payload.motion.base_time + payload.motion.t1[i];
        assert!(t0.is_finite() && t1.is_finite() && t1 > t0);
        assert!(
            [
                payload.motion.a[i],
                payload.motion.b[i],
                payload.motion.c[i],
                payload.motion.d[i]
            ]
            .into_iter()
            .all(f64::is_finite)
        );
    }
    assert!(
        (0..interval_count)
            .any(|i| payload.motion.b[i] + payload.motion.c[i] + payload.motion.d[i] > 0.0)
    );

    let shape_key = &payload.shapes[payload.trips.shape[0] as usize];
    let shapes_resp = server
        .get(&format!("/shapes/{source}?keys={shape_key}"))
        .await;
    shapes_resp.assert_status_ok();
    shapes_resp.assert_header("cache-control", "public, max-age=31536000, immutable");
    let shapes: ShapesResponse = shapes_resp.json();
    let shape = shapes.shapes.get(shape_key).expect("referenced shape");
    assert!(shape.coords.len() >= 4 && shape.coords.len().is_multiple_of(2));
    assert_eq!(shape.distances_m.len() * 2, shape.coords.len());
    assert!(shape.coords.iter().all(|v| v.is_finite()));

    // Exercise the live transport path using the computed render generation.
    let hot = trajectories
        .snapshot(source, Some(fixed_time()))
        .await
        .unwrap()
        .expect("historical snapshot");
    trajectories.publish_live(source, (*hot).clone()).await;
    let live = server.get(&format!("/trajectories/{source}")).await;
    live.assert_status_ok();
    let live_payload: Trajectories = live.json();
    let live_count: usize = live_payload
        .trips
        .unit_count
        .iter()
        .map(|&n| usize::from(n.max(1)))
        .sum();
    assert_eq!(live_count, expected_units);

    drop(server);
    drop(trajectories);
    let reopened = TestServer::new(
        backend::api::router(app_state(ctx.storage()))
            .split_for_parts()
            .0,
    );
    let response = reopened
        .get(&format!("/shapes/{source}?keys={shape_key}"))
        .await;
    response.assert_status_ok();
    response.assert_header("cache-control", "public, max-age=31536000, immutable");
    let restored: ShapesResponse = response.json();
    assert_eq!(restored.shapes[shape_key].coords, shape.coords);
    assert_eq!(restored.shapes[shape_key].distances_m, shape.distances_m);
}

#[tokio::test]
async fn subway_segments_render_one_unit_per_car() {
    assert_trajectory(Source::MtaSubway, 8).await;
}
#[tokio::test]
async fn mta_bus_route_renders_one_moving_unit() {
    assert_trajectory(Source::MtaBus, 1).await;
}
#[tokio::test]
async fn njt_bus_route_renders_one_moving_unit() {
    assert_trajectory(Source::NjtBus, 1).await;
}
