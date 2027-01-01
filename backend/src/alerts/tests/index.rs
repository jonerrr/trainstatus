use super::*;
use crate::alerts::types::{AlertDetails, AlertFormat, AlertSection, MtaAlert, MtaAlertData};
use crate::utils::clock::Clock;

struct TestRoot(PathBuf);
impl TestRoot {
    fn new() -> Self {
        Self(std::env::temp_dir().join(format!("alerts-index-{}", uuid::Uuid::new_v4())))
    }
    fn open(&self) -> Alerts {
        Alerts::new(
            Storage::open(&self.0).unwrap(),
            NetworkIndex::new(),
            Clock::System,
        )
        .unwrap()
    }
    fn open_with_clock(&self, clock: Clock) -> Alerts {
        Alerts::new(Storage::open(&self.0).unwrap(), NetworkIndex::new(), clock).unwrap()
    }
}
impl Drop for TestRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn at(value: &str) -> Timestamp {
    value.parse().unwrap()
}

fn alert(id: &str, start: &str, end: Option<&str>) -> AlertDetails {
    let start = at(start);
    AlertDetails {
        id: AlertId::new(Source::NjtBus, id, Some(start)),
        original_id: id.into(),
        created_at: Some(start),
        updated_at: start,
        recorded_at: start,
        translations: vec![AlertTranslation {
            section: AlertSection::Header,
            format: AlertFormat::Plain,
            language: "en".into(),
            text: id.into(),
        }],
        active_periods: vec![ActivePeriod {
            start_time: Some(start),
            end_time: end.map(at),
        }],
        entities: vec![AffectedEntity {
            route_id: Some("R1".into()),
            stop_id: None,
            sort_order: 0,
        }],
    }
}

fn source_state(store: &Alerts, source: Source) -> &SourceAlerts {
    &store.sources[source.index()]
}

fn block_files(state: &SourceAlerts) -> HashSet<PathBuf> {
    std::fs::read_dir(state.blocks.root())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "trsb"))
        .collect()
}

#[tokio::test]
async fn independent_monthly_pages_survive_membership_updates_gc_and_reopen() {
    let root = TestRoot::new();
    let store = root.open();
    let state = source_state(&store, Source::NjtBus);
    let january = alert(
        "january",
        "2025-01-01T00:00:00Z",
        Some("2025-01-31T00:00:00Z"),
    );
    let earlier_incarnation = alert(
        "january",
        "2024-12-01T00:00:00Z",
        Some("2024-12-31T00:00:00Z"),
    );
    let mut september = alert("september", "2025-09-01T00:00:00Z", None);
    let neighbor = alert("neighbor", "2025-09-02T00:00:00Z", None);
    store
        .save_all(AlertCollection::NjtBus(vec![
            january.clone(),
            earlier_incarnation.clone(),
        ]))
        .await
        .unwrap();
    store
        .save_all(AlertCollection::NjtBus(vec![
            september.clone(),
            neighbor.clone(),
        ]))
        .await
        .unwrap();

    let before = state.manifest.read().await.clone();
    assert!(before.months.contains_key(&(2025, 1)));
    assert!(before.months.contains_key(&(2024, 12)));
    assert_eq!(before.open.len(), 1);
    let jan_page = before.months[&(2025, 1)][0].clone();
    let jan_path = state.blocks.block_path(jan_page.page.block);
    let hidden = jan_path.with_extension("hidden");

    // Updating open alerts and running GC must not open an unrelated closed monthly page.
    std::fs::rename(&jan_path, &hidden).unwrap();
    september.translations[0].text = "September revised".into();
    store
        .save_all(AlertCollection::NjtBus(vec![september.clone()]))
        .await
        .unwrap();
    let september_result = store
        .get_all(Source::NjtBus, Some(at("2025-09-15T00:00:00Z")))
        .await
        .unwrap();
    let revised = september_result
        .iter()
        .find(|entry| entry.id == september.id)
        .unwrap();
    assert_eq!(revised.translations[0].text, "September revised");
    let unrelated = september_result
        .iter()
        .find(|entry| entry.id == neighbor.id)
        .unwrap();
    assert_eq!(unrelated.translations[0].text, "neighbor");
    assert!(state.gc_pending.lock().unwrap().is_empty());
    std::fs::rename(&hidden, &jan_path).unwrap();

    let after = state.manifest.read().await.clone();
    assert_eq!(after.months[&(2025, 1)][0].page, jan_page.page);
    assert!(
        store
            .get_all(Source::NjtBus, None)
            .await
            .unwrap()
            .iter()
            .all(|entry| entry.id != january.id && entry.id != neighbor.id)
    );

    drop(store);
    let reopened = root.open();
    let retained = reopened
        .get_all(Source::NjtBus, Some(at("2025-01-15T00:00:00Z")))
        .await
        .unwrap();
    assert_eq!(retained[0].id, january.id);
    assert_eq!(
        retained[0].translations[0].text,
        january.translations[0].text
    );
    assert_eq!(
        retained[0].entities[0].route_id,
        january.entities[0].route_id
    );
    let retained_neighbor = reopened
        .get_all(Source::NjtBus, Some(at("2025-09-15T00:00:00Z")))
        .await
        .unwrap()
        .into_iter()
        .find(|entry| entry.id == neighbor.id)
        .unwrap();
    assert_eq!(retained_neighbor.translations[0].text, "neighbor");
    let retained_incarnation = reopened
        .get_all(Source::NjtBus, Some(at("2024-12-15T00:00:00Z")))
        .await
        .unwrap();
    assert_eq!(retained_incarnation[0].id, earlier_incarnation.id);
}

