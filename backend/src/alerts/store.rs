//! Per-source alerts durable store: content-addressed records, separate open and
//! closed monthly pages, and atomic per-source manifests.

use super::types::{
    ActivePeriod, AffectedEntity, Alert, AlertCollection, AlertData, AlertDetails, AlertId,
    AlertTranslation,
};
use crate::network::index::NetworkIndex;
use crate::source::Source;
use crate::storage::blocks::{BlockStore, RecordRef};
use crate::storage::codec;
use crate::storage::content::ContentId;
use crate::storage::format::ALERTS_SCHEMA_VERSION;
use crate::storage::pins::PinRegistry;
use crate::storage::store::Storage;
use crate::storage::sync::create_dir_durable;
use crate::utils::clock::Clock;
use bytes::Bytes;
use jiff::{SignedDuration, Timestamp, tz::TimeZone};
use moka::sync::Cache;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::Duration;
use tokio::sync::{Mutex, RwLock};
use tracing::Instrument;

const TTL: Duration = Duration::from_secs(30);
const RECORD_CACHE_CAPACITY: u64 = 64 * 1024 * 1024;
const MAX_PAGE_ENTRIES: usize = 512;
const MAX_PAGE_BYTES: usize = 1_048_576;
const MANIFEST_NAME: &str = "manifest.trst";

type MonthKey = (i16, i8);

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

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct AlertKey {
    created_at: Option<Timestamp>,
    original_id: String,
}

struct NormalizedAlert {
    key: AlertKey,
    content: AlertContent,
    updated_at: Timestamp,
    recorded_at: Timestamp,
    content_hash: ContentId,
}

impl NormalizedAlert {
    fn clone_id(&self) -> Option<&str> {
        match &self.content.data {
            AlertData::MtaSubway(data) | AlertData::MtaBus(data) => data.clone_id.as_deref(),
            AlertData::NjtBus => None,
        }
    }

    fn to_alert(&self, updated_at: Timestamp, recorded_at: Timestamp) -> Alert {
        Alert {
            details: AlertDetails {
                id: self.content.id,
                original_id: self.content.original_id.clone(),
                created_at: self.content.created_at,
                updated_at,
                recorded_at,
                translations: self.content.translations.clone(),
                active_periods: self.content.active_periods.clone(),
                entities: self.content.entities.clone(),
            },
            data: self.content.data.clone(),
        }
    }
}

