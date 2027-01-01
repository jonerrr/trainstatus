//! Columnar full-fidelity vehicle telemetry and GPS sample store.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::Path,
    sync::Arc,
};

use anyhow::{Context, ensure};
use jiff::Timestamp;
use moka::sync::Cache;
use serde::{Deserialize, Serialize, de::DeserializeOwned, ser::SerializeSeq};

use super::{
    history::{GpsSample, ObservationSample},
    identity::RunId,
    native_types::{MtaBus, MtaSubway, NjtBus, RunSample, SourceSpec},
    types::{
        position::{MtaBusSampleData, MtaSubwaySampleData, NjtBusSampleData, OccupancyStatus},
        trip::SubwayStopStatus,
    },
};
use crate::{
    source::Source,
    storage::{
        blocks::{BlockStore, RecordRef},
        content::ContentId,
    },
};

pub const PAGE_SAMPLES: usize = 256;
pub const COORD_E7_SCALE: f64 = 1e7;
pub const MAX_LON_E7: i32 = 1_800_000_000;
pub const MAX_LAT_E7: i32 = 900_000_000;
const NODE_ITEMS: usize = 64;
const MAX_HEIGHT: u8 = 16;

/// Fixed-point WGS84 coordinate stored as `1e-7` degree signed integers (~1.1 cm resolution).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PointE7(pub i32, pub i32);

impl PointE7 {
    pub fn lon(self) -> i32 {
        self.0
    }

    pub fn lat(self) -> i32 {
        self.1
    }

    pub fn from_degrees(lon: f64, lat: f64) -> Option<Self> {
        if !lon.is_finite()
            || !lat.is_finite()
            || !(-180.0..=180.0).contains(&lon)
            || !(-90.0..=90.0).contains(&lat)
        {
            return None;
        }
        Some(Self(
            (lon * COORD_E7_SCALE).round() as i32,
            (lat * COORD_E7_SCALE).round() as i32,
        ))
    }

    pub fn from_point(point: geo::Point<f64>) -> Option<Self> {
        Self::from_degrees(point.x(), point.y())
    }

    pub fn to_point(self) -> geo::Point<f64> {
        geo::Point::new(
            f64::from(self.0) / COORD_E7_SCALE,
            f64::from(self.1) / COORD_E7_SCALE,
        )
    }

    pub fn validate(self) -> anyhow::Result<Self> {
        ensure!(
            (-MAX_LON_E7..=MAX_LON_E7).contains(&self.0)
                && (-MAX_LAT_E7..=MAX_LAT_E7).contains(&self.1),
            "fixed-point coordinate ({}, {}) exceeds WGS84 bounds",
            self.0,
            self.1
        );
        Ok(self)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct SamplePage {
    first_us: i64,
    last_us: i64,
    record: RecordRef,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Summary {
    first_us: i64,
    last_us: i64,
    pages: u64,
    height: u8,
}

/// Sealed immutable root of a run's interval-indexed sample tree.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SampleRoot {
    summary: Summary,
    record: RecordRef,
}

/// Unsealed in-memory sample retained in a series tail before page packing.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(bound(
    serialize = "S::Sample: Serialize",
    deserialize = "S::Sample: DeserializeOwned"
))]
pub struct TailEntry<S: SourceSpec> {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub point: Option<PointE7>,
    pub vehicle_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_id: Option<String>,
    #[serde(with = "super::compact")]
    pub data: S::Sample,
}

/// Sealed interval-index tree plus bounded unsealed tail for one run.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(bound(
    serialize = "S::Sample: Serialize",
    deserialize = "S::Sample: DeserializeOwned"
))]
pub struct SampleSeries<S: SourceSpec> {
    pub root: Option<Arc<SampleRoot>>,
    pub tail: BTreeMap<i64, TailEntry<S>>,
}

impl<S: SourceSpec> Default for SampleSeries<S> {
    fn default() -> Self {
        Self {
            root: None,
            tail: BTreeMap::new(),
        }
    }
}

impl<S: SourceSpec> SampleSeries<S> {
    /// Creates a series backed only by an already-sealed descriptor root.
    pub fn from_root(root: Option<Arc<SampleRoot>>) -> Self {
        Self {
            root,
            tail: BTreeMap::new(),
        }
    }

    /// Inserts a sample into the tail, keeping first-wins semantics at equal timestamps.
    pub fn insert(&mut self, sample: RunSample<S>) {
        self.tail
            .entry(sample.observed_at.as_microsecond())
            .or_insert_with(|| TailEntry {
                point: sample.point,
                vehicle_id: sample.vehicle_id,
                stop_id: sample.stop_id,
                data: sample.data,
            });
    }

    /// Latest timestamp present in either the unsealed tail or the sealed root summary.
    pub fn latest_us(&self) -> Option<i64> {
        self.tail
            .keys()
            .next_back()
            .copied()
            .into_iter()
            .chain(self.root.as_ref().map(|root| root.summary.last_us))
            .max()
    }
}

/// Shared sample handles for unlocked history reads and archive retirement.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum SourceSampleSeries {
    MtaBus(Arc<SampleSeries<MtaBus>>),
    MtaSubway(Arc<SampleSeries<MtaSubway>>),
    NjtBus(Arc<SampleSeries<NjtBus>>),
}

impl SourceSampleSeries {
    pub fn source(&self) -> Source {
        match self {
            Self::MtaBus(_) => Source::MtaBus,
            Self::MtaSubway(_) => Source::MtaSubway,
            Self::NjtBus(_) => Source::NjtBus,
        }
    }

    /// Creates an empty series for `source`.
    pub fn empty(source: Source) -> Self {
        Self::from_root(source, None)
    }

    /// Creates a sealed-only series for `source` from a durable root.
    pub fn from_root(source: Source, root: Option<Arc<SampleRoot>>) -> Self {
        match source {
            Source::MtaBus => Self::MtaBus(Arc::new(SampleSeries::from_root(root))),
            Source::MtaSubway => Self::MtaSubway(Arc::new(SampleSeries::from_root(root))),
            Source::NjtBus => Self::NjtBus(Arc::new(SampleSeries::from_root(root))),
        }
    }

    /// Reads the latest located GPS anchor in `[at - 5 min, at]`.
    pub fn latest_anchor(
        &self,
        store: &SampleStore,
        at: Timestamp,
    ) -> anyhow::Result<Option<GpsSample>> {
        with_source!(Self, self, |series| store.latest_anchor(series, at))
    }

    /// Reads the latest full observation sample in `[at - 5 min, at]`.
    pub fn latest_observation(
        &self,
        store: &SampleStore,
        at: Timestamp,
    ) -> anyhow::Result<Option<ObservationSample>> {
        with_source!(Self, self, |series| store.latest_observation(series, at))
    }

    /// Reads all observation samples retained in this hot series.
    pub fn all(&self, store: &SampleStore) -> anyhow::Result<Vec<ObservationSample>> {
        with_source!(Self, self, |series| store.all(series))
    }

    /// Reads all observation samples in inclusive `[start, end]`.
    pub fn window(
        &self,
        store: &SampleStore,
        start: Timestamp,
        end: Timestamp,
    ) -> anyhow::Result<Vec<ObservationSample>> {
        with_source!(Self, self, |series| store.window(series, start, end))
    }
}

/// Prepared page seal carrying both the new root and bounded unsealed remainder.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(bound(
    serialize = "S::Sample: Serialize",
    deserialize = "S::Sample: DeserializeOwned"
))]
pub struct SampleSeal<S: SourceSpec> {
    pub run: RunId,
    pub series: SampleSeries<S>,
}

#[derive(Serialize, Deserialize)]
enum Node {
    Leaf(Vec<SamplePage>),
    Branch(Vec<SampleRoot>),
}

#[derive(Serialize)]
enum NodeRecord<'a> {
    Leaf(&'a [SamplePage]),
    Branch(ResolvedChildren<'a>),
}

#[derive(Serialize)]
struct RootRecord<'a> {
    summary: &'a Summary,
    record: &'a RecordRef,
}

struct ResolvedChildren<'a> {
    plan: &'a Plan,
    children: &'a [Link],
    locations: &'a [Option<RecordRef>],
}

