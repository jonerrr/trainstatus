use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, RwLock},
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
        })
    }

    fn append(&self, mut records: BTreeMap<ContentId, Vec<u8>>) -> anyhow::Result<()> {
        if records.is_empty() {
            return Ok(());
        }
        let _guard = self.write_lock.lock().unwrap();
        let mut index = self.index.read().unwrap().clone();
        records.retain(|id, _| !index.contains_key(id));
        if records.is_empty() {
            return Ok(());
        }
        let (ids, bytes): (Vec<_>, Vec<_>) = records.into_iter().unzip();
        let locations = self.blocks.write_raw(bytes)?;
        index.extend(ids.into_iter().zip(locations));
        codec::write_atomic(&self.blocks.root().join("index.trst"), &index)?;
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
        for &id in ids {
            if !dest.primary.index.read().unwrap().contains_key(&id) {
                pending.insert(id, self.encoded(id)?);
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
        let mut ids = Vec::new();
        let mut pending = BTreeMap::new();
        for geometry in geometries {
            let bytes = codec::encode_to_file_bytes(geometry)?;
            let id = ContentId::hash(&bytes);
            ids.push(id);
            if !self.primary.index.read().unwrap().contains_key(&id) {
                pending.insert(id, bytes);
            }
        }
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
