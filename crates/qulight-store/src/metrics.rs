//! OTLP metric points: which ones are kept, their stored form, and metric files.
//!
//! A light LLM tool needs few series from `/v1/metrics`: `gen_ai` token usage and operation
//! duration histograms (`gen_ai.client.token.usage`, `gen_ai.client.operation.duration`,
//! `gen_ai.server.*`), and the usage, cost and activity counters of coding agents and
//! LLM libraries (`claude_code.*`, `gemini_cli.*`, `codex.*`, `cursor.*`, `llm.*`, ...).
//! By default only names with those prefixes are kept; process, runtime and HTTP metrics
//! that SDKs send along are counted and dropped ([`StoreConfig::keep_all_metrics`] keeps
//! everything).
//!
//! Points are kept as sent (value, temporality, histogram buckets); deltas and
//! cumulative sums are not turned into each other here.
//!
//! ```text
//! file      "PLMET\0\0\x01", groups (zstd frames of up to 4096 points, column by
//!           column), footer, trailer
//! footer    kind, project, day, sequence, merged inputs, group directory (sizes, point
//!           count, time range, CRC)
//! trailer   24 bytes: footer offset u64, length u32, CRC u32, "PLMETEND"
//! ```
//!
//! [`StoreConfig::keep_all_metrics`]: crate::StoreConfig::keep_all_metrics

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use qulight_normalise::input::{Buckets, MetricBatch, MetricData, Temporality};
use qulight_normalise::value::Attributes;
use serde_json::{Map, Value as Json};

use crate::codec::{Reader, put_bytes, put_var, unzigzag, zigzag};
use crate::error::{Error, Result};
use crate::fault::Faults;
use crate::handles::Handle;
use crate::record::canonical;

/// A gauge point.
pub const GAUGE: u8 = 0;
/// A sum that can go up and down.
pub const SUM: u8 = 1;
/// A monotonic sum (counter).
pub const COUNTER: u8 = 2;
/// A histogram with explicit bounds.
pub const HISTOGRAM: u8 = 3;
/// A histogram with exponential buckets.
pub const EXP_HISTOGRAM: u8 = 4;

/// Name prefixes kept by default: `gen_ai` semantic conventions, LLM libraries and coding
/// agents.
pub const KEPT_PREFIXES: &[&str] = &[
    "gen_ai.",
    "llm.",
    "ai.",
    "claude_code.",
    "gemini_cli.",
    "codex.",
    "cursor.",
    "copilot",
    "github.copilot",
    "cline.",
    "opencode.",
    "strands.",
    "traceloop.",
    "langchain.",
    "openai.",
    "anthropic.",
    "operation.cost",
];

/// Whether a metric name is kept by default.
#[must_use]
pub fn is_kept(name: &str) -> bool {
    KEPT_PREFIXES.iter().any(|p| name.starts_with(p))
}

/// One stored metric point.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct MetricPoint {
    /// Metric name.
    pub name: String,
    /// Unit, empty when none.
    pub unit: String,
    /// [`GAUGE`], [`SUM`], [`COUNTER`], [`HISTOGRAM`] or [`EXP_HISTOGRAM`].
    pub kind: u8,
    /// 0 unspecified, 1 delta, 2 cumulative.
    pub temporality: u8,
    /// Interval start, ns since the Unix epoch (0 when not sent).
    pub start: u64,
    /// Point time, ns since the Unix epoch.
    pub time: u64,
    /// `service.name` of the resource, empty when none.
    pub service: String,
    /// Instrumentation scope name.
    pub scope: String,
    /// Model from the point attributes, empty when none.
    pub model: String,
    /// Session id from the point or resource attributes, empty when none.
    pub session: String,
    /// The point attributes as one canonical JSON object.
    pub attrs: String,
    /// Gauge or sum value; histogram sum (NaN when not sent).
    pub value: f64,
    /// Histogram count (0 for gauges and sums).
    pub count: u64,
    /// Histogram minimum (NaN when not sent).
    pub min: f64,
    /// Histogram maximum (NaN when not sent).
    pub max: f64,
    /// Explicit bucket bounds.
    pub bounds: Vec<f64>,
    /// Bucket counts: explicit buckets, or the positive exponential buckets.
    pub buckets: Vec<u64>,
    /// Exponential histograms: scale.
    pub scale: i32,
    /// Exponential histograms: zero bucket count.
    pub zero_count: u64,
    /// Exponential histograms: index of the first positive bucket.
    pub offset: i32,
    /// Exponential histograms: index of the first negative bucket.
    pub negative_offset: i32,
    /// Exponential histograms: negative bucket counts.
    pub negative: Vec<u64>,
}

