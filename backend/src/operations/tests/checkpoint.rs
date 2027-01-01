use std::{collections::HashMap, sync::Arc};

use super::support::{TempStore, subway_series};
use crate::{
    network::{assets::ShapeAssets, dataset::NetworkDataset, index::NetworkRevision},
    operations::{
        archive::ArchivedRun,
        checkpoint::{
            LoadedCheckpoint, MANIFEST_NAME, SourceCheckpointMeta, load_active, write_active,
        },
        history::GpsSample,
        identity::{RunId, RunRef},
        native_poll::{PreparedPoll, apply_prepared, prepare_poll},
        native_state::ActiveState,
        native_types::{MtaSubway, RunSample},
        samples::{PointE7, SampleRoot, SourceSampleSeries},
        types::{
            position::{
                MtaSubwayPositionData, MtaSubwaySampleData, PositionData, VehicleObservation,
            },
            trip::{MtaSubwayTripData, StopVisit, SubwayStopStatus, TripData, TripRun},
        },
    },
    source::Source,
    storage::{codec::read, journal::JournalRecordId},
};

fn at() -> jiff::Timestamp {
    jiff::Timestamp::from_second(1_780_000_000).unwrap()
}

fn snapshot(context: &TempStore, label: &str, stop: &str, longitude: f64) -> (ActiveState, RunId) {
    let at = at();
    let id = RunId::arbitrary(label);
    let mut active = context.active(Source::MtaSubway);
    let samples = SourceSampleSeries::MtaSubway(
        subway_series(
            active.sample_store(),
            [GpsSample {
                observed_at: at,
                point: geo::Point::new(longitude, 40.7),
            }],
        )
        .into(),
    );
    let trip = TripRun {
        id,
        original_id: label.into(),
        vehicle_id: format!("vehicle-{label}"),
        route_id: "A".into(),
        shape_ids: vec![],
        direction: 1,
        created_at: at,
        updated_at: at,
        partition_date: at.to_zoned_datetime(jiff::tz::TimeZone::UTC).date(),
        data: TripData::MtaSubway(MtaSubwayTripData {
            consist: None,
            consist_cars: vec![],
        }),
    };
    let visits = vec![StopVisit {
        trip_id: id,
        stop_sequence: 0,
        stop_id: stop.into(),
        arrival: at + jiff::SignedDuration::from_mins(5),
        departure: at + jiff::SignedDuration::from_mins(6),
        platform_edges: Vec::new(),
    }];
    active.seed_run(&ArchivedRun::for_test(
        trip.clone(),
        visits.clone(),
        vec![],
        samples,
    ));
    let assets = ShapeAssets::open_root(&context.root, Source::MtaSubway).unwrap();
    let revision = NetworkRevision::from_dataset(&NetworkDataset::new(Source::MtaSubway));
    let PreparedPoll { frame, .. } = prepare_poll(
        &active,
        &[(trip, visits)],
        vec![VehicleObservation {
            vehicle_id: format!("vehicle-{label}"),
            trip_id: Some(RunRef {
                id,
                partition_date: at.to_zoned_datetime(jiff::tz::TimeZone::UTC).date(),
            }),
            stop_id: Some(stop.into()),
            updated_at: at,
            data: PositionData::MtaSubway(MtaSubwayPositionData {
                assigned: true,
                status: None,
            }),
            geom: None,
        }],
        &revision,
        &HashMap::new(),
        &assets,
        &crate::utils::clock::Clock::System,
    )
    .unwrap();
    apply_prepared(&mut active, frame);
    (active, id)
}

fn assert_snapshot(active: &ActiveState, id: RunId, label: &str, stop: &str, longitude: f64) {
    let trip = active.get_trip(&id).unwrap();
    assert_eq!(trip.original_id, label);
    let ActiveState::MtaSubway(state) = active else {
        panic!("expected subway state")
    };
    let retained = state.archive_run(&state.runs[&id]);
    assert_eq!(retained.passenger.stop_times()[0].stop_id, stop);
    let SourceSampleSeries::MtaSubway(series) = &retained.samples else {
        panic!("expected subway samples");
    };
    assert_eq!(
        active.sample_store().all(series).unwrap()[0].point,
        Some(geo::Point::new(longitude, 40.7))
    );
    assert!(
        active
            .positions()
            .iter()
            .any(|position| position.vehicle_id == format!("vehicle-{label}")
                && position.trip_id == Some(id))
    );
}

