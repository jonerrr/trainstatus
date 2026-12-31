use super::*;
use crate::operations::{
    native_types::{MtaBus, MtaSubway, NjtBus},
    tests::support::TempStore,
    types::{
        position::{MtaBusSampleData, MtaSubwaySampleData, NjtBusSampleData, SampleData},
        trip::SubwayStopStatus,
    },
};

fn instant(seconds: i64) -> Timestamp {
    Timestamp::from_second(1_700_000_000 + seconds).unwrap()
}

fn njt_sample(seconds: i64) -> RunSample<NjtBus> {
    RunSample {
        observed_at: instant(seconds),
        point: PointE7::from_degrees(-74.0 + seconds as f64 / 1_000_000.0, 40.7),
        vehicle_id: "njt-bus-1".into(),
        stop_id: Some("STOP1".into()),
        data: NjtBusSampleData {
            deviation: Some(15),
            occupancy_status: OccupancyStatus::FewSeatsAvailable,
        },
    }
}

#[test]
fn sparse_lookup_respects_byte_boundaries_and_partial_byte() {
    let points: Vec<_> = (0..19)
        .map(|i| [0, 7, 8, 16, 18].contains(&i).then_some(PointE7(i, i)))
        .collect();
    let column = CoordColumn::encode(points.iter().copied(), points.len());
    for (start, end, expected) in [
        (0, 1, Some(0)),
        (1, 7, None),
        (1, 8, Some(7)),
        (8, 9, Some(8)),
        (9, 18, Some(16)),
        (17, 19, Some(18)),
    ] {
        assert_eq!(
            column.latest_in_range(points.len(), start, end).unwrap(),
            expected.map(|i| (i, PointE7(i as i32, i as i32)))
        );
    }
}

#[test]
fn validate_root_checks_record_and_summary() {
    let context = TempStore::new();
    let store = SampleStore::from_blocks(context.blocks.clone());
    let run = RunId::arbitrary("validate-sample-root");
    let mut series = SampleSeries::<NjtBus>::default();
    append(
        &store,
        &mut series,
        (0..PAGE_SAMPLES)
            .map(|i| (run, njt_sample(i as i64)))
            .collect(),
    );
    let root = series.root.unwrap();
    let reader = SampleStore::open(context.blocks.root()).unwrap();
    reader.validate_root(&root).unwrap();
    let mut mismatched = (*root).clone();
    mismatched.summary.first_us -= 1;
    assert!(reader.validate_root(&Arc::new(mismatched)).is_err());
    std::fs::remove_file(
        context
            .blocks
            .root()
            .join(format!("{}.trsb", root.record.block)),
    )
    .unwrap();
    let reader = SampleStore::open(context.blocks.root()).unwrap();
    assert!(reader.validate_root(&root).is_err());
}

fn append<S: SamplePageCodec>(
    store: &SampleStore,
    series: &mut SampleSeries<S>,
    accepted: Vec<(RunId, RunSample<S>)>,
) {
    let run = accepted[0].0;
    let seals = store
        .prepare_seals(|id| (*id == run).then_some(&*series), &accepted)
        .unwrap();
    for (_, sample) in accepted {
        series.insert(sample);
    }
    for seal in seals {
        store.apply_seal(series, seal);
    }
}

#[test]
fn recent_anchor_does_not_read_an_unrelated_corrupt_history_subtree() {
    let context = TempStore::new();
    let store = SampleStore::from_blocks(context.blocks.clone());
    let run = RunId::arbitrary("indexed-samples");
    let mut series = SampleSeries::<NjtBus>::default();
    append(
        &store,
        &mut series,
        (0..PAGE_SAMPLES * NODE_ITEMS)
            .map(|offset| (run, njt_sample(offset as i64)))
            .collect(),
    );
    let old_node = series.root.as_ref().unwrap().record.clone();
    append(
        &store,
        &mut series,
        (20_000..20_000 + PAGE_SAMPLES)
            .map(|offset| (run, njt_sample(offset as i64)))
            .collect(),
    );
    std::fs::remove_file(
        context
            .blocks
            .root()
            .join(format!("{}.trsb", old_node.block)),
    )
    .unwrap();
    // A fresh cache ensures this exercises the on-disk interval index.
    let reader = SampleStore::open(context.blocks.root()).unwrap();
    let at = instant(20_000 + PAGE_SAMPLES as i64 - 1);
    let anchor = reader.latest_anchor(&series, at).unwrap().unwrap();
    assert_eq!(anchor.observed_at, at);
    let last_pt = njt_sample(20_000 + PAGE_SAMPLES as i64 - 1).point.unwrap();
    assert_eq!(anchor.point, last_pt.to_point());
    let before = reader
        .latest_anchor(&series, at - jiff::SignedDuration::from_micros(1))
        .unwrap()
        .unwrap();
    assert_eq!(before.observed_at, at - jiff::SignedDuration::from_secs(1));
    assert!(reader.latest_anchor(&series, instant(10)).is_err());
}

