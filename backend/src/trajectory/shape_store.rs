use std::collections::{BTreeMap, HashSet};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::types::{HotSnapshot, TrajectoryShape};
use crate::source::Source;
use crate::storage::{codec, content::ContentId, sync::fsync_parent};

fn shape_path(root: &Path, source: Source, key: ContentId) -> PathBuf {
    root.join(source.as_str()).join(key.to_hex())
}

/// Save every referenced shape before a cacheable historical response can leave the process.
pub fn retain(root: &Path, source: Source, snapshot: &HotSnapshot) -> anyhow::Result<()> {
    let mut seen = HashSet::new();
    let mut published = None;
    for trip in &snapshot.trips {
        let shape = &trip.trajectory.shape;
        if seen.insert(&shape.key) {
            let path = shape_path(root, source, ContentId::parse_hex(&shape.key)?);
            if !path.try_exists()? {
                codec::write_atomic(&path, shape.as_ref())?;
                published = Some(path);
            }
        }
    }
    // A previous write may have renamed a file before failing to sync its directory.
    if let Some(path) = published {
        fsync_parent(&path)?;
    }
    Ok(())
}

pub fn load(
    root: &Path,
    source: Source,
    keys: Vec<String>,
) -> anyhow::Result<BTreeMap<String, Arc<TrajectoryShape>>> {
    let mut found = BTreeMap::new();
    for key in keys {
        let Ok(id) = ContentId::parse_hex(&key) else {
            continue;
        };
        match codec::read::<TrajectoryShape>(&shape_path(root, source, id)) {
            Ok(shape) => {
                anyhow::ensure!(shape.key == key, "stored trajectory shape key mismatch");
                found.insert(key, Arc::new(shape));
            }
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|error| error.kind() == ErrorKind::NotFound) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(found)
}
