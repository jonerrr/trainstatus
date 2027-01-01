use jiff::{SignedDuration, Timestamp};

use super::support::TempStore;
use crate::{
    network::{assets::ShapeAssets, dataset::NetworkDataset, index::NetworkRevision},
    operations::{
        identity::{RunId, RunRef},
        native_poll::{AcceptedPoll, PreparedPoll, apply_accepted, apply_prepared, prepare_poll},
        native_state::ActiveState,
        types::{
            position::{
                NjtBusPositionData, NjtBusSampleData, OccupancyStatus, PositionData, SampleData,
                VehicleObservation,
            },
            trip::{NjtBusData, TripData, TripRun},
        },
    },
    source::Source,
};

struct Replay {
    active: ActiveState,
    frames: Vec<Vec<u8>>,
    trip: TripRun,
    revision: NetworkRevision,
    assets: ShapeAssets,
}

impl Replay {
    fn accept(
        &mut self,
        vehicle: &str,
        time: Timestamp,
        point: geo::Point<f64>,
        occupancy_status: OccupancyStatus,
        deviation: Option<i32>,
    ) {
        self.trip.vehicle_id = vehicle.into();
        self.trip.data = TripData::NjtBus(NjtBusData {
            deviation,
            headsign: "Terminus".into(),
        });
        let position = VehicleObservation {
            vehicle_id: vehicle.into(),
            trip_id: Some(RunRef::from(&self.trip)),
            stop_id: None,
            updated_at: time,
            data: PositionData::NjtBus(NjtBusPositionData { occupancy_status }),
            geom: Some(point.into()),
        };
        let PreparedPoll { frame, .. } = prepare_poll(
            &self.active,
            &[(self.trip.clone(), vec![])],
            vec![position],
            &self.revision,
            &Default::default(),
            &self.assets,
            &crate::utils::clock::Clock::System,
        )
        .unwrap();
        let mut bytes = Vec::new();
        ciborium::ser::into_writer(&frame, &mut bytes).unwrap();
        self.frames.push(bytes);
        apply_prepared(&mut self.active, frame);
    }
}

#[test]
fn sealed_history_preserves_late_fixes_first_coordinates_and_future_exclusion_on_replay() {
    let context = TempStore::new();
    let at = Timestamp::from_second(1_700_000_000).unwrap();
    let id = RunId::scheduled_bus(
        Source::NjtBus,
        "long-gps",
        at.to_zoned_datetime(jiff::tz::TimeZone::UTC).date(),
    );
    let trip = TripRun {
        id,
        original_id: "long-gps".into(),
        vehicle_id: "bus".into(),
        route_id: "1".into(),
        shape_ids: vec![],
        direction: 0,
        created_at: at,
        updated_at: at,
        partition_date: at.to_zoned_datetime(jiff::tz::TimeZone::UTC).date(),
        data: TripData::NjtBus(NjtBusData {
            deviation: None,
            headsign: "Terminus".into(),
        }),
    };
    let revision = NetworkRevision::from_dataset(&NetworkDataset::new(Source::NjtBus));
    let assets = ShapeAssets::open_root(&context.root, Source::NjtBus).unwrap();
    let mut replay = Replay {
        active: context.active(Source::NjtBus),
        frames: Vec::new(),
        trip,
        revision,
        assets,
    };
    for offset in 0..513 {
        replay.accept(
            "bus",
            at + SignedDuration::from_secs(offset),
            geo::Point::new(-74.0 + offset as f64 / 1_000_000.0, 40.7),
            OccupancyStatus::ManySeatsAvailable,
            Some(offset as i32),
        );
    }
    let late_at = at + SignedDuration::from_millis(300_500);
    let late_point = geo::Point::new(-73.5, 40.8);
    replay.accept(
        "late-report",
        late_at,
        late_point,
        OccupancyStatus::StandingRoomOnly,
        Some(999),
    );
    for offset in 513..769 {
        replay.accept(
            "bus",
            at + SignedDuration::from_secs(offset),
            geo::Point::new(-74.0 + offset as f64 / 1_000_000.0, 40.7),
            OccupancyStatus::Full,
            Some(offset as i32),
        );
    }
    // A third vehicle cannot rewrite coordinates or telemetry already present in an overlapping sealed page.
    replay.accept(
        "duplicate-report",
        late_at,
        geo::Point::new(-72.0, 42.0),
        OccupancyStatus::Empty,
        Some(0),
    );
    let mut recovered = context.active(Source::NjtBus);
    for frame in replay.frames {
        let frame: AcceptedPoll = ciborium::de::from_reader(frame.as_slice()).unwrap();
        apply_accepted(&mut recovered, frame, &[]).unwrap();
    }
    let ActiveState::NjtBus(state) = &recovered else {
        panic!("expected NJT bus state");
    };
    let series = &state.samples[&id];
    let mut expected: Vec<_> = (0..769)
        .map(|offset| at + SignedDuration::from_secs(offset))
        .collect();
    expected.push(late_at);
    expected.sort_unstable();
    let all = recovered.sample_store().all(series).unwrap();
    assert_eq!(
        all.iter()
            .map(|sample| sample.observed_at)
            .collect::<Vec<_>>(),
        expected
    );
    let late_sample = all
        .iter()
        .find(|sample| sample.observed_at == late_at)
        .unwrap();
    assert_eq!(late_sample.vehicle_id, "late-report");
    assert_eq!(late_sample.point, Some(late_point));
    assert_eq!(
        late_sample.data,
        SampleData::NjtBus(NjtBusSampleData {
            deviation: Some(999),
            occupancy_status: OccupancyStatus::StandingRoomOnly,
        })
    );

    let late = recovered
        .sample_store()
        .latest_anchor(series, late_at)
        .unwrap()
        .unwrap();
    assert_eq!(late.observed_at, late_at);
    assert_eq!(late.point, late_point);
    assert_eq!(
        recovered
            .sample_store()
            .latest_anchor(series, late_at - SignedDuration::from_micros(1))
            .unwrap()
            .unwrap()
            .observed_at,
        at + SignedDuration::from_secs(300)
    );
    assert_eq!(
        recovered
            .sample_store()
            .latest_anchor(series, at + SignedDuration::from_secs(400))
            .unwrap()
            .unwrap()
            .observed_at,
        at + SignedDuration::from_secs(400)
    );
    assert!(
        recovered
            .sample_store()
            .latest_anchor(series, at - SignedDuration::from_micros(1))
            .unwrap()
            .is_none()
    );
}