#[test]
fn old_reader_index_nodes_survive_reclamation_until_the_reader_drops() {
    let context = TempStore::new();
    let store = SampleStore::from_blocks(context.blocks.clone());
    let run = RunId::arbitrary("pinned-samples");
    let mut current = SampleSeries::<NjtBus>::default();
    append(
        &store,
        &mut current,
        (0..PAGE_SAMPLES)
            .map(|offset| (run, njt_sample(offset as i64)))
            .collect(),
    );
    let old = current.clone();
    let old_node = old.root.as_ref().unwrap().record.clone();
    append(
        &store,
        &mut current,
        (PAGE_SAMPLES..2 * PAGE_SAMPLES)
            .map(|offset| (run, njt_sample(offset as i64)))
            .collect(),
    );
    let mut live = HashSet::new();
    store
        .live_blocks_root(current.root.as_deref(), &mut live)
        .unwrap();
    store.live_pinned_blocks(&mut live).unwrap();
    context.blocks.collect_garbage(&live).unwrap();
    assert_eq!(
        store.all(&old).unwrap().last().unwrap().observed_at,
        instant(PAGE_SAMPLES as i64 - 1)
    );
    drop(old);
    let mut live = HashSet::new();
    store
        .live_blocks_root(current.root.as_deref(), &mut live)
        .unwrap();
    store.live_pinned_blocks(&mut live).unwrap();
    context.blocks.collect_garbage(&live).unwrap();
    assert!(
        !context
            .blocks
            .root()
            .join(format!("{}.trsb", old_node.block))
            .exists()
    );
    assert!(context.blocks.read::<Node>(&old_node).is_err());
    assert_eq!(
        store.all(&current).unwrap().last().unwrap().observed_at,
        instant((2 * PAGE_SAMPLES) as i64 - 1)
    );
}

#[test]
fn replay_after_uncertain_checkpoint_keeps_the_newer_unsealed_remainder() {
    let context = TempStore::new();
    let store = SampleStore::from_blocks(context.blocks.clone());
    let run = RunId::arbitrary("uncertain-checkpoint-tail");
    let mut runtime = SampleSeries::<NjtBus>::default();
    for offset in 1_000..1_100 {
        runtime.insert(njt_sample(offset));
    }
    let mut checkpoint = runtime.clone();
    let flush = store
        .flush_tails(&HashMap::from([(run, Arc::new(checkpoint.clone()))]))
        .unwrap();
    for seal in flush {
        store.apply_seal(&mut checkpoint, seal);
    }
    let path = context.root.join("checkpoint.trst");
    crate::storage::codec::write_atomic(&path, &checkpoint.root).unwrap();
    let accepted: Vec<_> = (0..PAGE_SAMPLES)
        .map(|offset| (run, njt_sample(offset as i64)))
        .collect();
    let seals = store
        .prepare_seals(|id| (*id == run).then_some(&runtime), &accepted)
        .unwrap();
    let mut frame = Vec::new();
    ciborium::ser::into_writer(&seals, &mut frame).unwrap();
    let recovered_root: Option<Arc<SampleRoot>> = crate::storage::codec::read(&path).unwrap();
    if let Some(root) = &recovered_root {
        store.validate_root(root).unwrap();
    }
    let mut recovered = SampleSeries::from_root(recovered_root);
    for (_, sample) in accepted {
        recovered.insert(sample);
    }
    for seal in ciborium::de::from_reader::<Vec<SampleSeal<NjtBus>>, _>(frame.as_slice()).unwrap() {
        store.apply_seal(&mut recovered, seal);
    }
    let expected: Vec<_> = (0..PAGE_SAMPLES as i64)
        .chain(1_000..1_100)
        .map(instant)
        .collect();
    let actual = store.all(&recovered).unwrap();
    assert_eq!(
        actual
            .iter()
            .map(|sample| sample.observed_at)
            .collect::<Vec<_>>(),
        expected
    );
    let last_pt = njt_sample(1_099).point.unwrap();
    assert_eq!(
        store
            .latest_anchor(&recovered, instant(1_099))
            .unwrap()
            .unwrap()
            .point,
        last_pt.to_point()
    );
}

