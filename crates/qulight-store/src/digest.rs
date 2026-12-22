//! Day digests: a small summary of a sealed day, written next to the sealed file, so lists
//! and usage totals read a few bytes per trace instead of every span row.
//!
//! A digest holds, per trace of the day, its time range, name and session, and one
//! *facet* per distinct combination of span fields (session, name, service, source, kind,
//! provider, model, agent, user), UTC hour and error status, with the sums of the spans
//! that have them (spans, model calls, billable tokens and cost) and their start-time
//! range. Every list and usage filter on span fields is a filter on facets, so a digest
//! answers them exactly; a facet whose start-time range is cut by a query's time range
//! is the only case that needs the trace's rows.
//!
//! The digest is built from the rows the seal writes, after the rows of one span were
//! merged into one, so a span that arrived in several requests counts once.
//!
//! ```text
//! file      write_durable: "PLDGST02", body, CRC-32
//! body      var project (zigzag), var day, var generation, var traces,
//!           header (zstd frame, length-prefixed), var blocks, blocks
//! header    strings, tuples (9 string indexes each), traces that may also be stored on
//!           other days, sessions that may be
//! block     var traces, first trace id (16 bytes), length-prefixed zstd frame of trace
//!           entries (sorted by trace id)
//! ```

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use serde_json::Value as Json;

use crate::codec::{Reader, Strings, put_bytes, put_var, unzigzag, unzip, zigzag};
use crate::error::{Error, Result};
use crate::fault::Faults;
use crate::files::{Emit, write_durable_with};
use crate::record::{FLAG_FRAGMENT, SpanRecord};

const MAGIC: [u8; 8] = *b"PLDGST02";
const LEGACY: [u8; 8] = *b"PLDGST01";
/// Trace entries per compressed block.
const BLOCK_TRACES: usize = 2048;
const MAX_ENTRIES: usize = 1 << 26;
const NS_PER_HOUR: u64 = 3_600_000_000_000;

/// File name of the digest of sealed generation `generation`.
pub(crate) fn file_name(generation: u64) -> String {
    format!("digest-{generation:08}.pld")
}

/// Parses a digest file name.
pub(crate) fn parse_name(name: &str) -> Option<u64> {
    let n = name.strip_prefix("digest-")?.strip_suffix(".pld")?;
    if n.is_empty() || !n.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    n.parse().ok()
}

/// Agent name and user id read from a record's metadata, as lists and usage match them.
/// Cheap when absent: the JSON is parsed only when it names them.
#[must_use]
pub fn agent_user(attrs: &str) -> (Option<String>, Option<String>) {
    /// Only the two fields: the others are skipped without building values for them.
    #[derive(serde::Deserialize)]
    struct Fields {
        #[serde(default)]
        agent: Option<Json>,
        #[serde(default)]
        user_id: Option<Json>,
    }
    // A struct also reads from a JSON array; metadata is always an object.
    if !attrs.trim_start().starts_with('{')
        || (!attrs.contains("\"agent\"") && !attrs.contains("\"user_id\""))
    {
        return (None, None);
    }
    let Ok(f) = serde_json::from_str::<Fields>(attrs) else {
        return (None, None);
    };
    (
        f.agent
            .as_ref()
            .and_then(|a| a.get("name"))
            .and_then(Json::as_str)
            .map(str::to_owned),
        f.user_id.as_ref().and_then(Json::as_str).map(str::to_owned),
    )
}

/// Index of a field in a [`Tuple`].
pub mod field {
    /// Session id.
    pub const SESSION: usize = 0;
    /// Span name.
    pub const NAME: usize = 1;
    /// `service.name`.
    pub const SERVICE: usize = 2;
    /// Detected source.
    pub const SOURCE: usize = 3;
    /// Observation kind.
    pub const KIND: usize = 4;
    /// Provider.
    pub const PROVIDER: usize = 5;
    /// Model.
    pub const MODEL: usize = 6;
    /// Agent name (from the metadata).
    pub const AGENT: usize = 7;
    /// User id (from the metadata).
    pub const USER: usize = 8;
}

/// String indexes of the span fields of a facet, in [`field`] order. Index 0 is the empty
/// string (field absent).
pub type Tuple = [u32; 9];

/// Spans of one trace that share their span fields, UTC hour and error status.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Facet {
    /// Index into [`Digest::tuple`].
    pub tuple: u32,
    /// Hours since the Unix epoch of the spans' start.
    pub hour: u32,
    /// Status error.
    pub error: bool,
    /// Rows (fragments included).
    pub rows: u32,
    /// Spans (fragments not counted).
    pub spans: u32,
    /// Spans of kind `llm` (fragments not counted).
    pub llm_calls: u32,
    /// Billable spans with usage or cost.
    pub cost_calls: u32,
    /// Of those, spans with missing prices.
    pub unpriced: u32,
    /// Includes usage summarized before price coverage was recorded.
    pub legacy_usage: bool,
    /// Billable tokens: input, output, cache read, cache write, reasoning.
    pub tokens: [u64; 5],
    /// Billable cost, USD.
    pub cost: f64,
    /// Earliest start of the rows (ns, 0 when a row has none).
    pub min_start: u64,
    /// Latest start of the rows.
    pub max_start: u64,
    /// Latest end (or start, when later) of the rows.
    pub max_end: u64,
}

/// One trace of a day.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TraceEntry {
    /// Trace id.
    pub trace_id: [u8; 16],
    /// String index of the trace's session (the first span's that has one), 0 for none.
    pub session: u32,
    /// String index of the name: the root span's, else the earliest span's.
    pub name: u32,
    /// The name is a root span's.
    pub name_is_root: bool,
    /// Start of the span the name comes from.
    pub name_start: u64,
    /// Earliest non-zero start of the day's spans.
    pub start: u64,
    /// Latest end (or start) of the day's spans.
    pub end: u64,
    /// The trace may also have spans stored on other days (seen when sealed).
    pub multi_day: bool,
    /// Facets, in the order first seen.
    pub facets: Vec<Facet>,
}

