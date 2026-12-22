//! Day totals: the sums of a sealed day by span fields, written next to its digest, so
//! usage and session lists over a month read a few rows per day instead of every trace.
//!
//! A day's totals hold one *row* per distinct combination of span fields (the digest's
//! tuples: session, name, service, source, kind, provider, model, agent, user), UTC hour
//! and error status, summed over every trace of the day: spans, model calls, billable
//! tokens and cost, the start-time range, and the day's traces that have such spans (as
//! ordinals: positions in the digest's trace order). Every usage and session filter on
//! span fields is a filter on rows; a row whose start-time range is cut by a query's time
//! range sends the query back to the digest for that day.
//!
//! Traces are counted once per group with the ordinals: within the day by ordinal, over
//! several days by trace id for the traces the digest marks as stored on other days too
//! (kept here with their ordinals). Traces with a fragment whose span is not on the day
//! are listed too, so usage can count them again over all days.
//!
//! Totals are built from the digest (by the seal, right after the digest; for days sealed
//! before totals existed, later from their digest), so they answer exactly what the
//! digest answers.
//!
//! ```text
//! file      write_durable: "PLTOTL02", body, CRC-32
//! body      var project (zigzag), var day, var generation, var traces,
//!           length-prefixed zstd frame of: multi (var count, then var ordinal and
//!           16-byte trace id each), orphans (var count, 16-byte trace ids);
//!           length-prefixed zstd frame of: strings, tuples (9 string indexes each),
//!           rows (var count, then each row)
//! row       var tuple, var hour, byte error, var rows, var spans, var llm calls, var calls with usage, var missing prices,
//!           5 var tokens, f64 cost (LE), var min start, var max start - min start,
//!           var max end - max start (zigzag), var ordinals, delta-coded ordinals
//! ```

use std::collections::HashMap;
use std::io::Write;
use std::path::Path;

use crate::codec::{Reader, Strings, put_bytes, put_var, unzigzag, unzip, zigzag};
use crate::digest::{Digest, Tuple};
use crate::error::{Error, Result};
use crate::fault::Faults;
use crate::files::write_durable;

const MAGIC: [u8; 8] = *b"PLTOTL02";
const LEGACY: [u8; 8] = *b"PLTOTL01";
const MAX_ENTRIES: usize = 1 << 28;

/// File name of the totals of sealed generation `generation`.
pub(crate) fn file_name(generation: u64) -> String {
    format!("totals-{generation:08}.pld")
}

/// Parses a totals file name.
pub(crate) fn parse_name(name: &str) -> Option<u64> {
    let n = name.strip_prefix("totals-")?.strip_suffix(".pld")?;
    if n.is_empty() || !n.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    n.parse().ok()
}

/// The sums of a day's spans that share their span fields, UTC hour and error status.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct TotalsRow {
    /// Index into [`DayTotals::tuple`].
    pub tuple: u32,
    /// Hours since the Unix epoch of the spans' start.
    pub hour: u32,
    /// Status error.
    pub error: bool,
    /// Rows (fragments included).
    pub rows: u64,
    /// Spans (fragments not counted).
    pub spans: u64,
    /// Spans of kind `llm` (fragments not counted).
    pub llm_calls: u64,
    /// Billable spans with usage or cost.
    pub cost_calls: u64,
    /// Of those, spans with missing prices.
    pub unpriced: u64,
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
    /// Number of traces (ordinals).
    pub traces: u32,
    /// Offset and length of the delta-coded ordinals in the decoded body.
    ords: (u32, u32),
}

#[derive(Default)]
struct RowAcc {
    row: TotalsRow,
    ords: Vec<u32>,
}

