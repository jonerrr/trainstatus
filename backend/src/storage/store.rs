use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, bail};

use super::format::{LOCK_FILE_NAME, TEMP_FILE_SUFFIX};
use super::sync::{create_dir_durable, replace_file};
use uuid::Uuid;

/// Process-wide storage root. Holds an exclusive lock for the root directory lifetime.
#[derive(Clone)]
pub struct Storage {
    root: Arc<PathBuf>,
    _lock: Arc<File>,
}

impl Storage {
    /// Open or create `path`, acquire an exclusive root lock, and return a cloneable handle.
    pub fn open(path: impl AsRef<Path>) -> anyhow::Result<Self> {
        let storage = Self::lock(path.as_ref())?;
        cleanup_abandoned_publications(storage.root())?;
        Ok(storage)
    }

    /// Validate both locked roots before sweeping files or opening any day for export.
    pub fn open_archive(&self, path: &Path) -> anyhow::Result<Self> {
        let archive = Self::lock(path)?;
        let local = self.root().join("operations/archive-id");
        let remote = path.join("native/archive-id");
        if remote.try_exists()? {
            anyhow::ensure!(
                local.try_exists()? && read_id(&local)? == read_id(&remote)?,
                "cold archive {} belongs to a different data root",
                path.display()
            );
        } else {
            // A crash during first pairing can leave just the directory and a temporary ID.
            for entry in fs::read_dir(path)? {
                let entry = entry?;
                if entry.file_name() == LOCK_FILE_NAME {
                    continue;
                }
                anyhow::ensure!(
                    entry.file_name() == "native" && entry.file_type()?.is_dir(),
                    "refusing to claim nonempty archive {}",
                    path.display()
                );
                for child in fs::read_dir(entry.path())? {
                    let child = child?;
                    anyhow::ensure!(
                        child.file_type()?.is_file()
                            && child
                                .file_name()
                                .to_str()
                                .is_some_and(|name| name.starts_with(".archive-id.")
                                    && recognized_temporary(name)),
                        "refusing to claim unpaired cold history in {}",
                        path.display()
                    );
                }
            }
            let id = if local.try_exists()? {
                read_id(&local)?
            } else {
                let id = Uuid::now_v7();
                replace_file(&local, |file| writeln!(file, "{id}"))?;
                id
            };
            replace_file(&remote, |file| writeln!(file, "{id}"))?;
        }
        cleanup_abandoned_publications(path)?;
        Ok(archive)
    }

    fn lock(path: &Path) -> anyhow::Result<Self> {
        let root = path.to_path_buf();
        create_dir_durable(&root)
            .with_context(|| format!("create storage root {}", root.display()))?;

        let lock_path = root.join(LOCK_FILE_NAME);
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .with_context(|| format!("open storage lock {}", lock_path.display()))?;

        match lock.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                bail!(
                    "storage root {} is already locked by another process",
                    root.display()
                );
            }
            Err(std::fs::TryLockError::Error(err)) => {
                return Err(err).with_context(|| format!("lock storage root {}", root.display()));
            }
        }

        Ok(Self {
            root: Arc::new(root),
            _lock: Arc::new(lock),
        })
    }

    pub fn root(&self) -> &Path {
        self.root.as_ref()
    }

    /// Return `root/{owner}`, creating the owner directory durably if missing.
    pub fn directory(&self, owner: &str) -> anyhow::Result<PathBuf> {
        validate_owner(owner)?;
        let dir = self.root.join(owner);
        create_dir_durable(&dir)
            .with_context(|| format!("create owner directory {}", dir.display()))?;
        Ok(dir)
    }
}

fn read_id(path: &Path) -> anyhow::Result<Uuid> {
    Uuid::parse_str(fs::read_to_string(path)?.trim())
        .with_context(|| format!("invalid archive identity {}", path.display()))
}

// Only the application's owner trees and the filenames its publishers generate are eligible.
fn cleanup_abandoned_publications(root: &Path) -> anyhow::Result<()> {
    for owner in ["network", "operations", "alerts", "trajectory", "native"] {
        let path = root.join(owner);
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_dir() => sweep_directory(&path)?,
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).with_context(|| format!("inspect {}", path.display())),
        }
    }
    Ok(())
}

fn sweep_directory(directory: &Path) -> anyhow::Result<()> {
    let mut removed = false;
    let result = (|| -> anyhow::Result<()> {
        for entry in fs::read_dir(directory)
            .with_context(|| format!("read storage directory {}", directory.display()))?
        {
            let entry = entry?;
            let kind = entry.file_type()?;
            let path = entry.path();
            if kind.is_dir() {
                sweep_directory(&path)?;
            } else if kind.is_file() && entry.file_name().to_str().is_some_and(recognized_temporary)
            {
                fs::remove_file(&path)
                    .with_context(|| format!("remove abandoned publication {}", path.display()))?;
                removed = true;
            }
        }
        Ok(())
    })();
    if removed {
        File::open(directory)
            .and_then(|dir| dir.sync_all())
            .with_context(|| format!("sync storage directory {}", directory.display()))?;
    }
    result
}

fn recognized_temporary(name: &str) -> bool {
    let Some(stem) = name
        .strip_prefix('.')
        .and_then(|n| n.strip_suffix(TEMP_FILE_SUFFIX))
    else {
        return false;
    };
    let Some((target, unique)) = stem.rsplit_once('.') else {
        return false;
    };
    if target.is_empty() {
        return false;
    }
    let Some((pid, sequence)) = unique.split_once('-') else {
        return false;
    };
    decimal(pid) && decimal(sequence)
}

fn decimal(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit())
}

fn validate_owner(owner: &str) -> anyhow::Result<()> {
    if owner.is_empty() {
        bail!("storage owner name must not be empty");
    }
    if owner == "." || owner == ".." {
        bail!("storage owner name must not be . or ..");
    }
    if owner.contains('/') || owner.contains('\\') {
        bail!("storage owner name must not contain path separators");
    }
    if owner.contains('\0') {
        bail!("storage owner name must not contain NUL");
    }
    if owner == LOCK_FILE_NAME {
        bail!("storage owner name must not be the root lock file");
    }
    Ok(())
}
