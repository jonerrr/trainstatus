use super::*;
use crate::network::types::route::Route;
use crate::network::types::stop::NjtBusStopData;
use crate::network::types::stop::RouteStop;
use crate::network::types::stop::RouteStopData;
use crate::network::types::stop::Stop;

#[test]
fn schedule_index_shares_equivalent_imported_templates() {
    use crate::network::schedule::{ScheduledTrip, TripTemplate};
    let template = TripTemplate {
        trip_id: "trip".into(),
        route_id: "route".into(),
        headsign: "Terminal".into(),
        direction_id: 0,
        start_seconds: 90_000,
        stop_times: vec![],
    };
    let expires_at = Utc::now() + chrono::Duration::hours(48);
    let entries = [8, 9].map(|day| ScheduledTripEntry {
        trip: ScheduledTrip {
            template: Arc::new(template.clone()),
            start_date: chrono::NaiveDate::from_ymd_opt(2026, 3, day).unwrap(),
        },
        expires_at,
    });
    let indexed = schedule_index(entries);
    assert!(Arc::ptr_eq(
        &indexed["trip"]["20260308"].trip.template,
        &indexed["trip"]["20260309"].trip.template,
    ));
}

fn subway_route() -> Route {
    Route {
        id: "1".into(),
        long_name: "Broadway".into(),
        short_name: "1".into(),
        color: "EE352E".into(),
        text_color: "FFFFFF".into(),
        data: RouteData::MtaSubway,
    }
}

fn njt_stop() -> Stop {
    Stop {
        id: "100".into(),
        name: "Journal Square".into(),
        geom: Geom(geo::Geometry::Point(geo::Point::new(-74.06, 40.73))),
        nearby_stops: Vec::new(),
        data: StopData::NjtBus(NjtBusStopData {
            stop_code: "100".into(),
        }),
        routes: Vec::new(),
    }
}

#[test]
fn njt_revision_without_saved_patterns_is_not_reused() {
    assert!(
        NetworkRevision::try_from_sections(
            Source::NjtBus,
            vec![subway_route()],
            vec![njt_stop()],
            crate::network::shape_index::ShapeIndex::from_prepared(HashMap::new()),
            HashMap::new(),
            HashMap::new(),
        )
        .is_none()
    );
}

#[test]
fn empty_tables_are_not_a_revision() {
    assert!(
        NetworkRevision::try_from_sections(
            Source::MtaSubway,
            Vec::new(),
            Vec::new(),
            crate::network::shape_index::ShapeIndex::from_prepared(HashMap::new()),
            HashMap::new(),
            HashMap::new(),
        )
        .is_none()
    );
}

#[test]
fn dataset_revision_uses_the_same_canonical_keys_and_colors_as_persistence() {
    let mut dataset = NetworkDataset::new(Source::NjtBus);
    let mut route = subway_route();
    route.id = "a".into();
    route.data = RouteData::NjtBus;
    route.color = "bad color".into();
    dataset.routes.push(route);
    let mut stop = njt_stop();
    stop.id = "platform-a".into();
    dataset.stops.push(stop);
    dataset.route_stops.push(RouteStop {
        route_id: "a".into(),
        stop_id: "platform-a".into(),
        stop_sequence: 1,
        data: RouteStopData::NjtBus {
            directions: vec![crate::network::types::stop::NjtBusStopDirection {
                direction_id: Some(1),
                headsign: "Uptown".into(),
            }],
        },
    });
    let revision = NetworkRevision::from_dataset(&dataset);
    assert!(revision.routes.contains_key("A"));
    assert_eq!(revision.routes["A"].color, "#8B95A1");
    assert!(revision.stops.contains_key("PLATFORM-A"));
    assert!(
        revision
            .route_stop_shapes
            .contains_key(&("A".into(), "PLATFORM-A".into()))
    );
}

#[test]
fn schedules_expire_at_the_explicit_observation_clock() {
    use crate::network::schedule::{ScheduledTrip, TripTemplate};

    let date = chrono::NaiveDate::from_ymd_opt(2026, 5, 28).unwrap();
    let expires_at = chrono::DateTime::parse_from_rfc3339("2026-05-28T12:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let mut dataset = NetworkDataset::new(Source::NjtBus);
    let mut route = subway_route();
    route.id = "87".into();
    route.data = RouteData::NjtBus;
    dataset.routes.push(route);
    dataset.stops.push(njt_stop());
    dataset.scheduled_trips.push(ScheduledTrip {
        template: Arc::new(TripTemplate {
            trip_id: "schedule-restart".into(),
            route_id: "87".into(),
            headsign: "Journal Square".into(),
            direction_id: 1,
            start_seconds: 0,
            stop_times: vec![],
        }),
        start_date: date,
    });
    let mut revision = NetworkRevision::from_dataset(&dataset);
    Arc::make_mut(&mut revision.scheduled_trips)
        .get_mut("schedule-restart")
        .unwrap()
        .get_mut("20260528")
        .unwrap()
        .expires_at = expires_at;

    assert!(
        revision
            .scheduled_trip(
                "schedule-restart",
                "20260528",
                expires_at - chrono::Duration::seconds(1)
            )
            .is_some()
    );
    assert!(
        revision
            .scheduled_trip("schedule-restart", "20260528", expires_at)
            .is_none(),
        "in-memory lookups respect expiration"
    );
}