#[test]
fn failed_checkpoint_preserves_published_data_and_watermark_until_repaired() {
    let context = TempStore::new();
    let root = context.root.join("checkpoint");
    let (mut first, first_id) = snapshot(&context, "run-a", "101", -73.99);
    let first_watermark = JournalRecordId {
        generation: 0,
        sequence: 1,
    };
    write_active(&root, &mut first, first_watermark, 0, at()).unwrap();
    let LoadedCheckpoint {
        active: loaded,
        head,
    } = load_active(&root, Source::MtaSubway, first.sample_store().clone()).unwrap();
    assert_eq!(head.unwrap().watermark, first_watermark);
    assert_snapshot(&loaded, first_id, "run-a", "101", -73.99);
    assert!(load_active(&root, Source::MtaBus, first.sample_store().clone()).is_err());

    let (mut second, second_id) = snapshot(&context, "run-b", "102", -74.01);
    let second_watermark = JournalRecordId {
        generation: 0,
        sequence: 2,
    };
    // A read-only checkpoint directory fails manifest replacement without changing the live root.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        struct RestoreMode(std::path::PathBuf, u32);
        impl Drop for RestoreMode {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(self.1));
            }
        }
        let prev_mode = std::fs::metadata(&root).unwrap().permissions().mode();
        let _restore = RestoreMode(root.clone(), prev_mode);
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o555)).unwrap();
        assert!(write_active(&root, &mut second, second_watermark, 1, at()).is_err());
        let LoadedCheckpoint {
            active: loaded,
            head,
        } = load_active(&root, Source::MtaSubway, first.sample_store().clone()).unwrap();
        assert_eq!(head.unwrap().watermark, first_watermark);
        assert_snapshot(&loaded, first_id, "run-a", "101", -73.99);
        assert!(loaded.get_trip(&second_id).is_none());
    }
    write_active(&root, &mut second, second_watermark, 1, at()).unwrap();
    let LoadedCheckpoint {
        active: loaded,
        head,
    } = load_active(&root, Source::MtaSubway, second.sample_store().clone()).unwrap();
    assert_eq!(head.unwrap().watermark, second_watermark);
    assert_snapshot(&loaded, second_id, "run-b", "102", -74.01);
    assert!(loaded.get_trip(&first_id).is_none());
}

fn subway_sample(observed_at: jiff::Timestamp, longitude: f64) -> RunSample<MtaSubway> {
    RunSample {
        observed_at,
        point: PointE7::from_degrees(longitude, 40.7),
        vehicle_id: "vehicle-run".into(),
        stop_id: Some("101".into()),
        data: MtaSubwaySampleData {
            assigned: true,
            status: Some(SubwayStopStatus::EnRoute),
        },
    }
}