#[test]
fn columnar_roundtrip_preserves_lossless_telemetry_for_all_sources() {
    let context = TempStore::new();
    let store = SampleStore::from_blocks(context.blocks.clone());

    // 1. MTA Bus: sparse coordinates, microsecond + whole-second timestamps, f32 bearing, swaps, crowding
    let bus_run = RunId::arbitrary("mta-bus-col");
    let mut bus_series = SampleSeries::<MtaBus>::default();
    let bus_inputs: Vec<_> = (0..260)
        .map(|i| {
            let us = if i % 7 == 0 { 123_456 } else { 0 };
            let observed_at = Timestamp::new(1_700_000_000 + i * 15, us * 1000).unwrap();
            let point = (i % 5 != 0).then(|| {
                PointE7::from_degrees(
                    -73.987654321 + i as f64 * 0.000137,
                    40.712345678 - i as f64 * 0.000091,
                )
                .unwrap()
            });
            let vehicle_id = if i < 140 { "bus-a" } else { "bus-b" };
            let stop_id = if i % 3 == 0 {
                Some(format!("S{}", i / 12))
            } else {
                None
            };
            let data = MtaBusSampleData {
                deviation: match i % 4 {
                    0 => None,
                    1 => Some(-25),
                    _ => Some(i as i32 * 2),
                },
                bearing: (i % 5 != 0).then_some((i as f32 * 1.37) % 360.0),
                passengers: (i % 6 != 0).then_some(10 + (i as i32 / 8)),
                capacity: Some(60),
                status: (i % 9 != 0).then(|| {
                    if i < 200 {
                        "default".into()
                    } else {
                        "blockInf+deviated".into()
                    }
                }),
                phase: Some(
                    if i < 20 {
                        "layover_before"
                    } else {
                        "in_progress"
                    }
                    .into(),
                ),
            };
            RunSample::<MtaBus> {
                observed_at,
                point,
                vehicle_id: vehicle_id.into(),
                stop_id,
                data,
            }
        })
        .collect();
    append(
        &store,
        &mut bus_series,
        bus_inputs.iter().cloned().map(|s| (bus_run, s)).collect(),
    );
    let bus_actual = store.all(&bus_series).unwrap();
    assert_eq!(bus_actual.len(), 260);
    for (expected, actual) in bus_inputs.iter().zip(&bus_actual) {
        assert_eq!(actual.observed_at, expected.observed_at);
        assert_eq!(actual.point, expected.point.map(PointE7::to_point));
        assert_eq!(actual.vehicle_id, expected.vehicle_id);
        assert_eq!(actual.stop_id, expected.stop_id);
        assert_eq!(actual.data, SampleData::MtaBus(expected.data.clone()));
    }

    // 2. NJT Bus: all coordinates present, all 9 OccupancyStatus variants
    let njt_run = RunId::arbitrary("njt-bus-col");
    let mut njt_series = SampleSeries::<NjtBus>::default();
    let occupancies = [
        OccupancyStatus::Empty,
        OccupancyStatus::ManySeatsAvailable,
        OccupancyStatus::FewSeatsAvailable,
        OccupancyStatus::StandingRoomOnly,
        OccupancyStatus::CrushedStandingRoomOnly,
        OccupancyStatus::Full,
        OccupancyStatus::NotAcceptingPassengers,
        OccupancyStatus::NoDataAvailable,
        OccupancyStatus::NotBoardable,
    ];
    let njt_inputs: Vec<_> = (0..PAGE_SAMPLES)
        .map(|i| RunSample::<NjtBus> {
            observed_at: instant(i as i64 * 10),
            point: PointE7::from_degrees(-74.123456 + i as f64 * 0.0002, 40.75 - i as f64 * 0.0001),
            vehicle_id: "njt-17".into(),
            stop_id: Some("31717".into()),
            data: NjtBusSampleData {
                deviation: Some(i as i32 - 50),
                occupancy_status: occupancies[i % occupancies.len()],
            },
        })
        .collect();
    append(
        &store,
        &mut njt_series,
        njt_inputs.iter().cloned().map(|s| (njt_run, s)).collect(),
    );
    let njt_actual = store.all(&njt_series).unwrap();
    assert_eq!(njt_actual.len(), PAGE_SAMPLES);
    for (expected, actual) in njt_inputs.iter().zip(&njt_actual) {
        assert_eq!(actual.observed_at, expected.observed_at);
        assert_eq!(actual.point, expected.point.map(PointE7::to_point));
        assert_eq!(actual.data, SampleData::NjtBus(expected.data.clone()));
    }

    // 3. MTA Subway: CoordColumn::None, all SubwayStopStatus variants including Other
    let sub_run = RunId::arbitrary("subway-col");
    let mut sub_series = SampleSeries::<MtaSubway>::default();
    let statuses = [
        Some(SubwayStopStatus::EnRoute),
        Some(SubwayStopStatus::Arriving),
        Some(SubwayStopStatus::AtStation),
        Some(SubwayStopStatus::Departed),
        Some(SubwayStopStatus::PresumedDeparted),
        Some(SubwayStopStatus::Other("HOLD".into())),
        None,
    ];
    let sub_inputs: Vec<_> = (0..PAGE_SAMPLES)
        .map(|i| RunSample::<MtaSubway> {
            observed_at: instant(i as i64 * 15),
            point: None,
            vehicle_id: "0A 0808 101/102".into(),
            stop_id: Some(format!("{}", 101 + (i / 32))),
            data: MtaSubwaySampleData {
                assigned: i >= 16,
                status: statuses[i % statuses.len()].clone(),
            },
        })
        .collect();
    append(
        &store,
        &mut sub_series,
        sub_inputs.iter().cloned().map(|s| (sub_run, s)).collect(),
    );
    let sub_actual = store.all(&sub_series).unwrap();
    assert_eq!(sub_actual.len(), PAGE_SAMPLES);
    for (expected, actual) in sub_inputs.iter().zip(&sub_actual) {
        assert_eq!(actual.observed_at, expected.observed_at);
        assert_eq!(actual.point, None);
        assert_eq!(actual.data, SampleData::MtaSubway(expected.data.clone()));
    }
    assert!(
        store
            .latest_anchor(&sub_series, instant(255 * 15))
            .unwrap()
            .is_none()
    );
}

