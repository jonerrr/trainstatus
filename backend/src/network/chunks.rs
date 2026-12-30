use super::{
    artifact::{MANIFEST_NAME, NetworkManifest},
    publication::{NetworkPublication, PUBLICATION_MANIFEST, PUBLICATIONS_DIR},
    retired::RetiredStop,
    types::stop::StopData,
};
use crate::source::Source;
use crate::storage::format::MAX_CODEC_UNCOMPRESSED;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

/// Headroom below the storage codec bound so chunk encoding stays under limit after envelope growth.
pub const CHUNK_PAYLOAD_MAX: usize = MAX_CODEC_UNCOMPRESSED - (8 * 1024 * 1024);

pub const BLOBS_DIR: &str = "network/blobs";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetiredStopRecord {
    pub source: Source,
    pub id: String,
    pub stop: RetiredStop,
}

#[derive(Serialize)]
enum RetiredStopWireRef<'a> {
    MtaSubway(
        &'a str,
        &'a crate::geometry::Geom,
        &'a super::types::stop::MtaSubwayStopData,
    ),
    MtaBus(
        &'a str,
        &'a crate::geometry::Geom,
        &'a super::types::stop::MtaBusStopData,
    ),
    NjtBus(
        &'a str,
        &'a crate::geometry::Geom,
        &'a super::types::stop::NjtBusStopData,
    ),
}

#[derive(Deserialize)]
enum RetiredStopWire {
    MtaSubway(
        String,
        crate::geometry::Geom,
        super::types::stop::MtaSubwayStopData,
    ),
    MtaBus(
        String,
        crate::geometry::Geom,
        super::types::stop::MtaBusStopData,
    ),
    NjtBus(
        String,
        crate::geometry::Geom,
        super::types::stop::NjtBusStopData,
    ),
}