impl Serialize for ResolvedChildren<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut sequence = serializer.serialize_seq(Some(self.children.len()))?;
        for child in self.children {
            let root = self
                .plan
                .reference(child, self.locations)
                .map_err(serde::ser::Error::custom)?;
            sequence.serialize_element(&root)?;
        }
        sequence.end()
    }
}

/// Source-specific columnar page encoding hook.
pub trait SamplePageCodec: SourceSpec {
    type PagePayload: Serialize + DeserializeOwned;

    fn encode_payload(entries: &[&TailEntry<Self>]) -> Self::PagePayload;
    fn decode_payload(
        payload: Self::PagePayload,
        count: usize,
    ) -> anyhow::Result<Vec<Self::Sample>>;
}

#[derive(Serialize, Deserialize)]
struct EncodedPage<P> {
    c: u16,
    t0: i64,
    ts: u32,
    dt: Vec<u64>,
    xy: CoordColumn,
    v: DictRleColumn,
    s: OptDictRleColumn,
    p: P,
}

#[derive(Deserialize)]
struct AnchorPage {
    c: u16,
    t0: i64,
    ts: u32,
    dt: Vec<u64>,
    xy: CoordColumn,
}

#[derive(Serialize, Deserialize)]
enum CoordColumn {
    None,
    All {
        #[serde(with = "serde_bytes")]
        lon: Vec<u8>,
        #[serde(with = "serde_bytes")]
        lat: Vec<u8>,
    },
    Sparse {
        #[serde(with = "serde_bytes")]
        present: Vec<u8>,
        #[serde(with = "serde_bytes")]
        lon: Vec<u8>,
        #[serde(with = "serde_bytes")]
        lat: Vec<u8>,
    },
}

impl CoordColumn {
    fn encode(points: impl Iterator<Item = Option<PointE7>>, count: usize) -> Self {
        let mut lons = Vec::new();
        let mut lats = Vec::new();
        let mut present = vec![0u8; count.div_ceil(8)];
        let mut present_count = 0usize;
        for (idx, point) in points.enumerate() {
            if let Some(point) = point {
                present[idx / 8] |= 1u8 << (idx % 8);
                lons.push(point.lon());
                lats.push(point.lat());
                present_count += 1;
            }
        }
        if present_count == 0 {
            Self::None
        } else if present_count == count {
            Self::All {
                lon: encode_e7_deltas(&lons),
                lat: encode_e7_deltas(&lats),
            }
        } else {
            Self::Sparse {
                present,
                lon: encode_e7_deltas(&lons),
                lat: encode_e7_deltas(&lats),
            }
        }
    }

    fn decode(self, count: usize) -> anyhow::Result<Vec<Option<PointE7>>> {
        match self {
            Self::None => Ok(vec![None; count]),
            Self::All { lon, lat } => {
                let lons = decode_e7_deltas(&lon, count, MAX_LON_E7)?;
                let lats = decode_e7_deltas(&lat, count, MAX_LAT_E7)?;
                Ok(lons
                    .into_iter()
                    .zip(lats)
                    .map(|(x, y)| Some(PointE7(x, y)))
                    .collect())
            }
            Self::Sparse { present, lon, lat } => {
                let present_count = validate_sparse_mask(&present, count)?;
                let lons = decode_e7_deltas(&lon, present_count, MAX_LON_E7)?;
                let lats = decode_e7_deltas(&lat, present_count, MAX_LAT_E7)?;
                let mut out = Vec::with_capacity(count);
                let mut dense_idx = 0usize;
                for idx in 0..count {
                    if (present[idx / 8] >> (idx % 8)) & 1 == 1 {
                        out.push(Some(PointE7(lons[dense_idx], lats[dense_idx])));
                        dense_idx += 1;
                    } else {
                        out.push(None);
                    }
                }
                Ok(out)
            }
        }
    }

    fn latest_in_range(
        &self,
        count: usize,
        start_idx: usize,
        end_idx: usize,
    ) -> anyhow::Result<Option<(usize, PointE7)>> {
        if start_idx >= end_idx || end_idx > count {
            return Ok(None);
        }
        match self {
            Self::None => Ok(None),
            Self::All { lon, lat } => {
                let target = end_idx - 1;
                let x = decode_e7_delta_at(lon, count, target, MAX_LON_E7)?;
                let y = decode_e7_delta_at(lat, count, target, MAX_LAT_E7)?;
                Ok(Some((target, PointE7(x, y))))
            }
            Self::Sparse { present, lon, lat } => {
                let present_count = validate_sparse_mask(present, count)?;
                let mut target = None;
                for idx in (start_idx..end_idx).rev() {
                    if (present[idx / 8] >> (idx % 8)) & 1 == 1 {
                        target = Some(idx);
                        break;
                    }
                }
                let Some(idx) = target else {
                    return Ok(None);
                };
                let byte = idx / 8;
                let preceding: u32 = present[..byte].iter().map(|b| b.count_ones()).sum();
                let partial = present[byte] & ((1u8 << (idx % 8)) - 1);
                let dense_idx = (preceding + partial.count_ones()) as usize;
                let x = decode_e7_delta_at(lon, present_count, dense_idx, MAX_LON_E7)?;
                let y = decode_e7_delta_at(lat, present_count, dense_idx, MAX_LAT_E7)?;
                Ok(Some((idx, PointE7(x, y))))
            }
        }
    }
}

fn validate_sparse_mask(present: &[u8], count: usize) -> anyhow::Result<usize> {
    ensure!(
        present.len() == count.div_ceil(8),
        "invalid sparse coordinate mask length"
    );
    let rem = count % 8;
    if rem != 0 {
        let valid_mask = (1u8 << rem) - 1;
        ensure!(
            present[present.len() - 1] & !valid_mask == 0,
            "sparse coordinate mask has trailing bits"
        );
    }
    let mut ones = 0usize;
    for (byte_idx, &byte) in present.iter().enumerate() {
        let bits = byte.count_ones() as usize;
        let max_bits = (count - byte_idx * 8).min(8);
        ones += bits.min(max_bits);
    }
    Ok(ones)
}

fn zigzag_encode(delta: i64) -> u64 {
    ((delta << 1) ^ (delta >> 63)) as u64
}

fn zigzag_decode(encoded: u64) -> i64 {
    ((encoded >> 1) as i64) ^ (-((encoded & 1) as i64))
}

fn push_varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push((value as u8 & 0x7f) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

fn read_varint(bytes: &[u8], cursor: &mut usize) -> anyhow::Result<u64> {
    let mut value = 0u64;
    let mut shift = 0u32;
    loop {
        let &byte = bytes.get(*cursor).context("truncated coordinate varint")?;
        *cursor += 1;
        if shift == 63 && byte > 1 {
            anyhow::bail!("coordinate varint overflow");
        }
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Ok(value);
        }
        shift += 7;
    }
}

fn encode_e7_deltas(values: &[i32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(values.len() * 2);
    let mut prev = 0i64;
    for &value in values {
        let cur = i64::from(value);
        let delta = cur - prev;
        prev = cur;
        push_varint(&mut out, zigzag_encode(delta));
    }
    out
}

fn decode_e7_deltas(bytes: &[u8], count: usize, max_abs: i32) -> anyhow::Result<Vec<i32>> {
    let mut cursor = 0usize;
    let mut cur = 0i64;
    let max = i64::from(max_abs);
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        let delta = zigzag_decode(read_varint(bytes, &mut cursor)?);
        cur = cur
            .checked_add(delta)
            .context("coordinate delta overflow")?;
        ensure!(
            (-max..=max).contains(&cur),
            "decoded coordinate {cur} exceeds WGS84 bound"
        );
        out.push(cur as i32);
    }
    ensure!(
        cursor == bytes.len(),
        "coordinate stream has trailing bytes"
    );
    Ok(out)
}

fn decode_e7_delta_at(
    bytes: &[u8],
    count: usize,
    target: usize,
    max_abs: i32,
) -> anyhow::Result<i32> {
    ensure!(target < count, "invalid coordinate index");
    let mut cursor = 0usize;
    let mut cur = 0i64;
    let max = i64::from(max_abs);
    let mut result = None;
    for idx in 0..count {
        let delta = zigzag_decode(read_varint(bytes, &mut cursor)?);
        cur = cur
            .checked_add(delta)
            .context("coordinate delta overflow")?;
        ensure!(
            (-max..=max).contains(&cur),
            "decoded coordinate {cur} exceeds WGS84 bound"
        );
        if idx == target {
            result = Some(cur as i32);
        }
    }
    ensure!(
        cursor == bytes.len(),
        "coordinate stream has trailing bytes"
    );
    Ok(result.expect("validated target < count"))
}