#[test]
fn latest_anchor_skips_unlocated_samples_and_respects_five_minute_window() {
    let context = TempStore::new();
    let store = SampleStore::from_blocks(context.blocks.clone());
    let run = RunId::arbitrary("anchor-skip-none");
    let mut series = SampleSeries::<MtaSubway>::default();
    let accepted: Vec<_> = (0..260)
        .map(|i| {
            let point =
                (i < 250).then(|| PointE7::from_degrees(-73.99 + i as f64 * 1e-4, 40.75).unwrap());
            (
                run,
                RunSample::<MtaSubway> {
                    observed_at: instant(i as i64),
                    point,
                    vehicle_id: "train".into(),
                    stop_id: Some("101".into()),
                    data: MtaSubwaySampleData {
                        assigned: true,
                        status: Some(SubwayStopStatus::EnRoute),
                    },
                },
            )
        })
        .collect();
    append(&store, &mut series, accepted);
    // Samples 250..256 (sealed page) and 256..260 (tail) lack coordinates.
    let anchor = store.latest_anchor(&series, instant(259)).unwrap().unwrap();
    assert_eq!(anchor.observed_at, instant(249));
    assert_eq!(
        anchor.point,
        PointE7::from_degrees(-73.99 + 249.0 * 1e-4, 40.75)
            .unwrap()
            .to_point()
    );
    // Past the 5-minute window from sample 249 -> None.
    assert!(
        store
            .latest_anchor(&series, instant(249 + 301))
            .unwrap()
            .is_none()
    );
}

