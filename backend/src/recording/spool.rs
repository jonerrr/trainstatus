use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    fmt,
    fs::{self, File, OpenOptions},
    io::{self, BufRead, BufReader, Read, Seek, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use jiff::Timestamp;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use uuid::Uuid;

use super::{
    coverage::Coverage,
    format::{
        AttemptOutcome, AttemptRecord, MAGIC, PayloadRef, Record, SPOOL_VERSION_DIR, StaticBinding,
        StreamKind,
    },
    policy::sealing_headroom,
};
use crate::{
    integrations::provider::CapturedResponse,
    source::Source,
    storage::sync::{create_dir_durable, fsync_parent, replace_file, truncate_durable},
};

const HEADER_BYTES: usize = 48;
const MAX_RECORD_BYTES: usize = 512 * 1024 * 1024;
const SEGMENT_BYTES: u64 = 256 * 1024 * 1024;
const SEGMENT_TIMESTAMP: &str = "%Y%m%dT%H%M%S%.9f";
const BINDINGS_FILE: &str = "bindings.trst";
pub const SYNC_INTERVAL: Duration = Duration::from_secs(5);

#[derive(Debug)]
pub struct SpoolLockConflict(pub PathBuf);

impl fmt::Display for SpoolLockConflict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "capture spool {} is already locked", self.0.display())
    }
}

impl std::error::Error for SpoolLockConflict {}

#[derive(Debug)]
pub struct BudgetExhausted {
    pub used: u64,
    pub needed: u64,
    pub limit: u64,
}

impl fmt::Display for BudgetExhausted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "capture spool budget reached ({} used, {} needed, {} effective limit)",
            self.used, self.needed, self.limit
        )
    }
}

impl std::error::Error for BudgetExhausted {}

pub struct Spool {
    sources: [SourceSpool; Source::ALL.len()],
    sealer: Sealer,
    root: PathBuf,
    budget: Arc<Budget>,
    _lock: File,
}

#[derive(Default)]
struct SourceSpool {
    active: Option<Active>,
    bindings: BTreeMap<Uuid, StaticBinding>,
    unclean_previous: bool,
    last_at: Option<Timestamp>,
}

struct Active {
    index: SegmentIndex,
    file: File,
    bytes: u64,
    dirty_since: Option<Instant>,
}

struct SegmentBounds {
    first: Timestamp,
    last: Timestamp,
}

impl Spool {
    pub fn open(root: &Path, max_bytes: u64) -> Result<Self> {
        let root = root.join(SPOOL_VERSION_DIR);
        create_dir_durable(&root)?;
        let lock_path = root.join("spool.lock");
        let lock = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)?;
        if lock.try_lock().is_err() {
            return Err(anyhow::Error::new(SpoolLockConflict(root)));
        }

