//! Alerts durable store: content-addressed records, bucketed immutable head pages,
//! and an atomic root manifest. Readers pin `Arc<AlertsManifest>` for the query lifetime.

use super::types::{
    ActivePeriod, AffectedEntity, Alert, AlertCollection, AlertData, AlertTranslation,
    InferredPresenceWindow, resolve_alert_id,
};
use crate::network::index::NetworkIndex;
use crate::operations::identity::AlertId;
use crate::source::Source;
use crate::storage::blocks::{BlockStore, RecordRef};
use crate::storage::codec;
use crate::storage::content::ContentId;
use crate::storage::store::Storage;
use crate::storage::sync::create_dir_durable;
use crate::utils::clock::Clock;
use bytes::Bytes;
use jiff::{Timestamp, tz::TimeZone};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, RwLock};
use tracing::Instrument;

const TTL: Duration = Duration::from_secs(30);
const RECORD_CACHE_CAPACITY: u64 = 64 * 1024 * 1024;

fn alert_content_weight(content: &AlertContent) -> u32 {
    let mut bytes = std::mem::size_of::<AlertContent>();
    bytes = bytes.saturating_add(content.original_id.len());
    match &content.data {
        AlertData::MtaSubway(data) | AlertData::MtaBus(data) => {
            bytes = bytes.saturating_add(data.alert_type.len());
            if let Some(clone_id) = &data.clone_id {
                bytes = bytes.saturating_add(clone_id.len());
            }
        }
        AlertData::NjtBus => {}
    }
    for translation in &content.translations {
        bytes = bytes
            .saturating_add(std::mem::size_of::<AlertTranslation>())
            .saturating_add(translation.language.len())
            .saturating_add(translation.text.len());
    }
    bytes = bytes.saturating_add(
        content
            .active_periods
            .len()
            .saturating_mul(std::mem::size_of::<ActivePeriod>()),
    );
    for entity in &content.entities {
        bytes = bytes.saturating_add(std::mem::size_of::<AffectedEntity>());
        if let Some(route_id) = &entity.route_id {
            bytes = bytes.saturating_add(route_id.len());
        }
        if let Some(stop_id) = &entity.stop_id {
            bytes = bytes.saturating_add(stop_id.len());
        }
    }
    bytes.min(u32::MAX as usize) as u32
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AlertKey {
    created_at: Timestamp,
    original_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct PersistedAlert {
    id: AlertId,
    source: Source,
    original_id: String,
    created_at: Timestamp,
    updated_at: Timestamp,
    #[serde(default)]
    recorded_at: Timestamp,
    data: AlertData,
    translations: Vec<AlertTranslation>,
    active_periods: Vec<ActivePeriod>,
    entities: Vec<AffectedEntity>,
}

// This owned durable DTO contains provider content only. Accepted clocks live in heads.
#[derive(Serialize, Deserialize)]
struct AlertContent {
    id: AlertId,
    source: Source,
    original_id: String,
    created_at: Timestamp,
    data: AlertData,
    translations: Vec<AlertTranslation>,
    active_periods: Vec<ActivePeriod>,
    entities: Vec<AffectedEntity>,
}

#[derive(Serialize)]
struct AlertContentRef<'a> {
    id: AlertId,
    source: Source,
    original_id: &'a str,
    created_at: Timestamp,
    data: &'a AlertData,
    translations: &'a [AlertTranslation],
    active_periods: &'a [ActivePeriod],
    entities: &'a [AffectedEntity],
}

impl<'a> From<&'a PersistedAlert> for AlertContentRef<'a> {
    fn from(alert: &'a PersistedAlert) -> Self {
        Self {
            id: alert.id,
            source: alert.source,
            original_id: &alert.original_id,
            created_at: alert.created_at,
            data: &alert.data,
            translations: &alert.translations,
            active_periods: &alert.active_periods,
            entities: &alert.entities,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct HeadIndexEntry {
    id: AlertId,
    record_path: RecordRef,
    content_hash: ContentId,
    bucket: String,
    updated_at: Timestamp,
    recorded_at: Timestamp,
    periods: Vec<ActivePeriod>,
    #[serde(default)]
    inferred_presence: Vec<InferredPresenceWindow>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct BucketDescriptor {
    bucket: String,
    page: RecordRef,
    record_paths: Vec<RecordRef>,
    earliest_start: Timestamp,
    max_end: Option<Timestamp>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct SourceHeadIndex {
    source_generation: u64,
    buckets: Vec<BucketDescriptor>,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum PageKey {
    Existing(RecordRef),
    New(String),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct HeadBucketPage {
    bucket: String,
    source: Source,
    entries: HashMap<AlertKey, HeadIndexEntry>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct CurrentAlertRef {
    key: AlertKey,
    record_path: RecordRef,
    content_hash: ContentId,
    id: AlertId,
    updated_at: Timestamp,
    recorded_at: Timestamp,
    periods: Vec<ActivePeriod>,
    #[serde(default)]
    inferred_presence: Vec<InferredPresenceWindow>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct SourcePublication {
    generation: u64,
    head_index: RecordRef,
    current: Vec<CurrentAlertRef>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
struct AlertsManifest {
    generation: u64,
    sources: HashMap<Source, SourcePublication>,
}

struct PreparedPublication {
    source: Source,
    alerts: Vec<CurrentAlertRef>,
    closed_presence: Vec<(AlertKey, Vec<InferredPresenceWindow>)>,
    tombstone_original_ids: HashSet<String>,
}

/// Tracks in-flight manifest pins so GC retains artifacts reachable from active readers.
struct ManifestPinRegistry {
    pins: StdMutex<Vec<Arc<AlertsManifest>>>,
}

impl ManifestPinRegistry {
    fn pin(self: &Arc<Self>, manifest: Arc<AlertsManifest>) -> ManifestPin {
        self.pins.lock().unwrap().push(manifest.clone());
        ManifestPin {
            manifest,
            registry: Arc::clone(self),
        }
    }

    fn active_manifests(&self) -> Vec<Arc<AlertsManifest>> {
        self.pins.lock().unwrap().clone()
    }
}

struct ManifestPin {
    manifest: Arc<AlertsManifest>,
    registry: Arc<ManifestPinRegistry>,
}

impl Drop for ManifestPin {
    fn drop(&mut self) {
        let pinned = Arc::as_ptr(&self.manifest);
        let mut pins = self.registry.pins.lock().unwrap();
        if let Some(position) = pins
            .iter()
            .position(|manifest| Arc::as_ptr(manifest) == pinned)
        {
            pins.swap_remove(position);
        }
    }
}

struct CachedLiveAlerts {
    alerts: Vec<Alert>,
    encoded: OnceLock<(Bytes, String)>,
}

type LiveCacheSlot = StdMutex<Option<(Instant, Arc<CachedLiveAlerts>)>>;

#[derive(Clone)]
pub struct Alerts {
    clock: Clock,
    _storage: Storage,
    blocks: BlockStore,
    manifest_path: PathBuf,
    network_index: NetworkIndex,
    manifest: Arc<RwLock<Arc<AlertsManifest>>>,
    pin_registry: Arc<ManifestPinRegistry>,
    mutation: Arc<Mutex<()>>,
    live_cache: Arc<[LiveCacheSlot; Source::ALL.len()]>,
    fill_locks: Arc<[Mutex<()>; Source::ALL.len()]>,
    record_cache: moka::sync::Cache<RecordRef, Arc<AlertContent>>,
    gc_pending: Arc<StdMutex<HashSet<ContentId>>>,
    publication_uncertain: Arc<AtomicBool>,
}

impl Alerts {
    /// Open or initialize the alerts owner directory.
    ///
    /// **Affected entities:** route/stop references are kept when [`NetworkIndex::route`] or
    /// [`NetworkIndex::stop`] resolves them (current or retained). When neither resolves, entities
    /// are normalized (uppercase, deduplicated) but not dropped if the source has no static revision yet.
    pub fn new(
        storage: Storage,
        network_index: NetworkIndex,
        clock: Clock,
    ) -> anyhow::Result<Self> {
        let root = storage.directory("alerts")?;
        create_dir_durable(&root)?;
        let blocks = BlockStore::open(root.join("records"))?;
        let manifest_path = root.join("manifest.cbor.zst");

        let manifest = load_manifest(&manifest_path)?;
        // Explicit startup maintenance also removes blocks left by interrupted publications.
        gc_unreferenced(&blocks, &[Arc::new(manifest.clone())])?;

        Ok(Self {
            clock,
            _storage: storage,
            blocks,
            manifest_path,
            network_index,
            manifest: Arc::new(RwLock::new(Arc::new(manifest))),
            pin_registry: Arc::new(ManifestPinRegistry {
                pins: StdMutex::new(Vec::new()),
            }),
            mutation: Arc::new(Mutex::new(())),
            live_cache: Arc::new(std::array::from_fn(|_| StdMutex::new(None))),
            fill_locks: Arc::new(std::array::from_fn(|_| Mutex::new(()))),
            record_cache: moka::sync::Cache::builder()
                .max_capacity(RECORD_CACHE_CAPACITY)
                .weigher(|_: &RecordRef, value: &Arc<AlertContent>| {
                    alert_content_weight(value.as_ref())
                })
                .build(),
            gc_pending: Arc::new(StdMutex::new(HashSet::new())),
            publication_uncertain: Arc::new(AtomicBool::new(false)),
        })
    }

    pub fn publication_uncertain(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.publication_uncertain)
    }

    fn get_live_cached(&self, source: Source) -> Option<Arc<CachedLiveAlerts>> {
        let mut slot = self.live_cache[source.index()].lock().unwrap();
        if let Some((cached_at, cached)) = slot.as_ref() {
            if cached_at.elapsed() < TTL {
                return Some(Arc::clone(cached));
            }
            *slot = None;
        }
        None
    }

    fn set_live_cached(&self, source: Source, cached: Arc<CachedLiveAlerts>) {
        *self.live_cache[source.index()].lock().unwrap() = Some((Instant::now(), cached));
    }

    pub async fn get_all(
        &self,
        source: Source,
        at: Option<Timestamp>,
    ) -> anyhow::Result<Vec<Alert>> {
        if let Some(at) = at {
            let guard = self.manifest.read().await;
            let manifest = guard.clone();
            let _pin = self.pin_registry.pin(manifest.clone());
            drop(guard);
            return self.query_historical(&manifest, source, at).await;
        }

        let cached = self.load_live_cached(source).await?;
        Ok(cached.alerts.clone())
    }

    pub async fn get_live_encoded(
        &self,
        source: Source,
        encode: fn(&[Alert]) -> anyhow::Result<Bytes>,
    ) -> anyhow::Result<(Bytes, String)> {
        let cached = self.load_live_cached(source).await?;
        if let Some(encoded) = cached.encoded.get() {
            return Ok(encoded.clone());
        }
        let bytes = encode(&cached.alerts)?;
        let etag = blake3::hash(&bytes).to_hex().to_string();
        Ok(cached.encoded.get_or_init(|| (bytes, etag)).clone())
    }

    async fn load_live_cached(&self, source: Source) -> anyhow::Result<Arc<CachedLiveAlerts>> {
        if let Some(cached) = self.get_live_cached(source) {
            return Ok(cached);
        }

        let _fill = self.fill_locks[source.index()].lock().await;
        if let Some(cached) = self.get_live_cached(source) {
            return Ok(cached);
        }

        let guard = self.manifest.read().await;
        let manifest = guard.clone();
        let _pin = self.pin_registry.pin(manifest.clone());
        drop(guard);
        let alerts = self
            .query_current(&manifest, source, self.clock.now())
            .await?;
        let cached = Arc::new(CachedLiveAlerts {
            alerts,
            encoded: OnceLock::new(),
        });
        self.set_live_cached(source, cached.clone());
        Ok(cached)
    }

    async fn query_current(
        &self,
        manifest: &Arc<AlertsManifest>,
        source: Source,
        at: Timestamp,
    ) -> anyhow::Result<Vec<Alert>> {
        if !manifest.sources.contains_key(&source) {
            return Ok(Vec::new());
        }
        let manifest = Arc::clone(manifest);
        let blocks = self.blocks.clone();
        let record_cache = self.record_cache.clone();
        tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<Alert>> {
            let publication = &manifest.sources[&source];
            let mut alerts = Vec::with_capacity(publication.current.len());
            for reference in &publication.current {
                if !membership_active_at(reference, at) {
                    continue;
                }
                let content = load_record_sync(&blocks, &record_cache, &reference.record_path)?;
                alerts.push(alert_from_content(
                    &content,
                    reference.updated_at,
                    reference.recorded_at,
                ));
            }
            alerts.sort_by_key(|alert| std::cmp::Reverse(alert.updated_at));
            Ok(alerts)
        })
        .await?
    }

    async fn query_historical(
        &self,
        manifest: &Arc<AlertsManifest>,
        source: Source,
        at: Timestamp,
    ) -> anyhow::Result<Vec<Alert>> {
        if !manifest.sources.contains_key(&source) {
            return Ok(Vec::new());
        }
        let manifest = Arc::clone(manifest);
        let blocks = self.blocks.clone();
        let record_cache = self.record_cache.clone();
        tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<Alert>> {
            let publication = &manifest.sources[&source];
            let index: SourceHeadIndex = blocks.read(&publication.head_index)?;
            let mut alerts = Vec::new();
            for descriptor in relevant_buckets(&index, at) {
                let page: HeadBucketPage = blocks.read(&descriptor.page)?;
                for (key, entry) in &page.entries {
                    if membership_active_at_entry(key, entry, at) {
                        let content = load_record_sync(&blocks, &record_cache, &entry.record_path)?;
                        alerts.push(alert_from_content(
                            &content,
                            entry.updated_at,
                            entry.recorded_at,
                        ));
                    }
                }
            }
            alerts.sort_by_key(|alert| std::cmp::Reverse(alert.updated_at));
            Ok(alerts)
        })
        .await?
    }

    #[tracing::instrument(skip_all, level = "debug")]
    pub async fn save_all(&self, collection: AlertCollection) -> anyhow::Result<usize> {
        let owner = self.clone();
        tokio::spawn(async move { owner.save_all_owned(collection).await }.in_current_span())
            .await?
    }

    async fn save_all_owned(&self, collection: AlertCollection) -> anyhow::Result<usize> {
        let (source, alerts) = collection.into_alerts();
        let cloned_mta_ids: HashSet<String> = alerts
            .iter()
            .filter_map(|a| match &a.data {
                AlertData::MtaSubway(data) | AlertData::MtaBus(data) => data.clone_id.clone(),
                AlertData::NjtBus => None,
            })
            .collect();

        let mut seen = HashSet::new();
        let alerts: Vec<Alert> = alerts
            .into_iter()
            .filter(|a| !cloned_mta_ids.contains(&a.original_id))
            .filter(|a| seen.insert((a.created_at, a.original_id.clone())))
            .collect();
        let published_count = alerts.len();

        let _mutation = self.mutation.lock().await;
        anyhow::ensure!(
            !self.publication_uncertain.load(Ordering::Acquire),
            "alerts manifest publication is uncertain; reopen storage before further writes"
        );
        let owner = self.clone();
        let Some((pinned, new_manifest, persisted)) =
            tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
                let pinned = owner.manifest.blocking_read().clone();
                let persisted: Vec<PersistedAlert> = alerts
                    .into_iter()
                    .map(|alert| to_persisted(alert, source, &owner.network_index))
                    .collect();
                let observed_at = owner.clock.now();
                if !source_needs_publish(
                    &owner.blocks,
                    &pinned,
                    source,
                    &cloned_mta_ids,
                    &persisted,
                )? {
                    return Ok(None);
                }
                let refs = prepare_alert_refs(
                    &owner.blocks,
                    &pinned,
                    source,
                    &cloned_mta_ids,
                    &persisted,
                )?;
                let closed_presence = prepare_closed_presence(&pinned, source, &refs, observed_at);
                let prepared = PreparedPublication {
                    source,
                    alerts: refs,
                    closed_presence,
                    tombstone_original_ids: cloned_mta_ids,
                };
                let new_manifest = publish_manifest(&owner.blocks, &pinned, prepared)?;
                validate_source_publication(&owner.blocks, &new_manifest, source, &persisted)?;
                if let Err(error) = write_manifest(&owner.manifest_path, &new_manifest) {
                    owner.publication_uncertain.store(true, Ordering::Release);
                    return Err(error);
                }
                Ok(Some((pinned, new_manifest, persisted)))
            })
            .await
            .inspect_err(|_| {
                self.publication_uncertain.store(true, Ordering::Release);
            })??
        else {
            if let Some(metrics) = crate::telemetry::metrics::metrics() {
                metrics.alerts_published(source, published_count);
            }
            return Ok(published_count);
        };

        let at = self.clock.now();
        let refreshed = materialize_current_live(&new_manifest, source, &persisted, at);

        let _fill = self.fill_locks[source.index()].lock().await;
        let new_manifest = Arc::new(new_manifest);
        {
            let mut manifest = self.manifest.write().await;
            *manifest = Arc::clone(&new_manifest);
        }

        let _pin = self.pin_registry.pin(Arc::clone(&new_manifest));
        self.set_live_cached(
            source,
            Arc::new(CachedLiveAlerts {
                alerts: refreshed,
                encoded: OnceLock::new(),
            }),
        );

        let gc_manifests = dedup_manifests_for_gc(
            self.pin_registry.active_manifests(),
            Arc::clone(&new_manifest),
        );
        let blocks = self.blocks.clone();
        let previous = pinned;
        let current = Arc::clone(&new_manifest);
        let pending = Arc::clone(&self.gc_pending);
        match tokio::task::spawn_blocking(move || {
            gc_obsolete(
                &blocks,
                &previous,
                &current,
                source,
                &gc_manifests,
                &mut pending.lock().unwrap(),
            )
        })
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                tracing::warn!(error = %format!("{error:#}"), "alerts storage gc failed");
            }
            Err(error) => {
                tracing::warn!(error = %format!("{error:#}"), "alerts storage gc failed");
            }
        }

        if let Some(metrics) = crate::telemetry::metrics::metrics() {
            metrics.alerts_published(source, published_count);
        }

        Ok(published_count)
    }
}

fn alert_from_persisted(persisted: &PersistedAlert) -> Alert {
    Alert {
        details: super::types::AlertDetails {
            id: persisted.id,
            original_id: persisted.original_id.clone(),
            created_at: persisted.created_at,
            updated_at: persisted.updated_at,
            recorded_at: persisted.recorded_at,
            translations: persisted.translations.clone(),
            active_periods: persisted.active_periods.clone(),
            entities: persisted.entities.clone(),
        },
        data: persisted.data.clone(),
    }
}

fn alert_from_content(
    content: &AlertContent,
    updated_at: Timestamp,
    recorded_at: Timestamp,
) -> Alert {
    Alert {
        details: super::types::AlertDetails {
            id: content.id,
            original_id: content.original_id.clone(),
            created_at: content.created_at,
            updated_at,
            recorded_at,
            translations: content.translations.clone(),
            active_periods: content.active_periods.clone(),
            entities: content.entities.clone(),
        },
        data: content.data.clone(),
    }
}

fn load_record_sync(
    blocks: &BlockStore,
    record_cache: &moka::sync::Cache<RecordRef, Arc<AlertContent>>,
    record_path: &RecordRef,
) -> anyhow::Result<Arc<AlertContent>> {
    if let Some(alert) = record_cache.get(record_path) {
        return Ok(alert);
    }
    let alert = Arc::new(blocks.read(record_path)?);
    record_cache.insert(record_path.clone(), Arc::clone(&alert));
    Ok(alert)
}

fn load_manifest(path: &Path) -> anyhow::Result<AlertsManifest> {
    if path.exists() {
        codec::read(path)
    } else {
        Ok(AlertsManifest::default())
    }
}

fn write_manifest(path: &Path, manifest: &AlertsManifest) -> anyhow::Result<()> {
    codec::write_atomic(path, manifest)
}

/// Bucket key for head-page indexing. Provider-empty periods use `anchor` (`recorded_at` or
/// inferred `first_seen`); declared periods use earliest `start_time`.
fn year_month(ts: Timestamp) -> String {
    let utc = ts.to_zoned_datetime(TimeZone::UTC);
    format!("{:04}-{:02}", utc.year(), utc.month())
}

fn period_bucket(
    periods: &[ActivePeriod],
    anchor: Timestamp,
) -> anyhow::Result<(String, Timestamp, Option<Timestamp>)> {
    if periods.is_empty() {
        return Ok((year_month(anchor), anchor, None));
    }
    let earliest_start = periods
        .iter()
        .map(|p| p.start_time)
        .min()
        .expect("non-empty periods");
    let max_end = if periods.iter().any(|period| period.end_time.is_none()) {
        None
    } else {
        periods.iter().filter_map(|period| period.end_time).max()
    };
    Ok((year_month(earliest_start), earliest_start, max_end))
}

fn relevant_buckets(index: &SourceHeadIndex, at: Timestamp) -> Vec<&BucketDescriptor> {
    index
        .buckets
        .iter()
        .filter(|descriptor| {
            descriptor.earliest_start <= at && descriptor.max_end.is_none_or(|end| end >= at)
        })
        .collect()
}

fn content_hash(alert: &PersistedAlert) -> anyhow::Result<ContentId> {
    let mut payload = Vec::new();
    ciborium::ser::into_writer(&AlertContentRef::from(alert), &mut payload)?;
    Ok(ContentId::hash(&payload))
}

fn validate_source_publication(
    blocks: &BlockStore,
    manifest: &AlertsManifest,
    source: Source,
    persisted: &[PersistedAlert],
) -> anyhow::Result<()> {
    let Some(publication) = manifest.sources.get(&source) else {
        anyhow::ensure!(
            persisted.is_empty(),
            "manifest missing publication for {} with {} persisted alerts",
            source,
            persisted.len()
        );
        return Ok(());
    };

    let mut by_key: HashMap<AlertKey, ContentId> = HashMap::new();
    for alert in persisted {
        let key = AlertKey {
            created_at: alert.created_at,
            original_id: alert.original_id.clone(),
        };
        by_key.insert(key, content_hash(alert)?);
    }

    for reference in &publication.current {
        let Some(expected) = by_key.get(&reference.key) else {
            anyhow::bail!(
                "manifest current references key {:?} missing from persisted batch",
                reference.key
            );
        };
        anyhow::ensure!(
            expected == &reference.content_hash,
            "manifest content hash mismatch for {}",
            reference.key.original_id
        );
        let path = blocks.block_path(reference.record_path.block);
        anyhow::ensure!(
            path.is_file(),
            "manifest record path missing on disk: {}",
            path.display()
        );
    }

    let head_index: SourceHeadIndex = blocks.read(&publication.head_index)?;
    anyhow::ensure!(
        head_index.source_generation <= publication.generation,
        "head index generation mismatch for {}",
        source
    );
    Ok(())
}

fn materialize_current_live(
    manifest: &AlertsManifest,
    source: Source,
    persisted: &[PersistedAlert],
    at: Timestamp,
) -> Vec<Alert> {
    let Some(publication) = manifest.sources.get(&source) else {
        return Vec::new();
    };

    let by_key: HashMap<AlertKey, &PersistedAlert> = persisted
        .iter()
        .map(|alert| {
            let key = AlertKey {
                created_at: alert.created_at,
                original_id: alert.original_id.clone(),
            };
            (key, alert)
        })
        .collect();

    let mut alerts = Vec::with_capacity(publication.current.len());
    for reference in &publication.current {
        if !membership_active_at(reference, at) {
            continue;
        }
        let Some(persisted) = by_key.get(&reference.key) else {
            continue;
        };
        alerts.push(alert_from_persisted(persisted));
    }
    alerts.sort_by_key(|alert| std::cmp::Reverse(alert.updated_at));
    alerts
}

fn dedup_manifests_for_gc(
    pinned: Vec<Arc<AlertsManifest>>,
    current: Arc<AlertsManifest>,
) -> Vec<Arc<AlertsManifest>> {
    let mut seen = HashSet::new();
    let mut manifests = pinned;
    manifests.push(current);
    manifests
        .into_iter()
        .filter(|manifest| seen.insert(Arc::as_ptr(manifest)))
        .collect()
}

fn uses_inferred_presence(periods: &[ActivePeriod]) -> bool {
    periods.is_empty()
}

fn is_open_entry(periods: &[ActivePeriod], inferred_presence: &[InferredPresenceWindow]) -> bool {
    if uses_inferred_presence(periods) {
        inferred_presence
            .iter()
            .any(|window| window.ended_at.is_none())
    } else {
        periods.iter().any(|period| period.end_time.is_none())
    }
}

fn active_at_inferred(windows: &[InferredPresenceWindow], at: Timestamp) -> bool {
    windows
        .iter()
        .any(|window| window.first_seen <= at && window.ended_at.is_none_or(|end| at < end))
}

fn membership_active_at(reference: &CurrentAlertRef, at: Timestamp) -> bool {
    if uses_inferred_presence(&reference.periods) {
        active_at_inferred(&reference.inferred_presence, at)
    } else {
        active_at_declared(&reference.periods, at)
    }
}

fn membership_active_at_entry(_key: &AlertKey, entry: &HeadIndexEntry, at: Timestamp) -> bool {
    if uses_inferred_presence(&entry.periods) {
        active_at_inferred(&entry.inferred_presence, at)
    } else {
        active_at_declared(&entry.periods, at)
    }
}

fn active_at_declared(periods: &[ActivePeriod], at: Timestamp) -> bool {
    periods
        .iter()
        .any(|period| period.start_time <= at && period.end_time.is_none_or(|end| end >= at))
}

fn extend_inferred_presence(
    previous: &[InferredPresenceWindow],
    recorded_at: Timestamp,
) -> Vec<InferredPresenceWindow> {
    let mut windows = previous.to_vec();
    if let Some(open) = windows.iter_mut().find(|window| window.ended_at.is_none()) {
        open.last_seen = recorded_at;
        return windows;
    }
    windows.push(InferredPresenceWindow {
        first_seen: recorded_at,
        last_seen: recorded_at,
        ended_at: None,
    });
    windows
}

fn close_inferred_presence(
    previous: &[InferredPresenceWindow],
    observed_at: Timestamp,
) -> Vec<InferredPresenceWindow> {
    let mut windows = previous.to_vec();
    if let Some(open) = windows.iter_mut().find(|window| window.ended_at.is_none()) {
        open.ended_at = Some(observed_at);
    }
    windows
}

fn initial_inferred_presence(recorded_at: Timestamp) -> Vec<InferredPresenceWindow> {
    vec![InferredPresenceWindow {
        first_seen: recorded_at,
        last_seen: recorded_at,
        ended_at: None,
    }]
}

fn entry_index_anchor(key: &AlertKey, entry: &HeadIndexEntry) -> Timestamp {
    if uses_inferred_presence(&entry.periods) {
        entry
            .inferred_presence
            .iter()
            .map(|window| window.first_seen)
            .min()
            .unwrap_or(entry.recorded_at)
    } else {
        key.created_at
    }
}

// Hashes route identities; each route can contain multiple bounded time-ordered pages.
fn head_bucket(original_id: &str) -> String {
    format!("{:02x}", blake3::hash(original_id.as_bytes()).as_bytes()[0])
}

fn load_source_bucket_page(
    blocks: &BlockStore,
    pages: &mut HashMap<String, HeadBucketPage>,
    index: &SourceHeadIndex,
    bucket: &str,
    source: Source,
) -> anyhow::Result<()> {
    if pages.contains_key(bucket) {
        return Ok(());
    }
    let mut page = HeadBucketPage {
        bucket: bucket.to_string(),
        source,
        entries: HashMap::new(),
    };
    for descriptor in index.buckets.iter().filter(|d| d.bucket == bucket) {
        let part: HeadBucketPage = blocks.read(&descriptor.page)?;
        anyhow::ensure!(
            part.bucket == bucket && part.source == source,
            "invalid alert head page"
        );
        for (key, entry) in part.entries {
            anyhow::ensure!(
                page.entries.insert(key, entry).is_none(),
                "duplicate alert head"
            );
        }
    }
    pages.insert(bucket.to_string(), page);
    Ok(())
}

fn tombstones_remove_entries(
    blocks: &BlockStore,
    pages: &mut HashMap<String, HeadBucketPage>,
    index: &SourceHeadIndex,
    tombstones: &HashSet<String>,
    source: Source,
) -> anyhow::Result<HashSet<String>> {
    let mut touched = HashSet::new();
    for original_id in tombstones {
        let bucket = head_bucket(original_id);
        load_source_bucket_page(blocks, pages, index, &bucket, source)?;
        let page = pages.get_mut(&bucket).expect("loaded tombstone bucket");
        let before = page.entries.len();
        page.entries
            .retain(|key, _| key.original_id != *original_id);
        if page.entries.len() != before {
            touched.insert(bucket);
        }
    }
    Ok(touched)
}

fn source_needs_publish(
    blocks: &BlockStore,
    manifest: &AlertsManifest,
    source: Source,
    tombstones: &HashSet<String>,
    persisted: &[PersistedAlert],
) -> anyhow::Result<bool> {
    let Some(publication) = manifest.sources.get(&source) else {
        return Ok(
            !persisted.is_empty() || tombstone_targets_exist(blocks, manifest, source, tombstones)?
        );
    };

    let mut next: HashMap<AlertKey, (ContentId, Timestamp)> = HashMap::new();
    for alert in persisted {
        let key = AlertKey {
            created_at: alert.created_at,
            original_id: alert.original_id.clone(),
        };
        next.insert(key, (content_hash(alert)?, alert.updated_at));
    }

    if persisted.is_empty() && !publication.current.is_empty() {
        return Ok(true);
    }

    if next.len() != publication.current.len() {
        return Ok(true);
    }

    for current in &publication.current {
        let Some((hash, updated_at)) = next.get(&current.key) else {
            return Ok(true);
        };
        let updated_changed = source != Source::NjtBus && *updated_at != current.updated_at;
        if hash != &current.content_hash || updated_changed {
            return Ok(true);
        }
    }

    if tombstones.is_empty() {
        return Ok(false);
    }

    tombstone_targets_exist(blocks, manifest, source, tombstones)
}

fn tombstone_targets_exist(
    blocks: &BlockStore,
    manifest: &AlertsManifest,
    source: Source,
    tombstones: &HashSet<String>,
) -> anyhow::Result<bool> {
    let Some(publication) = manifest.sources.get(&source) else {
        return Ok(false);
    };
    let index: SourceHeadIndex = blocks.read(&publication.head_index)?;
    for original_id in tombstones {
        let bucket = head_bucket(original_id);
        for descriptor in index.buckets.iter().filter(|entry| entry.bucket == bucket) {
            let page: HeadBucketPage = blocks.read(&descriptor.page)?;
            if page
                .entries
                .keys()
                .any(|key| key.original_id == *original_id)
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn current_heads(
    manifest: &AlertsManifest,
    source: Source,
) -> HashMap<&AlertKey, &CurrentAlertRef> {
    manifest
        .sources
        .get(&source)
        .into_iter()
        .flat_map(|publication| &publication.current)
        .map(|entry| (&entry.key, entry))
        .collect()
}

fn prepare_alert_refs(
    blocks: &BlockStore,
    previous: &AlertsManifest,
    source: Source,
    tombstones: &HashSet<String>,
    persisted: &[PersistedAlert],
) -> anyhow::Result<Vec<CurrentAlertRef>> {
    let index: SourceHeadIndex = match previous.sources.get(&source) {
        Some(publication) => blocks.read(&publication.head_index)?,
        None => SourceHeadIndex {
            source_generation: 0,
            buckets: Vec::new(),
        },
    };
    let mut pages = HashMap::new();
    tombstones_remove_entries(blocks, &mut pages, &index, tombstones, source)?;
    let previous_heads = current_heads(previous, source);
    let mut prepared = Vec::with_capacity(persisted.len());
    let mut content = Vec::new();
    for alert in persisted {
        let key = AlertKey {
            created_at: alert.created_at,
            original_id: alert.original_id.clone(),
        };
        if !tombstones.contains(&key.original_id)
            && let Some(&current) = previous_heads.get(&key)
        {
            let hash = content_hash(alert)?;
            let unchanged = current.content_hash == hash;
            let reference = unchanged.then(|| current.record_path.clone());
            let presence = if uses_inferred_presence(&alert.active_periods) {
                if unchanged {
                    current.inferred_presence.clone()
                } else {
                    extend_inferred_presence(&current.inferred_presence, alert.recorded_at)
                }
            } else {
                Vec::new()
            };
            let updated_at = if unchanged && source == Source::NjtBus {
                current.updated_at
            } else {
                alert.updated_at
            };
            let recorded_at = if unchanged {
                current.recorded_at
            } else {
                alert.recorded_at
            };
            if reference.is_none() {
                content.push(AlertContentRef::from(alert));
            }
            prepared.push((key, hash, reference, presence, updated_at, recorded_at));
            continue;
        }
        let bucket = head_bucket(&key.original_id);
        load_source_bucket_page(blocks, &mut pages, &index, &bucket, source)?;
        let hash = content_hash(alert)?;
        let previous_entry = pages[&bucket].entries.get(&key);
        let reference = previous_entry
            .filter(|entry| entry.content_hash == hash)
            .map(|entry| entry.record_path.clone());
        let presence = if uses_inferred_presence(&alert.active_periods) {
            previous_entry
                .map(|entry| extend_inferred_presence(&entry.inferred_presence, alert.recorded_at))
                .unwrap_or_else(|| initial_inferred_presence(alert.recorded_at))
        } else {
            Vec::new()
        };
        if reference.is_none() {
            content.push(AlertContentRef::from(alert));
        }
        prepared.push((
            key,
            hash,
            reference,
            presence,
            alert.updated_at,
            alert.recorded_at,
        ));
    }
    // Immutable content must be durable before the manifest can reference it.
    let mut written = blocks.write(&content)?.into_iter();
    Ok(persisted
        .iter()
        .zip(prepared)
        .map(
            |(alert, (key, hash, reference, presence, updated_at, recorded_at))| CurrentAlertRef {
                key,
                record_path: reference
                    .unwrap_or_else(|| written.next().expect("one reference per record")),
                content_hash: hash,
                id: alert.id,
                updated_at,
                recorded_at,
                periods: alert.active_periods.clone(),
                inferred_presence: presence,
            },
        )
        .collect())
}

fn prepare_closed_presence(
    previous: &AlertsManifest,
    source: Source,
    alerts: &[CurrentAlertRef],
    observed_at: Timestamp,
) -> Vec<(AlertKey, Vec<InferredPresenceWindow>)> {
    let present: HashSet<&AlertKey> = alerts.iter().map(|alert| &alert.key).collect();
    previous
        .sources
        .get(&source)
        .into_iter()
        .flat_map(|publication| &publication.current)
        .filter(|reference| {
            !present.contains(&reference.key) && uses_inferred_presence(&reference.periods)
        })
        .map(|reference| {
            (
                reference.key.clone(),
                close_inferred_presence(&reference.inferred_presence, observed_at),
            )
        })
        .collect()
}

fn ensure_page_loaded<'a>(
    blocks: &BlockStore,
    pages: &'a mut HashMap<PageKey, HeadBucketPage>,
    descriptor: &BucketDescriptor,
    source: Source,
) -> anyhow::Result<(PageKey, &'a mut HeadBucketPage)> {
    let page_key = PageKey::Existing(descriptor.page.clone());
    if !pages.contains_key(&page_key) {
        let page: HeadBucketPage = blocks.read(&descriptor.page)?;
        anyhow::ensure!(
            page.bucket == descriptor.bucket && page.source == source,
            "invalid alert head page"
        );
        pages.insert(page_key.clone(), page);
    }
    let page = pages.get_mut(&page_key).expect("page just loaded");
    Ok((page_key, page))
}

fn find_head_page(
    blocks: &BlockStore,
    index: &SourceHeadIndex,
    pages: &mut HashMap<PageKey, HeadBucketPage>,
    key: &AlertKey,
    previous_record: Option<&RecordRef>,
    source: Source,
) -> anyhow::Result<Option<PageKey>> {
    let bucket = head_bucket(&key.original_id);
    for descriptor in index.buckets.iter().filter(|descriptor| {
        descriptor.bucket == bucket
            && previous_record.is_none_or(|record| descriptor.record_paths.contains(record))
    }) {
        let (page_key, page) = ensure_page_loaded(blocks, pages, descriptor, source)?;
        if page.entries.contains_key(key) {
            return Ok(Some(page_key));
        }
    }
    Ok(None)
}

fn publish_manifest(
    blocks: &BlockStore,
    previous: &AlertsManifest,
    prepared: PreparedPublication,
) -> anyhow::Result<AlertsManifest> {
    let source = prepared.source;
    let prev_publication = previous.sources.get(&source);
    let prev_source_gen = prev_publication.map(|p| p.generation).unwrap_or(0);
    let next_source_gen = prev_source_gen.saturating_add(1);

    let prev_index: SourceHeadIndex = match prev_publication {
        Some(publication) => blocks.read(&publication.head_index)?,
        None => SourceHeadIndex {
            source_generation: 0,
            buckets: Vec::new(),
        },
    };

    let mut pages: HashMap<PageKey, HeadBucketPage> = HashMap::new();
    let mut touched: BTreeSet<PageKey> = BTreeSet::new();
    for original_id in &prepared.tombstone_original_ids {
        let bucket = head_bucket(original_id);
        for descriptor in prev_index.buckets.iter().filter(|d| d.bucket == bucket) {
            let (page_key, page) = ensure_page_loaded(blocks, &mut pages, descriptor, source)?;
            let before = page.entries.len();
            page.entries
                .retain(|key, _| key.original_id != *original_id);
            if page.entries.len() != before {
                touched.insert(page_key);
            }
        }
    }

    let previous_heads = current_heads(previous, source);
    for alert in &prepared.alerts {
        let key = &alert.key;
        let old = previous_heads.get(key).copied();
        // Content alone misses freshness and inferred-presence changes.
        if old == Some(alert) && !prepared.tombstone_original_ids.contains(&key.original_id) {
            continue;
        }
        let bucket = head_bucket(&key.original_id);
        let old_record = old.map(|entry| &entry.record_path);
        let page_key =
            match find_head_page(blocks, &prev_index, &mut pages, key, old_record, source)? {
                Some(existing) => existing,
                None => {
                    let open = is_open_entry(&alert.periods, &alert.inferred_presence);
                    let anchor = if uses_inferred_presence(&alert.periods) {
                        alert
                            .inferred_presence
                            .iter()
                            .map(|window| window.first_seen)
                            .min()
                            .unwrap_or(alert.recorded_at)
                    } else {
                        key.created_at
                    };
                    let month = period_bucket(&alert.periods, anchor)?.0;
                    if let Some(descriptor) = prev_index.buckets.iter().find(|descriptor| {
                        descriptor.bucket == bucket
                            && descriptor.record_paths.len() < 128
                            && if open {
                                descriptor.max_end.is_none()
                            } else {
                                descriptor.max_end.is_some()
                                    && year_month(descriptor.earliest_start) == month
                            }
                    }) {
                        ensure_page_loaded(blocks, &mut pages, descriptor, source)?.0
                    } else {
                        PageKey::New(bucket.clone())
                    }
                }
            };
        touched.insert(page_key.clone());
        let page = pages.entry(page_key).or_insert_with(|| HeadBucketPage {
            bucket: bucket.clone(),
            source,
            entries: HashMap::new(),
        });
        page.entries.insert(
            key.clone(),
            HeadIndexEntry {
                id: alert.id,
                record_path: alert.record_path.clone(),
                content_hash: alert.content_hash,
                bucket,
                updated_at: alert.updated_at,
                recorded_at: alert.recorded_at,
                periods: alert.periods.clone(),
                inferred_presence: alert.inferred_presence.clone(),
            },
        );
    }

    for (key, closed) in &prepared.closed_presence {
        let old_record = previous_heads.get(key).map(|entry| &entry.record_path);
        if let Some(page_key) =
            find_head_page(blocks, &prev_index, &mut pages, key, old_record, source)?
        {
            touched.insert(page_key.clone());
            if let Some(entry) = pages
                .get_mut(&page_key)
                .and_then(|page| page.entries.get_mut(key))
            {
                entry.inferred_presence = closed.clone();
            }
        }
    }

    let head_index = if touched.is_empty()
        && let Some(prev) = prev_publication
    {
        prev.head_index.clone()
    } else {
        let mut descriptors: Vec<BucketDescriptor> = prev_index
            .buckets
            .into_iter()
            .filter(|descriptor| !touched.contains(&PageKey::Existing(descriptor.page.clone())))
            .collect();
        let mut new_pages: Vec<HeadBucketPage> = Vec::new();
        for page_key in &touched {
            let page = pages.get(page_key).expect("touched bucket page");
            let bucket = &page.bucket;
            let mut entries: Vec<_> = page.entries.iter().collect();
            entries.sort_by(|(left_key, left), (right_key, right)| {
                let bounds = |key: &AlertKey, entry: &HeadIndexEntry| {
                    let start = period_bucket(&entry.periods, entry_index_anchor(key, entry))
                        .expect("period bounds")
                        .1;
                    let open = is_open_entry(&entry.periods, &entry.inferred_presence);
                    (open, start)
                };
                bounds(left_key, left)
                    .cmp(&bounds(right_key, right))
                    .then_with(|| left_key.original_id.cmp(&right_key.original_id))
                    .then_with(|| left_key.created_at.cmp(&right_key.created_at))
            });
            let mut part = HeadBucketPage {
                bucket: bucket.clone(),
                source,
                entries: HashMap::new(),
            };
            let mut bytes = 0usize;
            for (key, entry) in entries {
                let mut encoded = Vec::new();
                ciborium::ser::into_writer(&(key, entry), &mut encoded)?;
                if !part.entries.is_empty()
                    && (part.entries.len() >= 128 || bytes + encoded.len() > 1_048_576)
                {
                    new_pages.push(part);
                    part = HeadBucketPage {
                        bucket: bucket.clone(),
                        source,
                        entries: HashMap::new(),
                    };
                    bytes = 0;
                }
                bytes += encoded.len();
                part.entries.insert(key.clone(), entry.clone());
            }
            if !part.entries.is_empty() {
                new_pages.push(part);
            }
        }
        let page_refs = blocks.write(&new_pages)?;
        for (part, page) in new_pages.into_iter().zip(page_refs) {
            let (earliest_start, max_end) = bucket_bounds(&part)?;
            descriptors.push(BucketDescriptor {
                bucket: part.bucket,
                page,
                record_paths: part
                    .entries
                    .into_values()
                    .map(|entry| entry.record_path)
                    .collect(),
                earliest_start,
                max_end,
            });
        }
        descriptors.sort_by(|left, right| {
            left.bucket
                .cmp(&right.bucket)
                .then_with(|| left.earliest_start.cmp(&right.earliest_start))
        });

        let index = SourceHeadIndex {
            source_generation: next_source_gen,
            buckets: descriptors,
        };
        blocks
            .write(&[index])?
            .pop()
            .expect("one head index record")
    };

    let mut sources = previous.sources.clone();
    sources.insert(
        source,
        SourcePublication {
            generation: next_source_gen,
            head_index,
            current: prepared.alerts,
        },
    );

    Ok(AlertsManifest {
        generation: previous.generation.saturating_add(1),
        sources,
    })
}

fn bucket_bounds(page: &HeadBucketPage) -> anyhow::Result<(Timestamp, Option<Timestamp>)> {
    let mut earliest = None::<Timestamp>;
    let mut max_end = None::<Timestamp>;
    let mut open_ended = false;
    for (key, entry) in &page.entries {
        let anchor = entry_index_anchor(key, entry);
        let (_, start, end) = period_bucket(&entry.periods, anchor)?;
        earliest = Some(earliest.map(|value| value.min(start)).unwrap_or(start));
        if uses_inferred_presence(&entry.periods) {
            if entry
                .inferred_presence
                .iter()
                .any(|window| window.ended_at.is_none())
            {
                open_ended = true;
            }
            if let Some(ended) = entry
                .inferred_presence
                .iter()
                .filter_map(|window| window.ended_at)
                .max()
            {
                max_end = Some(max_end.map(|value| value.max(ended)).unwrap_or(ended));
            }
        } else {
            match end {
                None => open_ended = true,
                Some(end) => {
                    max_end = Some(max_end.map(|value| value.max(end)).unwrap_or(end));
                }
            }
        }
    }
    let earliest = earliest.ok_or_else(|| anyhow::anyhow!("empty bucket page"))?;
    let max_end = if open_ended { None } else { max_end };
    Ok((earliest, max_end))
}

fn collect_retained_blocks(
    blocks: &BlockStore,
    manifest: &AlertsManifest,
) -> anyhow::Result<HashSet<ContentId>> {
    let mut retained = HashSet::new();
    for publication in manifest.sources.values() {
        retained.insert(publication.head_index.block);
        let index: SourceHeadIndex = blocks.read(&publication.head_index)?;
        for descriptor in &index.buckets {
            retained.insert(descriptor.page.block);
            retained.extend(descriptor.record_paths.iter().map(|r| r.block));
        }
        for current in &publication.current {
            retained.insert(current.record_path.block);
        }
    }
    Ok(retained)
}

/// Reclaim only blocks displaced by this publication (plus previously pinned candidates).
/// Full orphan discovery is explicit startup maintenance, never a poll-time history scan.
fn gc_obsolete(
    blocks: &BlockStore,
    previous: &AlertsManifest,
    current: &AlertsManifest,
    source: Source,
    manifests: &[Arc<AlertsManifest>],
    pending: &mut HashSet<ContentId>,
) -> anyhow::Result<()> {
    if let Some(old) = previous.sources.get(&source) {
        let new = &current.sources[&source];
        if old.head_index != new.head_index {
            pending.insert(old.head_index.block);
            let old_index: SourceHeadIndex = blocks.read(&old.head_index)?;
            let new_index: SourceHeadIndex = blocks.read(&new.head_index)?;
            for descriptor in &old_index.buckets {
                if new_index
                    .buckets
                    .iter()
                    .any(|entry| entry.page == descriptor.page)
                {
                    continue;
                }
                pending.insert(descriptor.page.block);
                pending.extend(descriptor.record_paths.iter().map(|r| r.block));
            }
        }
    }

    let mut retained = HashSet::new();
    let mut current_retained = HashSet::new();
    for manifest in manifests {
        let ids = collect_retained_blocks(blocks, manifest)?;
        if manifest.generation == current.generation {
            current_retained.extend(ids.iter().copied());
        }
        retained.extend(ids);
    }
    pending.retain(|id| !current_retained.contains(id));
    let to_remove: Vec<ContentId> = pending
        .iter()
        .copied()
        .filter(|id| !retained.contains(id))
        .collect();
    if !to_remove.is_empty() {
        blocks.remove_blocks(&to_remove)?;
        for id in to_remove {
            pending.remove(&id);
        }
    }
    Ok(())
}

fn gc_unreferenced(blocks: &BlockStore, manifests: &[Arc<AlertsManifest>]) -> anyhow::Result<()> {
    let mut retained = HashSet::new();
    for manifest in manifests {
        retained.extend(collect_retained_blocks(blocks, manifest)?);
    }
    blocks.collect_garbage(&retained)
}

fn to_persisted(alert: Alert, source: Source, network_index: &NetworkIndex) -> PersistedAlert {
    let id = resolve_alert_id(source, &alert.original_id, alert.created_at);
    let entities = normalize_entities(source, &alert.entities, network_index);
    let mut details = alert.details;
    let mut seen_translation_keys = HashSet::new();
    details
        .translations
        .retain(|t| seen_translation_keys.insert((t.section, t.format, t.language.clone())));
    let mut seen_period_keys = HashSet::new();
    details
        .active_periods
        .retain(|p| seen_period_keys.insert(p.start_time));

    PersistedAlert {
        id,
        source,
        original_id: details.original_id,
        created_at: details.created_at,
        updated_at: details.updated_at,
        recorded_at: details.recorded_at,
        data: alert.data,
        translations: details.translations,
        active_periods: details.active_periods,
        entities,
    }
}

fn normalize_entities(
    source: Source,
    entities: &[AffectedEntity],
    network_index: &NetworkIndex,
) -> Vec<AffectedEntity> {
    let has_revision = network_index.get(source).is_some();
    let mut seen = HashSet::new();
    entities
        .iter()
        .filter_map(|entity| {
            let route_id = entity.route_id.as_ref().map(|id| id.to_uppercase());
            let stop_id = entity.stop_id.as_ref().map(|id| id.to_uppercase());

            if has_revision {
                if route_id
                    .as_ref()
                    .is_some_and(|id| network_index.route(source, id).is_none())
                {
                    return None;
                }
                if stop_id
                    .as_ref()
                    .is_some_and(|id| network_index.stop(source, id).is_none())
                {
                    return None;
                }
            }

            if !seen.insert((route_id.clone(), stop_id.clone())) {
                return None;
            }
            Some(AffectedEntity {
                route_id,
                stop_id,
                sort_order: entity.sort_order,
            })
        })
        .collect()
}

#[cfg(test)]
pub mod test_support {
    use super::*;

    pub fn manifest_generation(root: &Path) -> anyhow::Result<u64> {
        let manifest: AlertsManifest = codec::read(&root.join("manifest.cbor.zst"))?;
        Ok(manifest.generation)
    }
}

#[cfg(test)]
#[path = "tests/index.rs"]
mod index_tests;
