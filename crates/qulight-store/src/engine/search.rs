//! Text search of one day: which of some traces have a span whose content holds a text.
//!
//! A sealed file with a text index (see [`crate::textidx`]) is read only where the index
//! says the text may be: row groups that refer to a block that may hold it, and of their
//! rows only the items in such blocks. A word search uses the word index; a sealed file
//! without one (sealed before it existed) uses the text index with the longest word.
//! Part files, the write buffer and sealed files without an index are read whole, as
//! before.
//!
//! A search can stop between row groups and go on later from a [`DayScanPos`]: a day's
//! files are read in their ordinal order, and files added later (flushes) come after the
//! ones read. When the files before the position changed (a seal replaced them), the day
//! is read again from its start; reading a row twice finds the same traces.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use super::{Engine, Resolver, chunk_ords};
use crate::error::{Error, Result};
use crate::filter::{KeyFilter, trace_key};
use crate::rows::Row;
use crate::segment::{ITEM_CHUNKED, Kind, Segment, block_items};
use crate::textidx::{self, TextMatch};

type Items = HashMap<u32, (u8, Vec<u8>)>;
type Dicts = HashMap<u32, Arc<zstd::dict::DecoderDictionary<'static>>>;
type Snapshot = (Vec<Arc<Segment>>, Vec<Row>, Items, Dicts);

/// Most wanted traces for which [`Engine::search_day`] asks the trace filters of files
/// and row groups before reading them.
const FEW_TRACES: usize = 1024;

/// What [`Engine::search_day`] found and read.
#[derive(Debug, Default, Clone)]
pub struct DaySearch {
    /// Traces with a span whose content holds the text.
    pub hits: HashSet<[u8; 16]>,
    /// Row groups read.
    pub groups_read: u64,
    /// Row groups the text index ruled out.
    pub groups_skipped: u64,
    /// Where the search stopped when `stop` said so: the rows after it are not read yet.
    /// `None` when the whole day was read.
    pub stopped: Option<DayScanPos>,
}

/// A place between two row groups of a day's files, where [`Engine::search_day_from`]
/// stopped and can go on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DayScanPos {
    /// Sort key of the file read: first and end item ordinal, kind, sequence number.
    file: FileKey,
    /// Next row group of that file to read.
    group: u32,
    /// Hash of the files before it, so a changed list of files is noticed.
    before: u64,
}

type FileKey = (u32, u32, u8, u64);

/// What a day search looks for, for the indexes to rule out row groups and blocks. The
/// search's own test (`hit`) must not accept an item the needle rules out.
#[derive(Debug, Clone, Copy)]
pub enum Needle<'a> {
    /// The text as stored content spells it (JSON-escaped; ASCII case does not matter):
    /// an item without it is ruled out.
    Text(&'a [u8]),
    /// Words ([`crate::words::query_words`]): an item without every one of them whole is
    /// ruled out.
    Words(&'a [Vec<u8>]),
}

/// A needle made ready for the indexes of a day's files.
enum Probe<'a> {
    Text {
        text: &'a [u8],
    },
    Words {
        probe: textidx::WordProbe,
        /// The longest word, for files without a word index.
        longest: &'a [u8],
    },
}

impl<'a> Probe<'a> {
    fn new(needle: Needle<'a>) -> Self {
        match needle {
            Needle::Text(text) => Self::Text { text },
            Needle::Words(words) => {
                let longest = words
                    .iter()
                    .max_by_key(|w| w.len())
                    .map_or(&[][..], Vec::as_slice);
                Self::Words {
                    probe: textidx::WordProbe::new(words),
                    longest,
                }
            }
        }
    }

    /// What the indexes of sealed file `f` say; `None` when every group has to be read.
    fn text_match(&self, f: &Segment) -> Option<TextMatch> {
        if f.summary.kind != Kind::Sealed {
            return None;
        }
        let dir = f.path.parent()?;
        let substring =
            |text: &[u8]| textidx::search(&dir.join(textidx::file_name(f.summary.seq)), text);
        match self {
            Self::Text { text } => substring(text),
            Self::Words { probe, longest } => {
                textidx::search_words(&dir.join(textidx::word_file_name(f.summary.seq)), probe)
                    .or_else(|| substring(longest))
            }
        }
    }
}

