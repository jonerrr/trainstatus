use std::fs::{File, OpenOptions};
use std::io::{Cursor, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use super::format::{
    FRAME_HEADER_LEN, FRAME_MAGIC, JOURNAL_FORMAT_VERSION, JOURNAL_HEADER_LEN, JOURNAL_MAGIC,
    MAX_FRAME_PAYLOAD, frame_body_checksum, frame_header_seal,
};
use super::sync::{create_dir_durable, replace_file, truncate_durable};

/// Monotonic journal record identity and checkpoint replay boundary.
/// Survives `reset()` via `generation`; `sequence` restarts per generation.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct JournalRecordId {
    pub generation: u64,
    pub sequence: u64,
}

/// Result of a bounded streaming scan (no full-file buffering of payloads).
#[derive(Clone, Copy, Debug)]
pub struct JournalReplaySummary {
    pub generation: u64,
    pub next_sequence: u64,
    pub durable_end: u64,
    pub frames_replayed: u64,
}

/// Append-only typed journal with zstd-compressed CBOR frames, generation-scoped sequences,
/// durable tail recovery, and poisoned state.
///
/// **Operations:** persist `JournalRecordId` in checkpoints; on startup call
/// [`Journal::open_with_watermark_replay`] (recovery may truncate tails); skip frames with `id <= watermark`.
#[derive(Debug)]
pub struct Journal<T> {
    path: PathBuf,
    file: File,
    generation: u64,
    next_seq: u64,
    durable_end: u64,
    poisoned: bool,
    _marker: std::marker::PhantomData<T>,
}

/// Journal rejected an operation because a prior append may have left ambiguous on-disk state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JournalPoisoned {
    pub generation: u64,
    pub last_confirmed_seq: u64,
}

impl std::fmt::Display for JournalPoisoned {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "journal is poisoned after uncertain write (generation {}, last confirmed sequence {})",
            self.generation, self.last_confirmed_seq
        )
    }
}

impl std::error::Error for JournalPoisoned {}

#[derive(Clone, Copy, Debug)]
enum ScanMode {
    Recover,
    #[cfg(test)]
    ReadOnly,
}

impl ScanMode {
    fn is_read_only(self) -> bool {
        #[cfg(test)]
        {
            matches!(self, Self::ReadOnly)
        }
        #[cfg(not(test))]
        {
            let _ = self;
            false
        }
    }
}

