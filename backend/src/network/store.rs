use super::artifact::{NetworkBundle, ScheduledTripRecord};
use super::catalog::CatalogEncoder;
use super::chunks::{gc_stale_publications, gc_unreferenced_blobs};
use super::dataset::{NetworkDataset, attach_stop_routes, normalize_import_dataset};
use super::index::{NetworkIndex, NetworkRevision};
use super::nearby;
use super::publication::{
    PublicationDraft, commit_publication, load_current_publication, merge_publication_revisions,
    publication_manifest, retire_removed_sections,
};
use super::schedule::merge_schedules_on_import;
use crate::source::Source;
use crate::storage::store::Storage;
use crate::utils::clock::Clock;
use jiff::Timestamp;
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
    catalog_encoder: CatalogEncoder,
    import_lock: Arc<std::sync::Mutex<()>>,
    publication_uncertain: Arc<AtomicBool>,
}

impl Network {
    pub fn new(
        storage: Storage,
        index: NetworkIndex,
        clock: Clock,
        catalog_encoder: CatalogEncoder,
    ) -> anyhow::Result<Self> {
        let network = Self {
            clock,
            storage,
            index,
            catalog_encoder,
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
            Some(updated_at) => Ok(self.clock.now().duration_since(updated_at)
                > jiff::SignedDuration::try_from(refresh)?),
            None => Ok(self.index.get(source).is_none()),
        }
    }

    pub fn network_index(&self) -> NetworkIndex {
        self.index.clone()
    }

    pub fn publication_uncertain(&self) -> Arc<AtomicBool> {
        self.publication_uncertain.clone()
    }

    pub fn ensure_publication_certain(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.publication_uncertain.load(Ordering::Acquire),
            "network publication is uncertain; reopen storage before further imports or restores"
        );
        Ok(())
    }

    pub async fn persist(&self, dataset: NetworkDataset) -> anyhow::Result<()> {
        self.persist_revision(dataset, uuid::Uuid::now_v7(), None, |_| {})
            .await
    }

    pub async fn persist_revision(
        &self,
        dataset: NetworkDataset,
        revision_id: uuid::Uuid,
        imported_at: Option<Timestamp>,
        on_complete: impl FnOnce(Result<Timestamp, &anyhow::Error>) + Send + 'static,
    ) -> anyhow::Result<()> {
        self.ensure_publication_certain()?;
        let network = self.clone();
        let fence = self.publication_uncertain.clone();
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
        .await
        .inspect_err(|_| {
            fence.store(true, Ordering::Release);
        })?
    }

    fn restore_all(&self) -> anyhow::Result<()> {
        let root = self.storage.root();
        let Some(publication) = load_current_publication(root)? else {
            gc_stale_publications(root, None)?;
            gc_unreferenced_blobs(root, None)?;
            return Ok(());
        };
        let revisions =
            merge_publication_revisions(root, &publication, &self.index, self.catalog_encoder)?;
        let retired = publication.retired_index(root)?;
        self.index
            .publish_publication(&publication, revisions, retired);
        gc_stale_publications(root, Some(&publication.id))?;
        gc_unreferenced_blobs(root, Some(&publication.id))?;
        Ok(())
    }

    fn prepare_publication(
        &self,
        dataset: NetworkDataset,
        revision_id: uuid::Uuid,
        imported_at: Timestamp,
    ) -> anyhow::Result<PreparedPublication> {
        let source = dataset.source;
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
        let existing = match manifests.get(&source) {
            Some(manifest) => super::artifact::read_schedules(root, manifest)?,
            None => Vec::new(),
        };
        let schedules = merge_schedules_on_import(&existing, &dataset.scheduled_trips, imported_at);

        let mut normalized = normalize_import_dataset(dataset)?;
        let mut stops_by_source = HashMap::new();
        let mut old_nearby = HashMap::new();
        stops_by_source.insert(source, std::mem::take(&mut normalized.stops));
        for (&candidate, manifest) in &manifests {
            if candidate == source {
                continue;
            }
            let mut stops = super::artifact::read_stops(root, manifest)?;
            let route_stops = super::artifact::read_route_stops(root, manifest)?;
            attach_stop_routes(&mut stops, &route_stops);
            old_nearby.insert(
                candidate,
                stops
                    .iter()
                    .map(|stop| stop.nearby_stops.clone())
                    .collect::<Vec<_>>(),
            );
            stops_by_source.insert(candidate, stops);
        }
        nearby::attach_nearby_stops(&mut stops_by_source);
        normalized.stops = stops_by_source
            .remove(&source)
            .expect("importing source stops");
        let catalog = (self.catalog_encoder)(source, &normalized.routes, &normalized.stops)?;
        let imported = build_bundle(normalized, schedules, catalog, revision_id, imported_at);

        let (mut retired, previous_retired_stop_chunks) = match &current {
            Some(publication) => (
                publication.retired_index(root)?,
                publication.retired_stop_chunks.clone(),
            ),
            None => (super::retired::RetiredNetworkIndex::default(), Vec::new()),
        };
        let mut retired_stops_changed = false;
        if let Some(previous) = manifests.remove(&source) {
            let routes = super::artifact::read_routes(root, &previous)?;
            let stops = super::artifact::read_stops(root, &previous)?;
            let (updated, stops_changed) =
                retire_removed_sections(retired, source, &routes, &stops, &imported);
            retired = updated;
            retired_stops_changed = stops_changed;
        }
        let mut revisions = Vec::new();
        for (affected, stops) in stops_by_source {
            let unchanged = old_nearby.get(&affected).is_some_and(|prior| {
                prior.len() == stops.len()
                    && prior
                        .iter()
                        .zip(&stops)
                        .all(|(old, stop)| old == &stop.nearby_stops)
            });
            if unchanged {
                continue;
            }
            let manifest = manifests.get_mut(&affected).expect("source manifest");
            let routes = super::artifact::read_routes(root, manifest)?;
            let catalog = (self.catalog_encoder)(affected, &routes, &stops)?;
            manifest.stops = super::artifact::write_stops(root, affected, &stops)?;
            let revision = self
                .index
                .get(affected)
                .ok_or_else(|| anyhow::anyhow!("missing source revision for {affected}"))?;
            revisions.push(revision.with_stops(stops, catalog));
        }
        let sources = HashMap::from([(source, imported)]);
        Ok(PreparedPublication {
            draft: PublicationDraft::new(
                imported_at,
                sources,
                retired,
                retired_stops_changed,
                previous_retired_stop_chunks,
            )
            .with_reused(manifests),
            revisions,
        })
    }
}

fn build_bundle(
    dataset: NetworkDataset,
    schedules: Vec<ScheduledTripRecord>,
    catalog: super::catalog::CatalogResponse,
    revision_id: uuid::Uuid,
    updated_at: Timestamp,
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
        catalog,
    }
}

#[cfg(test)]
#[path = "tests/store.rs"]
mod store_tests;