impl MetricPoint {
    /// Rough size in memory, for buffer accounting.
    #[must_use]
    pub fn approx_bytes(&self) -> usize {
        size_of::<Self>()
            + self.name.len()
            + self.unit.len()
            + self.service.len()
            + self.scope.len()
            + self.model.len()
            + self.session.len()
            + self.attrs.len()
            + 8 * (self.bounds.len() + self.buckets.len() + self.negative.len())
    }

    fn strings(&self) -> [&str; 7] {
        [
            &self.name,
            &self.unit,
            &self.service,
            &self.scope,
            &self.model,
            &self.session,
            &self.attrs,
        ]
    }

    fn strings_mut(&mut self) -> [&mut String; 7] {
        [
            &mut self.name,
            &mut self.unit,
            &mut self.service,
            &mut self.scope,
            &mut self.model,
            &mut self.session,
            &mut self.attrs,
        ]
    }
}

const MODEL_KEYS: &[&str] = &[
    "gen_ai.response.model",
    "gen_ai.request.model",
    "model",
    "llm.model",
    "cursor.model.name",
];

fn temporality_code(t: Temporality) -> u8 {
    match t {
        Temporality::Unspecified => 0,
        Temporality::Delta => 1,
        Temporality::Cumulative => 2,
    }
}

fn attrs_json(a: &Attributes) -> String {
    let mut m = Map::new();
    for kv in a {
        m.insert(kv.key.clone(), kv.value.to_json());
    }
    String::from_utf8(canonical(&Json::Object(m))).unwrap_or_default()
}

/// The points of a metrics request that are kept, and how many were dropped.
#[must_use]
#[allow(clippy::too_many_lines, reason = "one flat pass over the request")]
pub fn points_of(batch: MetricBatch, keep_all: bool) -> (Vec<MetricPoint>, u64) {
    let mut out = Vec::new();
    let mut dropped = 0u64;
    for rm in batch.resource_metrics {
        let service = rm
            .resource
            .first_text(&["service.name"])
            .unwrap_or_default();
        let res_session = rm.resource.first_text(qulight_normalise::SESSION_KEYS);
        for sm in rm.scope_metrics {
            for m in sm.metrics {
                let base = |attrs: &Attributes, start: u64, time: u64| MetricPoint {
                    name: m.name.clone(),
                    unit: m.unit.clone(),
                    start,
                    time,
                    service: service.clone(),
                    scope: sm.scope.name.clone(),
                    model: attrs.first_text(MODEL_KEYS).unwrap_or_default(),
                    session: attrs
                        .first_text(qulight_normalise::SESSION_KEYS)
                        .or_else(|| res_session.clone())
                        .unwrap_or_default(),
                    attrs: attrs_json(attrs),
                    min: f64::NAN,
                    max: f64::NAN,
                    ..MetricPoint::default()
                };
                let keep = keep_all || is_kept(&m.name);
                match &m.data {
                    MetricData::Sum {
                        points,
                        temporality,
                        monotonic,
                    } => {
                        if !keep {
                            dropped += points.len() as u64;
                            continue;
                        }
                        for p in points {
                            let mut x =
                                base(&p.attributes, p.start_time_unix_nano, p.time_unix_nano);
                            x.kind = if *monotonic { COUNTER } else { SUM };
                            x.temporality = temporality_code(*temporality);
                            x.value = p.value;
                            out.push(x);
                        }
                    }
                    MetricData::Gauge { points } => {
                        if !keep {
                            dropped += points.len() as u64;
                            continue;
                        }
                        for p in points {
                            let mut x =
                                base(&p.attributes, p.start_time_unix_nano, p.time_unix_nano);
                            x.kind = GAUGE;
                            x.value = p.value;
                            out.push(x);
                        }
                    }
                    MetricData::Histogram {
                        points,
                        temporality,
                    } => {
                        if !keep {
                            dropped += points.len() as u64;
                            continue;
                        }
                        for p in points {
                            let mut x =
                                base(&p.attributes, p.start_time_unix_nano, p.time_unix_nano);
                            x.kind = HISTOGRAM;
                            x.temporality = temporality_code(*temporality);
                            x.value = p.sum.unwrap_or(f64::NAN);
                            x.count = p.count;
                            x.min = p.min.unwrap_or(f64::NAN);
                            x.max = p.max.unwrap_or(f64::NAN);
                            match &p.buckets {
                                Buckets::None => {}
                                Buckets::Explicit { bounds, counts } => {
                                    x.bounds.clone_from(bounds);
                                    x.buckets.clone_from(counts);
                                }
                                Buckets::Exponential {
                                    scale,
                                    zero_count,
                                    positive_offset,
                                    positive,
                                    negative_offset,
                                    negative,
                                } => {
                                    x.kind = EXP_HISTOGRAM;
                                    x.scale = *scale;
                                    x.zero_count = *zero_count;
                                    x.offset = *positive_offset;
                                    x.buckets.clone_from(positive);
                                    x.negative_offset = *negative_offset;
                                    x.negative.clone_from(negative);
                                }
                            }
                            out.push(x);
                        }
                    }
                    MetricData::Other => {}
                }
            }
        }
    }
    (out, dropped)
}

