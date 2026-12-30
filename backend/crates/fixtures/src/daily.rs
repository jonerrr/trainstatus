use std::{
    collections::BTreeSet,
    fs::{self, File},
    io,
    path::{Path, PathBuf},
};

use super::Staging;
use anyhow::{Context, Result, ensure};
use jiff::{civil::Date, tz::TimeZone};

use backend::{
    recording::{
        coverage::{Coverage, MAX_GAP},
        format::SPOOL_VERSION_DIR,
        spool,
    },
    source::Source,
};

pub fn export_day(root: &Path, date: Date, output: &Path) -> Result<()> {
    ensure!(
        root.join(SPOOL_VERSION_DIR).is_dir(),
        "recording spool ({SPOOL_VERSION_DIR}) is missing"
    );
    let from = TimeZone::UTC.to_timestamp(date.at(0, 0, 0, 0))?;
    let to = TimeZone::UTC.to_timestamp(
        date.tomorrow()
            .context("capture date has no following day")?
            .at(0, 0, 0, 0),
    )?;
    let stage = Staging::new(output)?;
    let mut found = false;
    for source in Source::ALL {
        let relative = Path::new(SPOOL_VERSION_DIR).join(source.as_str());
        let mut coverage = Coverage::default();
        let mut static_ids = BTreeSet::new();
        let mut payload_ids = BTreeSet::new();
        for segment in spool::sealed_segments_in_range(root, source, Some(from), Some(to))? {
            if segment.first_at < to && segment.last_at >= from {
                let file = segment
                    .path
                    .file_name()
                    .context("missing segment filename")?;
                stage_file(
                    &stage.path,
                    &segment.path,
                    &relative.join("segments").join(file),
                )?;
                let verified = spool::verify_segment(&segment.path)?;
                coverage.extend(verified.coverage);
                static_ids.extend(verified.static_ids);
                payload_ids.extend(verified.payload_ids);
                found = true;
            }
        }
        if !coverage
            .spans
            .iter()
            .any(|(a, b)| *a <= from + MAX_GAP && *b >= to - MAX_GAP)
        {
            eprintln!(
                "warning: {source} incomplete realtime coverage for {date}: {}",
                coverage.report()
            );
        }
        for id in static_ids {
            spool::verify_blob_checksum(root, source, "static", &id)?;
            let file = relative.join("static").join(format!("{id}.cbor.zst"));
            stage_file(&stage.path, &root.join(&file), &file)?;
        }
        for id in payload_ids {
            spool::verify_blob_checksum(root, source, "payloads", &id)?;
            let file = relative.join("payloads").join(format!("{id}.cbor.zst"));
            stage_file(&stage.path, &root.join(&file), &file)?;
        }
    }
    ensure!(found, "no sealed segments overlap {date}");
    stage.install()
}

pub fn restore_days(inputs: &[PathBuf], output: &Path) -> Result<()> {
    ensure!(!inputs.is_empty(), "provide at least one daily spool");
    let stage = Staging::new(output)?;
    for input in inputs {
        let version = input.join(SPOOL_VERSION_DIR);
        ensure!(
            fs::symlink_metadata(&version).is_ok_and(|metadata| metadata.is_dir()),
            "{} has no {SPOOL_VERSION_DIR} spool directory",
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
                        && matches!(kind.to_str(), Some("segments" | "static" | "payloads")),
                    "invalid spool directory {}",
                    group.path().display()
                );
                for file in fs::read_dir(group.path())? {
                    let file = file?;
                    let name = file.file_name();
                    if kind == "segments" && name.to_string_lossy().ends_with(".cbor.index") {
                        continue;
                    }
                    let stem = name
                        .to_str()
                        .and_then(|name| name.strip_suffix(".cbor.zst"));
                    ensure!(
                        file.file_type()?.is_file()
                            && stem.is_some_and(|stem| kind == "segments"
                                || spool::valid_digest(stem)),
                        "invalid spool file {}",
                        file.path().display()
                    );
                    let path = file.path();
                    stage_file(&stage.path, &path, path.strip_prefix(input)?)?;
                }
            }
        }
    }
    let mut segments = 0;
    for source in Source::ALL {
        segments += spool::inspect(&stage.path, source, true)?.segments;
    }
    ensure!(segments > 0, "no sealed segments in the daily spools");
    stage.install()
}

fn stage_file(stage: &Path, input: &Path, relative: &Path) -> Result<()> {
    let target = stage.join(relative);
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