#[derive(Default)]
struct TraceAcc {
    session: u32,
    name: u32,
    name_is_root: bool,
    name_start: u64,
    start: u64,
    end: u64,
    facets: Vec<Facet>,
}

/// Collects a sealed day's rows (merged, without content) into a digest.
#[derive(Default)]
pub(crate) struct DigestBuilder {
    strings: Vec<String>,
    string_ids: HashMap<String, u32>,
    tuples: Vec<Tuple>,
    tuple_ids: HashMap<Tuple, u32>,
    traces: HashMap<[u8; 16], TraceAcc>,
}

impl DigestBuilder {
    pub(crate) fn new() -> Self {
        let mut b = Self::default();
        b.intern("");
        b
    }

    fn intern(&mut self, s: &str) -> u32 {
        if let Some(&i) = self.string_ids.get(s) {
            return i;
        }
        let i = u32::try_from(self.strings.len()).unwrap_or(u32::MAX);
        self.strings.push(s.to_owned());
        self.string_ids.insert(s.to_owned(), i);
        i
    }

    /// Adds one row (a whole span, or a fragment whose span is not in the day).
    pub(crate) fn add(&mut self, r: &SpanRecord) {
        let (agent, user) = agent_user(&r.attrs);
        let t: Tuple = [
            self.intern(&r.session),
            self.intern(&r.name),
            self.intern(&r.service),
            self.intern(&r.source),
            self.intern(&r.kind),
            self.intern(&r.provider),
            self.intern(&r.model),
            self.intern(agent.as_deref().unwrap_or("")),
            self.intern(user.as_deref().unwrap_or("")),
        ];
        let next = u32::try_from(self.tuples.len()).unwrap_or(u32::MAX);
        let tuple = *self.tuple_ids.entry(t).or_insert_with(|| {
            self.tuples.push(t);
            next
        });
        let session = t[field::SESSION];
        let name = t[field::NAME];
        let acc = self.traces.entry(r.trace_id).or_default();
        if acc.session == 0 {
            acc.session = session;
        }
        let frag = r.flags & FLAG_FRAGMENT != 0;
        let root = r.parent_id == [0; 8] && !frag;
        if acc.name == 0
            || (root && !acc.name_is_root)
            || (root == acc.name_is_root && r.start < acc.name_start)
        {
            acc.name = name;
            acc.name_is_root = root;
            acc.name_start = r.start;
        }
        if r.start > 0 && (acc.start == 0 || r.start < acc.start) {
            acc.start = r.start;
        }
        let end = r.end.max(r.start);
        acc.end = acc.end.max(end);
        let hour = u32::try_from(r.start / NS_PER_HOUR).unwrap_or(u32::MAX);
        let error = r.status == 2;
        let f = if let Some(f) = acc
            .facets
            .iter_mut()
            .find(|f| f.tuple == tuple && f.hour == hour && f.error == error)
        {
            f.min_start = f.min_start.min(r.start);
            f.max_start = f.max_start.max(r.start);
            f
        } else {
            acc.facets.push(Facet {
                tuple,
                hour,
                error,
                min_start: r.start,
                max_start: r.start,
                ..Facet::default()
            });
            let n = acc.facets.len();
            &mut acc.facets[n - 1]
        };
        f.rows += 1;
        f.max_end = f.max_end.max(end);
        if !frag {
            f.spans += 1;
            if r.kind == "llm" {
                f.llm_calls += 1;
            }
        }
        if r.counts_for_pricing() {
            f.cost_calls += 1;
            f.unpriced += u32::from(!r.cost_known());
        }
        if r.usage_role == 0 {
            for (a, b) in f.tokens.iter_mut().zip(r.tokens) {
                *a += b;
            }
            f.cost += r.cost;
        }
    }

    /// Trace ids collected so far.
    pub(crate) fn trace_ids(&self) -> impl Iterator<Item = &[u8; 16]> {
        self.traces.keys()
    }

    /// Session ids collected so far.
    pub(crate) fn sessions(&self) -> impl Iterator<Item = &str> {
        let mut seen = vec![false; self.strings.len()];
        for t in &self.tuples {
            seen[t[field::SESSION] as usize] = true;
        }
        seen[0] = false;
        self.strings
            .iter()
            .zip(seen)
            .filter(|(_, s)| *s)
            .map(|(x, _)| x.as_str())
    }

    /// Encodes the traces collected so far into compressed blocks, appended to `out`, and
    /// forgets them (the strings and tuples stay). `multi` (sorted) are those that may
    /// also be stored on other days. Traces of later calls must sort after these.
    pub(crate) fn take_blocks(&mut self, multi: &[[u8; 16]], out: &mut Blocks) -> Result<()> {
        let mut ids: Vec<[u8; 16]> = self.traces.keys().copied().collect();
        ids.sort_unstable();
        let mut b = Vec::new();
        for chunk in ids.chunks(BLOCK_TRACES) {
            b.clear();
            for id in chunk {
                let Some(t) = self.traces.remove(id) else {
                    continue;
                };
                encode_trace(&mut b, id, &t, multi.binary_search(id).is_ok());
            }
            out.push(chunk.len(), chunk[0], &compress(&b)?)?;
        }
        self.traces = HashMap::new();
        Ok(())
    }