// ---------------------------------------------------------------------------------------
// Columns

const MAX_POINTS: usize = 1 << 24;

fn put_counts(out: &mut Vec<u8>, v: &[u64]) {
    put_var(out, v.len() as u64);
    for x in v {
        put_var(out, *x);
    }
}

fn counts(r: &mut Reader<'_>) -> Result<Vec<u64>> {
    let n = r.len(MAX_POINTS)?;
    (0..n).map(|_| r.var()).collect()
}

fn small(v: u64) -> Result<i32> {
    i32::try_from(unzigzag(v))
        .map_err(|_| Error::Corrupt("metric group: value out of range".to_owned()))
}

/// Encodes points column by column.
pub(crate) fn encode(points: &[MetricPoint]) -> Vec<u8> {
    let mut out = Vec::with_capacity(points.len() * 48);
    put_var(&mut out, points.len() as u64);
    for k in 0..7 {
        let mut dict: HashMap<&str, u64> = HashMap::new();
        let mut list = Vec::new();
        let mut codes = Vec::with_capacity(points.len());
        for p in points {
            let s = p.strings()[k];
            let next = dict.len() as u64;
            let code = *dict.entry(s).or_insert_with(|| {
                put_bytes(&mut list, s.as_bytes());
                next
            });
            put_var(&mut codes, code);
        }
        put_var(&mut out, dict.len() as u64);
        out.extend_from_slice(&list);
        out.extend_from_slice(&codes);
    }
    for p in points {
        out.push(p.kind);
        out.push(p.temporality);
    }
    let (mut ps, mut pt) = (0u64, 0u64);
    for p in points {
        put_var(&mut out, zigzag(p.start.wrapping_sub(ps).cast_signed()));
        put_var(&mut out, zigzag(p.time.wrapping_sub(pt).cast_signed()));
        ps = p.start;
        pt = p.time;
    }
    for p in points {
        out.extend_from_slice(&p.value.to_le_bytes());
    }
    for p in points.iter().filter(|p| p.kind >= HISTOGRAM) {
        put_var(&mut out, p.count);
        out.extend_from_slice(&p.min.to_le_bytes());
        out.extend_from_slice(&p.max.to_le_bytes());
    }
    // Bounds repeat per series: dictionary of bound lists, then codes.
    let mut dict: HashMap<Vec<u8>, u64> = HashMap::new();
    let mut list = Vec::new();
    let mut codes = Vec::new();
    for p in points.iter().filter(|p| p.kind == HISTOGRAM) {
        let b: Vec<u8> = p.bounds.iter().flat_map(|x| x.to_le_bytes()).collect();
        let next = dict.len() as u64;
        let code = *dict.entry(b).or_insert_with_key(|b| {
            put_bytes(&mut list, b);
            next
        });
        put_var(&mut codes, code);
    }
    put_var(&mut out, dict.len() as u64);
    out.extend_from_slice(&list);
    out.extend_from_slice(&codes);
    for p in points.iter().filter(|p| p.kind >= HISTOGRAM) {
        put_counts(&mut out, &p.buckets);
    }
    for p in points.iter().filter(|p| p.kind == EXP_HISTOGRAM) {
        put_var(&mut out, zigzag(i64::from(p.scale)));
        put_var(&mut out, p.zero_count);
        put_var(&mut out, zigzag(i64::from(p.offset)));
        put_var(&mut out, zigzag(i64::from(p.negative_offset)));
        put_counts(&mut out, &p.negative);
    }
    out
}

