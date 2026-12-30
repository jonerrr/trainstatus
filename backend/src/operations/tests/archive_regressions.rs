use crate::operations::archive::ArchiveStore;
use crate::operations::archive::ArchivedRun;
use crate::operations::history::HistoryProjection;
use crate::operations::identity::RunId;
use crate::operations::samples::SourceSampleSeries;
use crate::operations::types::trip::{
    BusStopTimeData, NjtBusData, StopTimeData, StopVisit, TripData, TripRun,
};
use crate::source::Source;
use jiff::civil::Date;
use std::collections::HashMap;

fn archived_trip(id: RunId, partition: Date, call: jiff::Timestamp) -> ArchivedRun {
    let trip = TripRun {
        id,
        original_id: "archived".into(),
        vehicle_id: "bus".into(),
        route_id: "1".into(),
        shape_ids: vec![],
        direction: 0,
        created_at: call,
        updated_at: call,
        partition_date: partition,
        data: TripData::NjtBus(NjtBusData {
            deviation: None,
            headsign: "Late".into(),
        }),
    };
    let visit = StopVisit {
        trip_id: id,
        stop_id: "STOP1".into(),
        stop_sequence: 1,
        arrival: call,
        departure: call + jiff::SignedDuration::from_hours(2),
        updated_at: call,
        data: StopTimeData::NjtBus(BusStopTimeData::default()),
    };
    ArchivedRun {
        trip: trip.clone(),
        visits: vec![visit],
        samples: SourceSampleSeries::empty(Source::NjtBus),
        shapes: vec![],
        min_call: call,
        max_call: call + jiff::SignedDuration::from_hours(2),
    }
}

#[test]
fn archived_gps_uses_its_own_window_even_when_all_calls_are_in_the_future() {
    let dir = std::env::temp_dir().join(format!("archive-gps-{}", uuid::Uuid::new_v4()));
    let at = jiff::tz::TimeZone::UTC
        .to_timestamp(jiff::civil::date(2026, 6, 1).at(8, 0, 0, 0))
        .unwrap();
    let id = RunId::scheduled_bus(
        Source::NjtBus,
        "gps-window",
        at.to_zoned_datetime(jiff::tz::TimeZone::UTC).date(),
    );
    let mut run = archived_trip(
        id,
        at.to_zoned_datetime(jiff::tz::TimeZone::UTC).date(),
        at + jiff::SignedDuration::from_hours(2),
    );
    let expected_at = at - jiff::SignedDuration::from_mins(3);
    let sample_store = crate::operations::samples::SampleStore::open(dir.join("blocks")).unwrap();
    run.samples = super::support::njt_series(
        &sample_store,
        [
            crate::operations::history::GpsSample {
                observed_at: at - jiff::SignedDuration::from_mins(6),
                point: geo::Point::new(-75.0, 40.0),
            },
            crate::operations::history::GpsSample {
                observed_at: expected_at,
                point: geo::Point::new(-74.0, 40.7),
            },
            crate::operations::history::GpsSample {
                observed_at: at + jiff::SignedDuration::from_secs(1),
                point: geo::Point::new(-73.0, 41.0),
            },
        ],
    );
    let mut store = ArchiveStore::open(dir.clone(), Source::NjtBus, sample_store).unwrap();
    store
        .append_batch(crate::operations::archive::ArchiveBatch {
            source: Source::NjtBus,
            runs: vec![run],
            dictionary: crate::operations::archive::RetainedDictionary {
                routes: HashMap::new(),
                stops: HashMap::new(),
            },
        })
        .unwrap();
    let anchors = store
        .query_service(at, None, &Default::default(), HistoryProjection::Trajectory)
        .unwrap()
        .gps;
    let anchor = &anchors[&id];
    assert_eq!(anchor.observed_at, expected_at);
    assert_eq!(anchor.point, geo::Point::new(-74.0, 40.7));
    drop(store);
    std::fs::remove_dir_all(dir).unwrap();
}