        let mut closed = Vec::new();
        let mut used = 0;
        let mut sources = std::array::from_fn(|_| SourceSpool::default());
        for source in Source::ALL {
            let dir = root.join(source.as_str());
            if !dir.exists() {
                continue;
            }
            let segments = dir.join("segments");
            create_dir_durable(&segments)?;
            cleanup_hidden_parts(&dir)?;
            let bindings_path = dir.join(BINDINGS_FILE);
            if bindings_path.is_file() {
                sources[source.index()].bindings = read_meta(&bindings_path)
                    .with_context(|| format!("read {}", bindings_path.display()))?;
            }
            let mut latest_segment: Option<PathBuf> = None;
            let mut removed_segment_temp = false;
            for entry in fs::read_dir(&segments)? {
                let entry = entry?;
                let path = entry.path();
                if is_seal_temp(&path) || is_hidden_part(&path) {
                    fs::remove_file(&path)?;
                    removed_segment_temp = true;
                    continue;
                }
                let name = entry.file_name();
                let name = name.to_string_lossy();
                let raw = name.ends_with(".cbor");
                if (raw || name.ends_with(".cbor.zst"))
                    && latest_segment.as_ref().is_none_or(|prev| prev < &path)
                {
                    latest_segment = Some(path.clone());
                }
                if raw {
                    if path.with_extension("cbor.zst").is_file() {
                        fs::remove_file(&path)?;
                        fsync_parent(&path)?;
                    } else {
                        closed.push(path);
                    }
                }
            }
            if removed_segment_temp {
                fsync_parent(&segments.join("placeholder"))?;
            }
            let state = &mut sources[source.index()];
            state.last_at = latest_segment
                .as_deref()
                .map(segment_bounds)
                .transpose()?
                .map(|bounds| bounds.last);
            let active = dir.join("active.cbor");
            match recover_active(&active)? {
                ActiveRecovery::Recovered(bounds) => {
                    ensure!(
                        state.last_at.is_none_or(|last| bounds.first > last),
                        "active capture overlaps a closed segment for {source}"
                    );
                    state.last_at = Some(bounds.last);
                    state.unclean_previous = true;
                    closed.push(close_active(&active, &segments, &bounds)?);
                }
                ActiveRecovery::CorruptedEmpty => {
                    state.unclean_previous = true;
                }
                ActiveRecovery::Absent => {
                    if let Some(last_path) = latest_segment {
                        let sealed = last_path.with_extension("cbor.zst");
                        let path = if last_path.extension().is_some_and(|ext| ext == "cbor")
                            && sealed.is_file()
                        {
                            sealed
                        } else {
                            last_path
                        };
                        state.unclean_previous =
                            match read_meta::<SegmentIndex>(&segment_index_path(&path)) {
                                Ok(index) => !index.session_closed,
                                Err(_) => segment_has_unclosed_session(&path).unwrap_or(true),
                            };
                    }
                }
            }
            for subdir in ["static", "payloads"] {
                cleanup_blob_staging_temps(&dir.join(subdir))?;
            }
            used += disk_bytes(&dir)?;
        }
        let headroom = sealing_headroom(max_bytes);
        let budget = Arc::new(Budget {
            pending: AtomicU64::new(0),
            used: AtomicU64::new(used),
            effective_max: max_bytes.saturating_sub(headroom),
        });
        let sealer = Sealer::start(budget.clone(), closed)?;
        Ok(Self {
            sources,
            sealer,
            root,
            budget,
            _lock: lock,
        })
    }

    pub fn had_unclean_previous(&self, source: Source) -> bool {
        self.sources[source.index()].unclean_previous
    }

    pub fn last_at(&self, source: Source) -> Option<Timestamp> {
        self.sources[source.index()].last_at
    }

    pub fn remaining_bytes(&self) -> u64 {
        let used = self.budget.used.load(Ordering::Relaxed);
        self.budget.effective_max.saturating_sub(used)
    }

    pub fn seal_backlog(&self) -> u64 {
        self.budget.pending.load(Ordering::Relaxed)
    }

    pub fn blob_stager(&self) -> BlobStager {
        BlobStager {
            root: self.root.clone(),
            budget: self.budget.clone(),
        }
    }

    pub fn commit_static_binding(&mut self, source: Source, binding: StaticBinding) -> Result<()> {
        let state = &mut self.sources[source.index()];
        state.bindings.insert(binding.revision_id, binding);
        let dir = self.root.join(source.as_str());
        create_dir_durable(&dir)?;
        let path = dir.join(BINDINGS_FILE);
        let old_bytes = file_len(&path);
        let new_bytes = write_meta_atomic(&path, &state.bindings)?;
        adjust_budget(&self.budget, old_bytes, new_bytes);
        Ok(())
    }

    pub fn register_static_at(
        &mut self,
        source: Source,
        revision_id: Uuid,
        imported_at: Timestamp,
        expanded_at: Timestamp,
        activated_at: Timestamp,
        responses: &[CapturedResponse],
    ) -> Result<StaticBinding> {
        let digest = self.blob_stager().stage_static(source, responses)?;
        let binding = StaticBinding {
            revision_id,
            blob_digest: digest,
            imported_at,
            expanded_at,
            activated_at,
        };
        self.commit_static_binding(source, binding.clone())?;
        Ok(binding)
    }

    pub fn verified_binding(
        &mut self,
        source: Source,
        revision_id: Uuid,
    ) -> Result<Option<StaticBinding>> {
        let Some(binding) = self.sources[source.index()]
            .bindings
            .get(&revision_id)
            .cloned()
        else {
            return Ok(None);
        };
        let dir = self.root.join(source.as_str());
        if verify_blob(&dir, "static", &binding.blob_digest).is_ok() {
            Ok(Some(binding))
        } else {
            let state = &mut self.sources[source.index()];
            state.bindings.remove(&revision_id);
            let path = dir.join(BINDINGS_FILE);
            let old_bytes = file_len(&path);
            let new_bytes = write_meta_atomic(&path, &state.bindings)?;
            adjust_budget(&self.budget, old_bytes, new_bytes);
            Ok(None)
        }
    }

    pub fn stage_payload(&self, source: Source, responses: &[CapturedResponse]) -> Result<String> {
        stage_blob_at(&self.root, &self.budget, source, "payloads", &responses)
    }

    pub fn sync_due(&mut self) -> Result<()> {
        for state in &mut self.sources {
            if let Some(active) = state.active.as_mut()
                && active
                    .dirty_since
                    .is_some_and(|since| since.elapsed() >= SYNC_INTERVAL)
            {
                active.file.sync_data()?;
                active.dirty_since = None;
            }
        }
        Ok(())
    }

    pub fn append(&mut self, source: Source, mut record: Record) -> Result<()> {
        self.sealer.check()?;
        let dir = self.root.join(source.as_str());
        let state = &mut self.sources[source.index()];
        let at = record.event_at();
        ensure!(
            state.last_at.is_none_or(|last| at > last),
            "capture records out of order for {source}"
        );
        if let Record::Attempt(attempt) = &mut record {
            if attempt.activates_static() {
                let binding = attempt
                    .static_binding
                    .as_ref()
                    .context("static activation missing binding")?;
                ensure!(
                    valid_digest(&binding.blob_digest)
                        && static_path(&dir, &binding.blob_digest).is_file(),
                    "static activation blob missing for {source}"
                );
                ensure!(
                    binding.activated_at == at,
                    "static binding timestamp mismatch for {source}"
                );
                state
                    .bindings
                    .entry(binding.revision_id)
                    .or_insert_with(|| binding.clone());
            } else if let Some(rev_id) = attempt.static_revision_id {
                match state.bindings.get(&rev_id) {
                    Some(binding) => {
                        attempt.static_binding = Some(binding.clone());
                        attempt.baseline_missing = false;
                    }
                    None => {
                        attempt.static_binding = None;
                        attempt.baseline_missing = true;
                    }
                }
            }
        }

        let barrier_sync = matches!(
            &record,
            Record::SessionStarted { .. } | Record::SessionEnded { .. }
        ) || matches!(&record, Record::Attempt(a) if a.activates_static());
        let payload = encode(&record)?;
        let bytes = (HEADER_BYTES + payload.len()) as u64;
        if state.active.as_ref().is_some_and(|active| {
            active.bytes + bytes > SEGMENT_BYTES
                || active
                    .index
                    .first_at
                    .is_some_and(|first| hour(first) != hour(at))
        }) {
            self.rotate(source)?;
        }
        self.budget.reserve(bytes)?;
        let write_result = (|| -> Result<()> {
            let state = &mut self.sources[source.index()];
            if state.active.is_none() {
                create_dir_durable(&dir)?;
                let path = dir.join("active.cbor");
                let file = OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .open(&path)?;
                fsync_parent(&path)?;
                state.active = Some(Active {
                    index: SegmentIndex::default(),
                    file,
                    bytes: 0,
                    dirty_since: None,
                });
            }
            let active = state.active.as_mut().unwrap();
            write_frame(&mut active.file, &payload)?;
            if barrier_sync
                || active
                    .dirty_since
                    .is_some_and(|since| since.elapsed() >= SYNC_INTERVAL)
            {
                active.file.sync_data()?;
                active.dirty_since = None;
            } else if active.dirty_since.is_none() {
                active.dirty_since = Some(Instant::now());
            }
            active.bytes += bytes;
            active.index.observe(&record);
            state.last_at = Some(at);
            Ok(())
        })();
        if let Err(error) = write_result {
            self.budget.used.fetch_sub(bytes, Ordering::Relaxed);
            return Err(error);
        }
        Ok(())
    }

    fn rotate(&mut self, source: Source) -> Result<()> {
        let state = &mut self.sources[source.index()];
        if let Some(active) = state.active.take() {
            if active.dirty_since.is_some() {
                active.file.sync_data()?;
            }
            drop(active.file);
            let dir = self.root.join(source.as_str());
            let bounds = SegmentBounds {
                first: active.index.first_at.context("empty capture segment")?,
                last: active.index.last_at.context("empty capture segment")?,
            };
            let path = close_active(&dir.join("active.cbor"), &dir.join("segments"), &bounds)?;
            let index_path = segment_index_path(&path);
            let old_index_bytes = file_len(&index_path);
            match active.index.save(&path) {
                Ok(new_index_bytes) => {
                    adjust_budget(&self.budget, old_index_bytes, new_index_bytes);
                }
                Err(error) => {
                    tracing::warn!(
                        error = %format_args!("{error:#}"),
                        path = %path.display(),
                        "capture segment index unavailable; reads will scan segment"
                    );
                }
            }
            self.sealer.queue(path)?;
        }
        Ok(())
    }

    /// Rotate active segments and stop sealing without waiting for a large backlog.
    /// Any remaining raw `.cbor` segments are sealed automatically on next open.
    pub fn flush_and_close_fast(&mut self) -> Result<()> {
        for source in Source::ALL {
            self.rotate(source)?;
        }
        self.sealer.stop_fast();
        Ok(())
    }

    /// Rotate active segments and wait for every queued segment to finish compressing.
    pub fn finish(&mut self) -> Result<()> {
        for source in Source::ALL {
            self.rotate(source)?;
        }
        self.sealer.finish()
    }
}