    /// The start of the digest's body (everything before the blocks). `multi_traces` and
    /// `multi_sessions` are the ids that may also be stored on other days.
    fn start(
        &self,
        project: i64,
        day: u32,
        generation: u64,
        multi_traces: &[[u8; 16]],
        multi_sessions: &[&str],
        blocks: &Blocks,
    ) -> Result<Vec<u8>> {
        let mut head = Vec::new();
        put_var(&mut head, self.strings.len() as u64);
        for s in &self.strings {
            put_bytes(&mut head, s.as_bytes());
        }
        put_var(&mut head, self.tuples.len() as u64);
        for t in &self.tuples {
            for x in t {
                put_var(&mut head, u64::from(*x));
            }
        }
        put_var(&mut head, multi_traces.len() as u64);
        for t in multi_traces {
            head.extend_from_slice(t);
        }
        put_var(&mut head, multi_sessions.len() as u64);
        for s in multi_sessions {
            let i = self.string_ids.get(*s).copied().unwrap_or(0);
            put_var(&mut head, u64::from(i));
        }
        let traces: usize = blocks.list.iter().map(|b| b.0).sum();
        let mut out = Vec::new();
        put_var(&mut out, zigzag(project));
        put_var(&mut out, u64::from(day));
        put_var(&mut out, generation);
        put_var(&mut out, traces as u64);
        put_bytes(&mut out, &compress(&head)?);
        put_var(&mut out, blocks.list.len() as u64);
        Ok(out)
    }

    /// Encodes the digest from `blocks` (in trace id order, from [`Self::take_blocks`]),
    /// whole in memory.
    #[cfg(test)]
    pub(crate) fn encode(
        self,
        project: i64,
        day: u32,
        generation: u64,
        multi_traces: &[[u8; 16]],
        multi_sessions: &[&str],
        blocks: &Blocks,
    ) -> Result<Vec<u8>> {
        let mut out = self.start(
            project,
            day,
            generation,
            multi_traces,
            multi_sessions,
            blocks,
        )?;
        blocks.each(&mut |b| {
            out.extend_from_slice(b);
            Ok(())
        })?;
        Ok(out)
    }

    /// Writes the digest file from `blocks` (in trace id order, from
    /// [`Self::take_blocks`]): the builder is gone before the blocks are copied in, and
    /// the blocks are copied a piece at a time.
    #[allow(clippy::too_many_arguments, reason = "the digest's parts and its file")]
    pub(crate) fn write(
        self,
        path: &Path,
        project: i64,
        day: u32,
        generation: u64,
        multi_traces: &[[u8; 16]],
        multi_sessions: &[&str],
        blocks: &Blocks,
        faults: &Faults,
    ) -> Result<()> {
        let start = self.start(
            project,
            day,
            generation,
            multi_traces,
            multi_sessions,
            blocks,
        )?;
        drop(self);
        let len = start.len() as u64 + blocks.encoded_len();
        write_durable_with(path, MAGIC, len, faults, "digest", &mut |emit| {
            emit(&start)?;
            blocks.each(emit)
        })
    }
}

/// Compressed blocks of trace entries, in trace id order, until the digest is written:
/// in a file next to it (a large day's blocks run to a few MB), or in memory.
pub(crate) struct Blocks {
    /// The compressed bytes of every block, one after the other.
    spill: Spill,
    /// (traces, first trace id, compressed length) of each block.
    list: Vec<(usize, [u8; 16], usize)>,
}

enum Spill {
    Memory(Vec<u8>),
    /// A temporary file (deleted when done, and on open after a crash: it ends `.tmp`).
    File(fs::File, PathBuf),
}

impl Blocks {
    /// Blocks kept in memory.
    pub(crate) fn in_memory() -> Self {
        Self {
            spill: Spill::Memory(Vec::new()),
            list: Vec::new(),
        }
    }

    /// Blocks kept in a temporary file next to the digest at `digest`.
    pub(crate) fn beside(digest: &Path) -> Result<Self> {
        let mut name = digest.as_os_str().to_owned();
        name.push(".blocks.tmp");
        let path = PathBuf::from(name);
        let f = qulight_wal::private_open_options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .map_err(|e| Error::io(format!("creating {}", path.display()), e))?;
        Ok(Self {
            spill: Spill::File(f, path),
            list: Vec::new(),
        })
    }

    fn push(&mut self, traces: usize, first: [u8; 16], z: &[u8]) -> Result<()> {
        match &mut self.spill {
            Spill::Memory(m) => m.extend_from_slice(z),
            Spill::File(f, path) => f
                .write_all(z)
                .map_err(|e| Error::io(format!("writing {}", path.display()), e))?,
        }
        self.list.push((traces, first, z.len()));
        Ok(())
    }

    /// Bytes of the blocks in the digest: each with its count, first id and length.
    fn encoded_len(&self) -> u64 {
        let mut head = Vec::new();
        self.list
            .iter()
            .map(|&(n, _, len)| {
                head.clear();
                put_var(&mut head, n as u64);
                put_var(&mut head, len as u64);
                (head.len() + 16 + len) as u64
            })
            .sum()
    }

    /// Hands each block over as the digest stores it, in pieces of at most 64 KiB.
    fn each(&self, emit: &mut Emit<'_>) -> Result<()> {
        let mut head = Vec::new();
        let mut buf = Vec::new();
        let mut at = 0usize;
        if let Spill::File(f, path) = &self.spill {
            let mut f: &fs::File = f;
            f.seek(SeekFrom::Start(0))
                .map_err(|e| Error::io(format!("reading {}", path.display()), e))?;
            buf.resize(64 << 10, 0);
        }
        for &(n, first, len) in &self.list {
            head.clear();
            put_var(&mut head, n as u64);
            head.extend_from_slice(&first);
            put_var(&mut head, len as u64);
            emit(&head)?;
            match &self.spill {
                Spill::Memory(m) => emit(&m[at..at + len])?,
                Spill::File(f, path) => {
                    let mut f: &fs::File = f;
                    let mut left = len;
                    while left > 0 {
                        let k = left.min(buf.len());
                        f.read_exact(&mut buf[..k])
                            .map_err(|e| Error::io(format!("reading {}", path.display()), e))?;
                        emit(&buf[..k])?;
                        left -= k;
                    }
                }
            }
            at += len;
        }
        Ok(())
    }
}