#[test]
fn corrupt_columnar_page_fails_closed() {
    let context = TempStore::new();
    let store = SampleStore::from_blocks(context.blocks.clone());
    let t0 = instant(0).as_microsecond();
    let page_meta = |last_us, record| SamplePage {
        first_us: t0,
        last_us,
        record,
    };

    // 1. RLE run sum != count
    let bad_rle = EncodedPage {
        c: 2,
        t0,
        ts: 1_000_000,
        dt: vec![1],
        xy: CoordColumn::None,
        v: DictRleColumn {
            dict: vec!["bus".into()],
            runs: vec![(0, 1)], // sums to 1 != 2
        },
        s: OptDictRleColumn {
            dict: vec![],
            runs: vec![(0, 2)],
        },
        p: NjtBusPagePayload {
            deviation: RleColumn(vec![(None, 2)]),
            occupancy: RleColumn(vec![(0, 2)]),
        },
    };
    let r1 = context.blocks.write(&[bad_rle]).unwrap().pop().unwrap();
    assert!(
        store
            .read_full_page::<NjtBus>(&page_meta(instant(1).as_microsecond(), r1))
            .is_err()
    );

    // 2. Out-of-bounds dict index
    let bad_dict = EncodedPage {
        c: 1,
        t0,
        ts: 1_000_000,
        dt: vec![],
        xy: CoordColumn::None,
        v: DictRleColumn {
            dict: vec![],
            runs: vec![(0, 1)],
        },
        s: OptDictRleColumn {
            dict: vec![],
            runs: vec![(0, 1)],
        },
        p: NjtBusPagePayload {
            deviation: RleColumn(vec![(None, 1)]),
            occupancy: RleColumn(vec![(0, 1)]),
        },
    };
    let r2 = context.blocks.write(&[bad_dict]).unwrap().pop().unwrap();
    assert!(store.read_full_page::<NjtBus>(&page_meta(t0, r2)).is_err());

    // 3. Non-monotonic timestamp delta (dt = 0)
    let bad_dt = EncodedPage {
        c: 2,
        t0,
        ts: 1_000_000,
        dt: vec![0],
        xy: CoordColumn::None,
        v: DictRleColumn {
            dict: vec!["bus".into()],
            runs: vec![(0, 2)],
        },
        s: OptDictRleColumn {
            dict: vec![],
            runs: vec![(0, 2)],
        },
        p: NjtBusPagePayload {
            deviation: RleColumn(vec![(None, 2)]),
            occupancy: RleColumn(vec![(0, 2)]),
        },
    };
    let r3 = context.blocks.write(&[bad_dt]).unwrap().pop().unwrap();
    let p3 = page_meta(t0, r3);
    assert!(store.read_full_page::<NjtBus>(&p3).is_err());
    let anchor3 = store.read_anchor_page(&p3).unwrap();
    assert!(decode_timestamps(anchor3.c, anchor3.t0, anchor3.ts, &anchor3.dt, &p3).is_err());

    // 4. Truncated varint, trailing bytes, out-of-range WGS84 coordinate & trailing sparse mask bit
    let make_bad_coord_page = |xy: CoordColumn| EncodedPage {
        c: 1,
        t0,
        ts: 1_000_000,
        dt: vec![],
        xy,
        v: DictRleColumn {
            dict: vec!["bus".into()],
            runs: vec![(0, 1)],
        },
        s: OptDictRleColumn {
            dict: vec![],
            runs: vec![(0, 1)],
        },
        p: NjtBusPagePayload {
            deviation: RleColumn(vec![(None, 1)]),
            occupancy: RleColumn(vec![(0, 1)]),
        },
    };
    for bad_xy in [
        CoordColumn::All {
            lon: vec![0x80],
            lat: vec![0],
        },
        CoordColumn::All {
            lon: vec![0, 0],
            lat: vec![0],
        },
        CoordColumn::All {
            lon: encode_e7_deltas(&[MAX_LON_E7 + 1]),
            lat: encode_e7_deltas(&[0]),
        },
        CoordColumn::Sparse {
            present: vec![0b10], // bit 1 >= c=1
            lon: vec![],
            lat: vec![],
        },
    ] {
        let record = context
            .blocks
            .write(&[make_bad_coord_page(bad_xy)])
            .unwrap()
            .pop()
            .unwrap();
        let page = page_meta(t0, record);
        assert!(store.read_full_page::<NjtBus>(&page).is_err());
        let anchor = store.read_anchor_page(&page).unwrap();
        assert!(anchor.xy.latest_in_range(1, 0, 1).is_err());
    }
}