impl DayScanPos {
    /// Bytes for a cursor (29 bytes).
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut b = Vec::with_capacity(29);
        b.extend_from_slice(&self.file.0.to_le_bytes());
        b.extend_from_slice(&self.file.1.to_le_bytes());
        b.push(self.file.2);
        b.extend_from_slice(&self.file.3.to_le_bytes());
        b.extend_from_slice(&self.group.to_le_bytes());
        b.extend_from_slice(&self.before.to_le_bytes());
        b
    }

    /// Parses [`Self::to_bytes`].
    #[must_use]
    pub fn from_bytes(b: &[u8]) -> Option<Self> {
        if b.len() != 29 {
            return None;
        }
        let u32_at = |i: usize| {
            b.get(i..i + 4)
                .and_then(|x| x.try_into().ok())
                .map(u32::from_le_bytes)
        };
        let u64_at = |i: usize| {
            b.get(i..i + 8)
                .and_then(|x| x.try_into().ok())
                .map(u64::from_le_bytes)
        };
        Some(Self {
            file: (u32_at(0)?, u32_at(4)?, b[8], u64_at(9)?),
            group: u32_at(17)?,
            before: u64_at(21)?,
        })
    }
}

fn file_key(f: &Segment) -> FileKey {
    let s = &f.summary;
    (s.first_ord, s.end_ord(), s.kind.code(), s.seq)
}