/// Builds a day's totals from its digest. Memory: the rows (about 150 bytes each, plus
/// an index of 16), 4 bytes per (trace, row) pair, and the compressed answer: the rows
/// are not put together a second time to be sorted or encoded.
///
/// # Errors
///
/// When a digest block is damaged.
pub(crate) fn build(d: &Digest) -> Result<Vec<u8>> {
    let mut at: HashMap<(u32, u32, bool), u32> = HashMap::new();
    let mut rows: Vec<RowAcc> = Vec::new();
    let mut multi_ids: Vec<[u8; 16]> = d.multi_traces().to_vec();
    multi_ids.sort_unstable();
    let mut multi: Vec<(u32, [u8; 16])> = Vec::new();
    let mut orphans: Vec<[u8; 16]> = Vec::new();
    let mut ord: u32 = 0;
    d.for_each_trace(&mut |e| {
        if multi_ids.binary_search(&e.trace_id).is_ok() {
            multi.push((ord, e.trace_id));
        }
        if e.facets.iter().any(|x| x.rows > x.spans) {
            orphans.push(e.trace_id);
        }
        for x in &e.facets {
            let i = *at.entry((x.tuple, x.hour, x.error)).or_insert_with(|| {
                rows.push(RowAcc::default());
                u32::try_from(rows.len() - 1).unwrap_or(u32::MAX)
            });
            let a = &mut rows[i as usize];
            let r = &mut a.row;
            if r.rows == 0 {
                r.tuple = x.tuple;
                r.hour = x.hour;
                r.error = x.error;
                r.min_start = x.min_start;
                r.max_start = x.max_start;
            } else {
                r.min_start = r.min_start.min(x.min_start);
                r.max_start = r.max_start.max(x.max_start);
            }
            r.max_end = r.max_end.max(x.max_end);
            r.rows += u64::from(x.rows);
            r.spans += u64::from(x.spans);
            r.llm_calls += u64::from(x.llm_calls);
            r.cost_calls += u64::from(x.cost_calls);
            r.unpriced += u64::from(x.unpriced);
            r.legacy_usage |= x.legacy_usage;
            for (a, b) in r.tokens.iter_mut().zip(x.tokens) {
                *a += b;
            }
            r.cost += x.cost;
            // One trace has one facet per (tuple, hour, error): ordinals stay distinct.
            a.ords.push(ord);
        }
        ord += 1;
        Ok(())
    })?;
    drop(at);
    rows.sort_unstable_by_key(|a| (a.row.tuple, a.row.hour, a.row.error));
    let mut m = Vec::new();
    put_var(&mut m, multi.len() as u64);
    for (o, id) in &multi {
        put_var(&mut m, u64::from(*o));
        m.extend_from_slice(id);
    }
    put_var(&mut m, orphans.len() as u64);
    for id in &orphans {
        m.extend_from_slice(id);
    }
    drop((multi, orphans));
    let zm = zstd::bulk::compress(&m, 3).map_err(|e| Error::io("compressing day totals", e))?;
    drop(m);
    // The rows are encoded twice: once to count the bytes (a frame that states its size
    // is read back without growing a buffer), once into the compressor.
    let mut n = Count(0);
    encode_rows(&mut n, d, &rows).map_err(|e| Error::io("encoding day totals", e))?;
    let z = (|| {
        let mut w = zstd::stream::write::Encoder::new(Vec::new(), 3)?;
        w.include_contentsize(true)?;
        w.set_pledged_src_size(Some(n.0))?;
        encode_rows(&mut w, d, &rows)?;
        w.finish()
    })()
    .map_err(|e| Error::io("compressing day totals", e))?;
    drop(rows);
    let mut out = Vec::with_capacity(zm.len() + z.len() + 32);
    put_var(&mut out, zigzag(d.project));
    put_var(&mut out, u64::from(d.day));
    put_var(&mut out, d.generation);
    put_var(&mut out, d.traces);
    put_bytes(&mut out, &zm);
    put_bytes(&mut out, &z);
    Ok(out)
}

/// Counts the bytes written to it.
struct Count(u64);