fn encode_f32_planes(values: &[f32]) -> Vec<u8> {
    let n = values.len();
    let mut out = vec![0u8; n * 4];
    let mut prev = 0u32;
    for (idx, &value) in values.iter().enumerate() {
        let bits = value.to_bits();
        let bytes = (bits ^ prev).to_be_bytes();
        prev = bits;
        for plane in 0..4 {
            out[plane * n + idx] = bytes[plane];
        }
    }
    out
}

fn decode_f32_planes(bytes: &[u8], count: usize) -> anyhow::Result<Vec<f32>> {
    ensure!(bytes.len() == count * 4, "invalid f32 plane byte length");
    let mut out = Vec::with_capacity(count);
    let mut prev = 0u32;
    for idx in 0..count {
        let mut buf = [0u8; 4];
        for plane in 0..4 {
            buf[plane] = bytes[plane * count + idx];
        }
        let bits = prev ^ u32::from_be_bytes(buf);
        prev = bits;
        out.push(f32::from_bits(bits));
    }
    Ok(out)
}

#[derive(Serialize, Deserialize)]
struct RleColumn<T>(Vec<(T, u16)>);

impl<T: PartialEq + Clone> RleColumn<T> {
    fn encode(iter: impl IntoIterator<Item = T>) -> Self {
        let mut runs: Vec<(T, u16)> = Vec::new();
        for item in iter {
            if let Some((last, len)) = runs.last_mut()
                && *last == item
            {
                *len += 1;
            } else {
                runs.push((item, 1));
            }
        }
        Self(runs)
    }

    fn decode(self, expected_count: usize) -> anyhow::Result<Vec<T>> {
        let mut out = Vec::with_capacity(expected_count);
        for (value, len) in self.0 {
            ensure!(len > 0, "RLE run length must be positive");
            let count = usize::from(len);
            ensure!(
                out.len() + count <= expected_count,
                "RLE column exceeds page sample count"
            );
            for _ in 0..count {
                out.push(value.clone());
            }
        }
        ensure!(
            out.len() == expected_count,
            "RLE column shorter than page sample count"
        );
        Ok(out)
    }
}

#[derive(Serialize, Deserialize)]
struct DictRleColumn {
    dict: Vec<String>,
    runs: Vec<(u16, u16)>,
}

impl DictRleColumn {
    fn encode<'a>(iter: impl IntoIterator<Item = &'a str>) -> Self {
        let mut dict = Vec::new();
        let mut index_by_val: HashMap<String, u16> = HashMap::new();
        let mut runs: Vec<(u16, u16)> = Vec::new();
        for item in iter {
            let code = if let Some(&idx) = index_by_val.get(item) {
                idx
            } else {
                let idx = dict.len() as u16;
                dict.push(item.to_owned());
                index_by_val.insert(item.to_owned(), idx);
                idx
            };
            if let Some((last, len)) = runs.last_mut()
                && *last == code
            {
                *len += 1;
            } else {
                runs.push((code, 1));
            }
        }
        Self { dict, runs }
    }

    fn decode(self, expected_count: usize) -> anyhow::Result<Vec<String>> {
        let mut out = Vec::with_capacity(expected_count);
        for (idx, len) in self.runs {
            ensure!(len > 0, "dict RLE run length must be positive");
            let value = self
                .dict
                .get(usize::from(idx))
                .context("dict RLE index out of bounds")?;
            let count = usize::from(len);
            ensure!(
                out.len() + count <= expected_count,
                "dict RLE column exceeds page sample count"
            );
            for _ in 0..count {
                out.push(value.clone());
            }
        }
        ensure!(
            out.len() == expected_count,
            "dict RLE column shorter than page sample count"
        );
        Ok(out)
    }
}

#[derive(Serialize, Deserialize)]
struct OptDictRleColumn {
    dict: Vec<String>,
    runs: Vec<(u16, u16)>,
}

impl OptDictRleColumn {
    fn encode<'a>(iter: impl IntoIterator<Item = Option<&'a str>>) -> Self {
        let mut dict = Vec::new();
        let mut index_by_val: HashMap<String, u16> = HashMap::new();
        let mut runs: Vec<(u16, u16)> = Vec::new();
        for item in iter {
            let code = match item {
                None => 0,
                Some(val) => {
                    if let Some(&idx) = index_by_val.get(val) {
                        idx
                    } else {
                        let idx = (dict.len() + 1) as u16;
                        dict.push(val.to_owned());
                        index_by_val.insert(val.to_owned(), idx);
                        idx
                    }
                }
            };
            if let Some((last, len)) = runs.last_mut()
                && *last == code
            {
                *len += 1;
            } else {
                runs.push((code, 1));
            }
        }
        Self { dict, runs }
    }

    fn decode(self, expected_count: usize) -> anyhow::Result<Vec<Option<String>>> {
        let mut out = Vec::with_capacity(expected_count);
        for (code, len) in self.runs {
            ensure!(len > 0, "optional dict RLE run length must be positive");
            let value = match code {
                0 => None,
                other => Some(
                    self.dict
                        .get(usize::from(other - 1))
                        .context("optional dict RLE index out of bounds")?
                        .clone(),
                ),
            };
            let count = usize::from(len);
            ensure!(
                out.len() + count <= expected_count,
                "optional dict RLE column exceeds page sample count"
            );
            for _ in 0..count {
                out.push(value.clone());
            }
        }
        ensure!(
            out.len() == expected_count,
            "optional dict RLE column shorter than page sample count"
        );
        Ok(out)
    }
}

#[derive(Serialize, Deserialize)]
enum OptF32Column {
    None,
    All(#[serde(with = "serde_bytes")] Vec<u8>),
    Sparse {
        #[serde(with = "serde_bytes")]
        present: Vec<u8>,
        #[serde(with = "serde_bytes")]
        values: Vec<u8>,
    },
}

impl OptF32Column {
    fn encode(values: impl Iterator<Item = Option<f32>>, count: usize) -> Self {
        let mut dense = Vec::new();
        let mut present = vec![0u8; count.div_ceil(8)];
        for (idx, value) in values.enumerate() {
            if let Some(value) = value {
                present[idx / 8] |= 1u8 << (idx % 8);
                dense.push(value);
            }
        }
        if dense.is_empty() {
            Self::None
        } else if dense.len() == count {
            Self::All(encode_f32_planes(&dense))
        } else {
            Self::Sparse {
                present,
                values: encode_f32_planes(&dense),
            }
        }
    }

    fn decode(self, count: usize) -> anyhow::Result<Vec<Option<f32>>> {
        match self {
            Self::None => Ok(vec![None; count]),
            Self::All(bytes) => Ok(decode_f32_planes(&bytes, count)?
                .into_iter()
                .map(Some)
                .collect()),
            Self::Sparse { present, values } => {
                let present_count = validate_sparse_mask(&present, count)?;
                let decoded = decode_f32_planes(&values, present_count)?;
                let mut out = Vec::with_capacity(count);
                let mut dense_idx = 0usize;
                for idx in 0..count {
                    if (present[idx / 8] >> (idx % 8)) & 1 == 1 {
                        out.push(Some(decoded[dense_idx]));
                        dense_idx += 1;
                    } else {
                        out.push(None);
                    }
                }
                Ok(out)
            }
        }
    }
}

#[derive(Serialize, Deserialize)]
pub struct MtaBusPagePayload {
    deviation: RleColumn<Option<i32>>,
    bearing: OptF32Column,
    passengers: RleColumn<Option<i32>>,
    capacity: RleColumn<Option<i32>>,
    status: OptDictRleColumn,
    phase: OptDictRleColumn,
}

impl SamplePageCodec for MtaBus {
    type PagePayload = MtaBusPagePayload;