#[test]
fn checkpoint_reuses_sealed_history_and_recovers_a_new_partial_page() {
    let context = TempStore::new();
    let root = context.root.join("checkpoint");
    let (mut active, id) = snapshot(&context, "run", "101", -73.99);
    let accepted: Vec<_> = (1..256)
        .map(|offset| {
            (
                id,
                subway_sample(at() + jiff::SignedDuration::from_secs(offset), -73.99),
            )
        })
        .collect();
    let seals = {
        let ActiveState::MtaSubway(state) = &active else {
            panic!("expected subway state");
        };
        active
            .sample_store()
            .prepare_seals(|id| state.samples.get(id).map(Arc::as_ref), &accepted)
            .unwrap()
    };
    {
        let ActiveState::MtaSubway(state) = &mut active else {
            panic!("expected subway state");
        };
        for (_, sample) in accepted {
            Arc::make_mut(state.samples.get_mut(&id).unwrap()).insert(sample);
        }
        for seal in seals {
            state
                .sample_store
                .apply_seal(Arc::make_mut(state.samples.get_mut(&id).unwrap()), seal);
        }
    }
    let write = |active: &mut ActiveState, sequence| {
        write_active(
            &root,
            active,
            JournalRecordId {
                generation: 0,
                sequence,
            },
            0,
            at(),
        )
        .unwrap();
        read::<SourceCheckpointMeta>(&root.join(MANIFEST_NAME)).unwrap()
    };
    let first = write(&mut active, 1);
    let second = write(&mut active, 2);
    assert_eq!(
        first.runs[0].passenger.location,
        second.runs[0].passenger.location
    );
    let sample_store = active.sample_store().clone();
    let sample_blocks = |root: &SampleRoot| {
        let mut blocks = std::collections::HashSet::new();
        sample_store
            .live_blocks_root(Some(root), &mut blocks)
            .unwrap();
        blocks
    };
    assert_eq!(
        sample_blocks(&first.samples[&id]),
        sample_blocks(&second.samples[&id])
    );
    let observed_at = at() + jiff::SignedDuration::from_secs(256);
    {
        let ActiveState::MtaSubway(state) = &mut active else {
            panic!("expected subway state");
        };
        Arc::make_mut(state.samples.get_mut(&id).unwrap())
            .insert(subway_sample(observed_at, -74.01));
    }
    let third = write(&mut active, 3);
    assert_eq!(
        second.runs[0].passenger.location,
        third.runs[0].passenger.location
    );
    assert!(!sample_blocks(&second.samples[&id]).is_disjoint(&sample_blocks(&third.samples[&id])));
    let LoadedCheckpoint {
        active: loaded,
        head,
    } = load_active(&root, Source::MtaSubway, active.sample_store().clone()).unwrap();
    assert_eq!(
        head.unwrap().watermark,
        JournalRecordId {
            generation: 0,
            sequence: 3
        }
    );
    let ActiveState::MtaSubway(loaded_state) = &loaded else {
        panic!("expected subway state");
    };
    let all = loaded
        .sample_store()
        .all(&loaded_state.samples[&id])
        .unwrap();
    assert_eq!(
        all.iter()
            .map(|sample| sample.observed_at)
            .collect::<Vec<_>>(),
        (0..257)
            .map(|offset| at() + jiff::SignedDuration::from_secs(offset))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        loaded
            .sample_store()
            .latest_anchor(&loaded_state.samples[&id], observed_at)
            .unwrap()
            .unwrap()
            .point,
        geo::Point::new(-74.01, 40.7)
    );
    assert_eq!(
        loaded
            .sample_store()
            .latest_anchor(&loaded_state.samples[&id], at())
            .unwrap()
            .unwrap()
            .point,
        geo::Point::new(-73.99, 40.7)
    );
}

#[test]
fn checkpoint_preserves_gps_without_passenger_record() {
    let context = TempStore::new();
    let root = context.root.join("checkpoint");
    let mut active = context.active(Source::MtaSubway);
    let id = RunId::arbitrary("gps-only");
    let sample = GpsSample {
        observed_at: at(),
        point: geo::Point::new(-73.99, 40.7),
    };
    {
        let series = subway_series(active.sample_store(), [sample.clone()]);
        let ActiveState::MtaSubway(state) = &mut active else {
            panic!("expected subway state");
        };
        state.samples.insert(id, Arc::new(series));
    }
    write_active(
        &root,
        &mut active,
        JournalRecordId {
            generation: 0,
            sequence: 1,
        },
        0,
        at(),
    )
    .unwrap();
    let LoadedCheckpoint { active: loaded, .. } =
        load_active(&root, Source::MtaSubway, active.sample_store().clone()).unwrap();
    let ActiveState::MtaSubway(loaded_state) = &loaded else {
        panic!("expected subway state");
    };
    let samples = loaded
        .sample_store()
        .all(&loaded_state.samples[&id])
        .unwrap();
    assert_eq!(samples.len(), 1);
    assert_eq!(samples[0].observed_at, sample.observed_at);
    assert_eq!(samples[0].point, Some(sample.point));
}