/// FNV-1a over the kind and sequence number of `files`.
fn files_hash(files: &[Arc<Segment>]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for f in files {
        let s = &f.summary;
        for b in std::iter::once(s.kind.code()).chain(s.seq.to_le_bytes()) {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
    }
    h
}

/// Whether a block or item contains the given bytes, ignoring ASCII case.
/// Start with a less frequent byte to skip stretches of unrelated text.
#[must_use]
pub fn contains_ci(raw: &[u8], text: &[u8]) -> bool {
    if text.is_empty() {
        return true;
    }
    if raw.len() < text.len() {
        return false;
    }
    let (at, &b) = text
        .iter()
        .enumerate()
        .min_by_key(|(_, b)| match b.to_ascii_lowercase() {
            b'q' | b'x' | b'z' | b'j' | b'k' => 0,
            b'e' | b't' | b'a' | b'o' | b'i' | b'n' | b' ' | b'"' => 2,
            _ => 1,
        })
        .unwrap_or((0, &0));
    let starts = raw.len() - text.len() + 1;
    memchr::memchr2_iter(
        b.to_ascii_lowercase(),
        b.to_ascii_uppercase(),
        &raw[at..at + starts],
    )
    .any(|i| raw[i..i + text.len()].eq_ignore_ascii_case(text))
}

impl Engine {
    /// Search a fully sealed local day in content order. Returns the exact
    /// set of matching trace IDs, or `None` to use the paged search instead.
    /// For frequent matches the newest traces are usually enough for a page.
    /// Limit speculative work and memory by switching back early in that case.
    ///
    /// # Errors
    ///
    /// On storage errors or cancellation.
    pub fn sparse_hits(
        &self,
        project: i64,
        day: u32,
        needle: Needle<'_>,
        stop: &dyn Fn() -> bool,
    ) -> Result<Option<HashSet<[u8; 16]>>> {
        let (f, dict) = {
            let st = self.read_state()?;
            let Some(p) = st.projects.get(&project) else {
                return Ok(None);
            };
            let Some(d) = p.days.get(&day) else {
                return Ok(None);
            };
            let [f] = d.files.as_slice() else {
                return Ok(None);
            };
            if d.buf.is_some() || f.summary.kind != Kind::Sealed || f.remote_key().is_some() {
                return Ok(None);
            }
            let dict = p.dicts.get(&f.summary.dict).map(|d| Arc::clone(&d.dec));
            (Arc::clone(f), dict)
        };
        if let Needle::Text(text) = needle
            && let Ok(three) = <[u8; 3]>::try_from(text)
        {
            return three_byte_hits(&f, dict.as_deref(), three, stop);
        }
        let Some(tm) = Probe::new(needle).text_match(&f) else {
            return Ok(None);
        };
        let idx = f.index()?;
        if tm.blocks.len() != idx.blocks.len() || tm.groups.len() != idx.groups.len() {
            return Ok(None);
        }
        if !tm.groups.contains(&true) {
            return Ok(Some(HashSet::new()));
        }
        let Needle::Text(text) = needle else {
            return Ok(None);
        };
        if tm.crosses || text.is_empty() {
            return Ok(None);
        }
        let mut items = HashSet::new();
        for (b, may) in idx.blocks.iter().zip(&tm.blocks) {
            if !may {
                continue;
            }
            crate::cancel::check()?;
            if stop() {
                return Ok(None);
            }
            let raw = f.block(b, dict.as_deref())?;
            // A raw hit can be in the metadata or across adjacent items.
            if !contains_ci(&raw, text) {
                continue;
            }
            for (i, (kind, body)) in block_items(&raw)?.into_iter().enumerate() {
                if kind != ITEM_CHUNKED && contains_ci(body, text) {
                    let ord = u32::try_from(i)
                        .ok()
                        .and_then(|i| b.first.checked_add(i))
                        .ok_or_else(|| Error::Corrupt("item ordinal".into()))?;
                    items.insert(ord);
                    if items.len() > 64 {
                        return Ok(None);
                    }
                }
            }
        }
        if !items.is_empty() {
            // A chunk can also be an ordinary item. Include every manifest
            // referring to a matching ordinal, whatever kind it was stored as.
            if !include_manifests(&f, &idx, dict.as_deref(), &tm, &mut items, stop)? {
                return Ok(None);
            }
        }
        let groups = idx
            .groups
            .iter()
            .zip(tm.groups)
            .filter_map(|(g, may)| may.then_some(g));
        matching_traces(&f, groups, &items, stop)
    }

    /// The traces among `want` with a span on `day` (days since the Unix epoch, UTC) that
    /// has a content item `hit` accepts. The indexes rule out blocks by `needle` (the
    /// text index those that miss a byte sequence, the word index
    /// those that miss a word), so `hit` must not accept an item `needle` rules out.
    ///
    /// Memory: one row group of rows and the items they refer to in blocks that may
    /// hold the text, plus the trace ids found.
    ///
    /// # Errors
    ///
    /// On I/O errors and damaged files.
    pub fn search_day(
        &self,
        project: i64,
        day: u32,
        want: &HashSet<[u8; 16]>,
        needle: Needle<'_>,
        hit: &dyn Fn(&[u8]) -> bool,
    ) -> Result<DaySearch> {
        self.search_day_from(project, day, Some(want), needle, hit, None, &|| false)
    }

    /// [`Self::search_day`] from `from` (where an earlier search of the day stopped) that
    /// stops between two row groups once `stop` says so and returns where (see
    /// [`DaySearch::stopped`]); it reads at least one row group first, so each call gets
    /// further. The rows not written to files yet are read last, at the end of the day.
    /// A trace found before the stop may be found again after it, if it was not taken out
    /// of `want`. With `want` `None` every trace of the day is wanted (no list of them is
    /// needed first).
    ///
    /// # Errors
    ///
    /// On I/O errors and damaged files.
    #[allow(clippy::too_many_arguments, reason = "the search and where it goes on")]
    pub fn search_day_from(
        &self,
        project: i64,
        day: u32,
        want: Option<&HashSet<[u8; 16]>>,
        needle: Needle<'_>,
        hit: &dyn Fn(&[u8]) -> bool,
        from: Option<&DayScanPos>,
        stop: &dyn Fn() -> bool,
    ) -> Result<DaySearch> {
        let Some((files, mem_rows, mem_items, dicts)) = self.search_snapshot(project, day, want)?
        else {
            return Ok(DaySearch::default());
        };
        let probe = Probe::new(needle);
        let mut out = DaySearch::default();
        let mut res = Resolver::new(&files, &dicts);
        let none: Items = HashMap::new();
        // A few wanted traces: files and row groups whose trace filter has none of them
        // are not read (cheap to ask for a few; a large set is read as it comes).
        let few = want.is_some_and(|w| w.len() <= FEW_TRACES);
        let has_one =
            |fl: &KeyFilter| want.is_none_or(|w| w.iter().any(|t| fl.may_contain(trace_key(t))));
        let wanted = |t: &[u8; 16]| want.is_none_or(|w| w.contains(t));
        // Where to start: the place `from` names, when the files before it are the same.
        let (first_file, first_group) = from
            .and_then(|p| {
                let i = files.iter().position(|f| file_key(f) == p.file)?;
                (files_hash(&files[..i]) == p.before).then_some((i, p.group as usize))
            })
            .unwrap_or((0, 0));
        let mut read_one = false;
        for (fi, f) in files.iter().enumerate().skip(first_file) {
            if few && !has_one(f.traces()) {
                continue;
            }
            let idx = f.index()?;
            let tm = probe.text_match(f).filter(|m| {
                m.blocks.len() == idx.blocks.len() && m.groups.len() == idx.groups.len()
            });
            let (first, end) = (f.summary.first_ord, f.summary.end_ord());
            // Whether an item may hold the text: items of other files are read.
            let may = |o: u32| {
                let Some(m) = &tm else { return true };
                if o < first || o >= end {
                    return true;
                }
                let b = idx.blocks.partition_point(|b| b.first <= o);
                b == 0 || m.item_may(o, b - 1)
            };
            let skip = if fi == first_file { first_group } else { 0 };
            for (gi, g) in idx.groups.iter().enumerate().skip(skip) {
                crate::cancel::check()?;
                if read_one && stop() {
                    out.stopped = Some(DayScanPos {
                        file: file_key(f),
                        group: u32::try_from(gi).unwrap_or(u32::MAX),
                        before: files_hash(&files[..fi]),
                    });
                    return Ok(out);
                }
                if tm.as_ref().is_some_and(|m| !m.groups[gi]) {
                    out.groups_skipped += 1;
                    continue;
                }
                if few && !has_one(&g.traces) {
                    continue;
                }
                out.groups_read += 1;
                read_one = true;
                let found = &out.hits;
                let rows: Vec<Row> = f
                    .group(g, &|t, _| wanted(t) && !found.contains(t))?
                    .into_iter()
                    .filter_map(|mut r| {
                        r.refs.retain(|o| may(*o));
                        (!r.refs.is_empty()).then_some(r)
                    })
                    .collect();
                check_rows(&mut res, &rows, &none, hit, &mut out.hits)?;
            }
        }
        check_rows(&mut res, &mem_rows, &mem_items, hit, &mut out.hits)?;
        Ok(out)
    }

    /// The day's files, its rows in the write buffer of traces in `want` (all with `None`)
    /// with their items, and the project's dictionaries; `None` when the day has no data.
    fn search_snapshot(
        &self,
        project: i64,
        day: u32,
        want: Option<&HashSet<[u8; 16]>>,
    ) -> Result<Option<Snapshot>> {
        let st = self.read_state()?;
        let Some(p) = st.projects.get(&project) else {
            return Ok(None);
        };
        let Some(d) = p.days.get(&day) else {
            return Ok(None);
        };
        let dicts: HashMap<u32, Arc<zstd::dict::DecoderDictionary<'static>>> = p
            .dicts
            .iter()
            .map(|(k, d)| (*k, Arc::clone(&d.dec)))
            .collect();
        let mut rows: Vec<Row> = Vec::new();
        let mut items: Items = HashMap::new();
        if let Some(b) = &d.buf {
            rows = b
                .rows
                .iter()
                .filter(|r| want.is_none_or(|w| w.contains(&r.rec.trace_id)))
                .cloned()
                .collect();
            let mut need: Vec<u32> = rows.iter().flat_map(|r| r.refs.iter().copied()).collect();
            while let Some(o) = need.pop() {
                if o < b.first_ord || items.contains_key(&o) {
                    continue;
                }
                if let Some(it) = b.items.get((o - b.first_ord) as usize) {
                    if it.0 == ITEM_CHUNKED {
                        need.extend(chunk_ords(&it.1)?);
                    }
                    items.insert(o, it.clone());
                }
            }
        }
        Ok(Some((d.files.clone(), rows, items, dicts)))
    }
}

/// A four-byte index cannot narrow down a three-byte query. Read the day
/// once in storage order so shared items need only one search. A manifest
/// follows its chunks. For each item keep which of the two possible splits
/// match at its start (low bits) and end (high bits).
fn three_byte_hits(
    file: &Segment,
    dict: Option<&zstd::dict::DecoderDictionary<'static>>,
    text: [u8; 3],
    stop: &dyn Fn() -> bool,
) -> Result<Option<HashSet<[u8; 16]>>> {
    let count = file.summary.items as usize;
    if count > 1 << 20 {
        return Ok(None);
    }
    let idx = file.index()?;
    let first = file.summary.first_ord;
    let mut edges: Vec<u8> = Vec::with_capacity(count);
    let mut wanted = HashSet::new();
    for block in &idx.blocks {
        crate::cancel::check()?;
        if stop() {
            return Ok(None);
        }
        let raw = file.block(block, dict)?;
        for (kind, body) in block_items(&raw)? {
            if edges.len() >= count {
                return Ok(None);
            }
            let ord = first
                .checked_add(u32::try_from(edges.len()).unwrap_or(u32::MAX))
                .ok_or_else(|| Error::Corrupt("item ordinal".into()))?;
            let mut edge = 0;
            let found = if kind == ITEM_CHUNKED {
                let mut prev = 0;
                let mut matched = false;
                for chunk in chunk_ords(body)? {
                    let Some(&next) = chunk.checked_sub(first).and_then(|i| edges.get(i as usize))
                    else {
                        return Ok(None);
                    };
                    matched |= wanted.contains(&chunk) || prev & next != 0;
                    prev = next >> 2;
                }
                matched
            } else {
                for cut in 1..=2 {
                    if body
                        .get(..3 - cut)
                        .is_some_and(|p| p.eq_ignore_ascii_case(&text[cut..]))
                    {
                        edge |= 1 << (cut - 1);
                    }
                    if body.len() >= cut
                        && body[body.len() - cut..].eq_ignore_ascii_case(&text[..cut])
                    {
                        edge |= 4 << (cut - 1);
                    }
                }
                contains_ci(body, &text)
            };
            edges.push(edge);
            if found {
                wanted.insert(ord);
                if wanted.len() > FEW_TRACES {
                    return Ok(None);
                }
            }
        }
    }
    if edges.len() != count {
        return Ok(None);
    }
    matching_traces(file, idx.groups.iter(), &wanted, stop)
}

fn matching_traces<'a>(
    file: &Segment,
    groups: impl Iterator<Item = &'a crate::segment::GroupRef>,
    wanted: &HashSet<u32>,
    stop: &dyn Fn() -> bool,
) -> Result<Option<HashSet<[u8; 16]>>> {
    let mut hits = HashSet::new();
    if !wanted.is_empty() {
        for g in groups {
            crate::cancel::check()?;
            if stop() {
                return Ok(None);
            }
            file.content_hits(g, wanted, &mut hits)?;
            if hits.len() > FEW_TRACES {
                return Ok(None);
            }
        }
    }
    Ok(Some(hits))
}