fn f64_at(r: &mut Reader<'_>) -> Result<f64> {
    Ok(f64::from_le_bytes(r.array()?))
}

/// Decodes a group written by [`encode`].
pub(crate) fn decode(raw: &[u8]) -> Result<Vec<MetricPoint>> {
    let mut r = Reader::new(raw, "metric group");
    let n = r.len(MAX_POINTS)?;
    let mut pts = vec![MetricPoint::default(); n];
    for k in 0..7 {
        let nd = r.len(MAX_POINTS)?;
        let mut dict = Vec::with_capacity(nd);
        for _ in 0..nd {
            dict.push(r.str()?);
        }
        for p in &mut pts {
            let code = r.len(nd.saturating_sub(1))?;
            let s: &str = dict
                .get(code)
                .ok_or_else(|| Error::Corrupt("metric group: string code".to_owned()))?;
            s.clone_into(p.strings_mut()[k]);
        }
    }
    for p in &mut pts {
        p.kind = r.byte()?;
        p.temporality = r.byte()?;
        if p.kind > EXP_HISTOGRAM {
            return Err(Error::Corrupt(format!(
                "metric group: unknown kind {}",
                p.kind
            )));
        }
    }
    let (mut ps, mut pt) = (0u64, 0u64);
    for p in &mut pts {
        ps = ps.wrapping_add(unzigzag(r.var()?).cast_unsigned());
        pt = pt.wrapping_add(unzigzag(r.var()?).cast_unsigned());
        p.start = ps;
        p.time = pt;
    }
    for p in &mut pts {
        p.value = f64_at(&mut r)?;
        p.min = f64::NAN;
        p.max = f64::NAN;
    }
    for p in pts.iter_mut().filter(|p| p.kind >= HISTOGRAM) {
        p.count = r.var()?;
        p.min = f64_at(&mut r)?;
        p.max = f64_at(&mut r)?;
    }
    let nd = r.len(MAX_POINTS)?;
    let mut bounds = Vec::with_capacity(nd);
    for _ in 0..nd {
        let b = r.bytes()?;
        if b.len() % 8 != 0 {
            return Err(Error::Corrupt("metric group: bounds".to_owned()));
        }
        bounds.push(
            b.as_chunks::<8>()
                .0
                .iter()
                .map(|c| f64::from_le_bytes(*c))
                .collect::<Vec<f64>>(),
        );
    }
    for p in pts.iter_mut().filter(|p| p.kind == HISTOGRAM) {
        let c = r.len(nd.saturating_sub(1))?;
        p.bounds = bounds
            .get(c)
            .cloned()
            .ok_or_else(|| Error::Corrupt("metric group: bounds code".to_owned()))?;
    }
    for p in pts.iter_mut().filter(|p| p.kind >= HISTOGRAM) {
        p.buckets = counts(&mut r)?;
    }
    for p in pts.iter_mut().filter(|p| p.kind == EXP_HISTOGRAM) {
        p.scale = small(r.var()?)?;
        p.zero_count = r.var()?;
        p.offset = small(r.var()?)?;
        p.negative_offset = small(r.var()?)?;
        p.negative = counts(&mut r)?;
    }
    if !r.is_empty() {
        return Err(Error::Corrupt("metric group: trailing bytes".to_owned()));
    }
    Ok(pts)
}

// ---------------------------------------------------------------------------------------
// Files

const MAGIC: [u8; 8] = *b"PLMET\0\0\x01";
const END_MAGIC: [u8; 8] = *b"PLMETEND";
const TRAILER_LEN: u64 = 24;
const GROUP_POINTS: usize = 4096;
const GROUP_BYTES: usize = 1 << 20;

/// Part (one flush) or sealed (a whole day).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum MKind {
    Part,
    Sealed,
}

impl MKind {
    fn code(self) -> u8 {
        match self {
            Self::Part => 0,
            Self::Sealed => 1,
        }
    }