    fn encode_payload(entries: &[&TailEntry<Self>]) -> Self::PagePayload {
        MtaBusPagePayload {
            deviation: RleColumn::encode(entries.iter().map(|entry| entry.data.deviation)),
            bearing: OptF32Column::encode(
                entries.iter().map(|entry| entry.data.bearing),
                entries.len(),
            ),
            passengers: RleColumn::encode(entries.iter().map(|entry| entry.data.passengers)),
            capacity: RleColumn::encode(entries.iter().map(|entry| entry.data.capacity)),
            status: OptDictRleColumn::encode(
                entries.iter().map(|entry| entry.data.status.as_deref()),
            ),
            phase: OptDictRleColumn::encode(
                entries.iter().map(|entry| entry.data.phase.as_deref()),
            ),
        }
    }

    fn decode_payload(
        payload: Self::PagePayload,
        count: usize,
    ) -> anyhow::Result<Vec<Self::Sample>> {
        let deviations = payload.deviation.decode(count)?;
        let bearings = payload.bearing.decode(count)?;
        let passengers = payload.passengers.decode(count)?;
        let capacities = payload.capacity.decode(count)?;
        let statuses = payload.status.decode(count)?;
        let phases = payload.phase.decode(count)?;
        Ok((0..count)
            .map(|i| MtaBusSampleData {
                deviation: deviations[i],
                bearing: bearings[i],
                passengers: passengers[i],
                capacity: capacities[i],
                status: statuses[i].clone(),
                phase: phases[i].clone(),
            })
            .collect())
    }
}

#[derive(Serialize, Deserialize)]
pub struct NjtBusPagePayload {
    deviation: RleColumn<Option<i32>>,
    occupancy: RleColumn<u8>,
}

impl SamplePageCodec for NjtBus {
    type PagePayload = NjtBusPagePayload;

    fn encode_payload(entries: &[&TailEntry<Self>]) -> Self::PagePayload {
        NjtBusPagePayload {
            deviation: RleColumn::encode(entries.iter().map(|entry| entry.data.deviation)),
            occupancy: RleColumn::encode(
                entries
                    .iter()
                    .map(|entry| entry.data.occupancy_status.to_u8()),
            ),
        }
    }

    fn decode_payload(
        payload: Self::PagePayload,
        count: usize,
    ) -> anyhow::Result<Vec<Self::Sample>> {
        let deviations = payload.deviation.decode(count)?;
        let occupancies = payload.occupancy.decode(count)?;
        let mut out = Vec::with_capacity(count);
        for (deviation, code) in deviations.into_iter().zip(occupancies) {
            out.push(NjtBusSampleData {
                deviation,
                occupancy_status: OccupancyStatus::from_u8(code)?,
            });
        }
        Ok(out)
    }
}

#[derive(Serialize, Deserialize)]
pub struct MtaSubwayPagePayload {
    assigned: RleColumn<bool>,
    status_other: Vec<String>,
    status_runs: Vec<(u16, u16)>,
}

impl SamplePageCodec for MtaSubway {
    type PagePayload = MtaSubwayPagePayload;

    fn encode_payload(entries: &[&TailEntry<Self>]) -> Self::PagePayload {
        let mut status_other = Vec::new();
        let mut other_idx: HashMap<&str, u16> = HashMap::new();
        let mut status_runs: Vec<(u16, u16)> = Vec::new();
        for entry in entries {
            let code = match &entry.data.status {
                None => 0,
                Some(status) => match status.to_code() {
                    Ok(known) => u16::from(known) + 1,
                    Err(raw) => {
                        if let Some(&idx) = other_idx.get(raw) {
                            idx
                        } else {
                            let idx = (status_other.len() + 6) as u16;
                            status_other.push(raw.to_owned());
                            other_idx.insert(raw, idx);
                            idx
                        }
                    }
                },
            };
            if let Some((last, len)) = status_runs.last_mut()
                && *last == code
            {
                *len += 1;
            } else {
                status_runs.push((code, 1));
            }
        }
        MtaSubwayPagePayload {
            assigned: RleColumn::encode(entries.iter().map(|entry| entry.data.assigned)),
            status_other,
            status_runs,
        }
    }

    fn decode_payload(
        payload: Self::PagePayload,
        count: usize,
    ) -> anyhow::Result<Vec<Self::Sample>> {
        let assigned = payload.assigned.decode(count)?;
        let mut statuses = Vec::with_capacity(count);
        for (code, len) in payload.status_runs {
            ensure!(len > 0, "subway status RLE run length must be positive");
            let status = match code {
                0 => None,
                1..=5 => Some(SubwayStopStatus::from_code((code - 1) as u8)?),
                other => Some(SubwayStopStatus::Other(
                    payload
                        .status_other
                        .get(usize::from(other - 6))
                        .context("subway status other index out of bounds")?
                        .clone(),
                )),
            };
            let run_len = usize::from(len);
            ensure!(
                statuses.len() + run_len <= count,
                "subway status RLE exceeds page sample count"
            );
            for _ in 0..run_len {
                statuses.push(status.clone());
            }
        }
        ensure!(
            statuses.len() == count,
            "subway status RLE shorter than page sample count"
        );
        Ok(assigned
            .into_iter()
            .zip(statuses)
            .map(|(assigned, status)| MtaSubwaySampleData { assigned, status })
            .collect())
    }
}

fn encode_page<S: SamplePageCodec>(slice: &[(i64, &TailEntry<S>)]) -> EncodedPage<S::PagePayload> {
    let count = slice.len();
    let t0 = slice[0].0;
    let ts = if slice.iter().all(|(t, _)| t % 1_000_000 == 0) {
        1_000_000
    } else {
        1
    };
    let dt: Vec<u64> = slice
        .windows(2)
        .map(|pair| {
            let diff = i128::from(pair[1].0) - i128::from(pair[0].0);
            debug_assert!(diff > 0);
            (diff / i128::from(ts)) as u64
        })
        .collect();
    let entries: Vec<&TailEntry<S>> = slice.iter().map(|(_, entry)| *entry).collect();
    EncodedPage {
        c: count as u16,
        t0,
        ts,
        dt,
        xy: CoordColumn::encode(entries.iter().map(|entry| entry.point), count),
        v: DictRleColumn::encode(entries.iter().map(|entry| entry.vehicle_id.as_str())),
        s: OptDictRleColumn::encode(entries.iter().map(|entry| entry.stop_id.as_deref())),
        p: S::encode_payload(&entries),
    }
}

fn decode_timestamps(
    c: u16,
    t0: i64,
    ts: u32,
    dt: &[u64],
    page: &SamplePage,
) -> anyhow::Result<Vec<i64>> {
    let count = usize::from(c);
    ensure!(
        count > 0 && count <= PAGE_SAMPLES,
        "invalid sample page count"
    );
    ensure!(
        ts == 1 || ts == 1_000_000,
        "invalid sample page timestamp scale"
    );
    ensure!(dt.len() + 1 == count, "sample page delta count mismatch");
    ensure!(t0 == page.first_us, "sample page first timestamp mismatch");
    let mut times = Vec::with_capacity(count);
    let mut cur = t0;
    times.push(cur);
    for &delta in dt {
        ensure!(delta > 0, "sample page timestamps are not strictly ordered");
        let step = i128::from(delta)
            .checked_mul(i128::from(ts))
            .context("sample timestamp step overflow")?;
        cur = i64::try_from(i128::from(cur) + step).context("sample timestamp overflow")?;
        times.push(cur);
    }
    ensure!(
        times.last().copied() == Some(page.last_us),
        "sample page last timestamp mismatch"
    );
    Ok(times)
}

#[derive(Clone)]
pub struct SampleStore {
    blocks: BlockStore,
    nodes: Cache<RecordRef, Arc<Node>>,
    roots: crate::storage::pins::PinRegistry<SampleRoot>,
}

impl SampleStore {
    pub fn open(root: impl AsRef<Path>) -> anyhow::Result<Self> {
        Ok(Self::from_blocks(BlockStore::open(root)?))
    }

    pub fn from_blocks(blocks: BlockStore) -> Self {
        Self {
            blocks,
            nodes: Cache::builder()
                .max_capacity(8 * 1024 * 1024)
                .weigher(|_: &RecordRef, node: &Arc<Node>| match node.as_ref() {
                    Node::Leaf(pages) => {
                        (128 + pages.capacity() * std::mem::size_of::<SamplePage>()) as u32
                    }
                    Node::Branch(children) => {
                        (128 + children.capacity() * std::mem::size_of::<SampleRoot>()) as u32
                    }
                })
                .build(),
            roots: crate::storage::pins::PinRegistry::new(),
        }
    }