fn static_path(dir: &Path, id: &str) -> PathBuf {
    dir.join("static").join(format!("{id}.cbor.zst"))
}

fn payload_path(dir: &Path, id: &str) -> PathBuf {
    dir.join("payloads").join(format!("{id}.cbor.zst"))
}

#[derive(Clone)]
pub struct BlobStager {
    root: PathBuf,
    budget: Arc<Budget>,
}

impl BlobStager {
    pub fn stage_static(&self, source: Source, responses: &[CapturedResponse]) -> Result<String> {
        let mut sorted: Vec<_> = responses.iter().collect();
        sorted.sort_by(|a, b| (&a.name, &a.key).cmp(&(&b.name, &b.key)));
        stage_blob_at(
            &self.root,
            &self.budget,
            source,
            "static",
            &sorted.as_slice(),
        )
    }
}

struct HashingBoundedWriter<W> {
    inner: W,
    hash: blake3::Hasher,
    len: usize,
}

impl<W: Write> Write for HashingBoundedWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let _ = self
            .len
            .checked_add(bytes.len())
            .filter(|&len| len <= MAX_RECORD_BYTES)
            .ok_or_else(|| io::Error::other("capture record exceeds size limit"))?;
        let written = self.inner.write(bytes)?;
        self.hash.update(&bytes[..written]);
        self.len += written;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

struct HashingBoundedReader<R> {
    inner: R,
    hash: blake3::Hasher,
    len: usize,
}

impl<R: Read> Read for HashingBoundedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let remaining = MAX_RECORD_BYTES.saturating_sub(self.len);
        if remaining == 0 {
            let mut probe = [0u8; 1];
            if self.inner.read(&mut probe)? == 0 {
                return Ok(0);
            }
            return Err(io::Error::other("capture record exceeds size limit"));
        }
        let max_len = buf.len().min(remaining);
        let read = self.inner.read(&mut buf[..max_len])?;
        self.hash.update(&buf[..read]);
        self.len += read;
        Ok(read)
    }
}

fn cleanup_hidden_parts(dir: &Path) -> Result<()> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let mut removed = false;
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        if is_hidden_part(&path) {
            fs::remove_file(path)?;
            removed = true;
        }
    }
    if removed {
        fsync_parent(&dir.join("placeholder"))?;
    }
    Ok(())
}

fn file_len(path: &Path) -> u64 {
    fs::metadata(path).map_or(0, |meta| meta.len())
}

fn adjust_budget(budget: &Budget, old_bytes: u64, new_bytes: u64) {
    if new_bytes >= old_bytes {
        budget
            .used
            .fetch_add(new_bytes - old_bytes, Ordering::Relaxed);
    } else {
        budget
            .used
            .fetch_sub(old_bytes - new_bytes, Ordering::Relaxed);
    }
}

fn is_hidden_part(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with('.') && name.ends_with(".part"))
}

fn segment_index_path(path: &Path) -> PathBuf {
    if path.extension().and_then(|ext| ext.to_str()) == Some("zst") {
        path.with_extension("index")
    } else {
        path.with_extension("cbor.index")
    }
}

fn write_meta_atomic<T: Serialize + ?Sized>(path: &Path, value: &T) -> Result<u64> {
    let payload = encode(value)?;
    replace_file(path, |file| {
        let mut encoder = zstd::Encoder::new(file, 3)?;
        write_frame(&mut encoder, &payload).map_err(io::Error::other)?;
        encoder.finish()?;
        Ok(())
    })?;
    Ok(fs::metadata(path)?.len())
}

fn read_meta<T: DeserializeOwned>(path: &Path) -> Result<T> {
    let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut decoder = zstd::Decoder::new(BufReader::new(file))?;
    let payload = read_frame(&mut decoder)?.context("empty capture metadata file")?;
    ensure!(
        read_frame(&mut decoder)?.is_none(),
        "trailing frame in capture metadata file"
    );
    decode(&payload)
}

pub fn read_segment_index(path: &Path) -> Result<SegmentIndex> {
    read_meta(path)
}

fn cleanup_blob_staging_temps(dir: &Path) -> Result<()> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let mut removed = false;
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(".staging-") && name.ends_with(".cbor.zst.part") {
            fs::remove_file(entry.path())?;
            removed = true;
        }
    }
    if removed {
        fsync_parent(&dir.join("placeholder"))?;
    }
    Ok(())
}