impl<T> Journal<T>
where
    T: Serialize + DeserializeOwned,
{
    /// Open with generation floor enforcement, recover tails, and return decoded records (`id > watermark` only).
    #[cfg(test)]
    pub fn open_with_watermark(
        path: &Path,
        watermark: Option<JournalRecordId>,
    ) -> anyhow::Result<(Self, Vec<T>)> {
        let mut records = Vec::new();
        let (journal, _) = Self::open_with_watermark_replay(path, watermark, |_id, payload| {
            let value: T =
                ciborium::de::from_reader(payload).context("decode journal record CBOR")?;
            records.push(value);
            Ok(())
        })?;
        Ok((journal, records))
    }

    /// Recover journal tails, enforce generation floor, and stream frames with `id > watermark` to `replay`.
    pub fn open_with_watermark_replay<F>(
        path: &Path,
        watermark: Option<JournalRecordId>,
        mut replay: F,
    ) -> anyhow::Result<(Self, JournalReplaySummary)>
    where
        F: FnMut(JournalRecordId, &mut dyn Read) -> anyhow::Result<()>,
    {
        anyhow::ensure!(
            watermark.is_none() || path.exists(),
            "checkpoint references missing journal {}",
            path.display()
        );
        let floor = watermark.map_or(0, |mark| mark.generation);
        ensure_parent_durable(path)?;

        let summary = scan_journal(path, ScanMode::Recover, floor, watermark, &mut replay)?;

        let mut file = OpenOptions::new()
            .read(true)
            .create(true)
            .append(true)
            .open(path)
            .with_context(|| format!("open journal {}", path.display()))?;

        file.seek(SeekFrom::Start(summary.durable_end))
            .with_context(|| "seek journal to durable end")?;

        Ok((
            Self {
                path: path.to_path_buf(),
                file,
                generation: summary.generation,
                next_seq: summary.next_sequence,
                durable_end: summary.durable_end,
                poisoned: false,
                _marker: std::marker::PhantomData,
            },
            summary,
        ))
    }

    /// Open without a checkpoint watermark (fresh storage).
    #[cfg(test)]
    pub fn open(path: &Path) -> anyhow::Result<(Self, Vec<T>)> {
        Self::open_with_watermark(path, None)
    }

    /// Read-only replay of all frames (no watermark filter).
    #[cfg(test)]
    pub fn replay_records<F>(path: &Path, mut replay: F) -> anyhow::Result<JournalReplaySummary>
    where
        F: FnMut(JournalRecordId, &mut dyn Read) -> anyhow::Result<()>,
    {
        scan_journal(path, ScanMode::ReadOnly, 0, None, &mut replay)
    }

    pub fn append(&mut self, record: &T) -> anyhow::Result<()> {
        self.ensure_healthy()?;

        let frame = vec![0u8; FRAME_HEADER_LEN];
        let mut encoder = BoundedWriter {
            inner: zstd::Encoder::new(frame, 1).context("open zstd journal encoder")?,
            written: 0,
            limit: MAX_FRAME_PAYLOAD,
        };
        ciborium::ser::into_writer(record, &mut encoder)
            .context("encode and compress journal record")?;
        let mut frame = encoder
            .inner
            .finish()
            .context("finish zstd journal frame")?;
        let payload_len = frame.len() - FRAME_HEADER_LEN;
        if payload_len > MAX_FRAME_PAYLOAD {
            bail!("compressed journal record size {payload_len} exceeds bound {MAX_FRAME_PAYLOAD}");
        }

        let seq = self.next_seq;
        write_frame_header(&mut frame, self.generation, seq);
        let start = self.durable_end;

        if let Err(err) = self.write_frame(&frame) {
            self.poisoned = true;
            let _ = truncate_durable(&self.path, start);
            return Err(err).context("append journal frame");
        }

        self.next_seq = seq + 1;
        self.durable_end += frame.len() as u64;
        Ok(())
    }

    /// Start a new generation after a durable checkpoint (atomic file replace).
    pub fn reset(&mut self) -> anyhow::Result<()> {
        self.ensure_healthy()?;

        let next_generation = self.generation.saturating_add(1);
        let header = journal_header_bytes(next_generation);

        if let Err(err) = replace_file(&self.path, |file| file.write_all(&header))
            .with_context(|| format!("reset journal {}", self.path.display()))
        {
            self.poisoned = true;
            return Err(err);
        }

        match (|| -> anyhow::Result<()> {
            self.file = OpenOptions::new()
                .read(true)
                .create(true)
                .append(true)
                .open(&self.path)
                .with_context(|| format!("reopen journal {}", self.path.display()))?;
            self.generation = next_generation;
            self.next_seq = 0;
            self.durable_end = JOURNAL_HEADER_LEN as u64;
            self.file
                .seek(SeekFrom::Start(self.durable_end))
                .context("seek reset journal")?;
            Ok(())
        })() {
            Ok(()) => Ok(()),
            Err(err) => {
                self.poisoned = true;
                Err(err)
            }
        }
    }

    pub fn next_record_id(&self) -> JournalRecordId {
        JournalRecordId {
            generation: self.generation,
            sequence: self.next_seq,
        }
    }

    pub fn is_poisoned(&self) -> bool {
        self.poisoned
    }

    pub fn ensure_healthy(&self) -> anyhow::Result<()> {
        if self.poisoned {
            return Err(anyhow::Error::new(JournalPoisoned {
                generation: self.generation,
                last_confirmed_seq: self.next_seq.saturating_sub(1),
            }));
        }
        Ok(())
    }

    fn write_frame(&mut self, frame: &[u8]) -> anyhow::Result<()> {
        self.file.write_all(frame).context("write journal frame")?;
        self.file.flush().context("flush journal")?;
        self.file.sync_all().context("fsync journal")?;
        Ok(())
    }
}

fn ensure_parent_durable(path: &Path) -> anyhow::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        create_dir_durable(parent)
            .with_context(|| format!("create journal parent {}", parent.display()))?;
    }
    Ok(())
}

fn journal_header_bytes(generation: u64) -> Vec<u8> {
    let mut header = Vec::with_capacity(JOURNAL_HEADER_LEN);
    header.extend_from_slice(&JOURNAL_MAGIC);
    header.extend_from_slice(&JOURNAL_FORMAT_VERSION.to_le_bytes());
    header.extend_from_slice(&generation.to_le_bytes());
    header
}