    pub fn blocks(&self) -> &BlockStore {
        &self.blocks
    }

    /// Validates a durable sealed root without decoding sample payloads or using the query cache.
    pub fn validate_root(&self, root: &Arc<SampleRoot>) -> anyhow::Result<()> {
        self.read_node_uncached(root)?;
        self.track_root(root);
        Ok(())
    }

    /// Registers a sealed root so active readers protect its blocks from GC.
    pub fn track_root(&self, root: &Arc<SampleRoot>) {
        self.roots.register(root);
    }

    /// Registers any sealed root attached to `series`.
    pub fn track_series<S: SourceSpec>(&self, series: &SampleSeries<S>) {
        if let Some(root) = &series.root {
            self.track_root(root);
        }
    }

    /// Replaces `series` with a prepared seal and pins its new root.
    pub fn apply_seal<S: SourceSpec>(&self, series: &mut SampleSeries<S>, seal: SampleSeal<S>) {
        self.track_series(&seal.series);
        *series = seal.series;
    }

    /// Collects all block IDs reachable from `root`.
    pub fn live_blocks_root(
        &self,
        root: Option<&SampleRoot>,
        live: &mut HashSet<ContentId>,
    ) -> anyhow::Result<()> {
        if let Some(root) = root {
            self.trace(root, live, &mut HashSet::new())?;
        }
        Ok(())
    }

    /// Collects all block IDs pinned by currently active readers.
    pub fn live_pinned_blocks(&self, live: &mut HashSet<ContentId>) -> anyhow::Result<()> {
        let roots = self.roots.live();
        let mut visited = HashSet::new();
        for root in roots {
            self.trace(&root, live, &mut visited)?;
        }
        Ok(())
    }

    pub fn copy_roots(
        &self,
        roots: &[Option<&SampleRoot>],
        dest: &SampleStore,
    ) -> anyhow::Result<Vec<Option<Arc<SampleRoot>>>> {
        let mut seen_nodes: HashSet<RecordRef> = HashSet::new();
        let mut seen_pages: HashSet<RecordRef> = HashSet::new();
        let mut leaf_refs: Vec<RecordRef> = Vec::new();
        let mut raw_pages: Vec<Vec<u8>> = Vec::new();
        let mut nodes_by_height: BTreeMap<u8, Vec<(RecordRef, Arc<Node>)>> = BTreeMap::new();

        for root in roots.iter().flatten() {
            self.collect_for_copy(
                root,
                &mut seen_nodes,
                &mut seen_pages,
                &mut leaf_refs,
                &mut raw_pages,
                &mut nodes_by_height,
            )?;
        }

        let new_page_refs = dest.blocks.write_raw(raw_pages)?;
        let page_map: HashMap<RecordRef, RecordRef> =
            leaf_refs.into_iter().zip(new_page_refs).collect();

        let mut node_map: HashMap<RecordRef, RecordRef> = HashMap::new();
        for (_height, entries) in nodes_by_height {
            let mut old_refs = Vec::with_capacity(entries.len());
            let mut remapped = Vec::with_capacity(entries.len());
            for (old_ref, node) in entries {
                let next = match node.as_ref() {
                    Node::Leaf(pages) => Node::Leaf(
                        pages
                            .iter()
                            .map(|page| SamplePage {
                                first_us: page.first_us,
                                last_us: page.last_us,
                                record: page_map[&page.record].clone(),
                            })
                            .collect(),
                    ),
                    Node::Branch(children) => Node::Branch(
                        children
                            .iter()
                            .map(|child| SampleRoot {
                                summary: child.summary,
                                record: node_map[&child.record].clone(),
                            })
                            .collect(),
                    ),
                };
                old_refs.push(old_ref);
                remapped.push(next);
            }
            let new_refs = dest.blocks.write(&remapped)?;
            for (old_ref, new_ref) in old_refs.into_iter().zip(new_refs) {
                node_map.insert(old_ref, new_ref);
            }
        }

        Ok(roots
            .iter()
            .map(|root| {
                root.map(|root| {
                    Arc::new(SampleRoot {
                        summary: root.summary,
                        record: node_map[&root.record].clone(),
                    })
                })
            })
            .collect())
    }

    fn collect_for_copy(
        &self,
        root: &SampleRoot,
        seen_nodes: &mut HashSet<RecordRef>,
        seen_pages: &mut HashSet<RecordRef>,
        leaf_refs: &mut Vec<RecordRef>,
        raw_pages: &mut Vec<Vec<u8>>,
        nodes_by_height: &mut BTreeMap<u8, Vec<(RecordRef, Arc<Node>)>>,
    ) -> anyhow::Result<()> {
        if !seen_nodes.insert(root.record.clone()) {
            return Ok(());
        }
        let node = self.read_node(root)?;
        match node.as_ref() {
            Node::Leaf(pages) => {
                for page in pages {
                    if seen_pages.insert(page.record.clone()) {
                        raw_pages.push(self.blocks.read_raw(&page.record)?);
                        leaf_refs.push(page.record.clone());
                    }
                }
            }
            Node::Branch(children) => {
                for child in children {
                    self.collect_for_copy(
                        child,
                        seen_nodes,
                        seen_pages,
                        leaf_refs,
                        raw_pages,
                        nodes_by_height,
                    )?;
                }
            }
        }
        nodes_by_height
            .entry(root.summary.height)
            .or_default()
            .push((root.record.clone(), node));
        Ok(())
    }

    fn trace(
        &self,
        root: &SampleRoot,
        live: &mut HashSet<ContentId>,
        visited: &mut HashSet<RecordRef>,
    ) -> anyhow::Result<()> {
        if !visited.insert(root.record.clone()) {
            return Ok(());
        }
        live.insert(root.record.block);
        match self.read_node_uncached(root)? {
            Node::Leaf(pages) => live.extend(pages.iter().map(|page| page.record.block)),
            Node::Branch(children) => {
                for child in children {
                    self.trace(&child, live, visited)?;
                }
            }
        }
        Ok(())
    }

    /// Returns whether any sample already exists at exact microsecond timestamp `time`.
    pub fn contains<S: SourceSpec>(
        &self,
        series: &SampleSeries<S>,
        time: Timestamp,
    ) -> anyhow::Result<bool> {
        let time = time.as_microsecond();
        if series.tail.contains_key(&time) {
            return Ok(true);
        }
        self.visit_root(series.root.as_deref(), time, time, &mut |page| {
            let anchor = self.read_anchor_page(page)?;
            let times = decode_timestamps(anchor.c, anchor.t0, anchor.ts, &anchor.dt, page)?;
            Ok(times.binary_search(&time).is_ok())
        })
    }

    /// Returns the newest located GPS anchor in inclusive `[at - 5 min, at]` for a series.
    pub fn latest_anchor<S: SourceSpec>(
        &self,
        series: &SampleSeries<S>,
        at: Timestamp,
    ) -> anyhow::Result<Option<GpsSample>> {
        let end = at.as_microsecond();
        let start = end.saturating_sub(300_000_000);
        let mut best: Option<(i64, PointE7)> = series
            .tail
            .range(start..=end)
            .rev()
            .find_map(|(&time, entry)| entry.point.map(|point| (time, point)));
        self.visit_latest_anchor(series.root.as_deref(), start, end, &mut best)?;
        best.map(|(time, point)| {
            Ok(GpsSample {
                observed_at: Timestamp::from_microsecond(time)
                    .context("sample anchor instant out of range")?,
                point: point.to_point(),
            })
        })
        .transpose()
    }

    /// Returns the newest located GPS anchor in inclusive `[at - 5 min, at]` from a sealed root.
    pub fn latest_anchor_sealed(
        &self,
        root: Option<&SampleRoot>,
        at: Timestamp,
    ) -> anyhow::Result<Option<GpsSample>> {
        let end = at.as_microsecond();
        let start = end.saturating_sub(300_000_000);
        let mut best: Option<(i64, PointE7)> = None;
        self.visit_latest_anchor(root, start, end, &mut best)?;
        best.map(|(time, point)| {
            Ok(GpsSample {
                observed_at: Timestamp::from_microsecond(time)
                    .context("sample anchor instant out of range")?,
                point: point.to_point(),
            })
        })
        .transpose()
    }

