use super::artifact::{NetworkBundle, ScheduledTripRecord, ShapeRecord};
use super::dataset::{NetworkDataset, attach_stop_routes, normalize_import_dataset};
use super::index::{NetworkIndex, NetworkRevision};
use super::nearby;
use super::publication::{
    PublicationDraft, commit_publication, load_current_publication, merge_publication_revisions,
    publication_manifest, retire_removed_sections,
};
use super::retired::RetiredImportDelta;
use super::schedule::merge_schedules_on_import;
use crate::api::dto::catalog;
use crate::source::Source;
use crate::storage::store::Storage;
use crate::utils::clock::Clock;
use chrono::{DateTime, Utc};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Debug)]
pub struct StaticValidationFailed(anyhow::Error);

impl std::fmt::Display for StaticValidationFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for StaticValidationFailed {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.0.source()
    }
}

struct PreparedPublication {
    draft: PublicationDraft,
    revisions: Vec<NetworkRevision>,
}

#[derive(Clone)]
pub struct Network {
    clock: Clock,
    storage: Storage,
    index: NetworkIndex,
    import_lock: Arc<std::sync::Mutex<()>>,
    publication_uncertain: Arc<AtomicBool>,
}

impl Network {
    pub fn new(storage: Storage, index: NetworkIndex, clock: Clock) -> anyhow::Result<Self> {
        let network = Self {
            clock,
            storage,
            index,
            import_lock: Arc::default(),
            publication_uncertain: Arc::default(),
        };
        network.restore_all()?;
        Ok(network)
    }

    pub async fn needs_import(
        &self,
        source: Source,
        refresh: std::time::Duration,
    ) -> anyhow::Result<bool> {
        self.ensure_publication_certain()?;
        match self.index.source_updated_at(source) {
            Some(updated_at) => Ok(self
                .clock
                .now()
                .signed_duration_since(updated_at)
                .num_seconds()
                > refresh.as_secs() as i64),
            None => Ok(self.index.get(source).is_none()),
        }
    }

    pub fn network_index(&self) -> NetworkIndex {
        self.index.clone()
    }

    pub fn publication_uncertain(&self) -> Arc<AtomicBool> {
        self.publication_uncertain.clone()
    }

    pub async fn persist(&self, dataset: NetworkDataset) -> anyhow::Result<()> {
        self.persist_revision(dataset, uuid::Uuid::now_v7(), None, |_| {})
            .await
    }

    pub async fn persist_revision(
        &self,
        dataset: NetworkDataset,
        revision_id: uuid::Uuid,
        imported_at: Option<DateTime<Utc>>,
        on_complete: impl FnOnce(Result<DateTime<Utc>, &anyhow::Error>) + Send + 'static,
    ) -> anyhow::Result<()> {
        let network = self.clone();
        tokio::task::spawn_blocking(move || {
            let validation = dataset.validate().map_err(StaticValidationFailed);
            let _guard = network.import_lock.lock().expect("network import lock");
            let imported_at = imported_at.unwrap_or_else(|| network.clock.now());
            let committed: anyhow::Result<_> = (|| {
                validation?.log_summary();
                network.ensure_publication_certain()?;
                let prepared = network.prepare_publication(dataset, revision_id, imported_at)?;
                let (committed, mut revisions, retired) = commit_publication(
                    &network.storage,
                    prepared.draft,
                    &network.index,
                    &network.publication_uncertain,
                )?;
                revisions.extend(prepared.revisions);
                Ok((committed, revisions, retired))
            })();
            // Register the outcome before readers can pin the newly durable revision.
            on_complete(committed.as_ref().map(|_| imported_at));
            let (committed, revisions, retired) = committed?;
            network
                .index
                .publish_publication(&committed, revisions, retired);
            Ok(())
        })
        .await?
    }

