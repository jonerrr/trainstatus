use std::{
    collections::BTreeSet,
    fs::{self, File},
    io,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use chrono::{NaiveDate, NaiveTime};
use uuid::Uuid;

use super::recording::spool;
use crate::source::Source;

pub fn export_day(root: &Path, date: NaiveDate, output: &Path) -> Result<()> {
    ensure!(root.join("v1").is_dir(), "recording spool is missing");
    let from = date.and_time(NaiveTime::MIN).and_utc();
    let to = date
        .succ_opt()
        .context("capture date has no following day")?
        .and_time(NaiveTime::MIN)
        .and_utc();
    let stage = Staging::new(output)?;
    let mut found = false;
    for source in Source::ALL {
        let relative = Path::new("v1").join(source.as_str());
        let mut static_ids = BTreeSet::new();
        for segment in spool::scan_segments(root, source)? {
            if segment.first_at < to && segment.last_at >= from {
                let file = segment
                    .path
                    .file_name()
                    .context("missing segment filename")?;
                stage.add(&segment.path, &relative.join("segments").join(file))?;
                static_ids.extend(segment.static_ids);
                found = true;
            }
        }
        for id in static_ids {
            spool::load_static(root, source, &id)?;
            let file = relative.join("static").join(format!("{id}.cbor.zst"));
            stage.add(&root.join(&file), &file)?;
        }
    }
    ensure!(found, "no sealed segments overlap {date}");
    stage.install(output)
}

pub fn restore_days(inputs: &[PathBuf], output: &Path) -> Result<()> {
    ensure!(!inputs.is_empty(), "provide at least one daily spool");
    let stage = Staging::new(output)?;
    for input in inputs {
        let version = input.join("v1");
        ensure!(
            fs::symlink_metadata(&version).is_ok_and(|metadata| metadata.is_dir()),
            "{} has no v1 spool directory",
            input.display()
        );
        for source in fs::read_dir(&version)? {
            let source = source?;
            let name = source.file_name();
            ensure!(
                source.file_type()?.is_dir()
                    && name
                        .to_str()
                        .is_some_and(|name| name.parse::<Source>().is_ok()),
                "invalid spool source {}",
                source.path().display()
            );
            for group in fs::read_dir(source.path())? {
                let group = group?;
                let kind = group.file_name();
                ensure!(
                    group.file_type()?.is_dir()
                        && matches!(kind.to_str(), Some("segments" | "static")),
                    "invalid spool directory {}",
                    group.path().display()
                );
                for file in fs::read_dir(group.path())? {
                    let file = file?;
                    let name = file.file_name();
                    let stem = name
                        .to_str()
                        .and_then(|name| name.strip_suffix(".cbor.zst"));
                    ensure!(
                        file.file_type()?.is_file()
                            && stem.is_some_and(|stem| kind == "segments" || spool::valid_digest(stem)),
                        "invalid spool file {}",
                        file.path().display()
                    );
                    let path = file.path();
                    stage.add(&path, path.strip_prefix(input)?)?;
                }
            }
        }
    }
    let mut segments = 0;
    for source in Source::ALL {
        segments += spool::inspect(&stage.0, source)?.segments;
    }
    ensure!(segments > 0, "no sealed segments in the daily spools");
    stage.install(output)
}

struct Staging(PathBuf);

impl Staging {
    fn new(output: &Path) -> Result<Self> {
        ensure!(
            !output.try_exists()?,
            "{} must be a new path",
            output.display()
        );
        let parent = output
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let path = parent.join(format!(".trainstatus-spool-{}", Uuid::new_v4()));
        fs::create_dir(&path).with_context(|| format!("create {}", path.display()))?;
        Ok(Self(path))
    }

    fn add(&self, input: &Path, relative: &Path) -> Result<()> {
        let target = self.0.join(relative);
        fs::create_dir_all(target.parent().expect("spool file has a parent"))?;
        match fs::hard_link(input, &target) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::CrossesDevices => {
                fs::copy(input, &target)?;
                Ok(())
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                let hash = |path: &Path| -> io::Result<_> {
                    Ok(blake3::Hasher::new()
                        .update_reader(File::open(path)?)?
                        .finalize())
                };
                ensure!(
                    hash(input)? == hash(&target)?,
                    "conflicting spool file {}",
                    relative.display()
                );
                Ok(())
            }
            Err(error) => Err(error).with_context(|| format!("stage {}", input.display())),
        }
    }

    fn install(self, output: &Path) -> Result<()> {
        ensure!(
            !output.try_exists()?,
            "{} must be a new path",
            output.display()
        );
        fs::rename(&self.0, output).with_context(|| format!("install spool {}", output.display()))
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