/// Streams CBOR directly through BLAKE3 and zstd into a unique temp file in one pass,
/// then atomically renames into place (or discards and refunds budget if already present).
fn stage_blob_at(
    root: &Path,
    budget: &Budget,
    source: Source,
    subdir: &str,
    responses: &impl Serialize,
) -> Result<String> {
    let dir = root.join(source.as_str()).join(subdir);
    create_dir_durable(&dir)?;
    let temp = dir.join(format!(".staging-{}.cbor.zst.part", Uuid::now_v7()));
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&temp)?;
    let mut reserved = 0u64;
    let write_result = (|| -> Result<String> {
        let writer = BudgetWriter {
            file: &mut file,
            budget,
            reserved: &mut reserved,
        };
        let encoder = zstd::Encoder::new(writer, 3)?;
        let mut hashing = HashingBoundedWriter {
            inner: encoder,
            hash: blake3::Hasher::new(),
            len: 0,
        };
        ciborium::ser::into_writer(responses, &mut hashing).map_err(|error| match error {
            ciborium::ser::Error::Io(error) => error,
            error => io::Error::other(error),
        })?;
        let checksum = hashing.hash.finalize();
        hashing.inner.finish()?;
        file.sync_all()?;
        Ok(checksum.to_hex().to_string())
    })();
    drop(file);
    let id = match write_result {
        Ok(id) => id,
        Err(error) => {
            let _ = fs::remove_file(&temp);
            budget.used.fetch_sub(reserved, Ordering::Relaxed);
            return Err(error);
        }
    };
    let final_path = dir.join(format!("{id}.cbor.zst"));
    let prior_len = match fs::metadata(&final_path) {
        Ok(meta) => meta.len(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => 0,
        Err(error) => {
            let _ = fs::remove_file(&temp);
            budget.used.fetch_sub(reserved, Ordering::Relaxed);
            return Err(error.into());
        }
    };
    if let Err(error) = fs::rename(&temp, &final_path).and_then(|()| fsync_parent(&final_path)) {
        let _ = fs::remove_file(&temp);
        budget.used.fetch_sub(reserved, Ordering::Relaxed);
        return Err(error.into());
    }
    if prior_len > 0 {
        let _ = budget
            .used
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                Some(used.saturating_sub(prior_len))
            });
    }
    Ok(id)
}

struct BudgetWriter<'a> {
    file: &'a mut File,
    budget: &'a Budget,
    reserved: &'a mut u64,
}

impl Write for BudgetWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let len = bytes.len() as u64;
        self.budget.reserve(len).map_err(io::Error::other)?;
        let result = self.file.write(bytes);
        let written = result.as_ref().map_or(0, |count| *count as u64);
        if written < len {
            self.budget.used.fetch_sub(len - written, Ordering::Relaxed);
        }
        *self.reserved += written;
        result
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

struct Budget {
    pending: AtomicU64,
    used: AtomicU64,
    effective_max: u64,
}

impl Budget {
    fn reserve(&self, bytes: u64) -> std::result::Result<(), BudgetExhausted> {
        self.used
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                used.checked_add(bytes)
                    .filter(|total| *total <= self.effective_max)
            })
            .map_err(|used| BudgetExhausted {
                used,
                needed: bytes,
                limit: self.effective_max,
            })?;
        Ok(())
    }
}

fn disk_bytes(dir: &Path) -> Result<u64> {
    let mut bytes = 0;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_dir() {
            bytes += disk_bytes(&entry.path())?;
        } else if kind.is_file() {
            bytes += entry.metadata()?.len();
        }
    }
    Ok(bytes)
}

struct Sealer {
    budget: Arc<Budget>,
    stop_early: Arc<AtomicBool>,
    sender: Option<mpsc::Sender<PathBuf>>,
    worker: Option<thread::JoinHandle<Result<()>>>,
}

impl Sealer {
    fn start(budget: Arc<Budget>, closed: Vec<PathBuf>) -> Result<Self> {
        let (sender, pending) = mpsc::channel::<PathBuf>();
        let counters = budget.clone();
        let stop_early = Arc::new(AtomicBool::new(false));
        let stop_flag = stop_early.clone();
        let worker = thread::Builder::new()
            .name("capture-compression".into())
            .spawn(move || {
                for path in pending {
                    if stop_flag.load(Ordering::Acquire) {
                        budget.pending.fetch_sub(1, Ordering::Relaxed);
                        continue;
                    }
                    let (raw, sealed) =
                        seal(&path).with_context(|| format!("seal {}", path.display()))?;
                    budget.pending.fetch_sub(1, Ordering::Relaxed);
                    if sealed <= raw {
                        budget.used.fetch_sub(raw - sealed, Ordering::Relaxed);
                    } else {
                        budget.used.fetch_add(sealed - raw, Ordering::Relaxed);
                    }
                }
                Ok(())
            })?;
        let mut sealer = Self {
            budget: counters,
            stop_early,
            sender: Some(sender),
            worker: Some(worker),
        };
        for path in closed {
            sealer.queue(path)?;
        }
        Ok(sealer)
    }

    fn check(&mut self) -> Result<()> {
        if self
            .worker
            .as_ref()
            .is_some_and(|worker| worker.is_finished())
        {
            self.finish()?;
            anyhow::bail!("capture compression worker stopped early");
        }
        Ok(())
    }

    fn queue(&mut self, path: PathBuf) -> Result<()> {
        self.budget.pending.fetch_add(1, Ordering::Relaxed);
        if self
            .sender
            .as_ref()
            .context("capture compression is closed")?
            .send(path)
            .is_err()
        {
            self.finish()?;
            anyhow::bail!("capture compression worker stopped early");
        }
        Ok(())
    }

    fn stop_fast(&mut self) {
        self.stop_early.store(true, Ordering::Release);
        self.sender.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }

    fn finish(&mut self) -> Result<()> {
        self.sender.take();
        if let Some(worker) = self.worker.take() {
            worker
                .join()
                .map_err(|_| anyhow::anyhow!("capture compression worker panicked"))??;
        }
        Ok(())
    }
}

impl Drop for Sealer {
    fn drop(&mut self) {
        self.stop_fast();
    }
}

fn hour(at: Timestamp) -> i64 {
    at.as_second().div_euclid(3600)
}

fn close_active(path: &Path, segments: &Path, bounds: &SegmentBounds) -> Result<PathBuf> {
    create_dir_durable(segments)?;
    let id = Uuid::now_v7();
    let name = format!(
        "{}_{}-{id}.cbor",
        bounds.first.strftime(SEGMENT_TIMESTAMP),
        bounds.last.strftime(SEGMENT_TIMESTAMP),
    );
    let closed = segments.join(name);
    fs::rename(path, &closed)?;
    fsync_parent(&closed)?;
    fsync_parent(path)?;
    Ok(closed)
}