    /// Returns the newest full observation sample in inclusive `[at - 5 min, at]` for a series.
    pub fn latest_observation<S: SamplePageCodec>(
        &self,
        series: &SampleSeries<S>,
        at: Timestamp,
    ) -> anyhow::Result<Option<ObservationSample>> {
        self.latest_observation_typed(series.root.as_deref(), Some(&series.tail), at)
    }

    /// Returns the newest full observation sample in inclusive `[at - 5 min, at]` from a sealed root.
    pub fn latest_observation_sealed(
        &self,
        source: Source,
        root: Option<&SampleRoot>,
        at: Timestamp,
    ) -> anyhow::Result<Option<ObservationSample>> {
        match source {
            Source::MtaBus => self.latest_observation_typed::<MtaBus>(root, None, at),
            Source::MtaSubway => self.latest_observation_typed::<MtaSubway>(root, None, at),
            Source::NjtBus => self.latest_observation_typed::<NjtBus>(root, None, at),
        }
    }

    fn latest_observation_typed<S: SamplePageCodec>(
        &self,
        root: Option<&SampleRoot>,
        tail: Option<&BTreeMap<i64, TailEntry<S>>>,
        at: Timestamp,
    ) -> anyhow::Result<Option<ObservationSample>> {
        let end = at.as_microsecond();
        let start = end.saturating_sub(300_000_000);
        let mut best: Option<(i64, TailEntry<S>)> = tail
            .and_then(|tail| tail.range(start..=end).next_back())
            .map(|(&time, entry)| (time, entry.clone()));
        self.visit_root(root, start, end, &mut |page| {
            if best.as_ref().is_some_and(|(time, _)| page.last_us <= *time) {
                return Ok(false);
            }
            let entries = self.read_full_page::<S>(page)?;
            if let Some((time, entry)) = entries
                .into_iter()
                .rev()
                .find(|(time, _)| *time >= start && *time <= end)
                && best.as_ref().is_none_or(|(old, _)| time > *old)
            {
                best = Some((time, entry));
            }
            Ok(false)
        })?;
        best.map(|(time, entry)| {
            Ok(ObservationSample {
                observed_at: Timestamp::from_microsecond(time)
                    .context("sample observation instant out of range")?,
                point: entry.point.map(PointE7::to_point),
                vehicle_id: entry.vehicle_id,
                stop_id: entry.stop_id,
                data: S::sample_into_edge(entry.data),
            })
        })
        .transpose()
    }

    fn visit_latest_anchor(
        &self,
        root: Option<&SampleRoot>,
        start: i64,
        end: i64,
        best: &mut Option<(i64, PointE7)>,
    ) -> anyhow::Result<()> {
        self.visit_root(root, start, end, &mut |page| {
            if best.as_ref().is_some_and(|&(time, _)| page.last_us <= time) {
                return Ok(false);
            }
            let anchor = self.read_anchor_page(page)?;
            let times = decode_timestamps(anchor.c, anchor.t0, anchor.ts, &anchor.dt, page)?;
            let lo = times.partition_point(|&t| t < start);
            let hi = times.partition_point(|&t| t <= end);
            if let Some((idx, point)) = anchor.xy.latest_in_range(times.len(), lo, hi)? {
                let time = times[idx];
                if best.as_ref().is_none_or(|&(old, _)| time > old) {
                    *best = Some((time, point));
                }
            }
            Ok(false)
        })?;
        Ok(())
    }

    /// Packs full 256-sample pages before WAL append without modifying in-memory tails.
    pub fn prepare_seals<'a, S: SamplePageCodec + 'a>(
        &self,
        lookup: impl Fn(&RunId) -> Option<&'a SampleSeries<S>>,
        accepted: &[(RunId, RunSample<S>)],
    ) -> anyhow::Result<Vec<SampleSeal<S>>> {
        let mut tails: HashMap<RunId, BTreeMap<i64, TailEntry<S>>> = HashMap::new();
        for (run, sample) in accepted {
            let tail = tails.entry(*run).or_insert_with(|| {
                lookup(run)
                    .map(|series| series.tail.clone())
                    .unwrap_or_default()
            });
            tail.entry(sample.observed_at.as_microsecond())
                .or_insert_with(|| TailEntry {
                    point: sample.point,
                    vehicle_id: sample.vehicle_id.clone(),
                    stop_id: sample.stop_id.clone(),
                    data: sample.data.clone(),
                });
        }
        let mut runs: Vec<_> = tails.into_iter().collect();
        runs.sort_unstable_by_key(|(run, _)| *run);
        let mut records = Vec::new();
        let mut prepared = Vec::new();
        for (run, tail) in runs {
            let count = tail.len() / PAGE_SAMPLES;
            if count == 0 {
                continue;
            }
            let items: Vec<(i64, TailEntry<S>)> = tail.into_iter().collect();
            let split_at = count * PAGE_SAMPLES;
            let mut ranges = Vec::with_capacity(count);
            let (chunks, _) = items[..split_at].as_chunks::<PAGE_SAMPLES>();
            for chunk in chunks {
                let borrowed: Vec<(i64, &TailEntry<S>)> =
                    chunk.iter().map(|(t, entry)| (*t, entry)).collect();
                ranges.push((chunk[0].0, chunk[PAGE_SAMPLES - 1].0));
                records.push(encode_page::<S>(&borrowed));
            }
            let remainder: BTreeMap<i64, TailEntry<S>> = items.into_iter().skip(split_at).collect();
            let root = lookup(&run).and_then(|series| series.root.clone());
            prepared.push(PreparedRun {
                run,
                root,
                ranges,
                tail: remainder,
            });
        }
        self.seal_records(records, prepared)
    }

    /// Seals all remaining non-empty tails into durable pages (for checkpoint or archive).
    pub fn flush_tails<S: SamplePageCodec>(
        &self,
        current: &HashMap<RunId, Arc<SampleSeries<S>>>,
    ) -> anyhow::Result<Vec<SampleSeal<S>>> {
        let mut runs: Vec<_> = current
            .iter()
            .filter(|(_, series)| !series.tail.is_empty())
            .collect();
        runs.sort_unstable_by_key(|(run, _)| **run);
        let mut records = Vec::with_capacity(runs.len());
        let mut prepared = Vec::with_capacity(runs.len());
        for (run, series) in runs {
            let borrowed: Vec<(i64, &TailEntry<S>)> =
                series.tail.iter().map(|(&t, entry)| (t, entry)).collect();
            let mut ranges = Vec::with_capacity(borrowed.len().div_ceil(PAGE_SAMPLES));
            for chunk in borrowed.chunks(PAGE_SAMPLES) {
                let first = chunk.first().expect("nonempty sample chunk").0;
                let last = chunk.last().expect("nonempty sample chunk").0;
                ranges.push((first, last));
                records.push(encode_page::<S>(chunk));
            }
            prepared.push(PreparedRun {
                run: *run,
                root: series.root.clone(),
                ranges,
                tail: BTreeMap::new(),
            });
        }
        self.seal_records(records, prepared)
    }

    /// Flushes tails for a homogeneous batch of `SourceSampleSeries` being archived.
    pub fn flush_source_tails(
        &self,
        source: Source,
        runs: impl Iterator<Item = (RunId, SourceSampleSeries)>,
    ) -> anyhow::Result<HashMap<RunId, Arc<SampleRoot>>> {
        match source {
            Source::MtaBus => self.flush_into_roots::<MtaBus>(runs),
            Source::MtaSubway => self.flush_into_roots::<MtaSubway>(runs),
            Source::NjtBus => self.flush_into_roots::<NjtBus>(runs),
        }
    }

    pub fn seal_tails<S: SamplePageCodec>(
        &self,
        series: &mut HashMap<RunId, Arc<SampleSeries<S>>>,
    ) -> anyhow::Result<HashMap<RunId, Arc<SampleRoot>>> {
        for seal in self.flush_tails(series)? {
            self.track_series(&seal.series);
            series.insert(seal.run, Arc::new(seal.series));
        }
        Ok(series
            .iter()
            .filter_map(|(&id, entry)| entry.root.as_ref().map(|root| (id, Arc::clone(root))))
            .collect())
    }