impl Drop for Blocks {
    fn drop(&mut self) {
        if let Spill::File(_, path) = &self.spill {
            let _ = fs::remove_file(path);
        }
    }
}

fn compress(b: &[u8]) -> Result<Vec<u8>> {
    zstd::bulk::compress(b, 3).map_err(|e| Error::io("compressing a day digest", e))
}

fn signed(a: u64, b: u64) -> u64 {
    zigzag(a.cast_signed().wrapping_sub(b.cast_signed()))
}

fn encode_trace(b: &mut Vec<u8>, id: &[u8; 16], t: &TraceAcc, multi: bool) {
    b.extend_from_slice(id);
    put_var(b, u64::from(t.session));
    put_var(b, u64::from(t.name));
    b.push(u8::from(t.name_is_root) | (u8::from(multi) << 1));
    put_var(b, t.start);
    put_var(b, signed(t.name_start, t.start));
    put_var(b, signed(t.end, t.start));
    put_var(b, t.facets.len() as u64);
    for f in &t.facets {
        put_var(b, u64::from(f.tuple));
        put_var(b, u64::from(f.hour));
        // Bit 1 distinguishes price coverage counts from legacy rows.
        b.push(2 | u8::from(f.error));
        put_var(b, u64::from(f.rows));
        put_var(b, u64::from(f.spans));
        put_var(b, u64::from(f.llm_calls));
        put_var(b, u64::from(f.cost_calls));
        put_var(b, u64::from(f.unpriced));
        for x in f.tokens {
            put_var(b, x);
        }
        b.extend_from_slice(&f.cost.to_le_bytes());
        put_var(b, signed(f.min_start, t.start));
        put_var(b, f.max_start.wrapping_sub(f.min_start));
        put_var(b, signed(f.max_end, f.max_start));
    }
}

fn unsigned(base: u64, d: u64) -> u64 {
    base.cast_signed().wrapping_add(unzigzag(d)).cast_unsigned()
}

fn decode_trace(r: &mut Reader<'_>, ntuples: usize, nstrings: usize) -> Result<TraceEntry> {
    let mut t = TraceEntry::default();
    decode_trace_into(r, ntuples, nstrings, &mut t)?;
    Ok(t)
}

/// Decodes a trace entry into `t`, reusing its facet vector.
fn decode_trace_into(
    r: &mut Reader<'_>,
    ntuples: usize,
    nstrings: usize,
    t: &mut TraceEntry,
) -> Result<()> {
    let bad = |w: &str| Error::Corrupt(format!("day digest: {w}"));
    let trace_id = r.array::<16>()?;
    let session = u32::try_from(r.len(nstrings.saturating_sub(1))?).unwrap_or(0);
    let name = u32::try_from(r.len(nstrings.saturating_sub(1))?).unwrap_or(0);
    let flags = r.byte()?;
    let start = r.var()?;
    let name_start = unsigned(start, r.var()?);
    let end = unsigned(start, r.var()?);
    let n = r.len(MAX_ENTRIES)?;
    let mut facets = std::mem::take(&mut t.facets);
    facets.clear();
    for _ in 0..n {
        let tuple = u32::try_from(r.len(ntuples.saturating_sub(1))?).map_err(|_| bad("tuple"))?;
        let hour = u32::try_from(r.var()?).map_err(|_| bad("hour"))?;
        let status = r.byte()?;
        let error = status & 1 != 0;
        let small = |r: &mut Reader<'_>| -> Result<u32> {
            u32::try_from(r.var()?).map_err(|_| bad("count"))
        };
        let rows = small(r)?;
        let spans = small(r)?;
        let llm_calls = small(r)?;
        let cost_calls = if status & 2 == 0 { 0 } else { small(r)? };
        let unpriced = if status & 2 == 0 { 0 } else { small(r)? };
        let mut tokens = [0u64; 5];
        for x in &mut tokens {
            *x = r.var()?;
        }
        let cost = f64::from_le_bytes(r.array()?);
        let min_start = unsigned(start, r.var()?);
        let max_start = min_start.wrapping_add(r.var()?);
        let max_end = unsigned(max_start, r.var()?);
        facets.push(Facet {
            tuple,
            hour,
            error,
            rows,
            spans,
            llm_calls,
            cost_calls,
            unpriced,
            legacy_usage: status & 2 == 0 && (cost != 0.0 || tokens.iter().any(|&n| n != 0)),
            tokens,
            cost,
            min_start,
            max_start,
            max_end,
        });
    }
    *t = TraceEntry {
        trace_id,
        session,
        name,
        name_is_root: flags & 1 != 0,
        name_start,
        start,
        end,
        multi_day: flags & 2 != 0,
        facets,
    };
    Ok(())
}

/// Writes a digest file from its whole body (temporary name, sync, rename).
#[cfg(test)]
pub(crate) fn write(path: &Path, body: &[u8], faults: &Faults) -> Result<()> {
    crate::files::write_durable(path, MAGIC, body, faults, "digest")
}

/// Reads a varint from a file being walked; `at` counts the bytes read.
fn read_var(r: &mut impl Read, at: &mut u64) -> std::io::Result<u64> {
    let mut v = 0u64;
    for shift in (0..64).step_by(7) {
        let mut b = [0u8; 1];
        r.read_exact(&mut b)?;
        *at += 1;
        v |= u64::from(b[0] & 0x7f) << shift;
        if b[0] < 0x80 {
            return Ok(v);
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        "varint too long",
    ))
}