fn segment_bounds(path: &Path) -> Result<SegmentBounds> {
    let (range, _) = path
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.split_once('-'))
        .context("invalid capture segment filename")?;
    let (first, last) = range
        .split_once('_')
        .context("missing capture segment time range")?;
    let parse = |at| {
        jiff::civil::DateTime::strptime(SEGMENT_TIMESTAMP, at)
            .and_then(|at| jiff::tz::TimeZone::UTC.to_timestamp(at))
    };
    let first = parse(first)?;
    let last = parse(last)?;
    ensure!(first <= last, "invalid capture segment time range");
    Ok(SegmentBounds { first, last })
}

fn is_seal_temp(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.ends_with(".cbor.zst.part"))
}

fn seal(path: &Path) -> Result<(u64, u64)> {
    let mut raw = File::open(path)?;
    let raw_bytes = raw.metadata()?.len();
    let sealed = path.with_extension("cbor.zst");
    let temp = path.with_extension("cbor.zst.part");
    let file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&temp)?;
    let mut encoder = zstd::Encoder::new(file, 3)?;
    io::copy(&mut raw, &mut encoder)?;
    let file = encoder.finish()?;
    file.sync_all()?;
    let sealed_bytes = file.metadata()?.len();
    fs::rename(&temp, &sealed)?;
    fsync_parent(&sealed)?;
    fs::remove_file(path)?;
    fsync_parent(path)?;
    Ok((raw_bytes, sealed_bytes))
}

fn encode(value: &(impl Serialize + ?Sized)) -> Result<Vec<u8>> {
    let mut payload = Vec::new();
    ciborium::ser::into_writer(value, &mut payload)?;
    ensure!(
        payload.len() <= MAX_RECORD_BYTES,
        "capture record exceeds size limit"
    );
    Ok(payload)
}

fn write_frame(writer: &mut impl Write, payload: &[u8]) -> Result<()> {
    let checksum = blake3::hash(payload);
    let mut header = [0; HEADER_BYTES];
    header[..4].copy_from_slice(MAGIC);
    header[4..8].copy_from_slice(&(payload.len() as u32).to_le_bytes());
    let header_checksum = blake3::hash(&header[..8]);
    header[8..16].copy_from_slice(&header_checksum.as_bytes()[..8]);
    header[16..].copy_from_slice(checksum.as_bytes());
    writer.write_all(&header)?;
    writer.write_all(payload)?;
    Ok(())
}

fn read_frame(reader: &mut impl Read) -> Result<Option<Vec<u8>>> {
    let mut header = [0; HEADER_BYTES];
    if reader.read(&mut header[..1])? == 0 {
        return Ok(None);
    }
    reader.read_exact(&mut header[1..])?;
    ensure!(&header[..4] == MAGIC, "unsupported capture format");
    ensure!(
        header[8..16] == blake3::hash(&header[..8]).as_bytes()[..8],
        "capture frame header checksum mismatch"
    );
    let len = u32::from_le_bytes(header[4..8].try_into().unwrap()) as usize;
    ensure!(len <= MAX_RECORD_BYTES, "capture record exceeds size limit");
    let mut payload = Vec::new();
    reader.take(len as u64).read_to_end(&mut payload)?;
    if payload.len() != len {
        return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
    }
    ensure!(
        header[16..] == *blake3::hash(&payload).as_bytes(),
        "capture frame checksum mismatch"
    );
    Ok(Some(payload))
}

fn decode<T: DeserializeOwned>(payload: &[u8]) -> Result<T> {
    let mut reader = payload;
    let value = ciborium::de::from_reader(&mut reader)?;
    ensure!(reader.is_empty(), "trailing bytes in capture frame");
    Ok(value)
}

enum ActiveRecovery {
    Absent,
    CorruptedEmpty,
    Recovered(SegmentBounds),
}

fn capture_frame_header_valid(bytes: &[u8]) -> bool {
    if bytes.len() < HEADER_BYTES || &bytes[..4] != MAGIC {
        return false;
    }
    let len = u32::from_le_bytes(bytes[4..8].try_into().unwrap()) as usize;
    let header_checksum = blake3::hash(&bytes[..8]);
    len <= MAX_RECORD_BYTES && bytes[8..16] == header_checksum.as_bytes()[..8]
}

fn has_sealed_capture_header_after(path: &Path, start: u64) -> Result<bool> {
    let mut file = File::open(path)?;
    let file_len = file.metadata()?.len();
    if file_len.saturating_sub(start) < HEADER_BYTES as u64 {
        return Ok(false);
    }
    const CHUNK_LEN: usize = 64 * 1024;
    let overlap = HEADER_BYTES - 1;
    let mut buf = vec![0u8; CHUNK_LEN + overlap];
    let mut carry = 0usize;
    let mut remaining = file_len - start;
    file.seek(io::SeekFrom::Start(start))?;
    while remaining > 0 {
        let to_read = remaining.min(CHUNK_LEN as u64) as usize;
        file.read_exact(&mut buf[carry..carry + to_read])?;
        let total = carry + to_read;
        if buf[..total]
            .windows(HEADER_BYTES)
            .any(capture_frame_header_valid)
        {
            return Ok(true);
        }
        remaining -= to_read as u64;
        carry = total.min(overlap);
        buf.copy_within(total - carry..total, 0);
    }
    Ok(false)
}

fn recover_active(path: &Path) -> Result<ActiveRecovery> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(ActiveRecovery::Absent),
        Err(error) => return Err(error.into()),
    };
    let mut reader = BufReader::new(file);
    let mut recovered = None;
    loop {
        let offset = reader.stream_position()?;
        let frame_result: Result<Option<Record>> = match read_frame(&mut reader) {
            Ok(Some(payload)) => decode(&payload).map(Some),
            Ok(None) => Ok(None),
            Err(error) => Err(error),
        };
        match frame_result {
            Ok(Some(record)) => {
                let at = record.event_at();
                if let Record::Attempt(attempt) = record
                    && let Some(binding) = &attempt.static_binding
                {
                    ensure!(
                        valid_digest(&binding.blob_digest),
                        "invalid recovered static capture ID"
                    );
                }
                match &mut recovered {
                    Some(SegmentBounds { last, .. }) => {
                        ensure!(at > *last, "active capture records out of order");
                        *last = at;
                    }
                    None => {
                        recovered = Some(SegmentBounds {
                            first: at,
                            last: at,
                        })
                    }
                }
            }
            Ok(None) => break,
            Err(error) if !has_sealed_capture_header_after(path, offset + 1)? => {
                tracing::warn!(
                    path = %path.display(),
                    offset,
                    error = %format_args!("{error:#}"),
                    "truncating torn active capture tail with no following sealed header"
                );
                truncate_durable(path, offset)?;
                break;
            }
            Err(error) => return Err(error).with_context(|| format!("recover {}", path.display())),
        }
    }
    match recovered {
        Some(bounds) => Ok(ActiveRecovery::Recovered(bounds)),
        None => {
            fs::remove_file(path)?;
            fsync_parent(path)?;
            Ok(ActiveRecovery::CorruptedEmpty)
        }
    }
}