    fn from_code(c: u8) -> Result<Self> {
        match c {
            0 => Ok(Self::Part),
            1 => Ok(Self::Sealed),
            _ => Err(Error::Corrupt(format!("unknown metric file kind {c}"))),
        }
    }

    /// File name of a metric file of this kind.
    pub(crate) fn file_name(self, seq: u64) -> String {
        match self {
            Self::Part => format!("mpart-{seq:016}.plm"),
            Self::Sealed => format!("mseal-{seq:08}.plm"),
        }
    }

    /// Parses a metric file name.
    pub(crate) fn parse_name(name: &str) -> Option<(Self, u64)> {
        let stem = name.strip_suffix(".plm")?;
        let (kind, num) = if let Some(n) = stem.strip_prefix("mpart-") {
            (Self::Part, n)
        } else {
            (Self::Sealed, stem.strip_prefix("mseal-")?)
        };
        if num.is_empty() || !num.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        Some((kind, num.parse().ok()?))
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct MGroup {
    off: u64,
    zlen: u32,
    raw: u32,
    /// Points in the group.
    pub(crate) points: u32,
    /// Earliest point time.
    pub(crate) min_time: u64,
    /// Latest point time.
    pub(crate) max_time: u64,
    crc: u32,
}

/// An open metric file; its directory is kept in memory (about 40 bytes per group).
#[derive(Debug)]
pub(crate) struct MetricFile {
    pub(crate) path: PathBuf,
    file: Handle,
    pub(crate) kind: MKind,
    pub(crate) project: i64,
    pub(crate) day: u32,
    pub(crate) seq: u64,
    pub(crate) inputs: Vec<(MKind, u64)>,
    pub(crate) groups: Vec<MGroup>,
    pub(crate) size: u64,
}

fn ioe(path: &Path, what: &str) -> impl FnOnce(std::io::Error) -> Error {
    let ctx = format!("{what} {}", path.display());
    move |e| Error::io(ctx, e)
}

impl MetricFile {
    /// Opens a metric file and checks its trailer and footer.
    pub(crate) fn open(path: &Path) -> Result<Self> {
        let bytes_of = |off: u64, len: usize, file: &File| -> Result<Vec<u8>> {
            let mut b = vec![0u8; len];
            crate::segment::read_at(file, &mut b, off).map_err(ioe(path, "reading"))?;
            Ok(b)
        };
        let file = File::open(path).map_err(ioe(path, "opening"))?;
        let size = file.metadata().map_err(ioe(path, "reading size of"))?.len();
        let bad = |what: &str| Error::Corrupt(format!("{}: {what}", path.display()));
        if size < MAGIC.len() as u64 + TRAILER_LEN {
            return Err(bad("too short"));
        }
        let head = bytes_of(0, 8, &file)?;
        let t = bytes_of(size - TRAILER_LEN, 24, &file)?;
        if head != MAGIC || t[16..] != END_MAGIC {
            return Err(bad("bad magic"));
        }
        let mut r = Reader::new(&t, "metric trailer");
        let f_off = u64::from_le_bytes(r.array()?);
        let f_len = u32::from_le_bytes(r.array()?);
        let f_crc = u32::from_le_bytes(r.array()?);
        if f_off.checked_add(u64::from(f_len)) != Some(size - TRAILER_LEN) || f_off < 8 {
            return Err(bad("trailer offsets out of range"));
        }
        let f = bytes_of(f_off, f_len as usize, &file)?;
        if crc32fast::hash(&f) != f_crc {
            return Err(bad("footer CRC does not match"));
        }
        let mut r = Reader::new(&f, "metric footer");
        let kind = MKind::from_code(r.byte()?)?;
        let project = unzigzag(r.var()?);
        let day = r.u32()?;
        let seq = r.var()?;
        let n = r.len(MAX_POINTS)?;
        let mut inputs = Vec::with_capacity(n);
        for _ in 0..n {
            inputs.push((MKind::from_code(r.byte()?)?, r.var()?));
        }
        let ng = r.len(MAX_POINTS)?;
        let mut groups = Vec::with_capacity(ng);
        let mut off = MAGIC.len() as u64;
        for _ in 0..ng {
            let zlen = r.u32()?;
            let raw = r.u32()?;
            let points = r.u32()?;
            let min_time = r.var()?;
            let max_time = r.var()?;
            let crc = u32::from_le_bytes(r.array()?);
            groups.push(MGroup {
                off,
                zlen,
                raw,
                points,
                min_time,
                max_time,
                crc,
            });
            off += u64::from(zlen);
        }
        if off != f_off || !r.is_empty() {
            return Err(bad("group directory does not match the file layout"));
        }
        Ok(Self {
            path: path.to_path_buf(),
            file: Handle::new(file),
            kind,
            project,
            day,
            seq,
            inputs,
            groups,
            size,
        })
    }

    /// Points in the file.
    #[cfg(test)]
    pub(crate) fn points(&self) -> u64 {
        self.groups.iter().map(|g| u64::from(g.points)).sum()
    }

    /// Reads one group.
    pub(crate) fn group(&self, g: &MGroup) -> Result<Vec<MetricPoint>> {
        let mut z = vec![0u8; g.zlen as usize];
        let f = self
            .file
            .file(&self.path)
            .map_err(ioe(&self.path, "opening"))?;
        crate::segment::read_at(&f, &mut z, g.off).map_err(ioe(&self.path, "reading"))?;
        let bad = |what: &str| Error::Corrupt(format!("{}: {what}", self.path.display()));
        if crc32fast::hash(&z) != g.crc {
            return Err(bad("group CRC does not match"));
        }
        let raw = zstd::bulk::decompress(&z, g.raw as usize)
            .map_err(|e| bad(&format!("group does not decompress: {e}")))?;
        let pts = decode(&raw)?;
        if pts.len() != g.points as usize {
            return Err(bad("group point count"));
        }
        Ok(pts)
    }
}

/// Settings of one metric file write.
pub(crate) struct MetricWriteOptions {
    pub(crate) kind: MKind,
    pub(crate) project: i64,
    pub(crate) day: u32,
    pub(crate) seq: u64,
    pub(crate) inputs: Vec<(MKind, u64)>,
    pub(crate) level: i32,
}

/// Writes a metric file: [`MetricWriter::push`] every point, then
/// [`MetricWriter::finish`].
pub(crate) struct MetricWriter {
    o: MetricWriteOptions,
    path: PathBuf,
    tmp: PathBuf,
    w: BufWriter<File>,
    pos: u64,
    comp: zstd::bulk::Compressor<'static>,
    cur: Vec<MetricPoint>,
    cur_bytes: usize,
    dir: Vec<u8>,
    ngroups: u64,
}

impl MetricWriter {
    /// Starts writing `dir/<name>` under a temporary name.
    pub(crate) fn create(dir: &Path, o: MetricWriteOptions) -> Result<Self> {
        let name = o.kind.file_name(o.seq);
        let path = dir.join(&name);
        let tmp = dir.join(format!("{name}.tmp"));
        let f = qulight_wal::private_open_options()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp)
            .map_err(ioe(&tmp, "creating"))?;
        let mut w = BufWriter::with_capacity(64 * 1024, f);
        w.write_all(&MAGIC).map_err(ioe(&tmp, "writing"))?;
        let comp = zstd::bulk::Compressor::new(o.level).map_err(ioe(&tmp, "starting zstd for"))?;
        Ok(Self {
            o,
            path,
            tmp,
            w,
            pos: MAGIC.len() as u64,
            comp,
            cur: Vec::new(),
            cur_bytes: 0,
            dir: Vec::new(),
            ngroups: 0,
        })
    }

    /// Adds a point.
    pub(crate) fn push(&mut self, p: MetricPoint) -> Result<()> {
        self.cur_bytes += p.approx_bytes();
        self.cur.push(p);
        if self.cur.len() >= GROUP_POINTS || self.cur_bytes >= GROUP_BYTES {
            self.close_group()?;
        }
        Ok(())
    }

    fn close_group(&mut self) -> Result<()> {
        if self.cur.is_empty() {
            return Ok(());
        }
        let pts = std::mem::take(&mut self.cur);
        self.cur_bytes = 0;
        let raw = encode(&pts);
        let z = self
            .comp
            .compress(&raw)
            .map_err(ioe(&self.tmp, "compressing"))?;
        put_var(&mut self.dir, z.len() as u64);
        put_var(&mut self.dir, raw.len() as u64);
        put_var(&mut self.dir, pts.len() as u64);
        put_var(&mut self.dir, pts.iter().map(|p| p.time).min().unwrap_or(0));
        put_var(&mut self.dir, pts.iter().map(|p| p.time).max().unwrap_or(0));
        self.dir
            .extend_from_slice(&crc32fast::hash(&z).to_le_bytes());
        self.ngroups += 1;
        self.w.write_all(&z).map_err(ioe(&self.tmp, "writing"))?;
        self.pos += z.len() as u64;
        Ok(())
    }

    /// Writes the footer, syncs and renames. Returns the final path.
    pub(crate) fn finish(mut self, faults: &Faults) -> Result<PathBuf> {
        self.close_group()?;
        let mut f = Vec::new();
        f.push(self.o.kind.code());
        put_var(&mut f, zigzag(self.o.project));
        put_var(&mut f, u64::from(self.o.day));
        put_var(&mut f, self.o.seq);
        put_var(&mut f, self.o.inputs.len() as u64);
        for (k, q) in &self.o.inputs {
            f.push(k.code());
            put_var(&mut f, *q);
        }
        put_var(&mut f, self.ngroups);
        f.extend_from_slice(&self.dir);
        let mut t = Vec::with_capacity(24);
        t.extend_from_slice(&self.pos.to_le_bytes());
        t.extend_from_slice(&u32::try_from(f.len()).unwrap_or(u32::MAX).to_le_bytes());
        t.extend_from_slice(&crc32fast::hash(&f).to_le_bytes());
        t.extend_from_slice(&END_MAGIC);
        self.w.write_all(&f).map_err(ioe(&self.tmp, "writing"))?;
        faults.torn("metrics.write", &mut self.w, &t)?;
        self.w.write_all(&t).map_err(ioe(&self.tmp, "writing"))?;
        let file = self
            .w
            .into_inner()
            .map_err(|e| Error::io(format!("writing {}", self.tmp.display()), e.into_error()))?;
        faults.check("metrics.sync")?;
        file.sync_all().map_err(ioe(&self.tmp, "syncing"))?;
        drop(file);
        faults.check("metrics.rename")?;
        fs::rename(&self.tmp, &self.path).map_err(ioe(&self.path, "renaming to"))?;
        Ok(self.path)
    }
}

#[cfg(test)]
#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    reason = "small test numbers"
)]
mod tests {
    use super::*;