    fn ensure_publication_certain(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.publication_uncertain.load(Ordering::Acquire),
            "network publication is uncertain; reopen storage before further imports or restores"
        );
        Ok(())
    }

    fn restore_all(&self) -> anyhow::Result<()> {
        let Some(publication) = load_current_publication(self.storage.root())? else {
            return Ok(());
        };
        let revisions =
            merge_publication_revisions(self.storage.root(), &publication, &self.index)?;
        let retired = publication.retired_index(self.storage.root())?;
        self.index
            .publish_publication(&publication, revisions, retired);
        Ok(())
    }

    fn prepare_publication(
        &self,
        dataset: NetworkDataset,
        revision_id: uuid::Uuid,
        imported_at: DateTime<Utc>,
    ) -> anyhow::Result<PreparedPublication> {
        let source = dataset.source;
        let existing = NetworkBundle::load_schedules(&self.storage, source)?;
        let schedules = merge_schedules_on_import(&existing, &dataset.scheduled_trips, imported_at);

        let mut normalized = normalize_import_dataset(dataset)?;
        let root = self.storage.root();
        let current = load_current_publication(root)?;
        let mut manifests = HashMap::new();
        if let Some(publication) = &current {
            for candidate in Source::ALL {
                if let Some(manifest) = publication_manifest(root, publication, candidate)? {
                    manifests.insert(candidate, manifest);
                }
            }
        }
        let mut stops_by_source = HashMap::new();
        stops_by_source.insert(source, std::mem::take(&mut normalized.stops));
        for (&candidate, manifest) in &manifests {
            if candidate == source {
                continue;
            }
            let mut stops = super::artifact::read_stops(root, manifest)?;
            let route_stops = super::artifact::read_route_stops(root, manifest)?;
            attach_stop_routes(&mut stops, &route_stops);
            stops_by_source.insert(candidate, stops);
        }
        nearby::attach_nearby_stops(&mut stops_by_source);
        normalized.stops = stops_by_source
            .remove(&source)
            .expect("importing source stops");
        let catalog = catalog::encode(source, &normalized.routes, &normalized.stops)?;
        let imported = build_bundle(normalized, schedules, catalog, revision_id, imported_at);

        let mut retired = match &current {
            Some(publication) => publication.retired_index(root)?,
            None => super::retired::RetiredNetworkIndex::default(),
        };
        let mut retired_delta = RetiredImportDelta::default();
        if let Some(previous) = manifests.remove(&source) {
            let routes = super::artifact::read_routes(root, &previous)?;
            let stops = super::artifact::read_stops(root, &previous)?;
            let shapes = super::chunks::read_blob_union::<ShapeRecord>(root, &previous.shapes)?;
            retired = retire_removed_sections(
                retired,
                source,
                &routes,
                &stops,
                &shapes,
                &imported,
                &mut retired_delta,
            );
        }
        let mut revisions = Vec::new();
        for (affected, stops) in stops_by_source {
            let manifest = manifests.get_mut(&affected).expect("source manifest");
            let routes = super::artifact::read_routes(root, manifest)?;
            let catalog = catalog::encode(affected, &routes, &stops)?;
            manifest.stops = super::artifact::write_stops(root, affected, &stops)?;
            manifest.catalog = super::artifact::write_catalog(root, &catalog.body)?;
            manifest.catalog_etag = catalog.etag.clone();
            let revision = self
                .index
                .get(affected)
                .ok_or_else(|| anyhow::anyhow!("missing source revision for {affected}"))?;
            revisions.push(revision.with_stops(stops, catalog));
        }
        let sources = HashMap::from([(source, imported)]);
        Ok(PreparedPublication {
            draft: PublicationDraft::new(sources, retired, retired_delta).with_reused(manifests),
            revisions,
        })
    }
}

fn build_bundle(
    dataset: NetworkDataset,
    schedules: Vec<ScheduledTripRecord>,
    catalog: super::catalog::CatalogResponse,
    revision_id: uuid::Uuid,
    updated_at: chrono::DateTime<Utc>,
) -> NetworkBundle {
    NetworkBundle {
        source: dataset.source,
        revision_id,
        updated_at,
        routes: dataset.routes,
        stops: dataset.stops,
        route_stops: dataset.route_stops,
        shapes: dataset.shapes,
        schedules,
        trip_patterns: dataset.trip_patterns,
        stop_remap: dataset.stop_remap,
        catalog_body: catalog.body.to_vec(),
        catalog_etag: catalog.etag,
    }
}

#[cfg(test)]
#[path = "tests/store.rs"]
mod store_tests;