/// Read each block with candidate manifests at most once. Boundary matches
/// always take the ordinary search path, where whole bodies are reassembled.
fn include_manifests(
    file: &Segment,
    idx: &crate::segment::Index,
    dict: Option<&zstd::dict::DecoderDictionary<'static>>,
    tm: &TextMatch,
    items: &mut HashSet<u32>,
    stop: &dyn Fn() -> bool,
) -> Result<bool> {
    let mut pending = tm.lists.iter().filter(|x| x.1).map(|x| x.0).peekable();
    while let Some(&ord) = pending.peek() {
        crate::cancel::check()?;
        if stop() {
            return Ok(false);
        }
        let Some(i) = idx
            .blocks
            .partition_point(|b| b.first <= ord)
            .checked_sub(1)
        else {
            return Ok(false);
        };
        let block = &idx.blocks[i];
        let raw = file.block(block, dict)?;
        let entries = block_items(&raw)?;
        let end = idx
            .blocks
            .get(i + 1)
            .map_or(file.summary.end_ord(), |b| b.first);
        if ord >= end {
            return Ok(false);
        }
        while let Some(o) = pending.next_if(|o| *o < end) {
            let Some(&(ITEM_CHUNKED, body)) = entries.get((o - block.first) as usize) else {
                return Ok(false);
            };
            if chunk_ords(body)?.iter().any(|c| items.contains(c)) {
                items.insert(o);
                if items.len() > FEW_TRACES {
                    return Ok(false);
                }
            }
        }
    }
    Ok(true)
}