    fn flush_into_roots<S: SamplePageCodec>(
        &self,
        runs: impl Iterator<Item = (RunId, SourceSampleSeries)>,
    ) -> anyhow::Result<HashMap<RunId, Arc<SampleRoot>>> {
        let mut map = runs
            .map(|(id, series)| Ok((id, S::series_from_edge(series)?)))
            .collect::<anyhow::Result<HashMap<_, _>>>()?;
        self.seal_tails(&mut map)
    }

    fn seal_records<S: SamplePageCodec>(
        &self,
        records: Vec<EncodedPage<S::PagePayload>>,
        prepared: Vec<PreparedRun<S>>,
    ) -> anyhow::Result<Vec<SampleSeal<S>>> {
        let mut locations = self.blocks.write(&records)?.into_iter();
        let mut plan = Plan::default();
        let mut roots = Vec::with_capacity(prepared.len());
        for prepared in prepared {
            let pages: Vec<_> = prepared
                .ranges
                .into_iter()
                .map(|(first_us, last_us)| SamplePage {
                    first_us,
                    last_us,
                    record: locations.next().expect("one record per sample page"),
                })
                .collect();
            let mut links = self.update(prepared.root.as_deref(), pages, &mut plan)?;
            while links.len() > 1 {
                let mut parents = Vec::with_capacity(links.len().div_ceil(NODE_ITEMS));
                let mut children = links.into_iter();
                while children.len() > 0 {
                    parents.push(plan.branch(children.by_ref().take(NODE_ITEMS).collect())?);
                }
                links = parents;
            }
            roots.push((
                prepared.run,
                links.pop().expect("sealed pages produce a root"),
                prepared.tail,
            ));
        }
        let locations = self.persist_plan(&plan)?;
        roots
            .into_iter()
            .map(|(run, root, tail)| {
                Ok(SampleSeal {
                    run,
                    series: SampleSeries {
                        root: Some(Arc::new(plan.resolve(&root, &locations)?)),
                        tail,
                    },
                })
            })
            .collect()
    }

    fn update(
        &self,
        root: Option<&SampleRoot>,
        mut added: Vec<SamplePage>,
        plan: &mut Plan,
    ) -> anyhow::Result<Vec<Link>> {
        let Some(root) = root else {
            return plan.leaves(added);
        };
        if root.summary.height == 0
            && root.summary.pages == NODE_ITEMS as u64
            && added
                .first()
                .is_some_and(|page| page.first_us > root.summary.last_us)
        {
            let mut links = vec![Link::Stored(root.clone())];
            links.extend(plan.leaves(added)?);
            return Ok(links);
        }
        let node = self.read_node(root)?;
        let children = match node.as_ref() {
            Node::Leaf(old) => {
                added.extend_from_slice(old);
                added.sort_unstable_by_key(|page| page.first_us);
                ensure!(
                    added
                        .windows(2)
                        .all(|pair| pair[0].first_us < pair[1].first_us),
                    "duplicate sample page start"
                );
                return plan.leaves(added);
            }
            Node::Branch(children) => children,
        };
        let mut next = Vec::new();
        let mut added = added.into_iter().peekable();
        for (index, child) in children.iter().enumerate() {
            let limit = children.get(index + 1).map(|child| child.summary.first_us);
            let mut changes = Vec::new();
            while added
                .peek()
                .is_some_and(|page| limit.is_none_or(|limit| page.first_us < limit))
            {
                changes.push(added.next().expect("peeked page"));
            }
            if changes.is_empty() {
                next.push(Link::Stored(child.clone()));
            } else {
                next.extend(self.update(Some(child), changes, plan)?);
            }
        }
        let mut links = Vec::with_capacity(next.len().div_ceil(NODE_ITEMS));
        let mut next = next.into_iter();
        while next.len() > 0 {
            links.push(plan.branch(next.by_ref().take(NODE_ITEMS).collect())?);
        }
        Ok(links)
    }

    fn persist_plan(&self, plan: &Plan) -> anyhow::Result<Vec<Option<RecordRef>>> {
        let mut levels: BTreeMap<u8, Vec<usize>> = BTreeMap::new();
        for (index, node) in plan.nodes.iter().enumerate() {
            levels.entry(node.summary.height).or_default().push(index);
        }
        let mut locations = vec![None; plan.nodes.len()];
        for indices in levels.into_values() {
            let records: Vec<_> = indices
                .iter()
                .map(|index| match &plan.nodes[*index].body {
                    Body::Leaf(pages) => NodeRecord::Leaf(pages),
                    Body::Branch(children) => NodeRecord::Branch(ResolvedChildren {
                        plan,
                        children,
                        locations: &locations,
                    }),
                })
                .collect();
            let written = self.blocks.write(&records)?;
            drop(records);
            for (index, location) in indices.into_iter().zip(written) {
                locations[index] = Some(location);
            }
        }
        Ok(locations)
    }

    /// Reads full observation samples in inclusive `[start, end]` for a typed series.
    pub fn window<S: SamplePageCodec>(
        &self,
        series: &SampleSeries<S>,
        start: Timestamp,
        end: Timestamp,
    ) -> anyhow::Result<Vec<ObservationSample>> {
        ensure!(start <= end, "invalid sample window");
        self.samples(
            series.root.as_deref(),
            Some(&series.tail),
            start.as_microsecond(),
            end.as_microsecond(),
        )
    }

    /// Reads all full observation samples retained for a typed series.
    pub fn all<S: SamplePageCodec>(
        &self,
        series: &SampleSeries<S>,
    ) -> anyhow::Result<Vec<ObservationSample>> {
        self.samples(
            series.root.as_deref(),
            Some(&series.tail),
            i64::MIN,
            i64::MAX,
        )
    }

    /// Reads full observation samples in inclusive `[start, end]` from a sealed root.
    pub fn window_sealed(
        &self,
        source: Source,
        root: Option<&SampleRoot>,
        start: Timestamp,
        end: Timestamp,
    ) -> anyhow::Result<Vec<ObservationSample>> {
        ensure!(start <= end, "invalid sample window");
        let start = start.as_microsecond();
        let end = end.as_microsecond();
        self.samples_sealed(source, root, start, end)
    }

    /// Reads all full observation samples from a sealed root.
    pub fn all_sealed(
        &self,
        source: Source,
        root: Option<&SampleRoot>,
    ) -> anyhow::Result<Vec<ObservationSample>> {
        self.samples_sealed(source, root, i64::MIN, i64::MAX)
    }

    fn samples_sealed(
        &self,
        source: Source,
        root: Option<&SampleRoot>,
        start: i64,
        end: i64,
    ) -> anyhow::Result<Vec<ObservationSample>> {
        match source {
            Source::MtaBus => self.samples::<MtaBus>(root, None, start, end),
            Source::MtaSubway => self.samples::<MtaSubway>(root, None, start, end),
            Source::NjtBus => self.samples::<NjtBus>(root, None, start, end),
        }
    }

    fn samples<S: SamplePageCodec>(
        &self,
        root: Option<&SampleRoot>,
        tail: Option<&BTreeMap<i64, TailEntry<S>>>,
        start: i64,
        end: i64,
    ) -> anyhow::Result<Vec<ObservationSample>> {
        let mut by_time: BTreeMap<i64, TailEntry<S>> = BTreeMap::new();
        self.visit_root(root, start, end, &mut |page| {
            for (time, entry) in self.read_full_page::<S>(page)? {
                if time >= start && time <= end {
                    by_time.entry(time).or_insert(entry);
                }
            }
            Ok(false)
        })?;
        if let Some(tail) = tail {
            for (&time, entry) in tail.range(start..=end) {
                by_time.entry(time).or_insert_with(|| entry.clone());
            }
        }
        by_time
            .into_iter()
            .map(|(time, entry)| {
                Ok(ObservationSample {
                    observed_at: Timestamp::from_microsecond(time)
                        .context("sample instant out of range")?,
                    point: entry.point.map(PointE7::to_point),
                    vehicle_id: entry.vehicle_id,
                    stop_id: entry.stop_id,
                    data: S::sample_into_edge(entry.data),
                })
            })
            .collect()
    }