fn scan_journal<F>(
    path: &Path,
    mode: ScanMode,
    generation_floor: u64,
    watermark: Option<JournalRecordId>,
    replay: &mut F,
) -> anyhow::Result<JournalReplaySummary>
where
    F: FnMut(JournalRecordId, &mut dyn Read) -> anyhow::Result<()>,
{
    if !path.exists() {
        if mode.is_read_only() {
            bail!("journal {} does not exist", path.display());
        }
        let header = journal_header_bytes(generation_floor);
        replace_file(path, |file| file.write_all(&header)).context("initialize empty journal")?;
        return Ok(JournalReplaySummary {
            generation: generation_floor,
            next_sequence: 0,
            durable_end: JOURNAL_HEADER_LEN as u64,
            frames_replayed: 0,
        });
    }

    let mut file = File::open(path).with_context(|| format!("open journal {}", path.display()))?;
    let file_len = file.metadata()?.len();

    if file_len == 0 {
        bail!("journal file is empty");
    }

    if file_len < JOURNAL_HEADER_LEN as u64 {
        bail!(
            "journal header truncated ({} bytes, need {})",
            file_len,
            JOURNAL_HEADER_LEN
        );
    }

    let generation = read_journal_header(&mut file)?;
    if generation < generation_floor {
        bail!("journal generation {generation} is below checkpoint generation {generation_floor}");
    }

    let mut offset = JOURNAL_HEADER_LEN as u64;
    let mut next_seq = 0u64;
    let mut frames_replayed = 0u64;
    let mut payload = Vec::new();

    while offset < file_len {
        file.seek(SeekFrom::Start(offset))?;
        let header = match read_frame_header(&mut file, file_len - offset) {
            HeaderRead::Complete(h) => h,
            HeaderRead::IncompleteTail => {
                if mode.is_read_only() {
                    bail!("journal has incomplete tail at offset {offset}");
                }
                tracing::warn!(
                    path = %path.display(),
                    offset,
                    "truncating incomplete journal tail"
                );
                truncate_durable(path, offset).with_context(|| {
                    format!(
                        "truncate incomplete journal tail at offset {offset} in {}",
                        path.display()
                    )
                })?;
                break;
            }
            HeaderRead::Corrupt(err) => {
                if matches!(mode, ScanMode::Recover)
                    && !has_sealed_frame_header_after(&mut file, offset + 1, file_len)?
                {
                    tracing::warn!(
                        path = %path.display(),
                        offset,
                        error = %format_args!("{err:#}"),
                        "truncating torn journal tail with no following sealed header"
                    );
                    truncate_durable(path, offset).with_context(|| {
                        format!(
                            "truncate torn journal tail at offset {offset} in {}",
                            path.display()
                        )
                    })?;
                    break;
                }
                return Err(err).context("journal frame header corrupt");
            }
        };

        if header.generation != generation {
            bail!(
                "journal frame generation {} does not match file generation {}",
                header.generation,
                generation
            );
        }

        if header.sequence != next_seq {
            bail!(
                "journal frame sequence mismatch: expected {next_seq}, got {}",
                header.sequence
            );
        }

        if header.payload_len > MAX_FRAME_PAYLOAD {
            bail!(
                "journal frame payload length {} exceeds bound {}",
                header.payload_len,
                MAX_FRAME_PAYLOAD
            );
        }

        let payload_start = offset + FRAME_HEADER_LEN as u64;
        let payload_available = file_len.saturating_sub(payload_start);

        if header.payload_len as u64 > payload_available {
            // The unfinished payload can precede later established frames. Checking
            // only its first bytes would mistake a corrupted length for a torn tail
            // and discard those frames during recovery. Fail closed if any sealed
            // frame header survives in the remaining bytes.
            if has_sealed_frame_header_after(&mut file, payload_start, file_len)? {
                bail!(
                    "corrupt journal frame payload length {} at offset {offset} ({payload_available} bytes follow)",
                    header.payload_len
                );
            }
            if mode.is_read_only() {
                bail!(
                    "journal frame body short at offset {offset}: declared {} bytes, {} available",
                    header.payload_len,
                    payload_available
                );
            }
            tracing::warn!(
                path = %path.display(),
                offset,
                declared_len = header.payload_len,
                available = payload_available,
                "truncating incomplete journal frame tail"
            );
            truncate_durable(path, offset).with_context(|| {
                format!(
                    "truncate incomplete journal frame at offset {offset} in {}",
                    path.display()
                )
            })?;
            break;
        }

        payload.resize(header.payload_len, 0);
        file.read_exact(&mut payload)
            .context("read journal frame payload")?;

        let body_checksum = frame_body_checksum(
            header.generation,
            header.sequence,
            header.payload_len as u32,
            &payload,
        );
        if body_checksum != header.body_checksum {
            if matches!(mode, ScanMode::Recover)
                && !has_sealed_frame_header_after(&mut file, payload_start, file_len)?
            {
                tracing::warn!(
                    path = %path.display(),
                    offset,
                    generation = header.generation,
                    sequence = header.sequence,
                    "truncating torn journal tail with checksum mismatch and no following sealed header"
                );
                truncate_durable(path, offset).with_context(|| {
                    format!(
                        "truncate torn journal frame at offset {offset} in {}",
                        path.display()
                    )
                })?;
                break;
            }
            bail!(
                "journal frame body checksum mismatch at generation {} sequence {}",
                header.generation,
                header.sequence
            );
        }

        let id = JournalRecordId {
            generation: header.generation,
            sequence: header.sequence,
        };
        if !watermark.is_some_and(|mark| id <= mark) {
            let decoder =
                zstd::Decoder::new(Cursor::new(payload.as_slice())).with_context(|| {
                    format!(
                        "open zstd decoder for journal frame at generation {} sequence {}",
                        header.generation, header.sequence
                    )
                })?;
            let mut reader = BoundedReader {
                inner: decoder,
                read: 0,
                limit: MAX_FRAME_PAYLOAD,
            };
            replay(id, &mut reader)?;
            frames_replayed += 1;
        }

        offset += FRAME_HEADER_LEN as u64 + header.payload_len as u64;
        next_seq = next_seq.saturating_add(1);
    }

    if let Some(mark) = watermark
        && generation == mark.generation
        && next_seq <= mark.sequence
    {
        bail!(
            "journal generation {generation} ends at sequence {next_seq}, behind checkpoint watermark {}",
            mark.sequence
        );
    }

    Ok(JournalReplaySummary {
        generation,
        next_sequence: next_seq,
        durable_end: offset,
        frames_replayed,
    })
}