impl Write for Count {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0 += b.len() as u64;
        Ok(b.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Writes the strings, tuples and `rows` of a day's totals (the second zstd frame).
fn encode_rows(w: &mut impl Write, d: &Digest, rows: &[RowAcc]) -> std::io::Result<()> {
    let mut b = Vec::with_capacity(4 << 10);
    let flush = |b: &mut Vec<u8>, w: &mut dyn Write, force: bool| -> std::io::Result<()> {
        if force || b.len() >= 4 << 10 {
            w.write_all(b)?;
            b.clear();
        }
        Ok(())
    };
    put_var(&mut b, d.string_count() as u64);
    for i in 0..d.string_count() {
        put_bytes(&mut b, d.str(u32::try_from(i).unwrap_or(0)).as_bytes());
        flush(&mut b, w, false)?;
    }
    put_var(&mut b, d.tuple_count() as u64);
    for i in 0..d.tuple_count() {
        for x in d.tuple(u32::try_from(i).unwrap_or(0)) {
            put_var(&mut b, u64::from(x));
        }
        flush(&mut b, w, false)?;
    }
    put_var(&mut b, rows.len() as u64);
    for a in rows {
        let r = &a.row;
        put_var(&mut b, u64::from(r.tuple));
        put_var(&mut b, u64::from(r.hour));
        // Bit 1 distinguishes price coverage counts from legacy rows.
        // Bit 2 keeps legacy coverage when regenerating totals from an old digest.
        b.push(2 | u8::from(r.error) | (u8::from(r.legacy_usage) << 2));
        put_var(&mut b, r.rows);
        put_var(&mut b, r.spans);
        put_var(&mut b, r.llm_calls);
        put_var(&mut b, r.cost_calls);
        put_var(&mut b, r.unpriced);
        for x in r.tokens {
            put_var(&mut b, x);
        }
        b.extend_from_slice(&r.cost.to_le_bytes());
        put_var(&mut b, r.min_start);
        put_var(&mut b, r.max_start.wrapping_sub(r.min_start));
        put_var(
            &mut b,
            zigzag(
                r.max_end
                    .cast_signed()
                    .wrapping_sub(r.max_start.cast_signed()),
            ),
        );
        put_var(&mut b, a.ords.len() as u64);
        let mut prev = 0u32;
        for &o in &a.ords {
            put_var(&mut b, u64::from(o - prev));
            prev = o;
            flush(&mut b, w, false)?;
        }
        flush(&mut b, w, false)?;
    }
    flush(&mut b, w, true)
}

/// Writes a totals file (temporary name, sync, rename).
pub(crate) fn write(path: &Path, body: &[u8], faults: &Faults) -> Result<()> {
    write_durable(path, MAGIC, body, faults, "totals")
}

/// A day's totals read from their file.
#[derive(Debug)]
pub struct DayTotals {
    /// Project id.
    pub project: i64,
    /// Day (days since the Unix epoch, UTC).
    pub day: u32,
    /// Generation of the sealed file (and digest) they describe.
    pub generation: u64,
    /// Number of traces of the day.
    pub traces: u64,
    strings: Strings,
    tuples: Vec<Tuple>,
    /// (ordinal, trace id) of traces that may also be stored on other days, by ordinal.
    multi: Vec<(u32, [u8; 16])>,
    orphans: Vec<[u8; 16]>,
    /// The decoded body. The rows stay encoded in it and are decoded as they are walked
    /// (a decoded row is 120 bytes, and a day at 10M spans a month has tens of thousands).
    raw: Vec<u8>,
    /// Number of rows, and where the first one starts in `raw`.
    nrows: usize,
    rows_at: usize,
    /// Earliest and latest start over all rows.
    starts: (u64, u64),
}

/// Decodes the next row. `raw_len` is the length of the whole decoded body, which the
/// ordinals' offset counts from; the ordinals are read past, not checked.
fn read_row(h: &mut Reader<'_>, raw_len: usize) -> Result<TotalsRow> {
    let tuple = h.u32()?;
    let hour = h.u32()?;
    let status = h.byte()?;
    let error = status & 1 != 0;
    let rows = h.var()?;
    let spans = h.var()?;
    let llm_calls = h.var()?;
    let cost_calls = if status & 2 == 0 { 0 } else { h.var()? };
    let unpriced = if status & 2 == 0 { 0 } else { h.var()? };
    let mut tokens = [0u64; 5];
    for x in &mut tokens {
        *x = h.var()?;
    }
    let cost = f64::from_le_bytes(h.array()?);
    let min_start = h.var()?;
    let max_start = min_start.wrapping_add(h.var()?);
    let max_end = max_start
        .cast_signed()
        .wrapping_add(unzigzag(h.var()?))
        .cast_unsigned();
    let traces = h.u32()?;
    let off = raw_len - h.remaining();
    h.skip_vars(traces as usize)?;
    let len = raw_len - h.remaining() - off;
    let small =
        |x: usize| u32::try_from(x).map_err(|_| Error::Corrupt("day totals: offset".to_owned()));
    Ok(TotalsRow {
        tuple,
        hour,
        error,
        rows,
        spans,
        llm_calls,
        cost_calls,
        unpriced,
        legacy_usage: status & 4 != 0
            || (status & 2 == 0 && (cost != 0.0 || tokens.iter().any(|&n| n != 0))),
        tokens,
        cost,
        min_start,
        max_start,
        max_end,
        traces,
        ords: (small(off)?, small(len)?),
    })
}

impl DayTotals {
    /// Reads a totals file.
    ///
    /// # Errors
    ///
    /// When it cannot be read or does not check out.
    pub(crate) fn open(path: &Path) -> Result<Self> {
        let body = crate::files::read_versions(path, &[MAGIC, LEGACY])?
            .ok_or_else(|| Error::Corrupt(format!("{} vanished", path.display())))?;
        Self::parse(&body, false).map_err(|e| match e {
            Error::Corrupt(m) => Error::Corrupt(format!("{}: {m}", path.display())),
            e => e,
        })
    }

    /// Reads only the traces stored on other days too and the orphans of a totals file
    /// (no strings, tuples or rows).
    ///
    /// # Errors
    ///
    /// When it cannot be read or does not check out.
    pub(crate) fn open_multi(path: &Path) -> Result<Self> {
        let body = crate::files::read_versions(path, &[MAGIC, LEGACY])?
            .ok_or_else(|| Error::Corrupt(format!("{} vanished", path.display())))?;
        Self::parse(&body, true).map_err(|e| match e {
            Error::Corrupt(m) => Error::Corrupt(format!("{}: {m}", path.display())),
            e => e,
        })
    }

    #[allow(
        clippy::too_many_lines,
        clippy::many_single_char_names,
        reason = "one pass over the format, short reader names"
    )]
    fn parse(body: &[u8], multi_only: bool) -> Result<Self> {
        let bad = |w: &str| Error::Corrupt(format!("day totals: {w}"));
        let mut r = Reader::new(body, "day totals");
        let project = unzigzag(r.var()?);
        let day = u32::try_from(r.var()?).map_err(|_| bad("day"))?;
        let generation = r.var()?;
        let traces = r.var()?;
        let zm = r.bytes()?;
        let z = r.bytes()?;
        if !r.is_empty() {
            return Err(bad("trailing bytes"));
        }
        let ntraces = usize::try_from(traces).unwrap_or(usize::MAX);
        let mraw = unzip(zm).map_err(|e| bad(&e.to_string()))?;
        let mut h = Reader::new(&mraw, "day totals");
        let nm = h.len(MAX_ENTRIES)?;
        let mut multi = Vec::with_capacity(nm);
        for _ in 0..nm {
            let o = u32::try_from(h.len(ntraces.saturating_sub(1))?).map_err(|_| bad("ordinal"))?;
            multi.push((o, h.array::<16>()?));
        }
        if !multi.is_sorted_by_key(|x| x.0) {
            return Err(bad("multi-day traces out of order"));
        }
        let no = h.len(MAX_ENTRIES)?;
        let mut orphans = Vec::with_capacity(no);
        for _ in 0..no {
            orphans.push(h.array::<16>()?);
        }
        if !h.is_empty() {
            return Err(bad("trailing bytes"));
        }
        if multi_only {
            return Ok(Self {
                project,
                day,
                generation,
                traces,
                strings: Strings::default(),
                tuples: Vec::new(),
                multi,
                orphans,
                raw: Vec::new(),
                nrows: 0,
                rows_at: 0,
                starts: (u64::MAX, 0),
            });
        }
        let raw = unzip(z).map_err(|e| bad(&e.to_string()))?;
        let mut h = Reader::new(&raw, "day totals");
        let ns = h.len(MAX_ENTRIES)?;
        if ns == 0 {
            return Err(bad("no strings"));
        }
        let strings = Strings::read(&mut h, ns)?;
        let nt = h.len(MAX_ENTRIES)?;
        let mut tuples = Vec::with_capacity(nt);
        for _ in 0..nt {
            let mut t = [0u32; 9];
            for x in &mut t {
                *x = u32::try_from(h.len(ns - 1)?).unwrap_or(0);
            }
            tuples.push(t);
        }
        let nrows = h.len(MAX_ENTRIES)?;
        let rows_at = raw.len() - h.remaining();
        let mut starts = (u64::MAX, 0);
        for _ in 0..nrows {
            let x = read_row(&mut h, raw.len())?;
            if x.tuple as usize >= nt {
                return Err(bad("tuple"));
            }
            let (off, len) = (x.ords.0 as usize, x.ords.1 as usize);
            let mut ords = Reader::new(&raw[off..off + len], "day totals");
            let mut o = 0u64;
            for i in 0..x.traces {
                let d = ords.var()?;
                if i > 0 && d == 0 {
                    return Err(bad("ordinals repeat"));
                }
                o = o.saturating_add(d);
            }
            if x.traces > 0 && o >= traces {
                return Err(bad("ordinal out of range"));
            }
            starts = (starts.0.min(x.min_start), starts.1.max(x.max_start));
        }
        if !h.is_empty() {
            return Err(bad("trailing bytes"));
        }
        Ok(Self {
            project,
            day,
            generation,
            traces,
            strings,
            tuples,
            multi,
            orphans,
            raw,
            nrows,
            rows_at,
            starts,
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

    /// The rows, by tuple, hour and error status.
    pub fn rows(&self) -> impl Iterator<Item = TotalsRow> + '_ {
        let mut h = Reader::new(self.raw.get(self.rows_at..).unwrap_or(&[]), "day totals");
        // Checked when the file was read, so no row fails here.
        (0..self.nrows).map_while(move |_| read_row(&mut h, self.raw.len()).ok())
    }

    /// Whether every row's spans start in `[from, to)`.
    #[must_use]
    pub fn inside(&self, from: u64, to: u64) -> bool {
        self.starts.0 >= from && self.starts.1 < to
    }

    /// Traces of this day that may also be stored on other days, with their ordinals,
    /// by ordinal.
    #[must_use]
    pub fn multi(&self) -> &[(u32, [u8; 16])] {
        &self.multi
    }

    /// The trace id of an ordinal of [`Self::multi`].
    #[must_use]
    pub fn multi_id(&self, ord: u32) -> Option<[u8; 16]> {
        self.multi
            .binary_search_by_key(&ord, |x| x.0)
            .ok()
            .map(|i| self.multi[i].1)
    }

    /// Traces with a fragment whose span is not stored on this day.
    #[must_use]
    pub fn orphans(&self) -> &[[u8; 16]] {
        &self.orphans
    }

    /// Hands over the ordinals of a row's traces, ascending.
    pub fn ordinals(&self, row: &TotalsRow, each: &mut dyn FnMut(u32)) {
        let (off, len) = (row.ords.0 as usize, row.ords.1 as usize);
        let Some(bytes) = self.raw.get(off..off + len) else {
            return;
        };
        let mut rd = Reader::new(bytes, "day totals");
        let mut ord = 0u32;
        for _ in 0..row.traces {
            // Checked when the file was read.
            let Ok(delta) = rd.var() else { return };
            ord = ord.wrapping_add(u32::try_from(delta).unwrap_or(0));
            each(ord);
        }
    }

    /// Bytes held.
    #[must_use]
    pub fn heap_bytes(&self) -> usize {
        self.raw.capacity()
            + self.strings.heap_bytes()
            + self.tuples.capacity() * size_of::<Tuple>()
            + self.multi.capacity() * 20
            + self.orphans.capacity() * 16
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::digest::{self, Blocks, DigestBuilder};
    use crate::record::{FLAG_FRAGMENT, SpanRecord};

    const H: u64 = 3_600_000_000_000;

    #[test]
    fn legacy_totals_do_not_claim_full_price_coverage() {
        let mut bytes = vec![0, 0, 0, 1, 1, 1]; // pre-coverage row
        bytes.extend([3, 0, 0, 0, 0]);
        bytes.extend(0.5_f64.to_le_bytes());
        bytes.extend([10, 0, 0, 0]);
        let mut reader = Reader::new(&bytes, "legacy totals");
        let row = read_row(&mut reader, bytes.len()).unwrap();
        assert!(row.legacy_usage);
        assert_eq!(row.cost.to_bits(), 0.5_f64.to_bits());
        assert_eq!(
            (row.cost_calls, row.unpriced, reader.remaining()),
            (0, 0, 0)
        );
    }

    fn rec(t: u8, s: u8, session: &str, start: u64, model: &str) -> SpanRecord {
        SpanRecord {
            trace_id: [t; 16],
            span_id: [s; 8],
            session: session.into(),
            name: "call".into(),
            kind: "llm".into(),
            model: model.into(),
            start,
            end: start + 5,
            tokens: [10, 2, 0, 0, 0],
            cost: 0.5,
            ..SpanRecord::default()
        }
    }

    #[test]
    #[allow(clippy::many_single_char_names, reason = "short test names")]
    fn totals_sum_the_digest() {
        let mut b = DigestBuilder::new();
        b.add(&rec(1, 1, "s1", 100 * H + 7, "m1"));
        b.add(&rec(1, 2, "s1", 100 * H + 9, "m1"));
        b.add(&rec(2, 1, "s1", 100 * H + 3, "m1"));
        b.add(&rec(3, 1, "s2", 101 * H, "m2"));
        let mut f = rec(4, 1, "s2", 101 * H + 1, "m2");
        f.flags = FLAG_FRAGMENT;
        b.add(&f);
        let mut blocks = Blocks::in_memory();
        b.take_blocks(&[[3; 16]], &mut blocks).unwrap();
        let body = b
            .encode(7, 20_000, 3, &[[3; 16]], &["s2"], &blocks)
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(digest::file_name(3));
        digest::write(&p, &body, &Faults::none()).unwrap();
        let d = Digest::open(&p).unwrap();
        let body = build(&d).unwrap();
        let m = DayTotals::parse(&body, true).unwrap();
        assert_eq!(m.multi(), &[(2, [3; 16])]);
        assert_eq!(m.orphans(), &[[4; 16]]);
        assert_eq!(m.rows().count(), 0);
        let t = DayTotals::parse(&body, false).unwrap();
        assert_eq!(
            (t.project, t.day, t.generation, t.traces),
            (7, 20_000, 3, 4)
        );
        assert_eq!(t.multi(), &[(2, [3; 16])]);
        assert_eq!(t.multi_id(2), Some([3; 16]));
        assert_eq!(t.multi_id(1), None);
        assert_eq!(t.orphans(), &[[4; 16]]);
        let rows: Vec<TotalsRow> = t.rows().collect();
        assert_eq!(rows.len(), 2);
        assert!(t.inside(100 * H + 3, 101 * H + 2));
        assert!(!t.inside(100 * H + 4, 101 * H + 2));
        assert!(!t.inside(100 * H + 3, 101 * H + 1));
        let r = rows[0];
        assert_eq!(t.str(t.tuple(r.tuple)[digest::field::MODEL]), "m1");
        assert_eq!((r.rows, r.spans, r.llm_calls, r.traces), (3, 3, 3, 2));
        assert_eq!(r.tokens, [30, 6, 0, 0, 0]);
        assert_eq!(
            (r.min_start, r.max_start, r.max_end),
            (100 * H + 3, 100 * H + 9, 100 * H + 14)
        );
        let mut ords = Vec::new();
        t.ordinals(&r, &mut |o| ords.push(o));
        assert_eq!(ords, vec![0, 1]);
        let r = rows[1];
        assert_eq!((r.rows, r.spans, r.traces), (2, 1, 2));
        let mut ords = Vec::new();
        t.ordinals(&r, &mut |o| ords.push(o));
        assert_eq!(ords, vec![2, 3]);
        assert_eq!(parse_name(&file_name(3)), Some(3));
        assert!(DayTotals::parse(b"\x02\x01", false).is_err());
    }

    /// A body whose rows section is cut short gives an error, and one with any byte of
    /// that section changed gives an error or rows that can be walked, never a panic.
    /// (A damaged file fails its checksum before this; this covers a bad writer.)
    #[test]
    fn damaged_rows_give_errors_not_panics() {
        let mut b = DigestBuilder::new();
        b.add(&rec(1, 1, "s1", 100 * H + 7, "m1"));
        b.add(&rec(1, 2, "s1", 100 * H + 9, "m1"));
        b.add(&rec(2, 1, "s1", 100 * H + 3, "m1"));
        b.add(&rec(3, 1, "s2", 101 * H, "m2"));
        let mut blocks = Blocks::in_memory();
        b.take_blocks(&[[3; 16]], &mut blocks).unwrap();
        let body = b
            .encode(7, 20_000, 3, &[[3; 16]], &["s2"], &blocks)
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(digest::file_name(3));
        digest::write(&p, &body, &Faults::none()).unwrap();
        let body = build(&Digest::open(&p).unwrap()).unwrap();
        let mut r = Reader::new(&body, "test");
        let head: Vec<u64> = (0..4).map(|_| r.var().unwrap()).collect();
        let zm = r.bytes().unwrap().to_vec();
        let raw = unzip(r.bytes().unwrap()).unwrap();
        let with_raw = |raw: &[u8]| {
            let mut out = Vec::new();
            for &v in &head {
                put_var(&mut out, v);
            }
            put_bytes(&mut out, &zm);
            put_bytes(&mut out, &zstd::bulk::compress(raw, 3).unwrap());
            out
        };
        assert!(DayTotals::parse(&with_raw(&raw), false).is_ok());
        for n in 0..raw.len() {
            assert!(
                DayTotals::parse(&with_raw(&raw[..n]), false).is_err(),
                "cut at {n}"
            );
        }
        for i in 0..raw.len() {
            for v in [0, 1, 0x7f, 0x80, 0xff, raw[i] ^ 1] {
                let mut bad = raw.clone();
                bad[i] = v;
                if let Ok(t) = DayTotals::parse(&with_raw(&bad), false) {
                    for row in t.rows() {
                        let _ = t.str(t.tuple(row.tuple)[digest::field::MODEL]);
                        t.ordinals(&row, &mut |_| {});
                    }
                }
            }
        }
    }
}