/// Which of `ids` (sorted) the digest file at `path` has, as [`Digest::has_traces`]
/// answers, reading only the list of blocks and the blocks that may hold one of them:
/// memory is one block, not the digest. The file's CRC is not checked (most of it is
/// not read); a damaged block read is an error.
///
/// # Errors
///
/// When the file cannot be read or what is read does not check out.
pub(crate) fn has_traces_at(path: &Path, ids: &[[u8; 16]]) -> Result<Vec<bool>> {
    let ctx = |e: std::io::Error| Error::Corrupt(format!("{}: {e}", path.display()));
    let file =
        fs::File::open(path).map_err(|e| Error::io(format!("reading {}", path.display()), e))?;
    // Lengths read are checked against the file's size: a damaged one sets nothing aside.
    let size = file.metadata().map_err(ctx)?.len();
    let mut input = std::io::BufReader::with_capacity(8 << 10, file);
    let mut magic = [0u8; 8];
    input.read_exact(&mut magic).map_err(ctx)?;
    if magic != MAGIC && magic != LEGACY {
        return Err(Error::Corrupt(format!("{}: bad magic", path.display())));
    }
    let mut at = 8u64;
    for _ in 0..4 {
        read_var(&mut input, &mut at).map_err(ctx)?;
    }
    let skip = |input: &mut std::io::BufReader<fs::File>, at: &mut u64, n: u64| -> Result<()> {
        input
            .seek_relative(
                i64::try_from(n).map_err(|_| Error::Corrupt("day digest: length".into()))?,
            )
            .map_err(ctx)?;
        *at += n;
        Ok(())
    };
    let head = read_var(&mut input, &mut at).map_err(ctx)?;
    skip(&mut input, &mut at, head)?;
    let nb = usize::try_from(read_var(&mut input, &mut at).map_err(ctx)?)
        .ok()
        .filter(|n| *n <= MAX_ENTRIES && (*n as u64) <= size / 18)
        .ok_or_else(|| Error::Corrupt("day digest: blocks".into()))?;
    // (traces, offset, length) and first trace id of each block.
    let mut blocks = Vec::with_capacity(nb);
    let mut firsts = Vec::with_capacity(nb);
    for _ in 0..nb {
        let n = read_var(&mut input, &mut at).map_err(ctx)?;
        let mut first = [0u8; 16];
        input.read_exact(&mut first).map_err(ctx)?;
        at += 16;
        let len = read_var(&mut input, &mut at).map_err(ctx)?;
        if len > size.saturating_sub(at) {
            return Err(Error::Corrupt("day digest: block length".into()));
        }
        blocks.push((n, at, len));
        firsts.push(first);
        skip(&mut input, &mut at, len)?;
    }
    let mut out = vec![false; ids.len()];
    let mut packed = Vec::new();
    let mut next = 0;
    while next < ids.len() {
        let Some(i) = firsts.partition_point(|x| *x <= ids[next]).checked_sub(1) else {
            next += 1;
            continue;
        };
        let (n, off, len) = blocks[i];
        input.seek(SeekFrom::Start(off)).map_err(ctx)?;
        packed.resize(usize::try_from(len).unwrap_or(usize::MAX), 0);
        input.read_exact(&mut packed).map_err(ctx)?;
        let raw = unzip(&packed).map_err(|e| Error::Corrupt(format!("day digest block: {e}")))?;
        let mut rd = Reader::new(&raw, "day digest block");
        let n = usize::try_from(n).unwrap_or(usize::MAX);
        let mut seen = Vec::with_capacity(n.min(BLOCK_TRACES));
        for _ in 0..n {
            seen.push(decode_trace(&mut rd, usize::MAX, usize::MAX)?.trace_id);
        }
        let last = firsts.get(i + 1);
        while next < ids.len() && last.is_none_or(|l| ids[next] < *l) {
            out[next] = seen.binary_search(&ids[next]).is_ok();
            next += 1;
        }
    }
    Ok(out)
}

/// A day digest read from its file. Trace entries are decoded block by block as they are
/// walked, so memory is the file's compressed bytes, its strings and one block.
#[derive(Debug)]
pub struct Digest {
    /// Project id.
    pub project: i64,
    /// Day (days since the Unix epoch, UTC).
    pub day: u32,
    /// Generation of the sealed file it describes.
    pub generation: u64,
    /// Number of traces.
    pub traces: u64,
    strings: Strings,
    tuples: Vec<Tuple>,
    multi_traces: Vec<[u8; 16]>,
    multi_sessions: Vec<u32>,
    body: Vec<u8>,
    /// (traces, offset, length) of each compressed block in `body`.
    blocks: Vec<(usize, usize, usize)>,
    /// First trace id of each block.
    firsts: Vec<[u8; 16]>,
}

impl Digest {
    /// Reads a digest file.
    ///
    /// # Errors
    ///
    /// When it cannot be read or does not check out.
    pub(crate) fn open(path: &Path) -> Result<Self> {
        let body = crate::files::read_versions(path, &[MAGIC, LEGACY])?
            .ok_or_else(|| Error::Corrupt(format!("{} vanished", path.display())))?;
        Self::parse(body).map_err(|e| match e {
            Error::Corrupt(m) => Error::Corrupt(format!("{}: {m}", path.display())),
            e => e,
        })
    }

