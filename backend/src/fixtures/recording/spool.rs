use std::{
    collections::{BTreeSet, HashSet},
    fs::{self, File, OpenOptions},
    io::{self, BufReader, Read, Seek, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    thread,
};

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, NaiveDateTime, Utc};
use serde::{Serialize, de::DeserializeOwned};
use uuid::Uuid;

use crate::{
    fixtures::FixtureKind,
    integrations::provider::{CapturedResponse, ResponseOutcome},
    source::Source,
    storage::sync::{create_dir_durable, fsync_parent, replace_file, truncate_durable},
};

use super::{Poll, PollOutcome, Record};

#[cfg(test)]
#[path = "tests/daily.rs"]
mod daily_tests;
#[cfg(test)]
#[path = "tests/spool.rs"]
mod tests;

const MAGIC: &[u8; 4] = b"TFX1";
const HEADER_BYTES: usize = 48;
const MAX_RECORD_BYTES: usize = 512 * 1024 * 1024;
const SEGMENT_BYTES: u64 = 256 * 1024 * 1024;
const SEGMENT_TIMESTAMP: &str = "%Y%m%dT%H%M%S%.9f";

pub struct Spool {
    sources: [SourceSpool; Source::ALL.len()],
    sealer: Sealer,
    static_store: StaticStore,
}

#[derive(Default)]
struct SourceSpool {
    active: Option<Active>,
    static_id: Option<String>,
    last_poll_at: Option<DateTime<Utc>>,
}

struct Active {
    file: File,
    bytes: u64,
    first_poll_at: Option<DateTime<Utc>>,
}

struct PollBounds {
    first: DateTime<Utc>,
    last: DateTime<Utc>,
    static_id: Option<String>,
}

impl Spool {
    pub fn open(root: &Path, max_bytes: u64) -> Result<Self> {
        let root = root.join("v1");
        create_dir_durable(&root)?;
        let lock = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(root.join("spool.lock"))?;
        lock.try_lock()
            .with_context(|| format!("lock fixture spool {}", root.display()))?;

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
            let mut latest: Option<(PathBuf, PollBounds)> = None;
            for entry in fs::read_dir(&segments)? {
                let entry = entry?;
                let path = entry.path();
                if is_seal_temp(&path) {
                    fs::remove_file(&path)?;
                    continue;
                }
                let name = entry.file_name();
                let name = name.to_string_lossy();
                let raw = name.ends_with(".cbor");
                if (raw || name.ends_with(".cbor.zst"))
                    && latest.as_ref().is_none_or(|(previous, _)| previous < &path)
                    && let Some(bounds) = segment_poll_bounds(&path)?
                {
                    latest = Some((path.clone(), bounds));
                }
                if raw {
                    if path.with_extension("cbor.zst").is_file() {
                        // Publication finished before the raw file could be removed.
                        fs::remove_file(&path)?;
                        fsync_parent(&path)?;
                    } else {
                        closed.push(path);
                    }
                }
            }
            let active = dir.join("active.cbor");
            let mut bounds = latest.map(|(_, bounds)| bounds);
            if let Some(recovered) = recover_active(&active)? {
                if let Some(current) = &recovered.bounds {
                    ensure!(
                        bounds
                            .as_ref()
                            .is_none_or(|prior| prior.last <= current.first),
                        "out-of-order recovered polls in {}",
                        active.display()
                    );
                }
                closed.push(close_active(&active, &segments, recovered.bounds.as_ref())?);
                bounds = recovered.bounds.or(bounds);
            }
            if let Some(bounds) = bounds {
                if let Some(id) = &bounds.static_id {
                    ensure!(
                        static_path(&dir, id).is_file(),
                        "missing static capture {id} for {source}"
                    );
                }
                sources[source.index()].static_id = bounds.static_id;
                sources[source.index()].last_poll_at = Some(bounds.last);
            }
            used += disk_bytes(&dir)?;
        }
        let budget = Arc::new(Budget {
            used: AtomicU64::new(used),
            max: max_bytes,
        });
        let sealer = Sealer::start(budget.clone(), closed)?;
        Ok(Self {
            static_store: StaticStore {
                root,
                budget,
                _lock: Arc::new(lock),
            },
            sources,
            sealer,
        })
    }

    pub fn static_store(&self) -> StaticStore {
        self.static_store.clone()
    }

    pub fn append(&mut self, source: Source, mut record: Record) -> Result<()> {
        self.sealer.check()?;
        let dir = self.static_store.root.join(source.as_str());
        let state = &self.sources[source.index()];
        let mut activated = None;
        let poll_at = if let Record::Poll(poll) = &mut record {
            let at = poll.event_at();
            ensure!(
                state.last_poll_at.is_none_or(|last| last <= at),
                "{source} poll time {at} precedes the last recorded poll"
            );
            if poll.activates_static() {
                let id = poll
                    .static_id
                    .as_deref()
                    .context("static capture was not staged")?;
                ensure!(
                    poll.static_activated_at.is_some()
                        && poll.responses.is_empty()
                        && valid_digest(id)
                        && static_path(&dir, id).is_file(),
                    "invalid static activation for {source}"
                );
                activated.clone_from(&poll.static_id);
            } else {
                poll.static_id.clone_from(&state.static_id);
            }
            Some(at)
        } else {
            None
        };

        let payload = encode(&record)?;
        let bytes = (HEADER_BYTES + payload.len()) as u64;
        if state.active.as_ref().is_some_and(|active| {
            active.bytes + bytes > SEGMENT_BYTES
                || active
                    .first_poll_at
                    .zip(poll_at)
                    .is_some_and(|(first, at)| hour(first) != hour(at))
        }) {
            self.rotate(source)?;
        }
        self.static_store.budget.reserve(bytes)?;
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
                file,
                bytes: 0,
                first_poll_at: None,
            });
        }
        let active = state.active.as_mut().unwrap();
        write_frame(&mut active.file, &payload)?;
        active.file.sync_data()?;
        active.bytes += bytes;
        if let Some(at) = poll_at {
            active.first_poll_at.get_or_insert(at);
            state.last_poll_at = Some(at);
        }
        if activated.is_some() {
            state.static_id = activated;
        }
        Ok(())
    }

    fn rotate(&mut self, source: Source) -> Result<()> {
        let state = &mut self.sources[source.index()];
        if let Some(active) = state.active.take() {
            drop(active.file);
            let dir = self.static_store.root.join(source.as_str());
            let bounds = active.first_poll_at.map(|first| PollBounds {
                first,
                last: state.last_poll_at.unwrap(),
                static_id: state.static_id.clone(),
            });
            let path = close_active(
                &dir.join("active.cbor"),
                &dir.join("segments"),
                bounds.as_ref(),
            )?;
            self.sealer.queue(path)?;
        }
        Ok(())
    }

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

