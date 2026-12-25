use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, ensure};

use crate::geometry::Geom;
use crate::source::Source;
use crate::storage::content::ContentId;
use crate::storage::store::Storage;

/// Immutable, source-scoped geometry assets shared by catalogs and accepted operations.
#[derive(Clone, Debug)]
pub struct ShapeAssets {
    directory: Arc<PathBuf>,
    fallback: Option<Arc<PathBuf>>,
}

impl ShapeAssets {
    pub fn open(storage: &Storage, source: Source) -> anyhow::Result<Self> {
        Self::open_root(storage.root(), source)
    }

    pub fn open_root(root: &Path, source: Source) -> anyhow::Result<Self> {
        let directory = root.join("network").join("shapes").join(source.as_str());
        crate::storage::sync::create_dir_durable(&directory)?;
        Ok(Self {
            directory: Arc::new(directory),
            fallback: None,
        })
    }

    pub fn with_fallback(mut self, directory: PathBuf) -> Self {
        self.fallback = Some(Arc::new(directory));
        self
    }

    pub fn copy_to(&self, id: ContentId, dest_dir: &Path) -> anyhow::Result<()> {
        let dest = dest_dir.join(format!("{id}.trst"));
        if !dest.try_exists()? {
            let path = self.resolve_path(id);
            let bytes = std::fs::read(&path)
                .with_context(|| format!("read shape asset {}", path.display()))?;
            ensure!(
                ContentId::hash(&bytes) == id,
                "shape asset identity mismatch: {}",
                path.display()
            );
            crate::storage::codec::write_encoded_atomic(&dest, &bytes)?;
        }
        ensure!(
            ContentId::hash(&std::fs::read(&dest)?) == id,
            "cold shape asset identity mismatch: {}",
            dest.display()
        );
        Ok(())
    }

    pub fn put(&self, geometry: &Geom) -> anyhow::Result<ContentId> {
        // The codec envelope includes the format epoch, making the identity versioned.
        let bytes = crate::storage::codec::encode_to_file_bytes(geometry)?;
        let id = ContentId::hash(&bytes);
        let path = self.directory.join(format!("{id}.trst"));
        if !path.is_file() {
            crate::storage::codec::write_encoded_atomic(&path, &bytes)?;
        }
        Ok(id)
    }

    pub fn get(&self, id: ContentId) -> anyhow::Result<Geom> {
        Ok(self.get_weighted(id)?.0)
    }

    pub fn get_weighted(&self, id: ContentId) -> anyhow::Result<(Geom, usize)> {
        let path = self.resolve_path(id);
        let max = 16u64 + crate::storage::format::MAX_CODEC_UNCOMPRESSED as u64 + 16 * 1024 * 1024;
        ensure!(
            std::fs::metadata(&path)?.len() <= max,
            "shape asset exceeds codec size bound"
        );
        let bytes =
            std::fs::read(&path).with_context(|| format!("read shape asset {}", path.display()))?;
        ensure!(
            ContentId::hash(&bytes) == id,
            "shape asset identity mismatch: {}",
            path.display()
        );
        let geom: Geom = crate::storage::codec::decode_file_bytes(&bytes)?;
        let weight = geom.allocated_bytes().saturating_add(256);
        Ok((geom, weight))
    }

    fn resolve_path(&self, id: ContentId) -> PathBuf {
        let name = format!("{id}.trst");
        let primary = self.directory.join(&name);
        if primary.is_file() {
            return primary;
        }
        if let Some(fallback) = &self.fallback {
            let cold = fallback.join(&name);
            if cold.is_file() {
                return cold;
            }
        }
        primary
    }
}