    pub(crate) fn parse(body: Vec<u8>) -> Result<Self> {
        let mut r = Reader::new(&body, "day digest");
        let project = unzigzag(r.var()?);
        let day = u32::try_from(r.var()?).map_err(|_| Error::Corrupt("day digest: day".into()))?;
        let generation = r.var()?;
        let traces = r.var()?;
        let head = r.bytes()?;
        let head = unzip(head).map_err(|e| Error::Corrupt(format!("day digest header: {e}")))?;
        let nb = r.len(MAX_ENTRIES)?;
        let mut blocks = Vec::with_capacity(nb);
        let mut firsts = Vec::with_capacity(nb);
        for _ in 0..nb {
            let n = r.len(MAX_ENTRIES)?;
            firsts.push(r.array::<16>()?);
            let len = r.len(body.len())?;
            let off = body.len() - r.remaining();
            r.take(len)?;
            blocks.push((n, off, len));
        }
        if !r.is_empty() {
            return Err(Error::Corrupt("day digest: trailing bytes".into()));
        }
        let mut h = Reader::new(&head, "day digest header");
        let ns = h.len(MAX_ENTRIES)?;
        let strings = Strings::read(&mut h, ns)?;
        if strings.len() == 0 {
            return Err(Error::Corrupt("day digest: no strings".into()));
        }
        let nt = h.len(MAX_ENTRIES)?;
        let mut tuples = Vec::with_capacity(nt);
        for _ in 0..nt {
            let mut t = [0u32; 9];
            for x in &mut t {
                *x = u32::try_from(h.len(ns - 1)?).unwrap_or(0);
            }
            tuples.push(t);
        }
        let nm = h.len(MAX_ENTRIES)?;
        let mut multi_traces = Vec::with_capacity(nm);
        for _ in 0..nm {
            multi_traces.push(h.array::<16>()?);
        }
        let nm = h.len(MAX_ENTRIES)?;
        let mut multi_sessions = Vec::with_capacity(nm);
        for _ in 0..nm {
            multi_sessions.push(u32::try_from(h.len(ns - 1)?).unwrap_or(0));
        }
        Ok(Self {
            project,
            day,
            generation,
            traces,
            strings,
            tuples,
            multi_traces,
            multi_sessions,
            body,
            blocks,
            firsts,
        })
    }

    /// The string at index `i` ("" when out of range).
    #[must_use]
    pub fn str(&self, i: u32) -> &str {
        self.strings.get(i)
    }

    /// The tuple at index `i`.
    #[must_use]
    pub fn tuple(&self, i: u32) -> Tuple {
        self.tuples.get(i as usize).copied().unwrap_or_default()
    }

    /// Number of tuples.
    #[must_use]
    pub fn tuple_count(&self) -> usize {
        self.tuples.len()
    }

    /// Number of strings.
    #[must_use]
    pub fn string_count(&self) -> usize {
        self.strings.len()
    }

    /// Traces of this day that may also be stored on other days.
    #[must_use]
    pub fn multi_traces(&self) -> &[[u8; 16]] {
        &self.multi_traces
    }

    /// Sessions of this day that may also be stored on other days.
    pub fn multi_sessions(&self) -> impl Iterator<Item = &str> {
        self.multi_sessions.iter().map(|&i| self.str(i))
    }

    /// Bytes held.
    #[must_use]
    pub fn heap_bytes(&self) -> usize {
        self.body.capacity()
            + self.strings.heap_bytes()
            + self.tuples.capacity() * size_of::<Tuple>()
            + self.multi_traces.capacity() * 16
    }

    /// Hands over every trace entry, by trace id. Returning an error stops the walk.
    ///
    /// # Errors
    ///
    /// When a block is damaged, or what `f` returns.
    pub fn for_each_trace(&self, f: &mut dyn FnMut(&TraceEntry) -> Result<()>) -> Result<()> {
        let mut t = TraceEntry::default();
        for &(n, off, len) in &self.blocks {
            let raw = unzip(&self.body[off..off + len])
                .map_err(|e| Error::Corrupt(format!("day digest block: {e}")))?;
            let mut r = Reader::new(&raw, "day digest block");
            for _ in 0..n {
                decode_trace_into(&mut r, self.tuples.len(), self.strings.len(), &mut t)?;
                f(&t)?;
            }
            if !r.is_empty() {
                return Err(Error::Corrupt("day digest block: trailing bytes".into()));
            }
        }
        Ok(())
    }

    /// Hands over the entries of the traces at `ordinals` (ascending positions in trace
    /// id order), reading only the blocks that hold them. Returning an error stops the
    /// walk.
    ///
    /// # Errors
    ///
    /// When a block is damaged, or what `f` returns.
    pub fn for_each_trace_at(
        &self,
        ordinals: &[u32],
        f: &mut dyn FnMut(&TraceEntry) -> Result<()>,
    ) -> Result<()> {
        let mut t = TraceEntry::default();
        let mut k = 0;
        let mut base = 0usize;
        for (i, &(n, _, _)) in self.blocks.iter().enumerate() {
            let end = base + n;
            while k < ordinals.len() && (ordinals[k] as usize) < base {
                k += 1;
            }
            if k >= ordinals.len() {
                break;
            }
            if (ordinals[k] as usize) < end {
                let raw = self.block(i)?;
                let mut r = Reader::new(&raw, "day digest block");
                for pos in base..end {
                    decode_trace_into(&mut r, self.tuples.len(), self.strings.len(), &mut t)?;
                    if k < ordinals.len() && ordinals[k] as usize == pos {
                        f(&t)?;
                        k += 1;
                    }
                }
            }
            base = end;
        }
        Ok(())
    }

    fn block(&self, i: usize) -> Result<Vec<u8>> {
        let (_, off, len) = self.blocks[i];
        unzip(&self.body[off..off + len])
            .map_err(|e| Error::Corrupt(format!("day digest block: {e}")))
    }

    /// The block that would hold a trace id.
    fn block_of(&self, id: &[u8; 16]) -> Option<usize> {
        self.firsts.partition_point(|f| f <= id).checked_sub(1)
    }

    /// The entry of one trace, if the day has it. Reads one block.
    ///
    /// # Errors
    ///
    /// When a block is damaged.
    pub fn trace(&self, id: &[u8; 16]) -> Result<Option<TraceEntry>> {
        let Some(i) = self.block_of(id) else {
            return Ok(None);
        };
        let raw = self.block(i)?;
        let mut r = Reader::new(&raw, "day digest block");
        for _ in 0..self.blocks[i].0 {
            let t = decode_trace(&mut r, self.tuples.len(), self.strings.len())?;
            match t.trace_id.cmp(id) {
                std::cmp::Ordering::Equal => return Ok(Some(t)),
                std::cmp::Ordering::Greater => return Ok(None),
                std::cmp::Ordering::Less => {}
            }
        }
        Ok(None)
    }