fn read_journal_header(file: &mut File) -> anyhow::Result<u64> {
    let mut buf = [0u8; JOURNAL_HEADER_LEN];
    file.read_exact(&mut buf)
        .context("read journal file header")?;

    let magic: [u8; 4] = buf[..4].try_into().unwrap();
    if magic != JOURNAL_MAGIC {
        bail!(
            "journal magic mismatch: expected {:?}, got {:?}",
            JOURNAL_MAGIC,
            magic
        );
    }

    let version = u32::from_le_bytes(buf[4..8].try_into().unwrap());
    if version != JOURNAL_FORMAT_VERSION {
        bail!("unsupported journal format version {version} (expected {JOURNAL_FORMAT_VERSION})");
    }

    Ok(u64::from_le_bytes(buf[8..16].try_into().unwrap()))
}

struct ParsedFrameHeader {
    generation: u64,
    sequence: u64,
    payload_len: usize,
    body_checksum: u32,
}

enum HeaderRead {
    Complete(ParsedFrameHeader),
    IncompleteTail,
    Corrupt(anyhow::Error),
}

fn has_sealed_frame_header_after(
    file: &mut File,
    start: u64,
    file_len: u64,
) -> anyhow::Result<bool> {
    if file_len.saturating_sub(start) < FRAME_HEADER_LEN as u64 {
        return Ok(false);
    }
    const CHUNK_LEN: usize = 64 * 1024;
    let overlap = FRAME_HEADER_LEN - 1;
    let mut buf = vec![0u8; CHUNK_LEN + overlap];
    let mut carry = 0usize;
    let mut remaining = file_len - start;
    file.seek(SeekFrom::Start(start))
        .context("seek journal for sealed frame scan")?;
    while remaining > 0 {
        let to_read = remaining.min(CHUNK_LEN as u64) as usize;
        file.read_exact(&mut buf[carry..carry + to_read])
            .context("read journal for sealed frame scan")?;
        let total = carry + to_read;
        if buf[..total]
            .windows(FRAME_HEADER_LEN)
            .any(frame_header_valid)
        {
            return Ok(true);
        }
        remaining -= to_read as u64;
        carry = total.min(overlap);
        buf.copy_within(total - carry..total, 0);
    }
    Ok(false)
}