fn segment_has_unclosed_session(path: &Path) -> Result<bool> {
    let mut open = true;
    let file = File::open(path)?;
    let mut reader: Box<dyn Read> = if path.extension().and_then(|s| s.to_str()) == Some("zst") {
        Box::new(zstd::Decoder::new(BufReader::new(file))?)
    } else {
        Box::new(BufReader::new(file))
    };
    while let Some(payload) = read_frame(&mut reader)? {
        match decode::<Record>(&payload)? {
            Record::SessionStarted { .. } | Record::Attempt(_) => open = true,
            Record::SessionEnded { .. } => open = false,
            Record::Gap { .. } => {}
        }
    }
    Ok(open)
}

pub fn valid_digest(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

#[derive(Default, Serialize)]
pub struct Summary {
    pub coverage: Coverage,
    pub segments: usize,
    pub compressed_bytes: u64,
    pub first_at: Option<Timestamp>,
    pub last_at: Option<Timestamp>,
    pub sessions_started: u64,
    pub sessions_ended: u64,
    pub unclean_sessions: u64,
    pub gaps: u64,
    pub dropped_events: u64,
    pub dropped_bytes: u64,
    pub realtime: StreamSummary,
    pub alerts: StreamSummary,
    pub static_refresh: StreamSummary,
    pub realtime_without_static: u64,
    pub static_revisions: usize,
    pub payload_blobs: usize,
    pub activations: Vec<(Timestamp, StaticBinding)>,
    pub static_compressed_bytes: u64,
    pub payload_compressed_bytes: u64,
}

#[derive(Default, Serialize)]
pub struct StreamSummary {
    pub successful: u64,
    pub empty: u64,
    pub degraded: u64,
    pub failed: u64,
    pub cancelled: u64,
    pub last_success_at: Option<Timestamp>,
}

impl Summary {
    fn observe(&mut self, record: &Record) {
        let at = record.event_at();
        self.first_at = Some(self.first_at.map_or(at, |first| first.min(at)));
        self.last_at = Some(self.last_at.map_or(at, |last| last.max(at)));
        match record {
            Record::SessionStarted {
                unclean_previous, ..
            } => {
                self.sessions_started += 1;
                if *unclean_previous {
                    self.unclean_sessions += 1;
                }
            }
            Record::SessionEnded { .. } => self.sessions_ended += 1,
            Record::Gap {
                dropped_events,
                dropped_bytes,
                ..
            } => {
                self.gaps += 1;
                self.dropped_events += dropped_events;
                self.dropped_bytes += dropped_bytes;
            }
            Record::Attempt(attempt) => {
                if attempt.kind == StreamKind::Realtime
                    && (attempt.static_binding.is_none() || attempt.baseline_missing)
                {
                    self.realtime_without_static += 1;
                }
                let stream = self.stream(attempt.kind);
                match attempt.outcome {
                    AttemptOutcome::Success => stream.successful += 1,
                    AttemptOutcome::Empty => stream.empty += 1,
                    AttemptOutcome::Degraded => stream.degraded += 1,
                    AttemptOutcome::Failed => stream.failed += 1,
                    AttemptOutcome::Cancelled => stream.cancelled += 1,
                }
                if matches!(
                    attempt.outcome,
                    AttemptOutcome::Success | AttemptOutcome::Empty | AttemptOutcome::Degraded
                ) {
                    stream.last_success_at = Some(attempt.event_at());
                }
            }
        }
    }

    fn stream(&mut self, kind: StreamKind) -> &mut StreamSummary {
        match kind {
            StreamKind::Realtime => &mut self.realtime,
            StreamKind::Alerts => &mut self.alerts,
            StreamKind::Static => &mut self.static_refresh,
        }
    }
}

pub fn inspect(root: &Path, source: Source, reindex: bool) -> Result<Summary> {
    let dir = root.join(SPOOL_VERSION_DIR).join(source.as_str());
    let mut summary = Summary::default();
    let mut static_ids = HashSet::new();
    let mut payload_ids = HashSet::new();
    for (_, path) in sealed_segments(root, source)? {
        summary.segments += 1;
        summary.compressed_bytes += path.metadata()?.len();
        let index = read_index(&path, Some(&mut summary))?;
        if reindex {
            index.save(&path)?;
        }
        summary.coverage.extend(index.coverage);
        summary.activations.extend(index.activations);
        for id in index.static_ids {
            if static_ids.insert(id.clone()) {
                summary.static_compressed_bytes += verify_blob(&dir, "static", &id)?;
            }
        }
        for id in index.payload_ids {
            if payload_ids.insert(id.clone()) {
                summary.payload_compressed_bytes += verify_blob(&dir, "payloads", &id)?;
            }
        }
    }
    summary.static_revisions = static_ids.len();
    summary.payload_blobs = payload_ids.len();
    Ok(summary)
}

fn verify_blob(dir: &Path, subdir: &str, id: &str) -> Result<u64> {
    ensure!(valid_digest(id), "invalid {subdir} capture digest");
    let path = dir.join(subdir).join(format!("{id}.cbor.zst"));
    let file = File::open(&path).with_context(|| format!("read {}", path.display()))?;
    let disk_bytes = file.metadata()?.len();
    let mut reader = zstd::Decoder::new(BufReader::new(file))?;
    let mut hasher = blake3::Hasher::new();
    let mut total = 0usize;
    let mut buf = [0u8; 65_536];
    loop {
        let read = reader.read(&mut buf)?;
        if read == 0 {
            break;
        }
        total = total
            .checked_add(read)
            .filter(|&len| len <= MAX_RECORD_BYTES)
            .context("capture record exceeds size limit")?;
        hasher.update(&buf[..read]);
    }
    ensure!(total > 0, "empty {subdir} capture blob");
    ensure!(
        hasher.finalize().to_hex().as_str() == id,
        "{subdir} capture digest mismatch"
    );
    Ok(disk_bytes)
}

/// Verifies a compressed blob's size bound and BLAKE3 digest by streaming through zstd
/// without CBOR-deserializing its contents. Returns disk bytes.
pub fn verify_blob_checksum(root: &Path, source: Source, subdir: &str, id: &str) -> Result<u64> {
    verify_blob(
        &root.join(SPOOL_VERSION_DIR).join(source.as_str()),
        subdir,
        id,
    )
}

pub fn load_static_blob(root: &Path, source: Source, id: &str) -> Result<Vec<CapturedResponse>> {
    Ok(read_blob(
        &root.join(SPOOL_VERSION_DIR).join(source.as_str()),
        "static",
        id,
    )?
    .0)
}

pub fn load_payload_blob(root: &Path, source: Source, id: &str) -> Result<Vec<CapturedResponse>> {
    Ok(read_blob(
        &root.join(SPOOL_VERSION_DIR).join(source.as_str()),
        "payloads",
        id,
    )?
    .0)
}

pub fn read_attempt_responses(
    root: &Path,
    source: Source,
    attempt: &AttemptRecord,
) -> Result<Vec<CapturedResponse>> {
    match &attempt.payload {
        PayloadRef::Inline(responses) => Ok(responses.clone()),
        PayloadRef::Blob(digest) => load_payload_blob(root, source, digest),
    }
}

fn read_blob(dir: &Path, subdir: &str, id: &str) -> Result<(Vec<CapturedResponse>, u64)> {
    ensure!(valid_digest(id), "invalid {subdir} capture digest");
    let path = dir.join(subdir).join(format!("{id}.cbor.zst"));
    let file = File::open(&path).with_context(|| format!("read {}", path.display()))?;
    let disk_bytes = file.metadata()?.len();
    let decoder = zstd::Decoder::new(BufReader::new(file))?;
    let mut hashing = HashingBoundedReader {
        inner: decoder,
        hash: blake3::Hasher::new(),
        len: 0,
    };
    let mut buffered = BufReader::new(&mut hashing);
    let responses: Vec<CapturedResponse> = ciborium::de::from_reader(&mut buffered)?;
    ensure!(
        buffered.fill_buf()?.is_empty(),
        "trailing bytes in {subdir} capture blob"
    );
    drop(buffered);
    ensure!(hashing.len > 0, "empty {subdir} capture blob");
    ensure!(
        hashing.hash.finalize().to_hex().as_str() == id,
        "{subdir} capture digest mismatch"
    );
    Ok((responses, disk_bytes))
}

pub struct PollReader {
    files: std::vec::IntoIter<PathBuf>,
    segment: Option<SegmentReader>,
    from: Option<Timestamp>,
    to: Option<Timestamp>,
}

impl PollReader {
    pub fn open(
        root: &Path,
        source: Source,
        from: Option<Timestamp>,
        to: Option<Timestamp>,
    ) -> Result<Self> {
        let files: Vec<_> = sealed_segments(root, source)?
            .into_iter()
            .filter(|(bounds, _)| {
                to.is_none_or(|to| bounds.first < to) && from.is_none_or(|from| bounds.last >= from)
            })
            .map(|(_, path)| path)
            .collect();
        Ok(Self {
            files: files.into_iter(),
            segment: None,
            from,
            to,
        })
    }

    pub fn next_attempt(&mut self) -> Result<Option<AttemptRecord>> {
        loop {
            if self.segment.is_none() {
                let Some(path) = self.files.next() else {
                    return Ok(None);
                };
                self.segment = Some(SegmentReader::open(path)?);
            }
            match self.segment.as_mut().unwrap().next_record()? {
                Some(record) if self.to.is_some_and(|to| record.event_at() >= to) => {
                    self.segment = None;
                    return Ok(None);
                }
                Some(Record::Attempt(attempt))
                    if self.from.is_none_or(|from| attempt.event_at() >= from) =>
                {
                    return Ok(Some(attempt));
                }
                Some(_) => {}
                None => self.segment = None,
            }
        }
    }
}

fn sealed_segments(root: &Path, source: Source) -> Result<Vec<(SegmentBounds, PathBuf)>> {
    let dir = root
        .join(SPOOL_VERSION_DIR)
        .join(source.as_str())
        .join("segments");
    let mut files = Vec::new();
    match fs::read_dir(&dir) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry?;
                if entry.file_name().to_string_lossy().ends_with(".cbor.zst") {
                    files.push(entry.path());
                }
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).with_context(|| format!("read {}", dir.display())),
    }
    files.sort_unstable();
    let mut segments = Vec::<(SegmentBounds, PathBuf)>::new();
    for path in files {
        let bounds = segment_bounds(&path)?;
        ensure!(
            segments
                .last()
                .is_none_or(|(previous, _)| previous.last < bounds.first),
            "overlapping capture segments for {source} at {}",
            path.display(),
        );
        segments.push((bounds, path));
    }
    Ok(segments)
}