#[test]
fn point_e7_bounds_accuracy_and_antimeridian_delta_roundtrip() {
    assert!(PointE7::from_degrees(f64::NAN, 40.7).is_none());
    assert!(PointE7::from_degrees(-74.0, f64::INFINITY).is_none());
    assert!(PointE7::from_degrees(180.000_001, 0.0).is_none());
    assert!(PointE7::from_degrees(-180.000_001, 0.0).is_none());
    assert!(PointE7::from_degrees(0.0, 90.000_001).is_none());
    assert!(PointE7::from_degrees(0.0, -90.000_001).is_none());
    assert!(PointE7(i32::MIN, 0).validate().is_err());
    assert!(PointE7(MAX_LON_E7 + 1, 0).validate().is_err());
    assert!(PointE7(0, -MAX_LAT_E7 - 1).validate().is_err());

    let lon = -73.987_654_321_f64;
    let lat = 40.712_345_678_f64;
    let quantized = PointE7::from_degrees(lon, lat).unwrap().to_point();
    assert!((quantized.x() - lon).abs() <= 0.55e-7);
    assert!((quantized.y() - lat).abs() <= 0.55e-7);

    let antimeridian = [
        PointE7::from_degrees(-180.0, -90.0).unwrap(),
        PointE7::from_degrees(180.0, 90.0).unwrap(),
        PointE7::from_degrees(-179.999_999_9, 0.0).unwrap(),
        PointE7::from_degrees(179.999_999_9, -0.000_000_1).unwrap(),
    ];
    let column = CoordColumn::encode(antimeridian.iter().copied().map(Some), antimeridian.len());
    let anchor = column
        .latest_in_range(antimeridian.len(), 0, antimeridian.len())
        .unwrap()
        .unwrap();
    assert_eq!(anchor, (3, antimeridian[3]));
    let decoded = column.decode(antimeridian.len()).unwrap();
    assert_eq!(
        decoded,
        antimeridian.into_iter().map(Some).collect::<Vec<_>>()
    );
}

#[test]
fn realistic_moving_bus_page_compresses_tightly() {
    let context = TempStore::new();
    let store = SampleStore::from_blocks(context.blocks.clone());
    let run = RunId::arbitrary("bus-page-size");
    let mut series = SampleSeries::<MtaBus>::default();
    let samples: Vec<_> = (0..PAGE_SAMPLES)
        .map(|i| {
            let lon = (-73.985_f32 + i as f32 * 0.00012) as f64;
            let lat = (40.748_f32 - i as f32 * 0.00009) as f64;
            (
                run,
                RunSample::<MtaBus> {
                    observed_at: instant(i as i64 * 15),
                    point: PointE7::from_degrees(lon, lat),
                    vehicle_id: "7113".into(),
                    stop_id: Some(format!("3078{:02}", (i / 17).min(14))),
                    data: MtaBusSampleData {
                        deviation: Some(120 + (i as i32 / 12) * 5),
                        bearing: Some(182.5 + ((i % 4) as f32) * 0.25),
                        passengers: Some(12 + (i as i32 / 17) * 2),
                        capacity: Some(60),
                        status: Some("default".into()),
                        phase: Some("in_progress".into()),
                    },
                },
            )
        })
        .collect();
    append(&store, &mut series, samples);
    let node = store.read_node(series.root.as_ref().unwrap()).unwrap();
    let Node::Leaf(pages) = node.as_ref() else {
        panic!("expected single leaf");
    };
    let block_path = context
        .blocks
        .root()
        .join(format!("{}.trsb", pages[0].record.block));
    let block_bytes = std::fs::metadata(&block_path).unwrap().len();
    assert!(
        block_bytes < 4096,
        "expected 256-sample moving bus block < 4096 bytes, got {block_bytes}"
    );
}

