use super::artifact::{NetworkBundle, NetworkManifest, revision_from_bundle, write_source_blobs};
use super::chunks::{
    flatten_retired_stops, gc_unreferenced_blobs, unflatten_retired_stops, write_retired_stops,
};
use super::index::{NetworkIndex, NetworkRevision};
use super::retired::{RetiredNetworkIndex, RetiredRoute, RetiredStop};
use super::types::stop::Stop;
use crate::source::Source;
use crate::storage::format::NETWORK_SCHEMA_VERSION;
use crate::storage::store::Storage;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use tracing::warn;

pub const CURRENT_POINTER_FILE: &str = "network/current.trst";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NetworkPublication {
    pub schema_version: u32,
    pub id: String,
    pub published_at: Timestamp,
    pub sources: HashMap<Source, NetworkManifest>,
    pub retired_routes: HashMap<Source, HashMap<String, RetiredRoute>>,
    pub retired_stop_chunks: Vec<String>,
}

impl NetworkPublication {
    pub fn retired_index(&self, storage_root: &Path) -> anyhow::Result<RetiredNetworkIndex> {
        let stop_records =
            super::chunks::read_retired_stops(storage_root, &self.retired_stop_chunks)?;
        Ok(RetiredNetworkIndex {
            routes: self.retired_routes.clone(),
            stops: unflatten_retired_stops(stop_records),
        })
    }
}

pub struct PublicationDraft {
    pub id: String,
    pub published_at: Timestamp,
    pub sources: HashMap<Source, NetworkBundle>,
    pub retired: RetiredNetworkIndex,
    pub retired_stops_changed: bool,
    pub previous_retired_stop_chunks: Vec<String>,
    pub reused: HashMap<Source, NetworkManifest>,
}

impl PublicationDraft {
    pub fn new(
        published_at: Timestamp,
        sources: HashMap<Source, NetworkBundle>,
        retired: RetiredNetworkIndex,
        retired_stops_changed: bool,
        previous_retired_stop_chunks: Vec<String>,
    ) -> Self {
        Self {
            id: uuid::Uuid::now_v7().to_string(),
            published_at,
            sources,
            retired,
            retired_stops_changed,
            previous_retired_stop_chunks,
            reused: HashMap::new(),
        }
    }

    pub fn with_reused(mut self, reused: HashMap<Source, NetworkManifest>) -> Self {
        self.reused = reused;
        self
    }
}

pub fn load_current_publication(root: &Path) -> anyhow::Result<Option<NetworkPublication>> {
    let path = root.join(CURRENT_POINTER_FILE);
    if !path.is_file() {
        return Ok(None);
    }
    let publication: NetworkPublication = crate::storage::codec::read(&path)?;
    anyhow::ensure!(
        publication.schema_version == NETWORK_SCHEMA_VERSION,
        "unsupported network publication schema version {} (expected {NETWORK_SCHEMA_VERSION})",
        publication.schema_version
    );
    for (source, manifest) in &publication.sources {
        anyhow::ensure!(
            manifest.source == *source,
            "network manifest source mismatch for {source}"
        );
    }
    Ok(Some(publication))
}

pub fn commit_publication(
    storage: &Storage,
    draft: PublicationDraft,
    index: &NetworkIndex,
    publication_uncertain: &AtomicBool,
) -> anyhow::Result<(
    NetworkPublication,
    Vec<NetworkRevision>,
    RetiredNetworkIndex,
)> {
    // Construct revisions from durable assets before exposing the publication.
    storage.directory("network")?;
    let storage_root = storage.root();
    let mut manifests = draft.reused;
    let mut revisions = Vec::with_capacity(draft.sources.len());
    for (source, bundle) in draft.sources {
        let shape_assets = index.shape_assets(storage_root, source)?;
        let (manifest, shape_ids) = write_source_blobs(storage_root, &bundle, &shape_assets)?;
        manifests.insert(source, manifest);
        revisions.push(revision_from_bundle(
            bundle,
            shape_assets,
            shape_ids,
            index.shape_cache(source),
        )?);
    }
    let retired = draft.retired;
    let retired_stop_chunks = if draft.retired_stops_changed {
        write_retired_stops(storage_root, &flatten_retired_stops(&retired.stops))?
    } else {
        draft.previous_retired_stop_chunks
    };
    let publication = NetworkPublication {
        schema_version: NETWORK_SCHEMA_VERSION,
        id: draft.id,
        published_at: draft.published_at,
        sources: manifests,
        retired_routes: retired.routes.clone(),
        retired_stop_chunks,
    };
    if let Err(err) =
        crate::storage::codec::write_atomic(&storage_root.join(CURRENT_POINTER_FILE), &publication)
    {
        publication_uncertain.store(true, Ordering::Release);
        return Err(err);
    }
    if let Err(err) = gc_unreferenced_blobs(storage_root, Some(&publication)) {
        warn!(
            error = %err,
            publication_id = %publication.id,
            "unreferenced blob GC failed after publication install"
        );
    }
    Ok((publication, revisions, retired))
}

pub fn retire_removed_sections(
    mut retired: RetiredNetworkIndex,
    source: Source,
    previous_routes: &[super::types::route::Route],
    previous_stops: &[Stop],
    current: &NetworkBundle,
) -> (RetiredNetworkIndex, bool) {
    let mut stops_changed = false;
    let new_routes: HashSet<_> = current
        .routes
        .iter()
        .map(|route| route.id.to_uppercase())
        .collect();
    for route in previous_routes {
        let id = route.id.to_uppercase();
        if new_routes.contains(&id) {
            continue;
        }
        retired.routes.entry(source).or_default().insert(
            id,
            RetiredRoute {
                color: crate::utils::color::normalize_hex_color(&route.color),
            },
        );
    }

    let new_stops: HashSet<_> = current
        .stops
        .iter()
        .map(|stop| stop.id.to_uppercase())
        .collect();
    for stop in previous_stops {
        let id = stop.id.to_uppercase();
        if new_stops.contains(&id) {
            continue;
        }
        let retired_stop = RetiredStop {
            data: stop.data.clone(),
            geom: stop.geom.clone(),
        };
        retired
            .stops
            .entry(source)
            .or_default()
            .insert(id, retired_stop);
        stops_changed = true;
    }

    if let Some(routes) = retired.routes.get_mut(&source) {
        for route in &current.routes {
            routes.remove(&route.id.to_uppercase());
        }
    }
    if let Some(stops) = retired.stops.get_mut(&source) {
        for stop in &current.stops {
            if stops.remove(&stop.id.to_uppercase()).is_some() {
                stops_changed = true;
            }
        }
    }

    (retired, stops_changed)
}

pub fn merge_publication_revisions(
    root: &Path,
    publication: &NetworkPublication,
    index: &NetworkIndex,
    catalog_encoder: super::catalog::CatalogEncoder,
) -> anyhow::Result<Vec<NetworkRevision>> {
    publication
        .sources
        .iter()
        .map(|(source, manifest)| {
            super::artifact::revision_from_manifest(
                root,
                manifest,
                index.shape_assets(root, *source)?,
                index.shape_cache(*source),
                catalog_encoder,
            )
        })
        .collect()
}