struct SegmentReader {
    path: PathBuf,
    decoder: zstd::Decoder<'static, BufReader<File>>,
    bounds: SegmentBounds,
    last_at: Option<Timestamp>,
}

impl SegmentReader {
    fn open(path: PathBuf) -> Result<Self> {
        let file = File::open(&path).with_context(|| format!("open {}", path.display()))?;
        Ok(Self {
            bounds: segment_bounds(&path)?,
            path,
            decoder: zstd::Decoder::new(file)?,
            last_at: None,
        })
    }

    fn next_record(&mut self) -> Result<Option<Record>> {
        let read = || format!("read segment {}", self.path.display());
        let Some(payload) = read_frame(&mut self.decoder).with_context(read)? else {
            ensure!(
                self.last_at == Some(self.bounds.last),
                "capture segment ended early: {}",
                self.path.display()
            );
            return Ok(None);
        };
        let record: Record = decode(&payload).with_context(read)?;
        let at = record.event_at();
        ensure!(
            self.last_at
                .map_or(at == self.bounds.first, |last| last < at)
                && at <= self.bounds.last,
            "out-of-order capture record or invalid bounds in {}",
            self.path.display(),
        );
        self.last_at = Some(at);
        Ok(Some(record))
    }
}

#[derive(Default, Serialize, Deserialize)]
pub struct SegmentIndex {
    pub first_at: Option<Timestamp>,
    pub last_at: Option<Timestamp>,
    pub static_ids: BTreeSet<String>,
    pub payload_ids: BTreeSet<String>,
    pub coverage: Coverage,
    pub activations: Vec<(Timestamp, StaticBinding)>,
    pub session_closed: bool,
}

