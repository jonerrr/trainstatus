use crate::support::fixture_root;
use backend::{
    fixtures::{self, FixtureKind},
    integrations::provider::{CapturedResponse, Inputs, ResponseOutcome},
    network::{index::NetworkRevision, schedule::ScheduledTrip},
    operations::{
        source::CollectedSnapshot,
        types::trip::{StopScheduleRelationship, StopTimeData},
    },
    source::Source,
    sources::njt_bus::realtime::NjtBusRealtime,
};

#[tokio::test]
async fn realtime_infers_missing_service_date_from_schedule() {
    let root = fixture_root();
    let manifest = fixtures::load_manifest_for(
        &root,
        Source::NjtBus,
        FixtureKind::Realtime,
        "missing_service_date",
    )
    .expect("NJT bus realtime manifest should load");
    let fixture = fixtures::read_gtfs_realtime_payload(&root, &manifest, "trip_updates")
        .expect("NJT bus realtime fixture should decode");
    assert!(
        fixture
            .entity
            .iter()
            .filter_map(|entity| entity.trip_update.as_ref())
            .all(|update| update.trip.start_date.is_none())
    );
    // Keep the provider payload unchanged: NJT omits start_date. Pin real
    // scheduled times to the capture's explicit New York service day.
    let gtfs = gtfs_structures::GtfsReader::default()
        .read_shapes(false)
        .raw()
        .read_from_reader(
            std::fs::File::open(manifest.fixture_dir(&root).join("raw/schedule_gtfs.zip")).unwrap(),
        )
        .and_then(gtfs_structures::Gtfs::try_from)
        .unwrap();
    let service_date = jiff::civil::date(2026, 10, 13);
    let scheduled_trips = fixture
        .entity
        .iter()
        .filter_map(|entity| {
            let update = entity.trip_update.as_ref()?;
            let trip_id = update.trip.trip_id.as_ref()?;
            let trip = gtfs.trips.get(trip_id)?;
            let start_seconds = trip.stop_times.first()?.arrival_time?;
            Some(ScheduledTrip {
                template: std::sync::Arc::new(backend::network::schedule::TripTemplate {
                    trip_id: trip_id.clone(),
                    route_id: trip.route_id.clone(),
                    direction_id: trip.direction_id.map(|d| d as i16).unwrap_or(0),
                    headsign: trip.trip_headsign.clone().unwrap_or_default(),
                    start_seconds,
                    stop_times: trip
                        .stop_times
                        .iter()
                        .filter_map(|stop| {
                            Some(backend::network::schedule::ScheduledStopTime {
                                stop_id: stop.stop.id.clone(),
                                stop_sequence: stop.stop_sequence as u16,
                                arrival: stop.arrival_time?,
                                departure: stop.departure_time?,
                            })
                        })
                        .collect(),
                }),
                start_date: service_date,
            })
        })
        .collect::<Vec<_>>();

    let mut dataset = backend::network::dataset::NetworkDataset::new(Source::NjtBus);
    dataset.scheduled_trips = scheduled_trips;
    drop(gtfs);
    let responses = [
        ("njt_bus_getTripUpdates", "trip_updates"),
        ("njt_bus_getVehiclePositions", "vehicle_positions"),
    ]
    .map(|(name, payload)| CapturedResponse {
        name: name.into(),
        key: None,
        outcome: ResponseOutcome::Body(
            fixtures::read_payload(&root, &manifest, payload)
                .unwrap()
                .into(),
        ),
    });
    let snapshot: CollectedSnapshot = NjtBusRealtime
        .collect_inputs(
            Inputs::Replay(&responses),
            std::sync::Arc::new(NetworkRevision::from_dataset(&dataset)),
        )
        .await
        .expect("NJT snapshot should normalize");
    assert_eq!(snapshot.source, Source::NjtBus);
    let (trip, times) = snapshot
        .trips
        .iter()
        .find(|(trip, times)| {
            !times.is_empty()
                && snapshot.positions.iter().any(|position| {
                    position.trip_id == Some(backend::operations::identity::RunRef::from(trip))
                        && position.vehicle_id == trip.vehicle_id
                })
        })
        .expect("fixture should contain a trip with predictions and a position");
    assert_eq!(trip.original_id, "27119247");
    assert_eq!(trip.vehicle_id, "17113");
    assert_eq!(trip.route_id, "553");
    assert_eq!(trip.direction, 1);
    let scheduled = dataset
        .scheduled_trips
        .iter()
        .find(|scheduled| scheduled.template.trip_id == trip.original_id)
        .unwrap();
    assert_eq!(
        Some(trip.created_at),
        scheduled
            .occurrence()
            .start_time(&Source::NjtBus.timezone())
    );
    assert_eq!(trip.route_id, scheduled.template.route_id);
    assert_eq!(trip.direction, scheduled.template.direction_id);
    let prediction = &times[0];
    assert_eq!(prediction.stop_id, "31717");
    assert_eq!(prediction.arrival.as_second(), 1_791_896_115);
    assert_eq!(prediction.updated_at, trip.updated_at);
    assert!(matches!(
        prediction.data,
        StopTimeData::NjtBus(data)
            if data.schedule_relationship == StopScheduleRelationship::Scheduled
    ));
    assert!(prediction.arrival <= prediction.departure);
    let position = snapshot
        .positions
        .iter()
        .find(|position| {
            position.trip_id == Some(backend::operations::identity::RunRef::from(trip))
        })
        .expect("captured bus position");
    assert_eq!(
        position.trip_id,
        Some(backend::operations::identity::RunRef::from(trip))
    );
    let geo::Geometry::Point(point) = position.geom.as_ref().unwrap().0 else {
        panic!("bus point")
    };
    assert!(point.x().is_finite());
    assert!(point.y().is_finite());
    assert!(
        !snapshot.trips.is_empty(),
        "fixture should include processable NJT trips"
    );
    assert!(
        !snapshot.positions.is_empty(),
        "fixture should include NJT positions"
    );
    for position in &snapshot.positions {
        if let Some(trip_id) = position.trip_id {
            assert!(snapshot.trips.iter().any(|(trip, _)| trip.id == trip_id.id
                && trip.partition_date == trip_id.partition_date
                && trip.vehicle_id == position.vehicle_id));
        }
    }
    for (trip, stop_times) in &snapshot.trips {
        assert!(!trip.original_id.is_empty());
        for stop_time in stop_times {
            assert_eq!(stop_time.trip_id, trip.id);
            assert_eq!(stop_time.updated_at, trip.updated_at);
        }
    }
}
