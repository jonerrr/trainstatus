use super::*;
use crate::alerts::types::{AlertDetails, AlertFormat, AlertSection};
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
        id: resolve_alert_id(Source::NjtBus, id, start),
        original_id: id.into(),
        created_at: start,
        updated_at: start,
        recorded_at: start,
        translations: vec![AlertTranslation {
            section: AlertSection::Header,
            format: AlertFormat::Plain,
            language: "en".into(),
            text: id.into(),
        }],
        active_periods: vec![ActivePeriod {
            start_time: start,
            end_time: end.map(at),
        }],
        entities: vec![AffectedEntity {
            route_id: Some("R1".into()),
            stop_id: None,
            sort_order: 0,
        }],
    }
}
fn index(store: &Alerts, manifest: &AlertsManifest) -> SourceHeadIndex {
    store
        .blocks
        .read(&manifest.sources[&Source::NjtBus].head_index)
        .unwrap()
}

fn block_files(store: &Alerts) -> HashSet<PathBuf> {
    std::fs::read_dir(store.blocks.root())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "trsb"))
        .collect()
}

#[tokio::test]
async fn independent_historical_pages_survive_membership_updates_gc_and_reopen() {
    let root = TestRoot::new();
    let store = root.open();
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
    let september_id = (0..10_000)
        .map(|value| format!("september-{value}"))
        .find(|id| head_bucket(id) != head_bucket(&january.original_id))
        .unwrap();
    let neighbor_id = (0..10_000)
        .map(|value| format!("neighbor-{value}"))
        .find(|id| head_bucket(id) == head_bucket(&september_id))
        .unwrap();
    let mut september = alert(&september_id, "2025-09-01T00:00:00Z", None);
    let neighbor = alert(&neighbor_id, "2025-09-02T00:00:00Z", None);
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
    let before = store.manifest.read().await.clone();
    let old_page = index(&store, &before)
        .buckets
        .into_iter()
        .find(|entry| entry.bucket == head_bucket("january"))
        .unwrap();
    let old_path = store.blocks.block_path(old_page.page.block);
    let hidden = old_path.with_extension("hidden");
    // An update and its GC must not open an unrelated retained historical head page.
    std::fs::rename(&old_path, &hidden).unwrap();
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
    assert_eq!(unrelated.translations[0].text, neighbor_id);
    assert!(store.gc_pending.lock().unwrap().is_empty());
    std::fs::rename(&hidden, &old_path).unwrap();
    let after = store.manifest.read().await.clone();
    assert!(
        index(&store, &after)
            .buckets
            .iter()
            .any(|entry| entry.page == old_page.page)
    );
    assert!(
        store
            .get_all(Source::NjtBus, None)
            .await
            .unwrap()
            .iter()
            .all(|entry| entry.id != january.id)
    );
    assert!(
        !store
            .get_all(Source::NjtBus, None)
            .await
            .unwrap()
            .iter()
            .any(|entry| entry.id == neighbor.id)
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
    assert_eq!(retained_neighbor.translations[0].text, neighbor.original_id);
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
    let mut notice = alert("versioned", "2025-01-01T00:00:00Z", None);
    store
        .save_all(AlertCollection::NjtBus(vec![notice.clone()]))
        .await
        .unwrap();
    let old = store.manifest.read().await.clone();
    let pin_a = store.pin_registry.pin(old.clone());
    let pin_b = store.pin_registry.pin(old.clone());
    let old_record = old.sources[&Source::NjtBus].current[0].record_path.clone();
    let old_page = index(&store, &old).buckets[0].page.clone();
    drop(pin_a);
    notice.translations[0].text = "replacement".into();
    store
        .save_all(AlertCollection::NjtBus(vec![notice.clone()]))
        .await
        .unwrap();
    let pinned = store
        .query_historical(&old, Source::NjtBus, at("2025-02-01T00:00:00Z"))
        .await
        .unwrap();
    assert_eq!(pinned[0].translations[0].text, "versioned");
    assert!(store.blocks.block_path(old_record.block).is_file());
    assert!(store.blocks.block_path(old_page.block).is_file());
    drop(pin_b);
    notice.translations[0].text = "third version".into();
    store
        .save_all(AlertCollection::NjtBus(vec![notice]))
        .await
        .unwrap();
    assert!(!store.blocks.block_path(old_record.block).exists());
    assert!(!store.blocks.block_path(old_page.block).exists());
    assert!(store.gc_pending.lock().unwrap().is_empty());
}

#[tokio::test]
async fn inferred_reappearance_across_months_remains_selectable() {
    let root = TestRoot::new();
    let store = root.open();
    let mut notice = alert("returns", "2025-01-01T00:00:00Z", None);
    notice.active_periods.clear();
    // Fixed journal observations exercise the durable membership boundary, not wall-clock polling.
    let persisted = |notice: &AlertDetails| PersistedAlert {
        id: notice.id,
        source: Source::NjtBus,
        original_id: notice.original_id.clone(),
        created_at: notice.created_at,
        updated_at: notice.updated_at,
        recorded_at: notice.recorded_at,
        data: AlertData::NjtBus,
        translations: notice.translations.clone(),
        active_periods: notice.active_periods.clone(),
        entities: notice.entities.clone(),
    };
    let mut manifest = AlertsManifest::default();
    for (observed, notices) in [
        ("2025-01-01T00:00:00Z", vec![persisted(&notice)]),
        ("2025-02-01T00:00:00Z", vec![]),
        ("2025-09-01T00:00:00Z", {
            notice.recorded_at = at("2025-09-01T00:00:00Z");
            vec![persisted(&notice)]
        }),
    ] {
        let refs = prepare_alert_refs(
            &store.blocks,
            &manifest,
            Source::NjtBus,
            &HashSet::new(),
            &notices,
        )
        .unwrap();
        let closed_presence =
            prepare_closed_presence(&manifest, Source::NjtBus, &refs, at(observed));
        let prepared = PreparedPublication {
            source: Source::NjtBus,
            alerts: refs,
            closed_presence,
            tombstone_original_ids: HashSet::new(),
        };
        manifest = publish_manifest(&store.blocks, &manifest, prepared).unwrap();
    }
    let manifest = Arc::new(manifest);
    for time in ["2025-01-15T00:00:00Z", "2025-09-15T00:00:00Z"] {
        assert_eq!(
            store
                .query_historical(&manifest, Source::NjtBus, at(time))
                .await
                .unwrap()[0]
                .id,
            notice.id
        );
    }
    assert!(
        store
            .query_historical(&manifest, Source::NjtBus, at("2025-06-01T00:00:00Z"))
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn uncertain_manifest_publication_requires_reopen_and_cleans_orphans_on_reopen() {
    let root = TestRoot::new();
    let store = root.open();
    let mut notice = alert("pending", "2025-01-01T00:00:00Z", None);
    store
        .save_all(AlertCollection::NjtBus(vec![notice.clone()]))
        .await
        .unwrap();
    let saved = store.manifest_path.with_file_name("saved-root");
    let before_blocks = block_files(&store);
    std::fs::rename(&store.manifest_path, &saved).unwrap();
    std::fs::create_dir(&store.manifest_path).unwrap();
    notice.translations[0].text = "uncommitted content".into();
    assert!(
        store
            .save_all(AlertCollection::NjtBus(vec![notice.clone()]))
            .await
            .is_err()
    );
    let after_blocks = block_files(&store);
    assert!(after_blocks.len() > before_blocks.len());
    std::fs::remove_dir(&store.manifest_path).unwrap();
    std::fs::rename(saved, &store.manifest_path).unwrap();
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
    assert_eq!(
        reopened
            .get_all(Source::NjtBus, Some(at("2025-02-01T00:00:00Z")))
            .await
            .unwrap()[0]
            .translations[0]
            .text,
        "pending"
    );
    assert_eq!(block_files(&reopened), before_blocks);
}

#[tokio::test]
async fn repeated_content_and_unchanged_polls_skip_rewrite_and_preserve_clocks() {
    let root = TestRoot::new();
    let store = root.open();
    let mut notice = alert("freshness", "2025-01-01T00:00:00Z", None);
    let initial_recorded_at = notice.recorded_at;
    let initial_updated_at = notice.updated_at;
    notice.active_periods.clear();
    store
        .save_all(AlertCollection::NjtBus(vec![notice.clone()]))
        .await
        .unwrap();
    let first = store.manifest.read().await.clone();
    let first_ref = &first.sources[&Source::NjtBus].current[0];

    // Poll-time recorded_at/updated_at bumps on unchanged NJT alerts must be a no-op.
    notice.recorded_at = at("2025-02-01T00:00:00Z");
    notice.updated_at = at("2025-02-01T00:00:00Z");
    store
        .save_all(AlertCollection::NjtBus(vec![notice.clone()]))
        .await
        .unwrap();
    let second = store.manifest.read().await.clone();
    assert_eq!(first.generation, second.generation);
    let second_ref = &second.sources[&Source::NjtBus].current[0];
    assert_eq!(first_ref.record_path, second_ref.record_path);
    assert_eq!(second_ref.recorded_at, initial_recorded_at);
    assert_eq!(second_ref.updated_at, initial_updated_at);
    assert_eq!(
        second_ref.inferred_presence[0].last_seen,
        initial_recorded_at
    );

    // Changing content on an NJT alert updates clocks and opens/extends presence.
    notice.translations[0].text = "updated".into();
    store
        .save_all(AlertCollection::NjtBus(vec![notice.clone()]))
        .await
        .unwrap();
    let third = store.manifest.read().await.clone();
    assert!(third.generation > second.generation);
    let third_ref = &third.sources[&Source::NjtBus].current[0];
    assert_eq!(third_ref.recorded_at, notice.recorded_at);
    assert_eq!(third_ref.updated_at, notice.updated_at);
    assert_eq!(third_ref.inferred_presence[0].last_seen, notice.recorded_at);
    drop(first);
    drop(second);
    drop(third);
    drop(store);
    let reopened = root.open();
    let result = reopened
        .get_all(Source::NjtBus, Some(at("2025-01-15T00:00:00Z")))
        .await
        .unwrap();
    assert_eq!(result[0].updated_at, notice.updated_at);
    assert_eq!(result[0].recorded_at, notice.recorded_at);

    // Repeated empty polls must also succeed without advancing generation.
    reopened
        .save_all(AlertCollection::MtaBus(vec![]))
        .await
        .unwrap();
    let gen_before_empty = reopened.manifest.read().await.generation;
    reopened
        .save_all(AlertCollection::MtaBus(vec![]))
        .await
        .unwrap();
    assert_eq!(reopened.manifest.read().await.generation, gen_before_empty);
}

#[tokio::test]
async fn crowded_identity_bucket_splits_and_prunes_by_time() {
    let root = TestRoot::new();
    let store = root.open();
    let bucket = head_bucket("seed");
    let ids: Vec<_> = (0..200_000)
        .map(|n| format!("crowded-{n}"))
        .filter(|id| head_bucket(id) == bucket)
        .take(130)
        .collect();
    assert_eq!(ids.len(), 130);
    let notices: Vec<_> = ids
        .iter()
        .enumerate()
        .map(|(n, id)| {
            if n < 128 {
                alert(id, "2025-01-01T00:00:00Z", Some("2025-01-31T00:00:00Z"))
            } else {
                alert(id, "2025-09-01T00:00:00Z", Some("2025-09-30T00:00:00Z"))
            }
        })
        .collect();
    store
        .save_all(AlertCollection::NjtBus(notices))
        .await
        .unwrap();
    let manifest = store.manifest.read().await.clone();
    let index = index(&store, &manifest);
    assert_eq!(
        index
            .buckets
            .iter()
            .filter(|page| page.bucket == bucket)
            .count(),
        2
    );
    assert_eq!(
        relevant_buckets(&index, at("2025-09-15T00:00:00Z")).len(),
        1
    );
    let result = store
        .get_all(Source::NjtBus, Some(at("2025-09-15T00:00:00Z")))
        .await
        .unwrap();
    assert_eq!(result.len(), 2);
    assert!(
        result
            .iter()
            .all(|alert| ids[128..].contains(&alert.original_id))
    );
}

#[tokio::test]
async fn crowded_bucket_freshness_preserves_historical_page_and_clocks() {
    let root = TestRoot::new();
    let store = root.open();
    let bucket = head_bucket("seed");
    let ids: Vec<_> = (0..200_000)
        .map(|n| format!("freshness-{n}"))
        .filter(|id| head_bucket(id) == bucket)
        .take(129)
        .collect();
    assert_eq!(ids.len(), 129);
    let mut notices: Vec<_> = ids[..128]
        .iter()
        .map(|id| alert(id, "2025-01-01T00:00:00Z", Some("2025-01-31T00:00:00Z")))
        .collect();
    let mut live = alert(&ids[128], "2025-09-01T00:00:00Z", None);
    let initial_recorded = live.recorded_at;
    notices.push(live.clone());
    let wrap_mta = |items: Vec<AlertDetails>| {
        AlertCollection::MtaBus(
            items
                .into_iter()
                .map(|details| crate::alerts::types::MtaAlert {
                    details,
                    data: crate::alerts::types::MtaAlertData {
                        display_before_active: 0,
                        alert_type: "TEST".into(),
                        clone_id: None,
                    },
                })
                .collect(),
        )
    };
    store.save_all(wrap_mta(notices)).await.unwrap();
    store.save_all(wrap_mta(vec![live.clone()])).await.unwrap();
    let before = store.manifest.read().await.clone();
    let closed_index: SourceHeadIndex = store
        .blocks
        .read(&before.sources[&Source::MtaBus].head_index)
        .unwrap();
    let closed = closed_index
        .buckets
        .into_iter()
        .find(|page| page.bucket == bucket && page.max_end == Some(at("2025-01-31T00:00:00Z")))
        .unwrap();

    // Only recorded_at advancing must not trigger a rewrite.
    live.recorded_at = at("2025-09-02T00:00:00Z");
    store.save_all(wrap_mta(vec![live.clone()])).await.unwrap();
    assert_eq!(store.manifest.read().await.generation, before.generation);

    // Provider updated_at advancing on MTA reuses the record path and preserves closed pages.
    live.updated_at = at("2025-09-03T00:00:00Z");
    live.recorded_at = at("2025-09-03T00:00:00Z");
    store.save_all(wrap_mta(vec![live.clone()])).await.unwrap();
    let after = store.manifest.read().await.clone();
    assert!(after.generation > before.generation);
    let after_index: SourceHeadIndex = store
        .blocks
        .read(&after.sources[&Source::MtaBus].head_index)
        .unwrap();
    let retained = after_index
        .buckets
        .into_iter()
        .find(|page| page.page == closed.page)
        .unwrap();
    assert_eq!(retained.earliest_start, closed.earliest_start);
    assert_eq!(retained.max_end, closed.max_end);
    assert_eq!(retained.record_paths, closed.record_paths);
    drop(store);
    let reopened = root.open();
    let manifest = reopened.manifest.read().await.clone();
    let current = reopened
        .query_current(&manifest, Source::MtaBus, at("2025-09-04T00:00:00Z"))
        .await
        .unwrap();
    assert_eq!(current.len(), 1);
    assert_eq!(current[0].updated_at, live.updated_at);
    assert_eq!(current[0].recorded_at, initial_recorded);
    let historical = reopened
        .get_all(Source::MtaBus, Some(at("2025-01-15T00:00:00Z")))
        .await
        .unwrap();
    assert_eq!(historical.len(), 128);
    assert!(
        historical
            .iter()
            .all(|entry| entry.recorded_at == at("2025-01-01T00:00:00Z"))
    );
    let historical_live = reopened
        .get_all(Source::MtaBus, Some(at("2025-09-04T00:00:00Z")))
        .await
        .unwrap();
    assert_eq!(historical_live[0].updated_at, live.updated_at);
    assert_eq!(historical_live[0].recorded_at, initial_recorded);
}

#[tokio::test(flavor = "current_thread")]
async fn cancelled_save_still_publishes_durable_manifest() {
    let root = TestRoot::new();
    let store = root.open();
    let fill = store.fill_locks[Source::NjtBus.index()].lock().await;
    let writer = store.clone();
    let notice = alert("cancelled-save", "2025-09-01T00:00:00Z", None);
    let save =
        tokio::spawn(async move { writer.save_all(AlertCollection::NjtBus(vec![notice])).await });
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let path = store.manifest_path.clone();
            let accepted = tokio::task::spawn_blocking(move || {
                load_manifest(&path)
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
    let _mutation = store.mutation.lock().await;
    let manifest = store.manifest.read().await.clone();
    assert_eq!(
        manifest.sources[&Source::NjtBus].current[0].key.original_id,
        "cancelled-save"
    );
    drop(_mutation);
    drop(store);
    let reopened = root.open();
    assert_eq!(
        reopened.manifest.read().await.sources[&Source::NjtBus].current[0]
            .key
            .original_id,
        "cancelled-save"
    );
}

#[tokio::test]
async fn shared_content_block_survives_when_one_record_is_replaced() {
    let root = TestRoot::new();
    let store = root.open();
    let mut first = alert("block-first", "2025-01-01T00:00:00Z", None);
    let second = alert("block-second", "2025-01-01T00:00:00Z", None);
    store
        .save_all(AlertCollection::NjtBus(vec![first.clone(), second.clone()]))
        .await
        .unwrap();
    let before = store.manifest.read().await.clone();
    let records = &before.sources[&Source::NjtBus].current;
    let shared = records[0].record_path.clone();
    assert_eq!(shared.block, records[1].record_path.block);
    first.translations[0].text = "revised".into();
    store
        .save_all(AlertCollection::NjtBus(vec![first, second.clone()]))
        .await
        .unwrap();
    assert!(store.blocks.block_path(shared.block).is_file());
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
async fn changed_poll_preserves_unchanged_current_page_across_reopen() {
    let root = TestRoot::new();
    let store = root.open();
    let start = "2025-01-01T00:00:00Z";
    let stable = alert("stable", start, None);
    let changed_id = (0..1000)
        .map(|i| format!("changed-{i}"))
        .find(|id| head_bucket(id) != head_bucket("stable"))
        .unwrap();
    let mut changed = alert(&changed_id, start, None);
    // Commit stable alone first so its page lives in its own block, separate from changed.
    store
        .save_all(AlertCollection::NjtBus(vec![stable.clone()]))
        .await
        .unwrap();
    store
        .save_all(AlertCollection::NjtBus(vec![
            stable.clone(),
            changed.clone(),
        ]))
        .await
        .unwrap();
    let manifest = store.manifest.read().await.clone();
    let stable_page = index(&store, &manifest)
        .buckets
        .into_iter()
        .find(|entry| entry.bucket == head_bucket("stable"))
        .unwrap()
        .page;
    let abs_path = store.blocks.block_path(stable_page.block);
    let hidden = abs_path.with_extension("hidden");
    // Hide the unchanged page block to verify a changed poll in another bucket never opens it.
    std::fs::rename(&abs_path, &hidden).unwrap();
    changed.translations[0].text = "revised".into();
    store
        .save_all(AlertCollection::NjtBus(vec![
            stable.clone(),
            changed.clone(),
        ]))
        .await
        .unwrap();
    std::fs::rename(&hidden, &abs_path).unwrap();
    let after = store.manifest.read().await.clone();
    let after_page = index(&store, &after)
        .buckets
        .into_iter()
        .find(|entry| entry.bucket == head_bucket("stable"))
        .unwrap()
        .page;
    assert_eq!(after_page, stable_page);

    drop(store);
    let reopened = root.open();
    for time in [None, Some(at(start))] {
        let alerts = reopened.get_all(Source::NjtBus, time).await.unwrap();
        for expected in [&stable, &changed] {
            let actual = alerts.iter().find(|a| a.id == expected.id).unwrap();
            assert_eq!(actual.translations[0].text, expected.translations[0].text);
        }
    }
}

#[tokio::test]
async fn same_bucket_changes_tombstones_inferred_presence_and_mta_freshness() {
    let root = TestRoot::new();
    let store = root.open();
    let start = "2025-01-01T00:00:00Z";
    let target_bucket = head_bucket("stable-mta");
    let same_bucket = |prefix: &str| {
        (0..10_000)
            .map(|i| format!("{prefix}-{i}"))
            .find(|id| head_bucket(id) == target_bucket)
            .unwrap()
    };
    let wrap_mta = |items: Vec<(AlertDetails, Option<String>)>| {
        AlertCollection::MtaBus(
            items
                .into_iter()
                .map(|(details, clone_id)| crate::alerts::types::MtaAlert {
                    details,
                    data: crate::alerts::types::MtaAlertData {
                        display_before_active: 0,
                        alert_type: "TEST".into(),
                        clone_id,
                    },
                })
                .collect(),
        )
    };

    let mut stable = alert("stable-mta", start, None);
    let mut changed = alert(&same_bucket("changed"), start, None);
    let doomed_id = same_bucket("doomed");
    let doomed = alert(&doomed_id, start, None);
    let replacement = alert(&same_bucket("replacement"), start, None);
    let mut inferred = alert(&same_bucket("inferred"), start, None);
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

    // Update one alert, tombstone another, and omit the inferred-presence alert in the same bucket.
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
    let bumped_at = at("2025-01-02T00:00:00Z");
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
    let reopened = root.open();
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
    // Verify inferred alert's presence window was recorded without error and is readable.
    let manifest = reopened.manifest.read().await.clone();
    let head_index: SourceHeadIndex = reopened
        .blocks
        .read(&manifest.sources[&Source::MtaBus].head_index)
        .unwrap();
    let bucket_pages: Vec<_> = head_index
        .buckets
        .into_iter()
        .filter(|b| b.bucket == target_bucket)
        .collect();
    assert_eq!(bucket_pages.len(), 1);
    let page: HeadBucketPage = reopened.blocks.read(&bucket_pages[0].page).unwrap();
    let inferred_entry = page
        .entries
        .into_iter()
        .find(|(k, _)| k.original_id == inferred.original_id)
        .map(|(_, entry)| entry)
        .expect("inferred alert retained in head page");
    assert_eq!(inferred_entry.inferred_presence.len(), 2);
    assert!(inferred_entry.inferred_presence[0].ended_at.is_some());
    assert!(inferred_entry.inferred_presence[1].ended_at.is_none());
}
