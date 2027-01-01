use std::fs;
use std::io::{Cursor, Read, Write};
use std::path::Path;

use anyhow::{Context, bail};
use serde::Serialize;
use serde::de::DeserializeOwned;

use super::content::ContentId;
use super::format::{CODEC_FORMAT_VERSION, CODEC_MAGIC, MAX_CODEC_UNCOMPRESSED, payload_checksum};
use super::sync::replace_file;

const CODEC_HEADER_LEN: usize = 16;

/// Digest uncompressed CBOR for reuse decisions without buffering the record.
pub fn record_digest<T: Serialize + ?Sized>(value: &T) -> anyhow::Result<ContentId> {
    let mut hash = blake3::Hasher::new();
    ciborium::ser::into_writer(value, &mut hash)?;
    Ok(ContentId::from_bytes(*hash.finalize().as_bytes()))
}

/// Measure CBOR encoded byte length without allocating an output buffer.
pub fn cbor_encoded_len<T: Serialize + ?Sized>(value: &T) -> anyhow::Result<usize> {
    struct Counter(usize);
    impl Write for Counter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0 += buf.len();
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut counter = Counter(0);
    ciborium::ser::into_writer(value, &mut counter)?;
    Ok(counter.0)
}

/// Return whether `value`'s CBOR encoding fits in `budget` bytes without buffering.
pub fn fits_cbor_budget<T: Serialize + ?Sized>(value: &T, budget: usize) -> anyhow::Result<bool> {
    struct Counter {
        remaining: usize,
        exceeded: bool,
    }
    impl Write for Counter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if buf.len() > self.remaining {
                self.exceeded = true;
                return Err(std::io::Error::other("cbor budget exceeded"));
            }
            self.remaining -= buf.len();
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut counter = Counter {
        remaining: budget,
        exceeded: false,
    };
    let result = ciborium::ser::into_writer(value, &mut counter);
    if counter.exceeded {
        return Ok(false);
    }
    result?;
    Ok(true)
}

/// Read a typed value from a codec file (`TSCB` envelope, zstd-compressed self-describing CBOR).
pub fn read<T: DeserializeOwned>(path: &Path) -> anyhow::Result<T> {
    let meta = fs::metadata(path).with_context(|| format!("stat codec file {}", path.display()))?;
    let max_on_disk =
        CODEC_HEADER_LEN as u64 + u64::from(MAX_CODEC_UNCOMPRESSED as u32) + (16 * 1024 * 1024);
    if meta.len() > max_on_disk {
        bail!(
            "codec file size {} exceeds bound {}",
            meta.len(),
            max_on_disk
        );
    }
    let bytes = fs::read(path).with_context(|| format!("read codec file {}", path.display()))?;
    decode_file_bytes(&bytes).with_context(|| format!("decode codec file {}", path.display()))
}

/// Encode a value to on-disk codec bytes (for content-addressed reuse).
pub fn encode_to_file_bytes<T: Serialize + ?Sized>(value: &T) -> anyhow::Result<Vec<u8>> {
    encode_codec_file(value, |bytes| zstd::bulk::compress(bytes, 3))
}

/// Encode one value reusing an existing zstd compressor workspace.
pub fn encode_with_compressor<T: Serialize + ?Sized>(
    value: &T,
    compressor: &mut zstd::bulk::Compressor<'_>,
) -> anyhow::Result<Vec<u8>> {
    encode_codec_file(value, |bytes| compressor.compress(bytes))
}

/// Reuse compression workspace, not frame history: every slot must decode independently.
pub fn encode_batch<T: Serialize>(
    records: &[T],
) -> anyhow::Result<impl ExactSizeIterator<Item = anyhow::Result<Vec<u8>>>> {
    let mut compressor = zstd::bulk::Compressor::new(3)?;
    Ok(records
        .iter()
        .map(move |record| encode_codec_file(record, |bytes| compressor.compress(bytes))))
}

/// Atomically write a typed value to `path` with magic/epoch, size bound, checksum, compression, and durable replace.
pub fn write_atomic<T: Serialize + ?Sized>(path: &Path, value: &T) -> anyhow::Result<()> {
    let file_bytes = encode_to_file_bytes(value)?;
    write_encoded_atomic(path, &file_bytes)
}

/// Publish already encoded bytes without repeating serialization and compression.
pub fn write_encoded_atomic(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    replace_file(path, |file| file.write_all(bytes))
        .with_context(|| format!("replace encoded file {}", path.display()))
}