impl SegmentIndex {
    fn observe(&mut self, record: &Record) {
        let at = record.event_at();
        match record {
            Record::Gap { kind, .. } => {
                if kind.is_none() || *kind == Some(StreamKind::Realtime) {
                    self.coverage.break_span();
                }
            }
            Record::Attempt(attempt) => {
                self.session_closed = false;
                if let PayloadRef::Blob(digest) = &attempt.payload {
                    self.payload_ids.insert(digest.clone());
                }
                if let Some(binding) = &attempt.static_binding {
                    self.static_ids.insert(binding.blob_digest.clone());
                    if attempt.activates_static() {
                        self.activations.push((attempt.event_at(), binding.clone()));
                    }
                }
                if attempt.is_complete_realtime() {
                    self.coverage.observe(at, attempt.session_id);
                } else if attempt.kind == StreamKind::Realtime && attempt.baseline_missing {
                    self.coverage.break_span();
                }
            }
            Record::SessionStarted { .. } => {
                self.session_closed = false;
                self.coverage.break_span();
            }
            Record::SessionEnded { .. } => {
                self.session_closed = true;
                self.coverage.break_span();
            }
        }
        self.first_at.get_or_insert(at);
        self.last_at = Some(at);
    }

    fn save(&self, path: &Path) -> Result<u64> {
        write_meta_atomic(&segment_index_path(path), self)
    }
}

fn read_index(path: &Path, mut summary: Option<&mut Summary>) -> Result<SegmentIndex> {
    let mut reader = SegmentReader::open(path.to_owned())?;
    let mut index = SegmentIndex::default();
    while let Some(record) = reader.next_record()? {
        if let Some(s) = summary.as_deref_mut() {
            s.observe(&record);
        }
        index.observe(&record);
    }
    ensure!(
        index.static_ids.iter().all(|id| valid_digest(id)),
        "invalid static reference in {}",
        path.display()
    );
    ensure!(
        index.payload_ids.iter().all(|id| valid_digest(id)),
        "invalid payload reference in {}",
        path.display()
    );
    Ok(index)
}

pub struct SealedSegment {
    pub path: PathBuf,
    pub first_at: Timestamp,
    pub last_at: Timestamp,
    pub index: SegmentIndex,
}

impl SealedSegment {
    pub fn verify(&self) -> Result<SegmentIndex> {
        read_index(&self.path, None)
    }
}

pub fn scan_segments(root: &Path, source: Source) -> Result<Vec<SealedSegment>> {
    scan_segments_in_range(root, source, None, None)
}

pub struct SegmentRef {
    pub path: PathBuf,
    pub first_at: Timestamp,
    pub last_at: Timestamp,
}

pub fn sealed_segments_in_range(
    root: &Path,
    source: Source,
    from: Option<Timestamp>,
    to: Option<Timestamp>,
) -> Result<Vec<SegmentRef>> {
    let mut segments = Vec::new();
    for (bounds, path) in sealed_segments(root, source)? {
        if to.is_some_and(|to| bounds.first >= to) || from.is_some_and(|from| bounds.last < from) {
            continue;
        }
        segments.push(SegmentRef {
            path,
            first_at: bounds.first,
            last_at: bounds.last,
        });
    }
    Ok(segments)
}

pub fn verify_segment(path: &Path) -> Result<SegmentIndex> {
    read_index(path, None)
}

pub fn scan_segments_in_range(
    root: &Path,
    source: Source,
    from: Option<Timestamp>,
    to: Option<Timestamp>,
) -> Result<Vec<SealedSegment>> {
    let mut segments = Vec::new();
    for (bounds, path) in sealed_segments(root, source)? {
        if to.is_some_and(|to| bounds.first >= to) || from.is_some_and(|from| bounds.last < from) {
            continue;
        }
        let index: SegmentIndex =
            read_meta(&segment_index_path(&path)).or_else(|_| read_index(&path, None))?;
        segments.push(SealedSegment {
            path,
            first_at: bounds.first,
            last_at: bounds.last,
            index,
        });
    }
    Ok(segments)
}

/// Writes an ordered slice of records directly into a sealed, indexed `v3` segment
/// without opening a live spool lock or background sealer thread.
pub fn write_sealed_segment(root: &Path, source: Source, records: &[Record]) -> Result<PathBuf> {
    let first = records
        .first()
        .context("cannot write empty capture segment")?
        .event_at();
    let last = records.last().unwrap().event_at();
    let segments = root
        .join(SPOOL_VERSION_DIR)
        .join(source.as_str())
        .join("segments");
    create_dir_durable(&segments)?;
    let id = Uuid::now_v7();
    let final_path = segments.join(format!(
        "{}_{}-{id}.cbor.zst",
        first.strftime(SEGMENT_TIMESTAMP),
        last.strftime(SEGMENT_TIMESTAMP),
    ));
    let mut index = SegmentIndex::default();
    let mut prev: Option<Timestamp> = None;
    replace_file(&final_path, |file| {
        let mut encoder = zstd::Encoder::new(file, 3)?;
        for record in records {
            let at = record.event_at();
            if let Some(prev_at) = prev
                && at <= prev_at
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "capture records out of order",
                ));
            }
            prev = Some(at);
            let payload = encode(record).map_err(io::Error::other)?;
            write_frame(&mut encoder, &payload).map_err(io::Error::other)?;
            index.observe(record);
        }
        encoder.finish()?;
        Ok(())
    })?;
    if let Err(error) = index.save(&final_path) {
        tracing::warn!(
            error = %format_args!("{error:#}"),
            path = %final_path.display(),
            "capture segment index unavailable; reads will scan segment"
        );
    }
    Ok(final_path)
}

pub fn payload_file_path(root: &Path, source: Source, digest: &str) -> PathBuf {
    payload_path(&root.join(SPOOL_VERSION_DIR).join(source.as_str()), digest)
}