#[tokio::test]
async fn duplicate_reader_pins_retain_old_versions_until_the_last_reader_leaves() {
    let root = TestRoot::new();
    let store = root.open();
    let state = source_state(&store, Source::NjtBus);
    let mut notice = alert("versioned", "2025-01-01T00:00:00Z", None);
    store
        .save_all(AlertCollection::NjtBus(vec![notice.clone()]))
        .await
        .unwrap();
    let pin_a = state.manifest.read().await.clone();
    let pin_b = pin_a.clone();
    state.pin_registry.register(&pin_a);
    state.pin_registry.register(&pin_b);
    let old_record = pin_b.current.values().next().unwrap().record.clone();
    let old_page = pin_b.open[0].page.clone();
    drop(pin_a);
    notice.translations[0].text = "replacement".into();
    store
        .save_all(AlertCollection::NjtBus(vec![notice.clone()]))
        .await
        .unwrap();
    let pinned = store
        .query_historical(&pin_b, Source::NjtBus, at("2025-02-01T00:00:00Z"))
        .await
        .unwrap();
    assert_eq!(pinned[0].translations[0].text, "versioned");
    assert!(state.blocks.block_path(old_record.block).is_file());
    assert!(state.blocks.block_path(old_page.block).is_file());
    drop(pin_b);
    notice.translations[0].text = "third version".into();
    store
        .save_all(AlertCollection::NjtBus(vec![notice]))
        .await
        .unwrap();
    assert!(!state.blocks.block_path(old_record.block).exists());
    assert!(!state.blocks.block_path(old_page.block).exists());
    assert!(state.gc_pending.lock().unwrap().is_empty());
}