    /// Which of `sessions` the day has spans of. Reads no block: the sessions are in the
    /// tuples.
    #[must_use]
    pub fn has_sessions(&self, sessions: &[&str]) -> Vec<bool> {
        let held: HashSet<&str> = self
            .tuples
            .iter()
            .map(|t| t[field::SESSION])
            .filter(|&i| i != 0)
            .map(|i| self.str(i))
            .collect();
        sessions.iter().map(|s| held.contains(s)).collect()
    }

    /// The ordinals (positions in trace id order, as [`crate::totals`] counts them) of
    /// `ids` (sorted), `None` for those the day does not have. Reads each block holding
    /// one of them once.
    ///
    /// # Errors
    ///
    /// When a block is damaged.
    pub fn ordinals(&self, ids: &[[u8; 16]]) -> Result<Vec<Option<u32>>> {
        let mut out = vec![None; ids.len()];
        let mut k = 0;
        while k < ids.len() {
            let Some(i) = self.block_of(&ids[k]) else {
                k += 1;
                continue;
            };
            let base: usize = self.blocks[..i].iter().map(|b| b.0).sum();
            let raw = self.block(i)?;
            let mut r = Reader::new(&raw, "day digest block");
            let mut seen = Vec::with_capacity(self.blocks[i].0);
            for _ in 0..self.blocks[i].0 {
                seen.push(decode_trace(&mut r, self.tuples.len(), self.strings.len())?.trace_id);
            }
            let last = self.firsts.get(i + 1);
            while k < ids.len() && last.is_none_or(|l| ids[k] < *l) {
                out[k] = seen
                    .binary_search(&ids[k])
                    .ok()
                    .and_then(|p| u32::try_from(base + p).ok());
                k += 1;
            }
        }
        Ok(out)
    }

    /// Which of `ids` (sorted) the day has. Reads each block holding one of them once.
    ///
    /// # Errors
    ///
    /// When a block is damaged.
    pub fn has_traces(&self, ids: &[[u8; 16]]) -> Result<Vec<bool>> {
        let mut out = vec![false; ids.len()];
        let mut k = 0;
        while k < ids.len() {
            let Some(i) = self.block_of(&ids[k]) else {
                k += 1;
                continue;
            };
            let raw = self.block(i)?;
            let mut r = Reader::new(&raw, "day digest block");
            let mut seen = Vec::with_capacity(self.blocks[i].0);
            for _ in 0..self.blocks[i].0 {
                seen.push(decode_trace(&mut r, self.tuples.len(), self.strings.len())?.trace_id);
            }
            let last = self.firsts.get(i + 1);
            while k < ids.len() && last.is_none_or(|l| ids[k] < *l) {
                out[k] = seen.binary_search(&ids[k]).is_ok();
                k += 1;
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_facet_keeps_cost_but_has_no_price_counts() {
        let mut bytes = vec![0; 16];
        bytes.extend([0, 0, 0, 10, 0, 0, 1]); // trace header and one facet
        bytes.extend([0, 0, 1, 1, 1, 1]); // tuple, hour, error, rows, spans, calls
        bytes.extend([3, 0, 0, 0, 0]);
        bytes.extend(0.5_f64.to_le_bytes());
        bytes.extend([0, 0, 0]);
        let mut reader = Reader::new(&bytes, "legacy facet");
        let entry = decode_trace(&mut reader, 1, 1).unwrap();
        let facet = &entry.facets[0];
        assert!(facet.error && facet.legacy_usage);
        assert_eq!(facet.cost.to_bits(), 0.5_f64.to_bits());
        assert_eq!(
            (facet.cost_calls, facet.unpriced, reader.remaining()),
            (0, 0, 0)
        );
    }

    fn rec(t: u8, s: u8, session: &str, start: u64, model: &str) -> SpanRecord {
        SpanRecord {
            trace_id: [t; 16],
            span_id: [s; 8],
            session: session.into(),
            name: format!("n{s}"),
            kind: "llm".into(),
            model: model.into(),
            start,
            end: start + 5,
            tokens: [10, 2, 0, 0, 0],
            cost: 0.5,
            attrs: r#"{"agent":{"name":"a1"},"user_id":"u1"}"#.into(),
            ..SpanRecord::default()
        }
    }

    #[test]
    #[allow(clippy::many_single_char_names, reason = "short test names")]
    fn digest_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let h = NS_PER_HOUR;
        let mut b = DigestBuilder::new();
        b.add(&rec(2, 1, "s1", 100 * h + 7, "m1"));
        let mut child = rec(2, 2, "s1", 100 * h + 3, "m1");
        child.parent_id = [1; 8];
        child.status = 2;
        b.add(&child);
        b.add(&rec(2, 3, "s1", 101 * h, "m2"));
        let mut dup = rec(1, 1, "", 100 * h, "m1");
        dup.usage_role = 2;
        b.add(&dup);
        let mut ids: Vec<[u8; 16]> = b.trace_ids().copied().collect();
        ids.sort_unstable();
        assert_eq!(ids, vec![[1; 16], [2; 16]]);
        assert_eq!(b.sessions().collect::<Vec<_>>(), vec!["s1"]);
        let mut blocks = Blocks::in_memory();
        b.take_blocks(&[[2; 16]], &mut blocks).unwrap();
        let body = b
            .encode(7, 20_000, 3, &[[2; 16]], &["s1"], &blocks)
            .unwrap();
        let p = dir.path().join(file_name(3));
        write(&p, &body, &Faults::none()).unwrap();
        let d = Digest::open(&p).unwrap();
        assert_eq!(
            (d.project, d.day, d.generation, d.traces),
            (7, 20_000, 3, 2)
        );
        assert_eq!(d.multi_traces(), &[[2; 16]]);
        assert_eq!(d.multi_sessions().collect::<Vec<_>>(), vec!["s1"]);
        // Sessions are checked exactly: "m1" is a string of the digest, not a session.
        assert_eq!(
            d.has_sessions(&["s1", "s2", "m1", ""]),
            vec![true, false, false, false]
        );
        let mut got = Vec::new();
        d.for_each_trace(&mut |t| {
            got.push(t.clone());
            Ok(())
        })
        .unwrap();
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].trace_id, [1; 16]);
        assert_eq!(got[0].facets[0].tokens, [0; 5]);
        assert_eq!(got[0].session, 0);
        let t = &got[1];
        assert!(t.multi_day && t.name_is_root);
        assert_eq!(d.str(t.name), "n1");
        assert_eq!(d.str(t.session), "s1");
        assert_eq!((t.start, t.end), (100 * h + 3, 101 * h + 5));
        assert_eq!(t.facets.len(), 3);
        let f = t.facets[0];
        assert_eq!((f.rows, f.spans, f.llm_calls, f.hour), (1, 1, 1, 100));
        assert_eq!(f.tokens, [10, 2, 0, 0, 0]);
        assert!(t.facets[1].error);
        let tu = d.tuple(f.tuple);
        assert_eq!(d.str(tu[field::AGENT]), "a1");
        assert_eq!(d.str(tu[field::USER]), "u1");
        assert_eq!(d.str(tu[field::MODEL]), "m1");
        assert_eq!(d.trace(&[2; 16]).unwrap().as_ref(), Some(t));
        assert_eq!(d.trace(&[3; 16]).unwrap(), None);
        assert_eq!(parse_name(&file_name(3)), Some(3));
    }

