use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, Ordering},
    },
};

use anyhow::{Context, ensure};

use crate::geometry::Geom;
use crate::source::Source;
use crate::storage::{
    blocks::{BlockStore, RecordRef},
    codec,
    content::ContentId,
    store::Storage,
};

type Index = BTreeMap<ContentId, RecordRef>;

pub fn shape_dir(root: &Path, source: Source) -> PathBuf {
    root.join("network").join("shapes").join(source.as_str())
}

/// Catalogs, retired shapes and accepted runs share immutable geometry identities.
#[derive(Clone, Debug)]
pub struct ShapeAssets {
    primary: Arc<Packs>,
    fallback: Option<Arc<Packs>>,
}

struct Packs {
    blocks: BlockStore,
    write_lock: Mutex<()>,
    index: RwLock<Index>,
    index_uncertain: AtomicBool,
}

impl std::fmt::Debug for Packs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Packs").field(&self.blocks.root()).finish()
    }
}

impl Packs {
    fn open(dir: &Path) -> anyhow::Result<Self> {
        let blocks = BlockStore::open(dir)?;
        let path = dir.join("index.trst");
        if !path.try_exists()? {
            for entry in std::fs::read_dir(dir)? {
                let path = entry?.path();
                let ext = path.extension().and_then(|ext| ext.to_str());
                ensure!(
                    !matches!(ext, Some("trsb" | "trst")),
                    "missing shape index in {}",
                    dir.display()
                );
            }
            codec::write_atomic(&path, &Index::new())?;
        }
        let index: Index = codec::read(&path)?;
        let live: HashSet<ContentId> = index.values().map(|r| r.block).collect();
        blocks.collect_garbage(&live)?;
        Ok(Self {
            blocks,
            write_lock: Mutex::new(()),
            index: RwLock::new(index),
            index_uncertain: AtomicBool::new(false),
        })
    }

    fn append(&self, mut records: BTreeMap<ContentId, Vec<u8>>) -> anyhow::Result<()> {
        if records.is_empty() {
            return Ok(());
        }
        let _guard = self.write_lock.lock().unwrap();
        let index_path = self.blocks.root().join("index.trst");
        if self.index_uncertain.load(Ordering::Acquire) {
            // A prior rename may have succeeded before fsync_parent failed; reload disk state
            // before merging so we never overwrite previously committed shape entries.
            let disk_index: Index = codec::read(&index_path)?;
            crate::storage::sync::fsync_file(&index_path)?;
            crate::storage::sync::fsync_parent(&index_path)?;
            *self.index.write().unwrap() = disk_index;
            self.index_uncertain.store(false, Ordering::Release);
        }
        let mut index = self.index.read().unwrap().clone();
        records.retain(|id, _| !index.contains_key(id));
        if records.is_empty() {
            return Ok(());
        }
        let (ids, bytes): (Vec<_>, Vec<_>) = records.into_iter().unzip();
        let locations = self.blocks.write_raw(bytes)?;
        index.extend(ids.into_iter().zip(locations));
        if let Err(error) = codec::write_atomic(&index_path, &index) {
            self.index_uncertain.store(true, Ordering::Release);
            return Err(error);
        }
        *self.index.write().unwrap() = index;
        Ok(())
    }

    fn read(&self, id: ContentId) -> anyhow::Result<Option<Vec<u8>>> {
        let Some(location) = self.index.read().unwrap().get(&id).cloned() else {
            return Ok(None);
        };
        read_verified(&self.blocks, id, &location).map(Some)
    }
}

fn read_verified(
    blocks: &BlockStore,
    id: ContentId,
    location: &RecordRef,
) -> anyhow::Result<Vec<u8>> {
    let bytes = blocks.read_raw(location)?;
    ensure!(
        ContentId::hash(&bytes) == id,
        "shape asset identity mismatch: {id}"
    );
    Ok(bytes)
}

impl ShapeAssets {
    pub fn open(storage: &Storage, source: Source) -> anyhow::Result<Self> {
        Self::open_root(storage.root(), source)
    }

    pub fn open_root(root: &Path, source: Source) -> anyhow::Result<Self> {
        Self::open_dir(&shape_dir(root, source))
    }

    pub fn open_dir(directory: &Path) -> anyhow::Result<Self> {
        Ok(Self {
            primary: Arc::new(Packs::open(directory)?),
            fallback: None,
        })
    }

    pub fn primary_root(&self) -> &Path {
        self.primary.blocks.root()
    }

    pub fn with_fallback(mut self, fallback: ShapeAssets) -> Self {
        self.fallback = Some(fallback.primary);
        self
    }

    pub fn copy_to(&self, ids: &BTreeSet<ContentId>, dest: &ShapeAssets) -> anyhow::Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let mut pending = BTreeMap::new();
        {
            let index = dest.primary.index.read().unwrap();
            for &id in ids {
                if !index.contains_key(&id) {
                    pending.insert(id, self.encoded(id)?);
                }
            }
        }
        dest.primary.append(pending)?;
        let dir = dest.primary.blocks.root();
        let index: Index = codec::read(&dir.join("index.trst"))?;
        let mut verify: Vec<_> = ids
            .iter()
            .map(|&id| {
                let location = index
                    .get(&id)
                    .cloned()
                    .with_context(|| format!("missing exported shape {id}"))?;
                Ok((location, id))
            })
            .collect::<anyhow::Result<_>>()?;
        verify.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        let blocks = BlockStore::open(dir)?;
        for (location, id) in verify {
            read_verified(&blocks, id, &location)?;
        }
        Ok(())
    }

    pub fn put_all<'a>(
        &self,
        geometries: impl IntoIterator<Item = &'a Geom>,
    ) -> anyhow::Result<Vec<ContentId>> {
        let mut compressor = zstd::bulk::Compressor::new(3)?;
        let mut encoded = Vec::new();
        let mut ids = Vec::new();
        for geometry in geometries {
            let bytes = codec::encode_with_compressor(geometry, &mut compressor)?;
            let id = ContentId::hash(&bytes);
            ids.push(id);
            encoded.push((id, bytes));
        }
        let pending: BTreeMap<ContentId, Vec<u8>> = {
            let index = self.primary.index.read().unwrap();
            encoded
                .into_iter()
                .filter(|(id, _)| !index.contains_key(id))
                .collect()
        };
        self.primary.append(pending)?;
        Ok(ids)
    }

    pub fn put(&self, geometry: &Geom) -> anyhow::Result<ContentId> {
        Ok(self.put_all([geometry])?[0])
    }

    fn encoded(&self, id: ContentId) -> anyhow::Result<Vec<u8>> {
        if let Some(bytes) = self.primary.read(id)? {
            return Ok(bytes);
        }
        if let Some(cold) = &self.fallback
            && let Some(bytes) = cold.read(id)?
        {
            return Ok(bytes);
        }
        anyhow::bail!("missing shape asset {id}")
    }

    pub fn get(&self, id: ContentId) -> anyhow::Result<Geom> {
        Ok(self.get_weighted(id)?.0)
    }

    pub fn get_weighted(&self, id: ContentId) -> anyhow::Result<(Geom, usize)> {
        let geom: Geom = codec::decode_file_bytes(&self.encoded(id)?)?;
        let weight = geom.allocated_bytes().saturating_add(256);
        Ok((geom, weight))
    }
}