#[derive(Serialize, Deserialize)]
struct AlertContent {
    id: AlertId,
    source: Source,
    original_id: String,
    created_at: Option<Timestamp>,
    data: AlertData,
    translations: Vec<AlertTranslation>,
    active_periods: Vec<ActivePeriod>,
    entities: Vec<AffectedEntity>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct AlertHead {
    record: RecordRef,
    content_hash: ContentId,
    updated_at: Timestamp,
    recorded_at: Timestamp,
    windows: Vec<EffectiveWindow>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum WindowOrigin {
    Declared,
    EndOnly,
    Presence,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct EffectiveWindow {
    start: Timestamp,
    end: Option<Timestamp>,
    origin: WindowOrigin,
}

impl AlertHead {
    fn is_open(&self) -> bool {
        self.windows.iter().any(|window| window.end.is_none())
    }

    fn time_bounds(&self) -> (Timestamp, Option<Timestamp>) {
        let earliest = self
            .windows
            .iter()
            .map(|window| window.start)
            .min()
            .expect("non-empty effective windows");
        let max_end = if self.is_open() {
            None
        } else {
            self.windows.iter().filter_map(|window| window.end).max()
        };
        (earliest, max_end)
    }

    fn month_key(&self) -> MonthKey {
        let utc = self.time_bounds().0.to_zoned_datetime(TimeZone::UTC);
        (utc.year(), utc.month())
    }

    fn active_at(&self, at: Timestamp) -> bool {
        self.windows
            .iter()
            .any(|window| window.start <= at && window.end.is_none_or(|end| at < end))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct AlertPage {
    source: Source,
    entries: BTreeMap<AlertKey, AlertHead>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct PageDescriptor {
    page: RecordRef,
    earliest_start: Timestamp,
    max_end: Option<Timestamp>,
    min_created_at: Option<Timestamp>,
    max_created_at: Option<Timestamp>,
    content_blocks: Vec<ContentId>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct SourceManifest {
    schema_version: u32,
    source: Source,
    generation: u64,
    current: BTreeMap<AlertKey, AlertHead>,
    open: Vec<PageDescriptor>,
    months: BTreeMap<MonthKey, Vec<PageDescriptor>>,
}

impl SourceManifest {
    fn next_boundary(&self, at: Timestamp) -> Option<Timestamp> {
        self.current
            .values()
            .flat_map(|head| &head.windows)
            .flat_map(|window| [Some(window.start), window.end])
            .flatten()
            .filter(|&bound| bound > at)
            .min()
    }

    fn empty(source: Source) -> Self {
        Self {
            schema_version: ALERTS_SCHEMA_VERSION,
            source,
            generation: 0,
            current: BTreeMap::new(),
            open: Vec::new(),
            months: BTreeMap::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum BucketId {
    Open,
    Month(MonthKey),
}

impl BucketId {
    fn for_head(head: &AlertHead) -> Self {
        if head.is_open() {
            Self::Open
        } else {
            Self::Month(head.month_key())
        }
    }
}

struct CachedLiveAlerts {
    next_boundary: Option<Timestamp>,
    alerts: Vec<Alert>,
    encoded: OnceLock<(Bytes, String)>,
}

type LiveCacheSlot = StdMutex<Option<(Timestamp, Arc<CachedLiveAlerts>)>>;

struct SourceAlerts {
    blocks: BlockStore,
    manifest_path: PathBuf,
    manifest: RwLock<Arc<SourceManifest>>,
    pin_registry: PinRegistry<SourceManifest>,
    mutation: Mutex<()>,
    live_cache: LiveCacheSlot,
    fill_lock: Mutex<()>,
    gc_pending: StdMutex<HashSet<ContentId>>,
    uncertain: AtomicBool,
}

impl SourceAlerts {
    fn open(root: &Path, source: Source) -> anyhow::Result<Self> {
        let dir = root.join(source.as_str());
        create_dir_durable(&dir)?;
        let blocks = BlockStore::open(dir.join("blocks"))?;
        let manifest_path = dir.join(MANIFEST_NAME);
        let manifest = load_manifest(&manifest_path, source)?;
        gc_unreferenced(&blocks, &manifest)?;
        Ok(Self {
            blocks,
            manifest_path,
            manifest: RwLock::new(Arc::new(manifest)),
            pin_registry: PinRegistry::new(),
            mutation: Mutex::new(()),
            live_cache: StdMutex::new(None),
            fill_lock: Mutex::new(()),
            gc_pending: StdMutex::new(HashSet::new()),
            uncertain: AtomicBool::new(false),
        })
    }

    fn get_live_cached(&self, now: Timestamp) -> Option<Arc<CachedLiveAlerts>> {
        let ttl = SignedDuration::try_from(TTL).expect("30s fits SignedDuration");
        let mut slot = self.live_cache.lock().unwrap();
        if let Some((cached_at, cached)) = slot.as_ref() {
            let elapsed = now.duration_since(*cached_at);
            if elapsed >= SignedDuration::ZERO
                && elapsed < ttl
                && cached.next_boundary.is_none_or(|bound| now < bound)
            {
                return Some(Arc::clone(cached));
            }
            *slot = None;
        }
        None
    }

    fn set_live_cached(&self, now: Timestamp, cached: Arc<CachedLiveAlerts>) {
        *self.live_cache.lock().unwrap() = Some((now, cached));
    }
}

#[derive(Clone)]
pub struct Alerts {
    clock: Clock,
    _storage: Storage,
    network_index: NetworkIndex,
    sources: Arc<[SourceAlerts; Source::ALL.len()]>,
    record_cache: Cache<(Source, RecordRef), Arc<AlertContent>>,
    publication_uncertain: Arc<AtomicBool>,
}

impl Alerts {
    /// Open or initialize the per-source alerts owner directories.
    pub fn new(
        storage: Storage,
        network_index: NetworkIndex,
        clock: Clock,
    ) -> anyhow::Result<Self> {
        let root = storage.directory("alerts")?;
        let mut opened = Vec::with_capacity(Source::ALL.len());
        for source in Source::ALL {
            opened.push(SourceAlerts::open(&root, source)?);
        }
        let sources: [SourceAlerts; Source::ALL.len()] = opened
            .try_into()
            .unwrap_or_else(|_| unreachable!("one alerts store per source"));
        Ok(Self {
            clock,
            _storage: storage,
            network_index,
            sources: Arc::new(sources),
            record_cache: Cache::builder()
                .max_capacity(RECORD_CACHE_CAPACITY)
                .weigher(|_: &(Source, RecordRef), value: &Arc<AlertContent>| {
                    alert_content_weight(value.as_ref())
                })
                .build(),
            publication_uncertain: Arc::new(AtomicBool::new(false)),
        })
    }

    pub fn publication_uncertain(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.publication_uncertain)
    }

    pub async fn get_all(
        &self,
        source: Source,
        at: Option<Timestamp>,
    ) -> anyhow::Result<Vec<Alert>> {
        if let Some(at) = at {
            let state = &self.sources[source.index()];
            let manifest = state.manifest.read().await.clone();
            state.pin_registry.register(&manifest);
            return self.query_historical(&manifest, source, at).await;
        }
        let cached = self.load_live_cached(source).await?;
        Ok(cached.alerts.clone())
    }

    pub async fn get_live_encoded(
        &self,
        source: Source,
        encode: fn(Source, &[Alert]) -> anyhow::Result<Bytes>,
    ) -> anyhow::Result<(Bytes, String)> {
        let cached = self.load_live_cached(source).await?;
        if let Some(encoded) = cached.encoded.get() {
            return Ok(encoded.clone());
        }
        let bytes = encode(source, &cached.alerts)?;
        let etag = blake3::hash(&bytes).to_hex().to_string();
        Ok(cached.encoded.get_or_init(|| (bytes, etag)).clone())
    }

    async fn load_live_cached(&self, source: Source) -> anyhow::Result<Arc<CachedLiveAlerts>> {
        let state = &self.sources[source.index()];
        let now = self.clock.now();
        if let Some(cached) = state.get_live_cached(now) {
            return Ok(cached);
        }

        let _fill = state.fill_lock.lock().await;
        let now = self.clock.now();
        if let Some(cached) = state.get_live_cached(now) {
            return Ok(cached);
        }

        let manifest = state.manifest.read().await.clone();
        state.pin_registry.register(&manifest);
        let alerts = self.query_current(&manifest, source, now).await?;
        let cached = Arc::new(CachedLiveAlerts {
            next_boundary: manifest.next_boundary(now),
            alerts,
            encoded: OnceLock::new(),
        });
        state.set_live_cached(now, cached.clone());
        Ok(cached)
    }

    async fn query_current(
        &self,
        manifest: &Arc<SourceManifest>,
        source: Source,
        at: Timestamp,
    ) -> anyhow::Result<Vec<Alert>> {
        if manifest.current.is_empty() {
            return Ok(Vec::new());
        }
        let manifest = Arc::clone(manifest);
        let blocks = self.sources[source.index()].blocks.clone();
        let record_cache = self.record_cache.clone();
        tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<Alert>> {
            let mut alerts = Vec::with_capacity(manifest.current.len());
            for head in manifest.current.values() {
                if !head.active_at(at) {
                    continue;
                }
                let content = load_record_sync(&blocks, &record_cache, source, &head.record)?;
                alerts.push(alert_from_content(
                    &content,
                    head.updated_at,
                    head.recorded_at,
                ));
            }
            alerts.sort_by_key(|alert| std::cmp::Reverse(alert.updated_at));
            Ok(alerts)
        })
        .await?
    }

    async fn query_historical(
        &self,
        manifest: &Arc<SourceManifest>,
        source: Source,
        at: Timestamp,
    ) -> anyhow::Result<Vec<Alert>> {
        let manifest = Arc::clone(manifest);
        let blocks = self.sources[source.index()].blocks.clone();
        let record_cache = self.record_cache.clone();
        tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<Alert>> {
            let mut alerts = Vec::new();
            let mut visit_descriptors = |descriptors: &[PageDescriptor]| -> anyhow::Result<()> {
                for descriptor in descriptors {
                    if descriptor.earliest_start > at
                        || descriptor.max_end.is_some_and(|end| at >= end)
                    {
                        continue;
                    }
                    let page: AlertPage = blocks.read(&descriptor.page)?;
                    for head in page.entries.values() {
                        if head.active_at(at) {
                            let content =
                                load_record_sync(&blocks, &record_cache, source, &head.record)?;
                            alerts.push(alert_from_content(
                                &content,
                                head.updated_at,
                                head.recorded_at,
                            ));
                        }
                    }
                }
                Ok(())
            };
            visit_descriptors(&manifest.open)?;
            for descriptors in manifest.months.values() {
                visit_descriptors(descriptors)?;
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

        let state = &self.sources[source.index()];
        let _mutation = state.mutation.lock().await;
        anyhow::ensure!(
            !state.uncertain.load(Ordering::Acquire),
            "alerts manifest publication is uncertain; reopen storage before further writes"
        );

        let owner = self.clone();
        let Some((pinned, new_manifest, normalized)) =
            tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
                let state = &owner.sources[source.index()];
                let pinned = state.manifest.blocking_read().clone();
                let observed_at = owner.clock.now();
                let normalized = alerts
                    .into_iter()
                    .map(|alert| normalize_alert(alert, source, &owner.network_index))
                    .collect::<anyhow::Result<Vec<_>>>()?;
                if !source_needs_publish(&pinned, source, &normalized) {
                    return Ok(None);
                }
                let new_manifest = publish_source_manifest(
                    &state.blocks,
                    &pinned,
                    source,
                    &cloned_mta_ids,
                    &normalized,
                    observed_at,
                )?;
                if let Err(error) = write_manifest(&state.manifest_path, &new_manifest) {
                    state.uncertain.store(true, Ordering::Release);
                    owner.publication_uncertain.store(true, Ordering::Release);
                    return Err(error);
                }
                Ok(Some((pinned, new_manifest, normalized)))
            })
            .await
            .inspect_err(|_| {
                state.uncertain.store(true, Ordering::Release);
                self.publication_uncertain.store(true, Ordering::Release);
            })??
        else {
            if let Some(metrics) = crate::telemetry::metrics::metrics() {
                metrics.alerts_published(source, published_count);
            }
            return Ok(published_count);
        };

        let at = self.clock.now();
        let refreshed = materialize_current_live(&new_manifest, &normalized, at);
        let new_manifest = Arc::new(new_manifest);
        {
            let _fill = state.fill_lock.lock().await;
            let mut manifest = state.manifest.write().await;
            *manifest = Arc::clone(&new_manifest);
            state.set_live_cached(
                at,
                Arc::new(CachedLiveAlerts {
                    next_boundary: new_manifest.next_boundary(at),
                    alerts: refreshed,
                    encoded: OnceLock::new(),
                }),
            );
        }

        let gc_manifests =
            dedup_manifests_for_gc(state.pin_registry.live(), Arc::clone(&new_manifest));
        let blocks = state.blocks.clone();
        let previous = pinned;
        let current = Arc::clone(&new_manifest);
        let owner_gc = self.clone();
        match tokio::task::spawn_blocking(move || {
            let state = &owner_gc.sources[source.index()];
            gc_obsolete(
                &blocks,
                &previous,
                &current,
                &gc_manifests,
                &mut state.gc_pending.lock().unwrap(),
            )
        })
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                tracing::warn!(error = %format!("{error:#}"), "alerts storage gc failed");
            }
            Err(error) => {
                tracing::warn!(error = %error, "alerts storage gc failed");
            }
        }

        if let Some(metrics) = crate::telemetry::metrics::metrics() {
            metrics.alerts_published(source, published_count);
        }

        Ok(published_count)
    }
}

fn alert_from_content(
    content: &AlertContent,
    updated_at: Timestamp,
    recorded_at: Timestamp,
) -> Alert {
    Alert {
        details: AlertDetails {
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
    record_cache: &Cache<(Source, RecordRef), Arc<AlertContent>>,
    source: Source,
    record: &RecordRef,
) -> anyhow::Result<Arc<AlertContent>> {
    let key = (source, record.clone());
    if let Some(alert) = record_cache.get(&key) {
        return Ok(alert);
    }
    let alert = Arc::new(blocks.read(record)?);
    record_cache.insert(key, Arc::clone(&alert));
    Ok(alert)
}

fn load_manifest(path: &Path, source: Source) -> anyhow::Result<SourceManifest> {
    if path.exists() {
        let manifest: SourceManifest = codec::read(path)?;
        anyhow::ensure!(
            manifest.schema_version == ALERTS_SCHEMA_VERSION,
            "unsupported alerts manifest schema version {} (expected {ALERTS_SCHEMA_VERSION})",
            manifest.schema_version
        );
        anyhow::ensure!(manifest.source == source, "alerts manifest source mismatch");
        Ok(manifest)
    } else {
        Ok(SourceManifest::empty(source))
    }
}

fn write_manifest(path: &Path, manifest: &SourceManifest) -> anyhow::Result<()> {
    codec::write_atomic(path, manifest)
}

fn materialize_current_live(
    manifest: &SourceManifest,
    normalized: &[NormalizedAlert],
    at: Timestamp,
) -> Vec<Alert> {
    let by_key: HashMap<&AlertKey, &NormalizedAlert> =
        normalized.iter().map(|alert| (&alert.key, alert)).collect();
    let mut alerts = Vec::with_capacity(manifest.current.len());
    for (key, head) in &manifest.current {
        if !head.active_at(at) {
            continue;
        }
        let Some(alert) = by_key.get(key) else {
            continue;
        };
        alerts.push(alert.to_alert(head.updated_at, head.recorded_at));
    }
    alerts.sort_by_key(|alert| std::cmp::Reverse(alert.updated_at));
    alerts
}

fn source_needs_publish(
    pinned: &SourceManifest,
    source: Source,
    normalized: &[NormalizedAlert],
) -> bool {
    if normalized.len() != pinned.current.len() {
        return true;
    }
    for alert in normalized {
        let Some(current) = pinned.current.get(&alert.key) else {
            return true;
        };
        let updated_changed = source != Source::NjtBus && alert.updated_at != current.updated_at;
        if alert.content_hash != current.content_hash || updated_changed {
            return true;
        }
    }
    false
}

fn effective_windows(
    periods: &[ActivePeriod],
    prior: &[EffectiveWindow],
    first_seen: Timestamp,
) -> Vec<EffectiveWindow> {
    if periods.is_empty() {
        let mut windows: Vec<_> = prior
            .iter()
            .copied()
            .filter(|window| window.origin == WindowOrigin::Presence)
            .collect();
        if windows.last().is_none_or(|window| window.end.is_some()) {
            windows.push(EffectiveWindow {
                start: first_seen,
                end: None,
                origin: WindowOrigin::Presence,
            });
        }
        return windows;
    }

    periods
        .iter()
        .map(|period| {
            if let Some(start) = period.start_time {
                return EffectiveWindow {
                    start,
                    end: period.end_time,
                    origin: WindowOrigin::Declared,
                };
            }
            // GTFS periods have no ID. Match by the supplied end, independently of feed order.
            let end = period
                .end_time
                .expect("normalized period has at least one bound");
            let start = prior
                .iter()
                .find(|window| window.origin == WindowOrigin::EndOnly && window.end == Some(end))
                .map_or(first_seen, |window| window.start);
            EffectiveWindow {
                // Already expired on first observation means an empty interval.
                start: start.min(end),
                end: Some(end),
                origin: WindowOrigin::EndOnly,
            }
        })
        .collect()
}

fn load_page_cached<'a>(
    blocks: &BlockStore,
    cache: &'a mut HashMap<RecordRef, AlertPage>,
    page_ref: &RecordRef,
    source: Source,
) -> anyhow::Result<&'a AlertPage> {
    if !cache.contains_key(page_ref) {
        let page: AlertPage = blocks.read(page_ref)?;
        anyhow::ensure!(page.source == source, "invalid alert page source");
        cache.insert(page_ref.clone(), page);
    }
    Ok(cache.get(page_ref).expect("page just loaded"))
}

fn find_historical_entry(
    blocks: &BlockStore,
    manifest: &SourceManifest,
    cache: &mut HashMap<RecordRef, AlertPage>,
    key: &AlertKey,
    source: Source,
) -> anyhow::Result<Option<(BucketId, AlertHead)>> {
    for descriptor in &manifest.open {
        if key.created_at < descriptor.min_created_at || key.created_at > descriptor.max_created_at
        {
            continue;
        }
        let page = load_page_cached(blocks, cache, &descriptor.page, source)?;
        if let Some(entry) = page.entries.get(key) {
            return Ok(Some((BucketId::Open, entry.clone())));
        }
    }
    for (&month, descriptors) in &manifest.months {
        for descriptor in descriptors {
            if key.created_at < descriptor.min_created_at
                || key.created_at > descriptor.max_created_at
            {
                continue;
            }
            let page = load_page_cached(blocks, cache, &descriptor.page, source)?;
            if let Some(entry) = page.entries.get(key) {
                return Ok(Some((BucketId::Month(month), entry.clone())));
            }
        }
    }
    Ok(None)
}

fn publish_source_manifest(
    blocks: &BlockStore,
    previous: &SourceManifest,
    source: Source,
    tombstones: &HashSet<String>,
    normalized: &[NormalizedAlert],
    observed_at: Timestamp,
) -> anyhow::Result<SourceManifest> {
    let mut page_cache: HashMap<RecordRef, AlertPage> = HashMap::new();
    let mut new_contents = Vec::new();
    let mut staged = Vec::with_capacity(normalized.len());
    let mut changed_clone_ids: HashSet<&str> = HashSet::new();
    let mut historical_locations: HashMap<&AlertKey, BucketId> = HashMap::new();

    for alert in normalized {
        let current = previous.current.get(&alert.key);
        let historical = if current.is_none() {
            find_historical_entry(blocks, previous, &mut page_cache, &alert.key, source)?
        } else {
            None
        };
        if let Some((bucket, _)) = &historical {
            historical_locations.insert(&alert.key, *bucket);
        }
        let prior = current.or_else(|| historical.as_ref().map(|(_, head)| head));
        let same_content = prior.filter(|head| head.content_hash == alert.content_hash);
        let unchanged = current.and(same_content);
        if unchanged.is_none()
            && let Some(clone_id) = alert.clone_id()
        {
            changed_clone_ids.insert(clone_id);
        }
        let record_slot = if let Some(head) = same_content {
            Ok(head.record.clone())
        } else {
            let slot = new_contents.len();
            new_contents.push(&alert.content);
            Err(slot)
        };
        let windows = if let Some(head) = unchanged {
            head.windows.clone()
        } else {
            effective_windows(
                &alert.content.active_periods,
                prior.map_or(&[], |head| head.windows.as_slice()),
                alert.recorded_at,
            )
        };
        let updated_at = unchanged
            .filter(|_| source == Source::NjtBus)
            .map_or(alert.updated_at, |head| head.updated_at);
        let recorded_at = unchanged.map_or(alert.recorded_at, |head| head.recorded_at);
        staged.push((alert, record_slot, windows, updated_at, recorded_at));
    }

    // Immutable content must be durable before any page or manifest can reference it.
    let written_contents = blocks.write(&new_contents)?;
    let mut next_current = BTreeMap::new();
    for (alert, record_slot, windows, updated_at, recorded_at) in staged {
        let record = match record_slot {
            Ok(existing) => existing,
            Err(index) => written_contents[index].clone(),
        };
        next_current.insert(
            alert.key.clone(),
            AlertHead {
                record,
                content_hash: alert.content_hash,
                updated_at,
                recorded_at,
                windows,
            },
        );
    }

    // Collect mutations per bucket so untouched open/month pages stay completely untouched.
    let mut bucket_removals: BTreeMap<BucketId, Vec<AlertKey>> = BTreeMap::new();
    let mut bucket_inserts: BTreeMap<BucketId, Vec<(AlertKey, AlertHead)>> = BTreeMap::new();
    let mut touched_buckets: BTreeSet<BucketId> = BTreeSet::new();

    for (key, new_head) in &next_current {
        let old_head = previous.current.get(key);
        if old_head == Some(new_head) {
            continue;
        }
        if let Some(old) = old_head {
            let old_bucket = BucketId::for_head(old);
            let new_bucket = BucketId::for_head(new_head);
            if old_bucket != new_bucket {
                bucket_removals
                    .entry(old_bucket)
                    .or_default()
                    .push(key.clone());
                touched_buckets.insert(old_bucket);
            }
        } else if let Some(&hist_bucket) = historical_locations.get(key) {
            let new_bucket = BucketId::for_head(new_head);
            if hist_bucket != new_bucket {
                bucket_removals
                    .entry(hist_bucket)
                    .or_default()
                    .push(key.clone());
                touched_buckets.insert(hist_bucket);
            }
        }
        let target = BucketId::for_head(new_head);
        bucket_inserts
            .entry(target)
            .or_default()
            .push((key.clone(), new_head.clone()));
        touched_buckets.insert(target);
    }

    for (key, old_head) in &previous.current {
        if next_current.contains_key(key) || tombstones.contains(&key.original_id) {
            continue;
        }
        let mut closed = old_head.clone();
        let Some(window) = closed
            .windows
            .last_mut()
            .filter(|window| window.origin == WindowOrigin::Presence && window.end.is_none())
        else {
            continue;
        };
        window.end = Some(observed_at);
        let old_bucket = BucketId::for_head(old_head);
        let new_bucket = BucketId::for_head(&closed);
        if old_bucket != new_bucket {
            bucket_removals
                .entry(old_bucket)
                .or_default()
                .push(key.clone());
            touched_buckets.insert(old_bucket);
        }
        bucket_inserts
            .entry(new_bucket)
            .or_default()
            .push((key.clone(), closed));
        touched_buckets.insert(new_bucket);
    }

    let tombstone_scan: HashSet<&str> = changed_clone_ids
        .into_iter()
        .chain(
            previous
                .current
                .keys()
                .map(|key| key.original_id.as_str())
                .filter(|id| tombstones.contains(*id)),
        )
        .collect();

    if !tombstone_scan.is_empty() {
        let mut scan_descriptors =
            |bucket: BucketId, descriptors: &[PageDescriptor]| -> anyhow::Result<()> {
                for descriptor in descriptors {
                    let page = load_page_cached(blocks, &mut page_cache, &descriptor.page, source)?;
                    for key in page.entries.keys() {
                        if tombstone_scan.contains(key.original_id.as_str()) {
                            bucket_removals.entry(bucket).or_default().push(key.clone());
                            touched_buckets.insert(bucket);
                        }
                    }
                }
                Ok(())
            };
        scan_descriptors(BucketId::Open, &previous.open)?;
        for (&month, descriptors) in &previous.months {
            scan_descriptors(BucketId::Month(month), descriptors)?;
        }
    }

    let mut next_open = previous.open.clone();
    let mut next_months = previous.months.clone();
    let mut pending_pages: Vec<(BucketId, AlertPage)> = Vec::new();
    for bucket in touched_buckets {
        let descriptors = match bucket {
            BucketId::Open => &previous.open,
            BucketId::Month(month) => previous.months.get(&month).map_or(&[][..], Vec::as_slice),
        };
        let mut entries = BTreeMap::new();
        for descriptor in descriptors {
            let page = load_page_cached(blocks, &mut page_cache, &descriptor.page, source)?;
            for (key, head) in &page.entries {
                entries.insert(key.clone(), head.clone());
            }
        }
        if let Some(removals) = bucket_removals.remove(&bucket) {
            for key in removals {
                entries.remove(&key);
            }
        }
        if let Some(inserts) = bucket_inserts.remove(&bucket) {
            for (key, head) in inserts {
                entries.insert(key, head);
            }
        }
        if entries.is_empty() {
            match bucket {
                BucketId::Open => next_open.clear(),
                BucketId::Month(month) => {
                    next_months.remove(&month);
                }
            }
            continue;
        }
        let packed = pack_bucket_pages(source, entries)?;
        for page in packed {
            pending_pages.push((bucket, page));
        }
    }

    if !pending_pages.is_empty() {
        let mut replaced_open = false;
        let mut replaced_months = HashSet::new();
        let page_values: Vec<AlertPage> = pending_pages.iter().map(|(_, p)| p.clone()).collect();
        let refs = blocks.write(&page_values)?;
        for ((bucket, page), page_ref) in pending_pages.into_iter().zip(refs) {
            let descriptor = descriptor_for(&page, page_ref)?;
            match bucket {
                BucketId::Open => {
                    if !replaced_open {
                        next_open.clear();
                        replaced_open = true;
                    }
                    next_open.push(descriptor);
                }
                BucketId::Month(month) => {
                    let slot = next_months.entry(month).or_default();
                    if replaced_months.insert(month) {
                        slot.clear();
                    }
                    slot.push(descriptor);
                }
            }
        }
    }

    Ok(SourceManifest {
        schema_version: ALERTS_SCHEMA_VERSION,
        source,
        generation: previous.generation.saturating_add(1),
        current: next_current,
        open: next_open,
        months: next_months,
    })
}

fn pack_bucket_pages(
    source: Source,
    entries: BTreeMap<AlertKey, AlertHead>,
) -> anyhow::Result<Vec<AlertPage>> {
    let mut pages = Vec::new();
    let mut current = AlertPage {
        source,
        entries: BTreeMap::new(),
    };
    let mut bytes = 0usize;
    for (key, head) in entries {
        let entry_bytes = codec::cbor_encoded_len(&(&key, &head))?;
        if !current.entries.is_empty()
            && (current.entries.len() >= MAX_PAGE_ENTRIES || bytes + entry_bytes > MAX_PAGE_BYTES)
        {
            pages.push(current);
            current = AlertPage {
                source,
                entries: BTreeMap::new(),
            };
            bytes = 0;
        }
        bytes += entry_bytes;
        current.entries.insert(key, head);
    }
    if !current.entries.is_empty() {
        pages.push(current);
    }
    Ok(pages)
}

fn descriptor_for(page: &AlertPage, page_ref: RecordRef) -> anyhow::Result<PageDescriptor> {
    let mut earliest_start: Option<Timestamp> = None;
    let mut max_end: Option<Timestamp> = None;
    let mut open_ended = false;
    let mut keys = page.entries.keys();
    let first = keys
        .next()
        .ok_or_else(|| anyhow::anyhow!("empty alert page"))?;
    let last = keys.next_back().unwrap_or(first);
    let mut content_blocks: BTreeSet<ContentId> = BTreeSet::new();
    for head in page.entries.values() {
        let (start, end) = head.time_bounds();
        earliest_start = Some(earliest_start.map_or(start, |prev| prev.min(start)));
        match end {
            None => open_ended = true,
            Some(end) => max_end = Some(max_end.map_or(end, |prev| prev.max(end))),
        }
        content_blocks.insert(head.record.block);
    }
    Ok(PageDescriptor {
        page: page_ref,
        earliest_start: earliest_start.ok_or_else(|| anyhow::anyhow!("empty alert page"))?,
        max_end: if open_ended { None } else { max_end },
        min_created_at: first.created_at,
        max_created_at: last.created_at,
        content_blocks: content_blocks.into_iter().collect(),
    })
}

fn dedup_manifests_for_gc(
    pinned: Vec<Arc<SourceManifest>>,
    current: Arc<SourceManifest>,
) -> Vec<Arc<SourceManifest>> {
    let mut seen = HashSet::new();
    let mut manifests = pinned;
    manifests.push(current);
    manifests
        .into_iter()
        .filter(|manifest| seen.insert(Arc::as_ptr(manifest)))
        .collect()
}

fn collect_retained_blocks(manifest: &SourceManifest) -> HashSet<ContentId> {
    let mut retained = HashSet::new();
    let mut collect_descriptors = |descriptors: &[PageDescriptor]| {
        for descriptor in descriptors {
            retained.insert(descriptor.page.block);
            retained.extend(descriptor.content_blocks.iter().copied());
        }
    };
    collect_descriptors(&manifest.open);
    for descriptors in manifest.months.values() {
        collect_descriptors(descriptors);
    }
    for head in manifest.current.values() {
        retained.insert(head.record.block);
    }
    retained
}

/// Reclaim blocks displaced by this publication without reading historical pages from disk.
fn gc_obsolete(
    blocks: &BlockStore,
    previous: &SourceManifest,
    current: &SourceManifest,
    manifests: &[Arc<SourceManifest>],
    pending: &mut HashSet<ContentId>,
) -> anyhow::Result<()> {
    let current_retained = collect_retained_blocks(current);
    for block in collect_retained_blocks(previous) {
        if !current_retained.contains(&block) {
            pending.insert(block);
        }
    }
    pending.retain(|id| !current_retained.contains(id));
    let mut retained = current_retained;
    for manifest in manifests {
        if manifest.generation != current.generation {
            retained.extend(collect_retained_blocks(manifest));
        }
    }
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

fn gc_unreferenced(blocks: &BlockStore, manifest: &SourceManifest) -> anyhow::Result<()> {
    blocks.collect_garbage(&collect_retained_blocks(manifest))
}

fn normalize_alert(
    alert: Alert,
    source: Source,
    network_index: &NetworkIndex,
) -> anyhow::Result<NormalizedAlert> {
    let id = AlertId::new(source, &alert.original_id, alert.created_at);
    let entities = normalize_entities(source, &alert.entities, network_index);
    let mut details = alert.details;
    let mut seen_translation_keys = HashSet::new();
    details
        .translations
        .retain(|t| seen_translation_keys.insert((t.section, t.format, t.language.clone())));
    let mut seen_period_keys = HashSet::new();
    details.active_periods.retain(|p| {
        (p.start_time.is_some() || p.end_time.is_some())
            && seen_period_keys.insert((p.start_time, p.end_time))
    });

    let content = AlertContent {
        id,
        source,
        original_id: details.original_id.clone(),
        created_at: details.created_at,
        data: alert.data,
        translations: details.translations,
        active_periods: details.active_periods,
        entities,
    };
    let content_hash = codec::record_digest(&content)?;
    Ok(NormalizedAlert {
        key: AlertKey {
            created_at: details.created_at,
            original_id: details.original_id,
        },
        content,
        updated_at: details.updated_at,
        recorded_at: details.recorded_at,
        content_hash,
    })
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
            let stop_id = entity
                .stop_id
                .as_ref()
                .map(|id| network_index.resolve_alert_stop_id(source, id));

            if has_revision {
                if route_id
                    .as_ref()
                    .is_some_and(|id| !network_index.has_route(source, id))
                {
                    return None;
                }
                if stop_id
                    .as_ref()
                    .is_some_and(|id| !network_index.has_stop(source, id))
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

    pub fn manifest_generation(root: &Path, source: Source) -> anyhow::Result<u64> {
        let manifest = load_manifest(&root.join(source.as_str()).join(MANIFEST_NAME), source)?;
        Ok(manifest.generation)
    }
}

#[cfg(test)]
#[path = "tests/index.rs"]
mod index_tests;