    fn pt(i: u64, kind: u8) -> MetricPoint {
        MetricPoint {
            name: format!("gen_ai.m{}", i % 3),
            unit: "s".into(),
            kind,
            temporality: (i % 3) as u8,
            start: 1_000 + i,
            time: 2_000 + i * 7,
            service: "svc".into(),
            scope: "sc".into(),
            model: if i.is_multiple_of(2) {
                "m".into()
            } else {
                String::new()
            },
            session: format!("s{}", i % 4),
            attrs: format!("{{\"i\":{i}}}"),
            value: i as f64 / 3.0,
            count: if kind >= HISTOGRAM { i } else { 0 },
            min: if kind >= HISTOGRAM { 0.5 } else { f64::NAN },
            max: f64::NAN,
            bounds: if kind == HISTOGRAM {
                vec![1.0, 2.5]
            } else {
                Vec::new()
            },
            buckets: if kind >= HISTOGRAM {
                vec![i, 1, 2]
            } else {
                Vec::new()
            },
            scale: if kind == EXP_HISTOGRAM { -2 } else { 0 },
            zero_count: if kind == EXP_HISTOGRAM { 3 } else { 0 },
            offset: if kind == EXP_HISTOGRAM { -5 } else { 0 },
            negative_offset: 0,
            negative: if kind == EXP_HISTOGRAM {
                vec![4]
            } else {
                Vec::new()
            },
        }
    }