fn encode_codec_file<T: Serialize + ?Sized>(
    value: &T,
    compress: impl FnOnce(&[u8]) -> std::io::Result<Vec<u8>>,
) -> anyhow::Result<Vec<u8>> {
    let mut cbor = Vec::new();
    ciborium::ser::into_writer(value, &mut cbor).context("encode value as CBOR")?;
    if cbor.len() > MAX_CODEC_UNCOMPRESSED {
        bail!(
            "uncompressed CBOR size {} exceeds {} byte bound; split the artifact into smaller typed codec files",
            cbor.len(),
            MAX_CODEC_UNCOMPRESSED
        );
    }

    let checksum = payload_checksum(&cbor);
    let compressed = compress(&cbor).context("zstd-compress codec payload")?;

    let mut out = Vec::with_capacity(CODEC_HEADER_LEN + compressed.len());
    out.extend_from_slice(&CODEC_MAGIC);
    out.extend_from_slice(&CODEC_FORMAT_VERSION.to_le_bytes());
    out.extend_from_slice(&(cbor.len() as u32).to_le_bytes());
    out.extend_from_slice(&checksum.to_le_bytes());
    out.extend_from_slice(&compressed);
    Ok(out)
}

pub fn decode_file_bytes<T: DeserializeOwned>(bytes: &[u8]) -> anyhow::Result<T> {
    let cbor = decode_cbor_bytes(bytes)?;
    ciborium::de::from_reader(Cursor::new(&cbor)).context("decode CBOR value")
}

/// Decodes a codec record and returns the BLAKE3 digest of its uncompressed CBOR bytes.
pub fn decode_file_bytes_with_digest<T: DeserializeOwned>(
    bytes: &[u8],
) -> anyhow::Result<(T, ContentId)> {
    let cbor = decode_cbor_bytes(bytes)?;
    let digest = ContentId::from_bytes(*blake3::hash(&cbor).as_bytes());
    let value = ciborium::de::from_reader(Cursor::new(&cbor)).context("decode CBOR value")?;
    Ok((value, digest))
}

fn decode_cbor_bytes(bytes: &[u8]) -> anyhow::Result<Vec<u8>> {
    if bytes.len() < CODEC_HEADER_LEN {
        bail!("codec file too short");
    }

    let magic: [u8; 4] = bytes[..4].try_into().unwrap();
    if magic != CODEC_MAGIC {
        bail!(
            "codec magic mismatch: expected {:?}, got {:?}",
            CODEC_MAGIC,
            magic
        );
    }

    let version = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
    if version != CODEC_FORMAT_VERSION {
        bail!("unsupported codec format version {version} (expected {CODEC_FORMAT_VERSION})");
    }

    let uncompressed_len = u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize;
    if uncompressed_len > MAX_CODEC_UNCOMPRESSED {
        bail!("declared uncompressed size {uncompressed_len} exceeds bound");
    }

    let expected_checksum = u32::from_le_bytes(bytes[12..16].try_into().unwrap());
    let compressed = &bytes[16..];

    let cbor = decompress_codec_payload(compressed, uncompressed_len)
        .context("zstd-decompress codec payload")?;

    let checksum = payload_checksum(&cbor);
    if checksum != expected_checksum {
        bail!("codec payload checksum mismatch");
    }

    Ok(cbor)
}

/// Stream-decompress with a hard ceiling so hostile zstd cannot allocate past the codec bound.
fn decompress_codec_payload(compressed: &[u8], expected_len: usize) -> anyhow::Result<Vec<u8>> {
    let mut decoder = zstd::Decoder::new(Cursor::new(compressed)).context("open zstd decoder")?;
    let mut out = Vec::with_capacity(expected_len.min(4096));
    let mut buf = [0u8; 65_536];

    loop {
        let read = decoder.read(&mut buf).context("read zstd codec chunk")?;
        if read == 0 {
            break;
        }
        let new_len = out
            .len()
            .checked_add(read)
            .ok_or_else(|| anyhow::anyhow!("decompressed codec payload length overflow"))?;
        if new_len > MAX_CODEC_UNCOMPRESSED {
            bail!(
                "decompressed codec payload exceeds {} byte bound",
                MAX_CODEC_UNCOMPRESSED
            );
        }
        out.extend_from_slice(&buf[..read]);
    }

    if out.len() != expected_len {
        bail!(
            "uncompressed length mismatch: header {expected_len}, actual {}",
            out.len()
        );
    }
    Ok(out)
}