#[tokio::test]
async fn inferred_reappearance_moves_between_open_and_closed_month_buckets() {
    let root = TestRoot::new();
    let clock_state = Arc::new(StdMutex::new(at("2025-01-01T00:00:00Z")));
    let store = root.open_with_clock(Clock::Recorded(Arc::clone(&clock_state)));
    let mut notice = alert("returns", "2025-01-01T00:00:00Z", None);
    notice.active_periods.clear();

    store
        .save_all(AlertCollection::NjtBus(vec![notice.clone()]))
        .await
        .unwrap();
    {
        let manifest = source_state(&store, Source::NjtBus).manifest.read().await;
        assert_eq!(manifest.open.len(), 1);
        assert!(manifest.months.is_empty());
    }

    *clock_state.lock().unwrap() = at("2025-02-01T00:00:00Z");
    store
        .save_all(AlertCollection::NjtBus(vec![]))
        .await
        .unwrap();
    {
        let manifest = source_state(&store, Source::NjtBus).manifest.read().await;
        assert!(manifest.open.is_empty());
        assert!(manifest.months.contains_key(&(2025, 1)));
    }

    *clock_state.lock().unwrap() = at("2025-09-01T00:00:00Z");
    notice.recorded_at = at("2025-09-01T00:00:00Z");
    notice.updated_at = at("2025-09-01T00:00:00Z");
    store
        .save_all(AlertCollection::NjtBus(vec![notice.clone()]))
        .await
        .unwrap();
    {
        let manifest = source_state(&store, Source::NjtBus).manifest.read().await;
        assert_eq!(manifest.open.len(), 1);
        assert!(!manifest.months.contains_key(&(2025, 1)));
    }

    for time in ["2025-01-15T00:00:00Z", "2025-09-15T00:00:00Z"] {
        assert_eq!(
            store.get_all(Source::NjtBus, Some(at(time))).await.unwrap()[0].id,
            notice.id
        );
    }
    assert!(
        store
            .get_all(Source::NjtBus, Some(at("2025-06-01T00:00:00Z")))
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn uncertain_manifest_publication_requires_reopen_and_cleans_orphans_on_reopen() {
    let root = TestRoot::new();
    let store = root.open();
    let state = source_state(&store, Source::NjtBus);
    let mut notice = alert("pending", "2025-01-01T00:00:00Z", None);
    store
        .save_all(AlertCollection::NjtBus(vec![notice.clone()]))
        .await
        .unwrap();
    let saved = state.manifest_path.with_file_name("saved-manifest");
    let before_blocks = block_files(state);
    std::fs::rename(&state.manifest_path, &saved).unwrap();
    std::fs::create_dir(&state.manifest_path).unwrap();
    notice.translations[0].text = "uncommitted content".into();
    assert!(
        store
            .save_all(AlertCollection::NjtBus(vec![notice.clone()]))
            .await
            .is_err()
    );
    let after_blocks = block_files(state);
    assert!(after_blocks.len() > before_blocks.len());
    std::fs::remove_dir(&state.manifest_path).unwrap();
    std::fs::rename(saved, &state.manifest_path).unwrap();
    let retry = store
        .save_all(AlertCollection::NjtBus(vec![notice]))
        .await
        .unwrap_err();
    assert!(retry.to_string().contains("publication is uncertain"));
    assert_eq!(
        store
            .get_all(Source::NjtBus, Some(at("2025-02-01T00:00:00Z")))
            .await
            .unwrap()[0]
            .translations[0]
            .text,
        "pending"
    );
    drop(store);
    let reopened = root.open();
    let reopened_state = source_state(&reopened, Source::NjtBus);
    assert_eq!(
        reopened
            .get_all(Source::NjtBus, Some(at("2025-02-01T00:00:00Z")))
            .await
            .unwrap()[0]
            .translations[0]
            .text,
        "pending"
    );
    assert_eq!(block_files(reopened_state), before_blocks);
}

#[tokio::test]
async fn repeated_content_partial_changes_and_empty_polls_preserve_committed_clocks() {
    let root = TestRoot::new();
    let clock_state = Arc::new(StdMutex::new(at("2025-01-01T00:00:00Z")));
    let store = root.open_with_clock(Clock::Recorded(Arc::clone(&clock_state)));
    let state = source_state(&store, Source::NjtBus);
    let mut notice = alert("freshness", "2025-01-01T00:00:00Z", None);
    let initial_recorded_at = notice.recorded_at;
    let initial_updated_at = notice.updated_at;
    notice.active_periods.clear();
    store
        .save_all(AlertCollection::NjtBus(vec![notice.clone()]))
        .await
        .unwrap();
    let first = state.manifest.read().await.clone();
    let first_ref = first.current.values().next().unwrap();

    // Poll-time recorded_at/updated_at bumps on unchanged NJT alerts must be a no-op.
    notice.recorded_at = at("2025-02-01T00:00:00Z");
    notice.updated_at = at("2025-02-01T00:00:00Z");
    store
        .save_all(AlertCollection::NjtBus(vec![notice.clone()]))
        .await
        .unwrap();
    let second = state.manifest.read().await.clone();
    assert_eq!(first.generation, second.generation);
    let second_ref = second.current.values().next().unwrap();
    assert_eq!(first_ref.record, second_ref.record);
    assert_eq!(second_ref.recorded_at, initial_recorded_at);
    assert_eq!(second_ref.updated_at, initial_updated_at);

    // Partial-change poll: adding a second alert must preserve committed clocks on the unchanged one.
    *clock_state.lock().unwrap() = at("2025-02-01T00:00:00Z");
    let extra = alert("extra", "2025-02-01T00:00:00Z", None);
    store
        .save_all(AlertCollection::NjtBus(vec![notice.clone(), extra.clone()]))
        .await
        .unwrap();
    let live = store.get_all(Source::NjtBus, None).await.unwrap();
    let got_unchanged = live.iter().find(|a| a.original_id == "freshness").unwrap();
    assert_eq!(got_unchanged.recorded_at, initial_recorded_at);
    assert_eq!(got_unchanged.updated_at, initial_updated_at);

    // Changing content on an NJT alert updates clocks.
    notice.translations[0].text = "updated".into();
    store
        .save_all(AlertCollection::NjtBus(vec![notice.clone(), extra]))
        .await
        .unwrap();
    let third = state.manifest.read().await.clone();
    assert!(third.generation > second.generation);
    let third_ref = third
        .current
        .get(&AlertKey {
            created_at: notice.created_at,
            original_id: notice.original_id.clone(),
        })
        .unwrap();
    assert_eq!(third_ref.recorded_at, notice.recorded_at);
    assert_eq!(third_ref.updated_at, notice.updated_at);

    // Repeated empty polls must succeed without advancing generation.
    store
        .save_all(AlertCollection::MtaBus(vec![]))
        .await
        .unwrap();
    let gen_before_empty = source_state(&store, Source::MtaBus)
        .manifest
        .read()
        .await
        .generation;
    store
        .save_all(AlertCollection::MtaBus(vec![]))
        .await
        .unwrap();
    assert_eq!(
        source_state(&store, Source::MtaBus)
            .manifest
            .read()
            .await
            .generation,
        gen_before_empty
    );
}

#[tokio::test]
async fn live_cache_uses_injected_clock_for_ttl_expiry() {
    let root = TestRoot::new();
    let start = at("2025-05-01T12:00:00Z");
    let clock_state = Arc::new(StdMutex::new(start));
    let store = root.open_with_clock(Clock::Recorded(Arc::clone(&clock_state)));
    let notice = alert("ongoing", "2025-05-01T12:00:00Z", None);
    store
        .save_all(AlertCollection::NjtBus(vec![notice]))
        .await
        .unwrap();
    let cached = store.load_live_cached(Source::NjtBus).await.unwrap();
    *clock_state.lock().unwrap() = start + SignedDuration::from_secs(29);
    let before = store.load_live_cached(Source::NjtBus).await.unwrap();
    assert!(Arc::ptr_eq(&cached, &before));

    *clock_state.lock().unwrap() = start + SignedDuration::from_secs(30);
    let after = store.load_live_cached(Source::NjtBus).await.unwrap();
    assert!(!Arc::ptr_eq(&cached, &after));
}

#[tokio::test]
async fn duplicate_active_periods_with_same_start_and_distinct_end_are_preserved() {
    let root = TestRoot::new();
    let store = root.open();
    let start = at("2025-06-01T00:00:00Z");
    let mut notice = alert(
        "multi-period",
        "2025-06-01T00:00:00Z",
        Some("2025-06-01T02:00:00Z"),
    );
    notice.active_periods.push(ActivePeriod {
        start_time: Some(start),
        end_time: Some(at("2025-06-01T05:00:00Z")),
    });
    store
        .save_all(AlertCollection::NjtBus(vec![notice]))
        .await
        .unwrap();
    let stored = store
        .get_all(Source::NjtBus, Some(at("2025-06-01T04:00:00Z")))
        .await
        .unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].active_periods.len(), 2);
}