    fn same(a: &[MetricPoint], b: &[MetricPoint]) -> bool {
        // NaN != NaN, so compare the bit patterns through Debug.
        format!("{a:?}") == format!("{b:?}")
    }

    #[test]
    fn columns_round_trip_and_fail_cleanly() {
        let pts: Vec<MetricPoint> = (0..40).map(|i| pt(i, (i % 5) as u8)).collect();
        let raw = encode(&pts);
        assert!(same(&decode(&raw).unwrap_or_default(), &pts));
        for cut in 0..raw.len() {
            assert!(decode(&raw[..cut]).is_err(), "cut {cut}");
        }
    }

    #[test]
    fn files_round_trip_and_names_parse() {
        let dir = tempfile::tempdir().unwrap();
        let mut w = MetricWriter::create(
            dir.path(),
            MetricWriteOptions {
                kind: MKind::Sealed,
                project: -3,
                day: 9,
                seq: 2,
                inputs: vec![(MKind::Part, 5)],
                level: 3,
            },
        )
        .unwrap();
        let pts: Vec<MetricPoint> = (0..5000).map(|i| pt(i, (i % 5) as u8)).collect();
        for p in &pts {
            w.push(p.clone()).unwrap();
        }
        let path = w.finish(&Faults::none()).unwrap();
        assert_eq!(
            MKind::parse_name("mseal-00000002.plm"),
            Some((MKind::Sealed, 2))
        );
        assert_eq!(
            MKind::parse_name("mpart-0000000000000002.plm"),
            Some((MKind::Part, 2))
        );
        assert_eq!(MKind::parse_name("part-1.pls"), None);
        let f = MetricFile::open(&path).unwrap();
        assert_eq!((f.project, f.day, f.seq, f.points()), (-3, 9, 2, 5000));
        assert_eq!(f.inputs, vec![(MKind::Part, 5)]);
        let mut back = Vec::new();
        for g in &f.groups {
            back.extend(f.group(g).unwrap());
        }
        assert!(same(&back, &pts));
        let mut b = fs::read(&path).unwrap();
        b[20] ^= 1;
        fs::write(&path, &b).unwrap();
        let f = MetricFile::open(&path).unwrap();
        assert!(f.group(&f.groups[0]).is_err());
    }