    #[test]
    fn lookups_across_blocks() {
        let id = |i: u32| {
            let mut t = [0u8; 16];
            t[..4].copy_from_slice(&(i * 2 + 1).to_be_bytes());
            t
        };
        // Built in two passes over id ranges, as a large day is.
        let mut b = DigestBuilder::new();
        let mut blocks = Blocks::in_memory();
        for (lo, hi) in [(0, 2500), (2500, 5000)] {
            for i in lo..hi {
                let mut r = rec(0, 1, "s", 1000 + u64::from(i), "m");
                r.trace_id = id(i);
                b.add(&r);
            }
            b.take_blocks(&[], &mut blocks).unwrap();
        }
        let d = Digest::parse(b.encode(1, 9, 1, &[], &[], &blocks).unwrap()).unwrap();
        assert_eq!(d.blocks.len(), 4);
        assert_eq!(d.traces, 5000);
        for i in [0, 2047, 2048, 4095, 4096, 4999] {
            assert_eq!(d.trace(&id(i)).unwrap().unwrap().start, 1000 + u64::from(i));
        }
        let mut ask: Vec<[u8; 16]> = (0..5002).map(id).collect();
        ask.push([0; 16]);
        for i in [0u32, 2047, 2048, 4999] {
            let mut t = id(i);
            t[15] = 1;
            ask.push(t);
        }
        ask.sort_unstable();
        let mut got = Vec::new();
        d.for_each_trace_at(&[0, 1, 2047, 2048, 4999], &mut |e| {
            got.push(e.start);
            Ok(())
        })
        .unwrap();
        assert_eq!(got, vec![1000, 1001, 3047, 3048, 5999]);
        let ords = d.ordinals(&[[0; 16], id(0), id(2048), id(4999)]).unwrap();
        assert_eq!(ords, vec![None, Some(0), Some(2048), Some(4999)]);
        let has = d.has_traces(&ask).unwrap();
        let stored: HashSet<[u8; 16]> = (0..5000).map(id).collect();
        for (t, h) in ask.iter().zip(has) {
            assert_eq!(h, stored.contains(t), "{t:?}");
        }
    }

    #[test]
    fn written_in_pieces_and_looked_up_from_the_file() {
        let id = |i: u32| {
            let mut t = [0u8; 16];
            t[..4].copy_from_slice(&(i * 2 + 1).to_be_bytes());
            t
        };
        let build = |blocks: &mut Blocks| {
            let mut b = DigestBuilder::new();
            for (lo, hi) in [(0, 2500), (2500, 5000)] {
                for i in lo..hi {
                    let mut r = rec(0, 1, "s", 1000 + u64::from(i), "m");
                    r.trace_id = id(i);
                    b.add(&r);
                }
                b.take_blocks(&[id(7)], blocks).unwrap();
            }
            b
        };
        let mut mem = Blocks::in_memory();
        let whole = build(&mut mem)
            .encode(1, 9, 1, &[id(7)], &["s"], &mem)
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(file_name(1));
        let mut spilled = Blocks::beside(&p).unwrap();
        let b = build(&mut spilled);
        b.write(&p, 1, 9, 1, &[id(7)], &["s"], &spilled, &Faults::none())
            .unwrap();
        drop(spilled);
        // The same bytes as a digest put together in memory; the spill file is gone.
        assert_eq!(
            crate::files::read_durable(&p, MAGIC).unwrap().unwrap(),
            whole
        );
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        let mut ask: Vec<[u8; 16]> = (0..5002).map(id).collect();
        ask.extend([[0; 16], [0xff; 16]]);
        for i in [0u32, 2047, 2048, 4999] {
            let mut t = id(i);
            t[15] = 1;
            ask.push(t);
        }
        ask.sort_unstable();
        let d = Digest::open(&p).unwrap();
        assert_eq!(
            has_traces_at(&p, &ask).unwrap(),
            d.has_traces(&ask).unwrap()
        );
        assert_eq!(has_traces_at(&p, &[]).unwrap(), Vec::<bool>::new());
        // A torn write leaves no digest under its name.
        let q = dir.path().join(file_name(2));
        let mut spilled = Blocks::beside(&q).unwrap();
        let b = build(&mut spilled);
        let faults = Faults::fail_at(1);
        assert!(b.write(&q, 1, 9, 2, &[], &[], &spilled, &faults).is_err());
        assert!(!q.exists());
    }
}