#[tokio::test(flavor = "current_thread")]
async fn cancelled_save_still_publishes_durable_manifest() {
    let root = TestRoot::new();
    let store = root.open();
    let state = source_state(&store, Source::NjtBus);
    let fill = state.fill_lock.lock().await;
    let writer = store.clone();
    let notice = alert("cancelled-save", "2025-09-01T00:00:00Z", None);
    let save =
        tokio::spawn(async move { writer.save_all(AlertCollection::NjtBus(vec![notice])).await });
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let path = state.manifest_path.clone();
            let accepted = tokio::task::spawn_blocking(move || {
                load_manifest(&path, Source::NjtBus)
                    .map(|manifest| manifest.generation > 0)
                    .unwrap_or(false)
            })
            .await
            .unwrap();
            if accepted {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("save did not durably publish");
    save.abort();
    assert!(save.await.unwrap_err().is_cancelled());
    drop(fill);
    let _mutation = state.mutation.lock().await;
    let manifest = state.manifest.read().await.clone();
    assert_eq!(
        manifest.current.keys().next().unwrap().original_id,
        "cancelled-save"
    );
    drop(_mutation);
    drop(store);
    let reopened = root.open();
    assert_eq!(
        source_state(&reopened, Source::NjtBus)
            .manifest
            .read()
            .await
            .current
            .keys()
            .next()
            .unwrap()
            .original_id,
        "cancelled-save"
    );
}

#[tokio::test]
async fn shared_content_block_survives_when_one_record_is_replaced() {
    let root = TestRoot::new();
    let store = root.open();
    let state = source_state(&store, Source::NjtBus);
    let mut first = alert("block-first", "2025-01-01T00:00:00Z", None);
    let second = alert("block-second", "2025-01-01T00:00:00Z", None);
    store
        .save_all(AlertCollection::NjtBus(vec![first.clone(), second.clone()]))
        .await
        .unwrap();
    let before = state.manifest.read().await.clone();
    let records: Vec<_> = before.current.values().collect();
    let shared = records[0].record.clone();
    assert_eq!(shared.block, records[1].record.block);
    first.translations[0].text = "revised".into();
    store
        .save_all(AlertCollection::NjtBus(vec![first, second.clone()]))
        .await
        .unwrap();
    assert!(state.blocks.block_path(shared.block).is_file());
    drop(before);
    drop(store);
    let reopened = root.open();
    let result = reopened
        .get_all(Source::NjtBus, Some(at("2025-02-01T00:00:00Z")))
        .await
        .unwrap();
    let retained = result.iter().find(|alert| alert.id == second.id).unwrap();
    assert_eq!(retained.translations[0].text, "block-second");
    assert_eq!(
        result
            .iter()
            .find(|alert| alert.original_id == "block-first")
            .unwrap()
            .translations[0]
            .text,
        "revised"
    );
}

#[tokio::test]
async fn tombstones_inferred_presence_and_mta_freshness_survive_reopen() {
    let root = TestRoot::new();
    let clock_state = Arc::new(StdMutex::new(at("2025-01-01T00:00:00Z")));
    let store = root.open_with_clock(Clock::Recorded(Arc::clone(&clock_state)));
    let start = "2025-01-01T00:00:00Z";
    let wrap_mta = |items: Vec<(AlertDetails, Option<String>)>| {
        AlertCollection::MtaBus(
            items
                .into_iter()
                .map(|(details, clone_id)| MtaAlert {
                    details,
                    data: MtaAlertData {
                        display_before_active: 0,
                        alert_type: "TEST".into(),
                        clone_id,
                    },
                })
                .collect(),
        )
    };

    let mut stable = alert("stable-mta", start, None);
    let mut changed = alert("changed-mta", start, None);
    let doomed_id = "doomed-mta".to_string();
    let doomed = alert(&doomed_id, start, None);
    let replacement = alert("replacement-mta", start, None);
    let mut inferred = alert("inferred-mta", start, None);
    inferred.active_periods.clear();

    store
        .save_all(wrap_mta(vec![
            (stable.clone(), None),
            (changed.clone(), None),
            (doomed.clone(), None),
            (inferred.clone(), None),
        ]))
        .await
        .unwrap();

    // Update one alert, tombstone another, and omit the inferred-presence alert.
    *clock_state.lock().unwrap() = at("2025-01-02T00:00:00Z");
    changed.translations[0].text = "revised".into();
    store
        .save_all(wrap_mta(vec![
            (stable.clone(), None),
            (changed.clone(), None),
            (replacement.clone(), Some(doomed_id.clone())),
        ]))
        .await
        .unwrap();

    // Bump only updated_at on the unchanged-content MTA alert; it must not be skipped.
    let bumped_at = at("2025-01-02T12:00:00Z");
    stable.updated_at = bumped_at;
    store
        .save_all(wrap_mta(vec![
            (stable.clone(), None),
            (changed.clone(), None),
            (replacement.clone(), Some(doomed_id)),
        ]))
        .await
        .unwrap();

    // Reintroduce inferred alert so its second presence window opens.
    *clock_state.lock().unwrap() = at("2025-01-03T00:00:00Z");
    inferred.recorded_at = at("2025-01-03T00:00:00Z");
    store
        .save_all(wrap_mta(vec![
            (stable.clone(), None),
            (changed.clone(), None),
            (replacement.clone(), None),
            (inferred.clone(), None),
        ]))
        .await
        .unwrap();

    drop(store);
    let reopened = root.open_with_clock(Clock::Recorded(Arc::clone(&clock_state)));
    let live = reopened.get_all(Source::MtaBus, None).await.unwrap();
    let got_stable = live
        .iter()
        .find(|a| a.original_id == stable.original_id)
        .unwrap();
    assert_eq!(got_stable.updated_at, bumped_at);
    assert_eq!(
        live.iter()
            .find(|a| a.original_id == changed.original_id)
            .unwrap()
            .translations[0]
            .text,
        "revised"
    );
    assert!(
        live.iter()
            .any(|a| a.original_id == replacement.original_id)
    );
    assert!(live.iter().all(|a| a.original_id != doomed.original_id));

    let hist = reopened
        .get_all(Source::MtaBus, Some(at("2025-01-03T00:00:00Z")))
        .await
        .unwrap();
    assert_eq!(
        hist.iter()
            .find(|a| a.original_id == stable.original_id)
            .unwrap()
            .updated_at,
        bumped_at
    );
    assert_eq!(
        hist.iter()
            .find(|a| a.original_id == changed.original_id)
            .unwrap()
            .translations[0]
            .text,
        "revised"
    );
    assert!(hist.iter().all(|a| a.original_id != doomed.original_id));
    assert!(
        hist.iter()
            .any(|a| a.original_id == replacement.original_id)
    );

    let manifest = source_state(&reopened, Source::MtaBus)
        .manifest
        .read()
        .await
        .clone();
    assert_eq!(manifest.open.len(), 1);
    let page: AlertPage = source_state(&reopened, Source::MtaBus)
        .blocks
        .read(&manifest.open[0].page)
        .unwrap();
    let inferred_entry = page
        .entries
        .into_iter()
        .find(|(k, _)| k.original_id == inferred.original_id)
        .map(|(_, entry)| entry)
        .expect("inferred alert retained in open page");
    assert_eq!(inferred_entry.windows.len(), 2);
    assert!(inferred_entry.windows[0].end.is_some());
    assert!(inferred_entry.windows[1].end.is_none());
}

#[tokio::test]
async fn end_only_period_keeps_first_observation_through_edits_omission_and_reopen() {
    let root = TestRoot::new();
    let first = at("2025-01-31T23:50:00Z");
    let end = at("2025-02-01T00:10:00Z");
    let clock = Arc::new(StdMutex::new(first));
    let store = root.open_with_clock(Clock::Recorded(Arc::clone(&clock)));
    let mut notice = alert(
        "end-only",
        "2025-01-31T23:50:00Z",
        Some("2025-02-01T00:10:00Z"),
    );
    notice.created_at = None;
    notice.active_periods[0].start_time = None;
    store
        .save_all(AlertCollection::NjtBus(vec![notice.clone()]))
        .await
        .unwrap();

    notice.recorded_at = first + SignedDuration::from_mins(3);
    *clock.lock().unwrap() = notice.recorded_at;
    notice.translations[0].text = "revised".into();
    store
        .save_all(AlertCollection::NjtBus(vec![notice.clone()]))
        .await
        .unwrap();
    store
        .save_all(AlertCollection::NjtBus(vec![]))
        .await
        .unwrap();
    assert!(
        store
            .get_all(Source::NjtBus, None)
            .await
            .unwrap()
            .is_empty()
    );
    drop(store);

    let store = root.open_with_clock(Clock::Recorded(Arc::clone(&clock)));
    let read = |when| store.get_all(Source::NjtBus, Some(when));
    assert!(
        read(first - SignedDuration::from_secs(1))
            .await
            .unwrap()
            .is_empty()
    );
    let records = read(first).await.unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].translations[0].text, "revised");
    assert_eq!(records[0].active_periods[0].start_time, None);
    assert_eq!(
        read(end - SignedDuration::from_secs(1))
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(read(end).await.unwrap().is_empty());

    notice.recorded_at = first + SignedDuration::from_mins(5);
    *clock.lock().unwrap() = notice.recorded_at;
    store
        .save_all(AlertCollection::NjtBus(vec![notice]))
        .await
        .unwrap();
    assert_eq!(read(first).await.unwrap().len(), 1);
    let state = source_state(&store, Source::NjtBus);
    let manifest = state.manifest.read().await;
    assert!(manifest.open.is_empty());
    let page = &manifest.months[&(2025, 1)][0];
    assert_eq!((page.earliest_start, page.max_end), (first, Some(end)));
}