fn frame_header_valid(bytes: &[u8]) -> bool {
    if bytes.len() < FRAME_HEADER_LEN {
        return false;
    }
    if bytes[..4] != FRAME_MAGIC {
        return false;
    }
    let generation = u64::from_le_bytes(bytes[4..12].try_into().expect("generation"));
    let sequence = u64::from_le_bytes(bytes[12..20].try_into().expect("sequence"));
    let payload_len = u32::from_le_bytes(bytes[20..24].try_into().expect("len"));
    let header_seal = u32::from_le_bytes(bytes[28..32].try_into().expect("seal"));
    header_seal == frame_header_seal(generation, sequence, payload_len)
        && payload_len as usize <= MAX_FRAME_PAYLOAD
}

fn read_frame_header(file: &mut File, remaining: u64) -> HeaderRead {
    if remaining < FRAME_HEADER_LEN as u64 {
        return HeaderRead::IncompleteTail;
    }

    let mut buf = [0u8; FRAME_HEADER_LEN];
    if let Err(err) = file.read_exact(&mut buf) {
        return if err.kind() == std::io::ErrorKind::UnexpectedEof {
            HeaderRead::IncompleteTail
        } else {
            HeaderRead::Corrupt(anyhow::Error::new(err).context("read frame header"))
        };
    }

    let magic: [u8; 4] = buf[..4].try_into().unwrap();
    if magic != FRAME_MAGIC {
        return HeaderRead::Corrupt(anyhow::anyhow!("journal frame magic mismatch"));
    }

    let generation = u64::from_le_bytes(buf[4..12].try_into().unwrap());
    let sequence = u64::from_le_bytes(buf[12..20].try_into().unwrap());
    let payload_len = u32::from_le_bytes(buf[20..24].try_into().unwrap()) as usize;
    let body_checksum = u32::from_le_bytes(buf[24..28].try_into().unwrap());
    let header_seal = u32::from_le_bytes(buf[28..32].try_into().unwrap());

    let expected_seal = frame_header_seal(generation, sequence, payload_len as u32);
    if header_seal != expected_seal {
        return HeaderRead::Corrupt(anyhow::anyhow!(
            "journal frame header seal mismatch at generation {generation} sequence {sequence}"
        ));
    }

    HeaderRead::Complete(ParsedFrameHeader {
        generation,
        sequence,
        payload_len,
        body_checksum,
    })
}

struct BoundedWriter<W> {
    inner: W,
    written: usize,
    limit: usize,
}

impl<W: Write> Write for BoundedWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if buf.len() > self.limit.saturating_sub(self.written) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("journal record exceeds {} byte bound", self.limit),
            ));
        }
        let n = self.inner.write(buf)?;
        self.written += n;
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

struct BoundedReader<R> {
    inner: R,
    read: usize,
    limit: usize,
}

impl<R: Read> Read for BoundedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let remaining = self.limit.saturating_sub(self.read);
        let probe = buf.len().min(remaining.saturating_add(1));
        let n = self.inner.read(&mut buf[..probe])?;
        if n > remaining {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "decompressed journal frame exceeds {} byte bound",
                    self.limit
                ),
            ));
        }
        self.read += n;
        Ok(n)
    }
}

fn write_frame_header(frame: &mut [u8], generation: u64, sequence: u64) {
    let payload_len = (frame.len() - FRAME_HEADER_LEN) as u32;
    let header_seal = frame_header_seal(generation, sequence, payload_len);
    let body_checksum = frame_body_checksum(
        generation,
        sequence,
        payload_len,
        &frame[FRAME_HEADER_LEN..],
    );
    frame[0..4].copy_from_slice(&FRAME_MAGIC);
    frame[4..12].copy_from_slice(&generation.to_le_bytes());
    frame[12..20].copy_from_slice(&sequence.to_le_bytes());
    frame[20..24].copy_from_slice(&payload_len.to_le_bytes());
    frame[24..28].copy_from_slice(&body_checksum.to_le_bytes());
    frame[28..32].copy_from_slice(&header_seal.to_le_bytes());
}

#[cfg(test)]
#[path = "tests/journal.rs"]
mod tests;