    fn visit_root(
        &self,
        root: Option<&SampleRoot>,
        start: i64,
        end: i64,
        visit: &mut impl FnMut(&SamplePage) -> anyhow::Result<bool>,
    ) -> anyhow::Result<bool> {
        match root {
            Some(root) => self.visit_node(root, start, end, visit),
            None => Ok(false),
        }
    }

    fn visit_node(
        &self,
        root: &SampleRoot,
        start: i64,
        end: i64,
        visit: &mut impl FnMut(&SamplePage) -> anyhow::Result<bool>,
    ) -> anyhow::Result<bool> {
        if root.summary.last_us < start || root.summary.first_us > end {
            return Ok(false);
        }
        match self.read_node(root)?.as_ref() {
            Node::Leaf(pages) => {
                for page in pages.iter().rev() {
                    if page.last_us >= start && page.first_us <= end && visit(page)? {
                        return Ok(true);
                    }
                }
            }
            Node::Branch(children) => {
                for child in children.iter().rev() {
                    if self.visit_node(child, start, end, visit)? {
                        return Ok(true);
                    }
                }
            }
        }
        Ok(false)
    }

    fn read_node_uncached(&self, root: &SampleRoot) -> anyhow::Result<Node> {
        validate_summary(root.summary)?;
        let node: Node = self.blocks.read(&root.record)?;
        let summary = match &node {
            Node::Leaf(pages) => leaf_summary(pages)?,
            Node::Branch(children) => branch_summary(children.iter().map(|child| child.summary))?,
        };
        ensure!(summary == root.summary, "sample index summary mismatch");
        Ok(node)
    }

    fn read_node(&self, root: &SampleRoot) -> anyhow::Result<Arc<Node>> {
        validate_summary(root.summary)?;
        let node = self
            .nodes
            .try_get_with(root.record.clone(), || {
                self.blocks.read::<Node>(&root.record).map(Arc::new)
            })
            .map_err(|error| anyhow::anyhow!("{error:#}"))?;
        let summary = match node.as_ref() {
            Node::Leaf(pages) => leaf_summary(pages)?,
            Node::Branch(children) => branch_summary(children.iter().map(|child| child.summary))?,
        };
        ensure!(summary == root.summary, "sample index summary mismatch");
        Ok(node)
    }

    fn read_anchor_page(&self, page: &SamplePage) -> anyhow::Result<AnchorPage> {
        self.blocks.read(&page.record)
    }

    fn read_full_page<S: SamplePageCodec>(
        &self,
        page: &SamplePage,
    ) -> anyhow::Result<Vec<(i64, TailEntry<S>)>> {
        let encoded: EncodedPage<S::PagePayload> = self.blocks.read(&page.record)?;
        let count = usize::from(encoded.c);
        let times = decode_timestamps(encoded.c, encoded.t0, encoded.ts, &encoded.dt, page)?;
        let points = encoded.xy.decode(count)?;
        let vehicle_ids = encoded.v.decode(count)?;
        let stop_ids = encoded.s.decode(count)?;
        let payloads = S::decode_payload(encoded.p, count)?;
        Ok(times
            .into_iter()
            .zip(points)
            .zip(vehicle_ids)
            .zip(stop_ids)
            .zip(payloads)
            .map(|((((time, point), vehicle_id), stop_id), data)| {
                (
                    time,
                    TailEntry {
                        point,
                        vehicle_id,
                        stop_id,
                        data,
                    },
                )
            })
            .collect())
    }
}

struct PreparedRun<S: SourceSpec> {
    run: RunId,
    root: Option<Arc<SampleRoot>>,
    ranges: Vec<(i64, i64)>,
    tail: BTreeMap<i64, TailEntry<S>>,
}

#[derive(Clone)]
enum Link {
    Stored(SampleRoot),
    Pending(usize),
}

enum Body {
    Leaf(Vec<SamplePage>),
    Branch(Vec<Link>),
}

struct PlannedNode {
    summary: Summary,
    body: Body,
}

#[derive(Default)]
struct Plan {
    nodes: Vec<PlannedNode>,
}

impl Plan {
    fn summary(&self, link: &Link) -> Summary {
        match link {
            Link::Stored(root) => root.summary,
            Link::Pending(index) => self.nodes[*index].summary,
        }
    }

    fn reference<'a>(
        &'a self,
        link: &'a Link,
        locations: &'a [Option<RecordRef>],
    ) -> anyhow::Result<RootRecord<'a>> {
        match link {
            Link::Stored(root) => Ok(RootRecord {
                summary: &root.summary,
                record: &root.record,
            }),
            Link::Pending(index) => Ok(RootRecord {
                summary: &self.nodes[*index].summary,
                record: locations[*index]
                    .as_ref()
                    .context("sample index child was not persisted")?,
            }),
        }
    }

    fn resolve(&self, link: &Link, locations: &[Option<RecordRef>]) -> anyhow::Result<SampleRoot> {
        match link {
            Link::Stored(root) => Ok(root.clone()),
            Link::Pending(index) => Ok(SampleRoot {
                summary: self.nodes[*index].summary,
                record: locations[*index]
                    .clone()
                    .context("sample index child was not persisted")?,
            }),
        }
    }

    fn leaves(&mut self, pages: Vec<SamplePage>) -> anyhow::Result<Vec<Link>> {
        let mut pages = pages.into_iter();
        let mut links = Vec::with_capacity(pages.len().div_ceil(NODE_ITEMS));
        while pages.len() > 0 {
            let pages: Vec<_> = pages.by_ref().take(NODE_ITEMS).collect();
            let summary = leaf_summary(&pages)?;
            links.push(Link::Pending(self.nodes.len()));
            self.nodes.push(PlannedNode {
                summary,
                body: Body::Leaf(pages),
            });
        }
        Ok(links)
    }

    fn branch(&mut self, children: Vec<Link>) -> anyhow::Result<Link> {
        let summary = branch_summary(children.iter().map(|child| self.summary(child)))?;
        let link = Link::Pending(self.nodes.len());
        self.nodes.push(PlannedNode {
            summary,
            body: Body::Branch(children),
        });
        Ok(link)
    }
}

fn validate_summary(summary: Summary) -> anyhow::Result<()> {
    ensure!(
        summary.first_us <= summary.last_us && summary.pages > 0 && summary.height <= MAX_HEIGHT,
        "invalid sample index bounds"
    );
    Ok(())
}

fn leaf_summary(pages: &[SamplePage]) -> anyhow::Result<Summary> {
    ensure!(
        !pages.is_empty() && pages.len() <= NODE_ITEMS,
        "invalid sample index leaf size"
    );
    ensure!(
        pages.iter().all(|page| page.first_us <= page.last_us)
            && pages
                .windows(2)
                .all(|pair| pair[0].first_us < pair[1].first_us),
        "invalid sample leaf ordering"
    );
    Ok(Summary {
        first_us: pages[0].first_us,
        last_us: pages
            .iter()
            .map(|page| page.last_us)
            .max()
            .expect("nonempty leaf"),
        pages: pages.len() as u64,
        height: 0,
    })
}

fn branch_summary(children: impl Iterator<Item = Summary>) -> anyhow::Result<Summary> {
    let mut children = children.peekable();
    let first = *children.peek().context("empty sample index branch")?;
    let mut summary = Summary {
        first_us: first.first_us,
        last_us: first.last_us,
        pages: 0,
        height: first
            .height
            .checked_add(1)
            .context("sample index height overflow")?,
    };
    let mut prior = None;
    let mut count = 0;
    for child in children {
        validate_summary(child)?;
        ensure!(
            child.height == first.height && prior.is_none_or(|prior| prior < child.first_us),
            "invalid sample branch ordering"
        );
        prior = Some(child.first_us);
        summary.last_us = summary.last_us.max(child.last_us);
        summary.pages = summary
            .pages
            .checked_add(child.pages)
            .context("sample page count overflow")?;
        count += 1;
    }
    ensure!(
        count <= NODE_ITEMS && summary.height <= MAX_HEIGHT,
        "sample index branch exceeds bounds"
    );
    Ok(summary)
}

#[cfg(test)]
#[path = "tests/samples_index.rs"]
mod tests;