#[test]
fn each_end_only_period_gets_its_own_start_even_when_periods_are_reordered() {
    let first = at("2025-03-01T00:00:00Z");
    let later = first + SignedDuration::from_hours(1);
    let declared = ActivePeriod {
        start_time: Some(first),
        end_time: None,
    };
    let end_only = |hours| ActivePeriod {
        start_time: None,
        end_time: Some(first + SignedDuration::from_hours(hours)),
    };
    let prior = effective_windows(&[declared.clone(), end_only(2)], &[], first);
    let windows = effective_windows(
        &[end_only(3), end_only(2), declared, end_only(-1)],
        &prior,
        later,
    );
    assert_eq!(windows[0].start, later);
    assert_eq!(windows[1], prior[1]);
    assert_eq!(windows[2], prior[0]);
    assert_eq!(Some(windows[3].start), windows[3].end);
}

#[tokio::test]
async fn live_cache_and_history_follow_half_open_windows_within_ttl() {
    let root = TestRoot::new();
    let now = at("2025-01-01T00:00:00Z");
    let clock = Arc::new(StdMutex::new(now));
    let store = root.open_with_clock(Clock::Recorded(Arc::clone(&clock)));
    let mut notice = alert(
        "short",
        "2025-01-01T00:00:05Z",
        Some("2025-01-01T00:00:10Z"),
    );
    notice.recorded_at = now;
    store
        .save_all(AlertCollection::NjtBus(vec![notice]))
        .await
        .unwrap();
    for (seconds, expected) in [(0, 0), (5, 1), (9, 1), (10, 0)] {
        let when = now + SignedDuration::from_secs(seconds);
        *clock.lock().unwrap() = when;
        for query in [None, Some(when)] {
            assert_eq!(
                store.get_all(Source::NjtBus, query).await.unwrap().len(),
                expected
            );
        }
    }
}