    #[test]
    fn only_genai_series_are_kept_by_default() {
        let json = r#"{"resourceMetrics":[{"resource":{"attributes":[
          {"key":"service.name","value":{"stringValue":"app"}},
          {"key":"session.id","value":{"stringValue":"S1"}}]},
          "scopeMetrics":[{"scope":{"name":"otel"},"metrics":[
          {"name":"gen_ai.client.operation.duration","unit":"s","histogram":{"aggregationTemporality":2,
            "dataPoints":[{"startTimeUnixNano":"1","timeUnixNano":"5","count":"3","sum":1.5,"min":0.1,"max":1,
            "bucketCounts":["1","2","0"],"explicitBounds":[0.5,1],
            "attributes":[{"key":"gen_ai.request.model","value":{"stringValue":"gpt-x"}}]}]}},
          {"name":"gen_ai.client.token.usage","exponentialHistogram":{"aggregationTemporality":1,
            "dataPoints":[{"timeUnixNano":"6","count":"2","sum":30,"scale":3,"zeroCount":"0",
            "positive":{"offset":10,"bucketCounts":["1","1"]}}]}},
          {"name":"claude_code.cost.usage","sum":{"isMonotonic":true,"aggregationTemporality":1,
            "dataPoints":[{"timeUnixNano":"7","asDouble":0.25}]}},
          {"name":"process.cpu.time","sum":{"dataPoints":[{"asInt":"9"},{"asInt":"10"}]}}
          ]}]}]}"#;
        let batch = qulight_normalise::otlp_json::parse_metrics(json).unwrap();
        let (pts, dropped) = points_of(batch.clone(), false);
        assert_eq!(dropped, 2);
        assert_eq!(pts.len(), 3);
        let d = &pts[0];
        assert_eq!((d.kind, d.temporality, d.count), (HISTOGRAM, 2, 3));
        assert_eq!(
            (d.model.as_str(), d.session.as_str(), d.service.as_str()),
            ("gpt-x", "S1", "app")
        );
        assert_eq!(d.bounds, vec![0.5, 1.0]);
        assert_eq!(d.buckets, vec![1, 2, 0]);
        assert_eq!(d.min.to_bits(), 0.1f64.to_bits());
        let e = &pts[1];
        assert_eq!(
            (e.kind, e.scale, e.offset, e.buckets.clone()),
            (EXP_HISTOGRAM, 3, 10, vec![1, 1])
        );
        assert!(e.min.is_nan());
        assert_eq!(
            (pts[2].kind, pts[2].value.to_bits()),
            (COUNTER, 0.25f64.to_bits())
        );
        assert_eq!(points_of(batch, true).0.len(), 5);
    }
}