#[test]
fn flush_tails_chunks_oversized_tail_into_multiple_pages() {
    let context = TempStore::new();
    let store = SampleStore::from_blocks(context.blocks.clone());
    let run = RunId::arbitrary("oversized-tail");
    let total = PAGE_SAMPLES + 44;
    let mut series = SampleSeries::<NjtBus>::default();
    for i in 0..total {
        series.insert(njt_sample(i as i64));
    }
    let mut map = HashMap::from([(run, Arc::new(series))]);
    let seals = store.flush_tails(&map).unwrap();
    assert_eq!(seals.len(), 1);
    let seal = seals.into_iter().next().unwrap();
    assert!(seal.series.tail.is_empty());
    store.apply_seal(Arc::make_mut(map.get_mut(&run).unwrap()), seal);
    let all = store.all(&map[&run]).unwrap();
    assert_eq!(all.len(), total);
    for (i, sample) in all.iter().enumerate() {
        assert_eq!(sample.observed_at, instant(i as i64));
    }
}

#[test]
fn trace_bypasses_node_cache_and_detects_missing_disk_block() {
    let context = TempStore::new();
    let store = SampleStore::from_blocks(context.blocks.clone());
    let run = RunId::arbitrary("trace-bypass-cache");
    let mut series = SampleSeries::<NjtBus>::default();
    append(
        &store,
        &mut series,
        (0..PAGE_SAMPLES)
            .map(|i| (run, njt_sample(i as i64)))
            .collect(),
    );
    let root = series.root.as_ref().unwrap();
    // Populate `SampleStore.nodes` via a normal query.
    let anchor = store
        .latest_anchor(&series, instant(PAGE_SAMPLES as i64))
        .unwrap();
    assert!(anchor.is_some());
    assert!(store.nodes.get(&root.record).is_some());
    // Overwrite in place so an open BlockReader fd also sees the corrupted bytes.
    let path = context
        .blocks
        .root()
        .join(format!("{}.trsb", root.record.block));
    let len = std::fs::metadata(&path).unwrap().len() as usize;
    std::fs::write(&path, vec![0xffu8; len]).unwrap();
    let mut live = HashSet::new();
    assert!(store.live_blocks_root(Some(root), &mut live).is_err());
    assert!(store.validate_root(root).is_err());
}

#[test]
fn optional_bus_bearing_round_trips_none_all_and_sparse_pages() {
    for (label, bearings) in [
        ("none", vec![None; PAGE_SAMPLES]),
        (
            "all",
            (0..PAGE_SAMPLES)
                .map(|i| Some((i as f32 * 1.5) % 360.0))
                .collect(),
        ),
        (
            "sparse",
            (0..PAGE_SAMPLES)
                .map(|i| (i % 7 == 0).then_some((i as f32 * 2.25) % 360.0))
                .collect(),
        ),
    ] {
        let context = TempStore::new();
        let store = SampleStore::from_blocks(context.blocks.clone());
        let run = RunId::arbitrary(label);
        let mut series = SampleSeries::<MtaBus>::default();
        let samples = bearings
            .iter()
            .enumerate()
            .map(|(i, &bearing)| {
                (
                    run,
                    RunSample::<MtaBus> {
                        observed_at: instant(i as i64),
                        point: PointE7::from_degrees(-73.99, 40.75),
                        vehicle_id: "7113".into(),
                        stop_id: None,
                        data: MtaBusSampleData {
                            deviation: None,
                            bearing,
                            passengers: None,
                            capacity: None,
                            status: None,
                            phase: None,
                        },
                    },
                )
            })
            .collect();
        append(&store, &mut series, samples);
        let decoded: Vec<_> = store
            .all(&series)
            .unwrap()
            .into_iter()
            .map(|sample| match sample.data {
                SampleData::MtaBus(data) => data.bearing,
                other => panic!("unexpected sample payload: {other:?}"),
            })
            .collect();
        assert_eq!(decoded, bearings, "case {label}");
    }
}