#[derive(Clone)]
pub struct StaticStore {
    root: PathBuf,
    budget: Arc<Budget>,
    // Blocking compression can finish after its collector is cancelled.
    _lock: Arc<File>,
}

impl StaticStore {
    pub fn stage(&self, source: Source, poll: &mut Poll) -> Result<()> {
        let mut responses = std::mem::take(&mut poll.responses);
        responses.sort_by(|a, b| (&a.name, &a.key).cmp(&(&b.name, &b.key)));
        let payload = encode(&responses)?;
        drop(responses);
        let checksum = blake3::hash(&payload);
        let id = checksum.to_hex().to_string();
        let path = static_path(&self.root.join(source.as_str()), &id);
        if !path.try_exists()? {
            let mut encoder = zstd::Encoder::new(Vec::new(), 3)?;
            write_checked_frame(&mut encoder, &payload, checksum)?;
            let compressed = encoder.finish()?;
            self.budget.reserve(compressed.len() as u64)?;
            replace_file(&path, &compressed)?;
        }
        poll.static_id = Some(id);
        Ok(())
    }
}

struct Budget {
    used: AtomicU64,
    max: u64,
}

impl Budget {
    fn reserve(&self, bytes: u64) -> Result<()> {
        self.used
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                used.checked_add(bytes).filter(|total| *total <= self.max)
            })
            .map_err(|used| {
                anyhow::anyhow!(
                    "fixture spool limit reached ({used} bytes used, {bytes} needed, {} limit)",
                    self.max
                )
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
    sender: Option<mpsc::Sender<PathBuf>>,
    worker: Option<thread::JoinHandle<Result<()>>>,
}

impl Sealer {
    fn start(budget: Arc<Budget>, closed: Vec<PathBuf>) -> Result<Self> {
        let (sender, pending) = mpsc::channel::<PathBuf>();
        let worker = thread::Builder::new()
            .name("fixture-compression".into())
            .spawn(move || {
                for path in pending {
                    let (raw, sealed) =
                        seal(&path).with_context(|| format!("seal {}", path.display()))?;
                    if sealed <= raw {
                        budget.used.fetch_sub(raw - sealed, Ordering::Relaxed);
                    } else {
                        budget.used.fetch_add(sealed - raw, Ordering::Relaxed);
                    }
                }
                Ok(())
            })?;
        let mut sealer = Self {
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
            anyhow::bail!("fixture compression worker stopped early");
        }
        Ok(())
    }

    fn queue(&mut self, path: PathBuf) -> Result<()> {
        if self
            .sender
            .as_ref()
            .context("fixture compression is closed")?
            .send(path)
            .is_err()
        {
            self.finish()?;
            anyhow::bail!("fixture compression worker stopped early");
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        self.sender.take();
        if let Some(worker) = self.worker.take() {
            worker
                .join()
                .map_err(|_| anyhow::anyhow!("fixture compression worker panicked"))??;
        }
        Ok(())
    }
}

impl Drop for Sealer {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}

fn hour(at: DateTime<Utc>) -> i64 {
    at.timestamp().div_euclid(3600)
}

fn close_active(path: &Path, segments: &Path, bounds: Option<&PollBounds>) -> Result<PathBuf> {
    create_dir_durable(segments)?;
    let id = Uuid::now_v7();
    let name = match bounds {
        None => format!("markers-{id}"),
        Some(bounds) => {
            format!(
                "{}_{}-{id}_{}",
                bounds.first.format(SEGMENT_TIMESTAMP),
                bounds.last.format(SEGMENT_TIMESTAMP),
                bounds.static_id.as_deref().unwrap_or("none"),
            )
        }
    };
    let closed = segments.join(format!("{name}.cbor"));
    fs::rename(path, &closed)?;
    fsync_parent(&closed)?;
    fsync_parent(path)?;
    Ok(closed)
}

fn segment_poll_bounds(path: &Path) -> Result<Option<PollBounds>> {
    let (range, suffix) = path
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.split_once('-'))
        .context("invalid capture segment filename")?;
    if range == "markers" {
        return Ok(None);
    }
    let (first, last) = range
        .split_once('_')
        .context("missing capture segment poll range")?;
    let parse = |at| NaiveDateTime::parse_from_str(at, SEGMENT_TIMESTAMP).map(|at| at.and_utc());
    let (_, revision) = suffix
        .split_once('_')
        .context("missing capture segment static ID")?;
    let (revision, _) = revision
        .split_once('.')
        .context("missing capture segment extension")?;
    let static_id = if revision == "none" {
        None
    } else {
        ensure!(valid_digest(revision), "invalid capture segment static ID");
        Some(revision.to_owned())
    };
    let first = parse(first)?;
    let last = parse(last)?;
    ensure!(first <= last, "invalid capture segment poll range");
    Ok(Some(PollBounds {
        first,
        last,
        static_id,
    }))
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
    write_checked_frame(writer, payload, blake3::hash(payload))
}

fn write_checked_frame(
    writer: &mut impl Write,
    payload: &[u8],
    checksum: blake3::Hash,
) -> Result<()> {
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

#[derive(Default)]
struct Recovered {
    bounds: Option<PollBounds>,
}

fn recover_active(path: &Path) -> Result<Option<Recovered>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let mut reader = BufReader::new(file);
    let mut recovered = None;
    loop {
        let offset = reader.stream_position()?;
        match read_frame(&mut reader) {
            Ok(Some(payload)) => {
                let record: Record = decode(&payload)?;
                let recovered = recovered.get_or_insert_with(Recovered::default);
                if let Record::Poll(poll) = record {
                    let at = poll.event_at();
                    let bounds = recovered.bounds.get_or_insert(PollBounds {
                        first: at,
                        last: at,
                        static_id: None,
                    });
                    ensure!(
                        bounds.last <= at,
                        "out-of-order polls in {}",
                        path.display()
                    );
                    if let Some(id) = &poll.static_id {
                        ensure!(valid_digest(id), "invalid recovered static capture ID");
                    }
                    bounds.last = at;
                    bounds.static_id = poll.static_id;
                }
            }
            Ok(None) => break,
            Err(error)
                if error
                    .downcast_ref::<io::Error>()
                    .is_some_and(|error| error.kind() == io::ErrorKind::UnexpectedEof) =>
            {
                truncate_durable(path, offset)?;
                break;
            }
            Err(error) => return Err(error).with_context(|| format!("recover {}", path.display())),
        }
    }
    if recovered.is_none() {
        fs::remove_file(path)?;
        fsync_parent(path)?;
    }
    Ok(recovered)
}

fn time(record: &Record) -> DateTime<Utc> {
    match record {
        Record::SessionStarted { at, .. } | Record::SessionEnded { at, .. } => *at,
        Record::Skipped { first_at, .. } => *first_at,
        Record::Poll(poll) => poll.completed_at,
    }
}

pub fn valid_digest(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

#[derive(Default, Serialize)]
pub struct Summary {
    pub segments: usize,
    pub compressed_bytes: u64,
    pub first_at: Option<DateTime<Utc>>,
    pub last_at: Option<DateTime<Utc>>,
    pub sessions_started: u64,
    pub sessions_ended: u64,
    pub realtime: StreamSummary,
    pub alerts: StreamSummary,
    pub static_refresh: StreamSummary,
    pub realtime_without_static: u64,
    pub static_revisions: usize,
    pub static_compressed_bytes: u64,
}

#[derive(Default, Serialize)]
pub struct StreamSummary {
    pub successful: u64,
    pub empty: u64,
    pub failed: u64,
    pub cancelled: u64,
    pub skipped: u64,
    pub malformed_responses: u64,
    pub failed_responses: u64,
    pub last_success_at: Option<DateTime<Utc>>,
}

impl Summary {
    fn stream(&mut self, kind: FixtureKind) -> &mut StreamSummary {
        match kind {
            FixtureKind::Realtime => &mut self.realtime,
            FixtureKind::Alerts => &mut self.alerts,
            FixtureKind::Static => &mut self.static_refresh,
        }
    }
}

pub fn inspect(root: &Path, source: Source) -> Result<Summary> {
    let dir = root.join("v1").join(source.as_str());
    let mut summary = Summary::default();
    let mut static_ids = HashSet::new();
    for path in sealed_segments(root, source)? {
        summary.segments += 1;
        summary.compressed_bytes += path.metadata()?.len();
        let mut reader = SegmentReader::open(path)?;
        while let Some(record) = reader.next_record()? {
            let at = time(&record);
            summary.first_at = Some(summary.first_at.map_or(at, |first| first.min(at)));
            summary.last_at = Some(summary.last_at.map_or(at, |last| last.max(at)));
            match record {
                Record::SessionStarted { .. } => summary.sessions_started += 1,
                Record::SessionEnded { .. } => summary.sessions_ended += 1,
                Record::Skipped { kind, slots, .. } => summary.stream(kind).skipped += slots,
                Record::Poll(poll) => {
                    if let Some(id) = poll.static_id {
                        if static_ids.insert(id.clone()) {
                            summary.static_compressed_bytes += verify_static(&dir, &id)?;
                        }
                    } else if poll.kind == FixtureKind::Realtime {
                        summary.realtime_without_static += 1;
                    }
                    let stream = summary.stream(poll.kind);
                    for response in poll.responses {
                        match response.outcome {
                            ResponseOutcome::Body(_) | ResponseOutcome::Cancelled => {}
                            ResponseOutcome::Malformed(_) => stream.malformed_responses += 1,
                            _ => stream.failed_responses += 1,
                        }
                    }
                    match poll.outcome {
                        PollOutcome::Success => stream.successful += 1,
                        PollOutcome::Empty => stream.empty += 1,
                        PollOutcome::Failed => stream.failed += 1,
                        PollOutcome::Cancelled => stream.cancelled += 1,
                    }
                    if matches!(poll.outcome, PollOutcome::Success | PollOutcome::Empty) {
                        stream.last_success_at = Some(
                            stream
                                .last_success_at
                                .map_or(at, |previous| previous.max(at)),
                        );
                    }
                }
            }
        }
    }
    summary.static_revisions = static_ids.len();
    Ok(summary)
}

fn verify_static(dir: &Path, id: &str) -> Result<u64> {
    Ok(read_static(dir, id)?.1)
}

pub fn load_static(root: &Path, source: Source, id: &str) -> Result<Vec<CapturedResponse>> {
    Ok(read_static(&root.join("v1").join(source.as_str()), id)?.0)
}

fn read_static(dir: &Path, id: &str) -> Result<(Vec<CapturedResponse>, u64)> {
    ensure!(valid_digest(id), "invalid static capture ID");
    let path = static_path(dir, id);
    let file = File::open(&path).with_context(|| format!("read {}", path.display()))?;
    let disk_bytes = file.metadata()?.len();
    let mut reader = zstd::Decoder::new(file)?;
    let payload = read_frame(&mut reader)?.context("empty static capture")?;
    ensure!(
        blake3::hash(&payload).to_hex().as_str() == id,
        "static capture digest mismatch"
    );
    let responses = decode(&payload)?;
    ensure!(
        read_frame(&mut reader)?.is_none(),
        "trailing static capture frame"
    );
    Ok((responses, disk_bytes))
}

pub struct PollReader {
    files: std::vec::IntoIter<PathBuf>,
    current: Option<SegmentReader>,
    from: Option<DateTime<Utc>>,
    to: Option<DateTime<Utc>>,
}

impl PollReader {
    pub fn open(
        root: &Path,
        source: Source,
        from: Option<DateTime<Utc>>,
        to: Option<DateTime<Utc>>,
    ) -> Result<Self> {
        Ok(Self {
            files: sealed_segments(root, source)?.into_iter(),
            current: None,
            from,
            to,
        })
    }

    pub fn next_poll(&mut self) -> Result<Option<Poll>> {
        loop {
            if let Some(reader) = &mut self.current
                && let Some(record) = reader.next_record()?
            {
                if let Record::Poll(poll) = record {
                    let at = poll.event_at();
                    if self.to.is_some_and(|to| at >= to) {
                        break;
                    }
                    if self.from.is_none_or(|from| at >= from) {
                        return Ok(Some(poll));
                    }
                }
                continue;
            }
            let Some(path) = self.files.next() else {
                break;
            };
            let Some(bounds) = segment_poll_bounds(&path)? else {
                continue;
            };
            if self.to.is_some_and(|to| bounds.first >= to) {
                break;
            }
            if self.from.is_some_and(|from| bounds.last < from) {
                continue;
            }
            self.current = Some(SegmentReader::open(path)?);
        }
        self.current = None;
        self.files = Default::default();
        Ok(None)
    }
}

fn sealed_segments(root: &Path, source: Source) -> Result<Vec<PathBuf>> {
    let dir = root.join("v1").join(source.as_str()).join("segments");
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
    // The timestamp prefix orders poll ranges. The UUID breaks ties when several
    // segments contain polls with the same timestamp.
    files.sort_unstable();
    Ok(files)
}

struct SegmentReader {
    path: PathBuf,
    decoder: zstd::Decoder<'static, BufReader<File>>,
}

impl SegmentReader {
    fn open(path: PathBuf) -> Result<Self> {
        let file = File::open(&path).with_context(|| format!("open {}", path.display()))?;
        Ok(Self {
            path,
            decoder: zstd::Decoder::new(file)?,
        })
    }

    fn next_record(&mut self) -> Result<Option<Record>> {
        let read = || format!("read segment {}", self.path.display());
        read_frame(&mut self.decoder)
            .with_context(read)?
            .map(|payload| decode(&payload).with_context(read))
            .transpose()
    }
}

pub struct SealedSegment {
    pub path: PathBuf,
    pub first_at: DateTime<Utc>,
    pub last_at: DateTime<Utc>,
    pub static_ids: BTreeSet<String>,
}

/// Inspect immutable inputs for publishing while the recorder can keep writing its active segment.
pub fn scan_segments(root: &Path, source: Source) -> Result<Vec<SealedSegment>> {
    let mut segments = Vec::new();
    for path in sealed_segments(root, source)? {
        let mut reader = SegmentReader::open(path.clone())?;
        let mut first = None;
        let mut last = None;
        let mut static_ids = BTreeSet::new();
        while let Some(record) = reader.next_record()? {
            let at = time(&record);
            let end = match record {
                Record::Skipped { next_at, .. } => next_at,
                Record::Poll(poll) => {
                    if let Some(id) = poll.static_id {
                        ensure!(
                            valid_digest(&id),
                            "invalid static capture ID in {}",
                            path.display()
                        );
                        static_ids.insert(id);
                    }
                    poll.static_activated_at.unwrap_or(at)
                }
                _ => at,
            };
            first = Some(first.map_or(at.min(end), |value: DateTime<Utc>| value.min(at).min(end)));
            last = Some(last.map_or(at.max(end), |value: DateTime<Utc>| value.max(at).max(end)));
        }
        if let Some((first_at, last_at)) = first.zip(last) {
            segments.push(SealedSegment {
                path,
                first_at,
                last_at,
                static_ids,
            });
        }
    }
    Ok(segments)
}