pub fn write_retired_stops(
    root: &Path,
    records: &[RetiredStopRecord],
) -> anyhow::Result<Vec<String>> {
    let wire = records
        .iter()
        .map(|record| {
            let id = record.id.as_str();
            let geom = &record.stop.geom;
            Ok(match (record.source, &record.stop.data) {
                (Source::MtaSubway, StopData::MtaSubway(data)) => {
                    RetiredStopWireRef::MtaSubway(id, geom, data)
                }
                (Source::MtaBus, StopData::MtaBus(data)) => {
                    RetiredStopWireRef::MtaBus(id, geom, data)
                }
                (Source::NjtBus, StopData::NjtBus(data)) => {
                    RetiredStopWireRef::NjtBus(id, geom, data)
                }
                _ => anyhow::bail!("retired stop source mismatch"),
            })
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    write_chunk_blobs(root, &wire, "retired_stops")
}

pub fn read_retired_stops(root: &Path, ids: &[String]) -> anyhow::Result<Vec<RetiredStopRecord>> {
    Ok(read_blob_union::<RetiredStopWire>(root, ids)?
        .into_iter()
        .map(|record| {
            let (source, id, geom, data) = match record {
                RetiredStopWire::MtaSubway(id, geom, data) => {
                    (Source::MtaSubway, id, geom, StopData::MtaSubway(data))
                }
                RetiredStopWire::MtaBus(id, geom, data) => {
                    (Source::MtaBus, id, geom, StopData::MtaBus(data))
                }
                RetiredStopWire::NjtBus(id, geom, data) => {
                    (Source::NjtBus, id, geom, StopData::NjtBus(data))
                }
            };
            RetiredStopRecord {
                source,
                id,
                stop: RetiredStop { geom, data },
            }
        })
        .collect())
}

pub fn blob_path(storage_root: &Path, blob_id: &str) -> PathBuf {
    storage_root.join(BLOBS_DIR).join(format!("{blob_id}.trst"))
}

pub fn write_immutable_blob<T: Serialize + ?Sized>(
    storage_root: &Path,
    value: &T,
) -> anyhow::Result<String> {
    let file_bytes = crate::storage::codec::encode_to_file_bytes(value)?;
    let blob_id = blake3::hash(&file_bytes).to_hex().to_string();
    let path = blob_path(storage_root, &blob_id);
    if path.is_file() {
        let mut existing = File::open(&path)?;
        let mut hash = blake3::Hasher::new();
        let mut buf = [0u8; 65_536];
        loop {
            let read = existing.read(&mut buf)?;
            if read == 0 {
                break;
            }
            hash.update(&buf[..read]);
        }
        anyhow::ensure!(
            hash.finalize().to_hex().as_str() == blob_id,
            "existing immutable blob {} is corrupt",
            path.display()
        );
        existing.sync_all()?;
        crate::storage::sync::fsync_parent(&path)?;
        return Ok(blob_id);
    }
    crate::storage::sync::create_dir_durable(&storage_root.join(BLOBS_DIR))
        .map_err(anyhow::Error::from)?;
    crate::storage::codec::write_encoded_atomic(&path, &file_bytes)?;
    Ok(blob_id)
}

pub fn read_blob<T: for<'de> Deserialize<'de>>(
    storage_root: &Path,
    blob_id: &str,
) -> anyhow::Result<T> {
    crate::storage::codec::read(&blob_path(storage_root, blob_id))
}

pub fn read_blob_union<T: for<'de> Deserialize<'de>>(
    storage_root: &Path,
    blob_ids: &[String],
) -> anyhow::Result<Vec<T>> {
    let mut items = Vec::new();
    for blob_id in blob_ids {
        let chunk: Vec<T> = read_blob(storage_root, blob_id)?;
        items.extend(chunk);
    }
    Ok(items)
}

/// Conservative CBOR `Vec` wrapper overhead when packing by summed element lengths.
const CBOR_VEC_OVERHEAD: usize = 9;

pub fn item_encoded_lengths<T: Serialize>(items: &[T], label: &str) -> anyhow::Result<Vec<usize>> {
    let mut item_lens = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let item_len = cbor_encoded_len(item)?;
        anyhow::ensure!(
            item_len <= CHUNK_PAYLOAD_MAX,
            "{label} item at index {index} encodes to {item_len} bytes, over chunk budget {CHUNK_PAYLOAD_MAX}"
        );
        item_lens.push(item_len);
    }
    Ok(item_lens)
}

pub fn chunk_ranges_for_codec(
    item_lens: &[usize],
    label: &str,
) -> anyhow::Result<Vec<(usize, usize)>> {
    if item_lens.is_empty() {
        return Ok(Vec::new());
    }
    let mut ranges = Vec::new();
    let mut start = 0;
    while start < item_lens.len() {
        let mut end = start;
        let mut estimate = CBOR_VEC_OVERHEAD;
        while end < item_lens.len() {
            let with_next = estimate.saturating_add(item_lens[end]);
            if with_next > CHUNK_PAYLOAD_MAX {
                break;
            }
            estimate = with_next;
            end += 1;
        }
        if end == start {
            anyhow::bail!("{label} item at index {start} cannot fit in one chunk");
        }
        ranges.push((start, end));
        start = end;
    }
    Ok(ranges)
}

struct CountingWriter(usize);

impl Write for CountingWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 += buf.len();
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn cbor_encoded_len<T: Serialize + ?Sized>(value: &T) -> anyhow::Result<usize> {
    let mut counter = CountingWriter(0);
    ciborium::ser::into_writer(value, &mut counter)?;
    Ok(counter.0)
}

pub fn write_chunk_blobs<T: Serialize>(
    storage_root: &Path,
    items: &[T],
    label: &str,
) -> anyhow::Result<Vec<String>> {
    let item_lens = item_encoded_lengths(items, label)?;
    let ranges = chunk_ranges_for_codec(&item_lens, label)?;
    let mut blob_ids = Vec::with_capacity(ranges.len());
    for (start, end) in ranges {
        blob_ids.push(write_immutable_blob(storage_root, &items[start..end])?);
    }
    Ok(blob_ids)
}

pub fn flatten_retired_stops(
    stops: &HashMap<Source, HashMap<String, RetiredStop>>,
) -> Vec<RetiredStopRecord> {
    let mut records = Vec::new();
    let mut sources: Vec<_> = stops.keys().copied().collect();
    sources.sort_by_key(|source| source.as_str());
    for source in sources {
        let Some(by_id) = stops.get(&source) else {
            continue;
        };
        let mut ids: Vec<_> = by_id.keys().cloned().collect();
        ids.sort();
        for id in ids {
            if let Some(stop) = by_id.get(&id) {
                records.push(RetiredStopRecord {
                    source,
                    id,
                    stop: stop.clone(),
                });
            }
        }
    }
    records
}

pub fn unflatten_retired_stops(
    records: Vec<RetiredStopRecord>,
) -> HashMap<Source, HashMap<String, RetiredStop>> {
    let mut stops: HashMap<Source, HashMap<String, RetiredStop>> = HashMap::new();
    for record in records {
        stops
            .entry(record.source)
            .or_default()
            .insert(record.id, record.stop);
    }
    stops
}

pub fn collect_publication_blob_refs(
    storage_root: &Path,
    publication_id: &str,
) -> anyhow::Result<HashSet<String>> {
    let pub_dir = storage_root.join(PUBLICATIONS_DIR).join(publication_id);
    let publication: NetworkPublication =
        crate::storage::codec::read(&pub_dir.join(PUBLICATION_MANIFEST))?;
    let mut refs = HashSet::new();
    refs.extend(publication.retired_stop_chunks.iter().cloned());
    for source_ref in publication.sources.values() {
        let manifest: NetworkManifest = crate::storage::codec::read(
            &pub_dir.join(&source_ref.relative_dir).join(MANIFEST_NAME),
        )?;
        refs.extend(manifest.trip_patterns.iter().cloned());
        refs.extend(manifest.stop_remap.iter().cloned());
        refs.extend(manifest.routes.iter().cloned());
        refs.extend(manifest.route_stops.iter().cloned());
        refs.extend(manifest.stops.iter().cloned());
        refs.extend(manifest.shape_bindings.iter().cloned());
        refs.extend(manifest.schedule_templates.iter().cloned());
        refs.extend(manifest.schedules.iter().cloned());
    }
    Ok(refs)
}

pub fn gc_unreferenced_blobs(
    storage_root: &Path,
    publication_id: Option<&str>,
) -> anyhow::Result<()> {
    let keep = match publication_id {
        Some(id) => collect_publication_blob_refs(storage_root, id)?,
        None => HashSet::new(),
    };
    let blob_dir = storage_root.join(BLOBS_DIR);
    if !blob_dir.is_dir() {
        return Ok(());
    }
    let mut removed = false;
    for entry in std::fs::read_dir(&blob_dir)? {
        let entry = entry?;
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        let Some(blob_id) = name.strip_suffix(".trst") else {
            continue;
        };
        if keep.contains(blob_id) {
            continue;
        }
        std::fs::remove_file(entry.path())?;
        removed = true;
    }
    if removed {
        File::open(&blob_dir)?.sync_all()?;
    }
    Ok(())
}

pub fn gc_stale_publications(storage_root: &Path, active_id: Option<&str>) -> anyhow::Result<()> {
    let dir = storage_root.join(PUBLICATIONS_DIR);
    if !dir.is_dir() {
        return Ok(());
    }
    let mut removed = false;
    for entry in std::fs::read_dir(&dir)? {
        let entry = entry?;
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if active_id == Some(name) {
            continue;
        }
        if entry.path().is_dir() {
            std::fs::remove_dir_all(entry.path())?;
            removed = true;
        }
    }
    if removed {
        File::open(&dir)?.sync_all()?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "tests/chunks.rs"]
mod tests;