/// Adds to `hits` the traces of `rows` with an item `hit` accepts.
fn check_rows(
    res: &mut Resolver<'_>,
    rows: &[Row],
    extra: &Items,
    hit: &dyn Fn(&[u8]) -> bool,
    hits: &mut HashSet<[u8; 16]>,
) -> Result<()> {
    if rows.is_empty() {
        return Ok(());
    }
    let borrowed: Vec<&Row> = rows.iter().collect();
    let got = res.load(&borrowed, extra)?;
    let mut seen: HashMap<u32, bool> = HashMap::new();
    for r in rows {
        if hits.contains(&r.rec.trace_id) {
            continue;
        }
        for &o in &r.refs {
            let m = *seen
                .entry(o)
                .or_insert_with(|| item_hits(o, &got, extra, hit));
            if m {
                hits.insert(r.rec.trace_id);
                break;
            }
        }
    }
    Ok(())
}

fn item_hits(o: u32, got: &Items, extra: &Items, hit: &dyn Fn(&[u8]) -> bool) -> bool {
    let Some((k, body)) = got.get(&o).or_else(|| extra.get(&o)) else {
        return false;
    };
    if *k != ITEM_CHUNKED {
        return hit(body);
    }
    let Ok(chunks) = chunk_ords(body) else {
        return false;
    };
    let mut whole = Vec::new();
    for c in chunks {
        if let Some((_, part)) = got.get(&c).or_else(|| extra.get(&c)) {
            whole.extend_from_slice(part);
        }
    }
    hit(&whole)
}
