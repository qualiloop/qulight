//! Read methods for queries and exports, kept apart from the lookups so they stay small
//! and additive: scan one day of a project, find the days a trace may be stored in, and
//! trace and session lookups that hand out content items shared between spans.
//!
//! The store keeps each content item once per project and day, but a plain lookup gives
//! every span its own copy of its items. In a long agent loop every model call resends
//! the whole history, so a 200-call trace is about 200 x 200 item copies. The shared
//! reads here give each distinct item once per day as an [`Arc`], and spans hold
//! pointers to it: a reader that keeps items once (a session view, an export cache)
//! does k work for k messages, not k^2.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use super::{Engine, Resolver, Want, chunk_ords, key_hash, repeated_counts};
use crate::digest::Digest;
use crate::error::{Error, Result};
use crate::filter::{session_key, trace_key};
use crate::gate::HeavyGate;
use crate::merge;
use crate::record::{FLAG_FRAGMENT, SpanRecord};
use crate::rows::Row;
use crate::segment::{ITEM_CHUNKED, Segment};
use crate::totals::DayTotals;

/// Picks rows in a scan. It sees every field except the content items (still empty).
pub type Keep<'a> = dyn Fn(&SpanRecord) -> bool + 'a;

/// A span whose content items are shared with other spans of the same answer.
#[derive(Debug, Clone)]
pub struct SharedSpan {
    /// Every field except `items` (empty).
    pub rec: SpanRecord,
    /// Content items in item order (canonical JSON each). Equal items of one day are the
    /// same allocation, so `Arc::ptr_eq` finds repeats without comparing bytes.
    pub items: Vec<Arc<[u8]>>,
}

/// Receives the digest of a sealed day. Returning an error stops the read.
pub type DigestSink<'a> = dyn FnMut(&Digest) -> Result<()> + 'a;

/// Receives shared spans one at a time. Returning an error stops the read.
pub type SharedSink<'a> = dyn FnMut(SharedSpan) -> Result<()> + 'a;

/// Most bytes of items kept for sharing per day; past it the cache starts over (items
/// read again are then new allocations, still correct).
const SHARE_CACHE_BYTES: usize = 4 << 20;

type Items = HashMap<u32, (u8, Vec<u8>)>;

/// One day's part of a read: files to search, all files of the day (content of matching
/// rows may be in any of them), buffered rows and their items.
struct DayRead {
    files: Vec<Arc<Segment>>,
    all: Vec<Arc<Segment>>,
    mem_rows: Vec<Row>,
    mem_items: Items,
}

#[derive(Default)]
struct ShareCache {
    map: HashMap<u32, Arc<[u8]>>,
    bytes: usize,
}

impl Engine {
    /// Every stored span of one day (days since the Unix epoch, UTC) of a project that
    /// `keep` picks, files first and then the write buffer, in no fixed order.
    ///
    /// With `content` false the spans come without content items (much cheaper: no
    /// content block is read). Memory stays at one row group, the content of its picked
    /// rows and a bounded cache of shared items.
    ///
    /// # Errors
    ///
    /// On I/O errors and damaged files, or what `sink` returns.
    pub fn scan_day(
        &self,
        project: i64,
        day: u32,
        keep: &Keep<'_>,
        content: bool,
        sink: &mut SharedSink<'_>,
    ) -> Result<()> {
        self.read_shared(project, Some(day), None, keep, content, sink)
    }

    /// One day of a project for lists and usage: `digest` gets the digest of the day's
    /// sealed part (when the day was sealed), then `sink` gets the spans not in it (part
    /// files and the write buffer) that `keep` picks, without content. Rows of one span
    /// (fragments, or a span sent again) are merged into one record before `keep` sees
    /// them, so nothing is counted twice. When the digest is missing or damaged, every
    /// row of the day comes to `sink` instead.
    ///
    /// Memory: the digest's compressed bytes and one block of it; for the rows, 8 bytes
    /// per row while repeats are counted, one row group, and the repeated rows.
    ///
    /// # Errors
    ///
    /// On I/O errors and damaged files, or what `digest` or `sink` return.
    pub fn read_day(
        &self,
        project: i64,
        day: u32,
        keep: &Keep<'_>,
        digest: &mut DigestSink<'_>,
        sink: &mut SharedSink<'_>,
    ) -> Result<()> {
        self.read_day_with(project, day, keep, Some(digest), sink)
    }

    /// [`Engine::read_day`] without the digest: every row of the day, rows of one span
    /// merged, comes to `sink` (for filters a digest cannot answer).
    ///
    /// # Errors
    ///
    /// As for [`Engine::read_day`].
    pub fn read_day_rows(
        &self,
        project: i64,
        day: u32,
        keep: &Keep<'_>,
        sink: &mut SharedSink<'_>,
    ) -> Result<()> {
        self.read_day_with(project, day, keep, None, sink)
    }

    /// The rows of some traces on one day, rows of one span merged, without content: with
    /// `digest_read` those [`Engine::read_day`] handed to its row sink after it handed
    /// over the day's digest (the rows the digest does not cover), else all. Row groups
    /// whose filters rule out every id are skipped. For a few traces of a large day not
    /// sealed yet.
    ///
    /// # Errors
    ///
    /// On I/O errors and damaged files, or what `sink` returns.
    pub fn read_day_traces(
        &self,
        project: i64,
        day: u32,
        ids: &HashSet<[u8; 16]>,
        digest_read: bool,
        sink: &mut SharedSink<'_>,
    ) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let (files, mut rows) = {
            let st = self.read_state()?;
            let Some(d) = st.projects.get(&project).and_then(|p| p.days.get(&day)) else {
                return Ok(());
            };
            let covered = d.cover().filter(|_| digest_read);
            let files: Vec<Arc<Segment>> = d
                .files
                .iter()
                .filter(|f| covered.as_ref().is_none_or(|c| !c.has(f)))
                .cloned()
                .collect();
            let mem: Vec<SpanRecord> = d.buf.as_ref().map_or_else(Vec::new, |b| {
                b.rows
                    .iter()
                    .filter(|r| ids.contains(&r.rec.trace_id))
                    .map(|r| r.rec.clone())
                    .collect()
            });
            (files, mem)
        };
        let keys: Vec<u64> = ids.iter().map(trace_key).collect();
        for f in &files {
            if !keys.iter().any(|k| f.traces().may_contain(*k)) {
                continue;
            }
            let idx = f.index()?;
            for g in &idx.groups {
                crate::cancel::check()?;
                if !keys.iter().any(|k| g.traces.may_contain(*k)) {
                    continue;
                }
                rows.extend(
                    f.group(g, &|t, _| ids.contains(t))?
                        .into_iter()
                        .map(|r| r.rec),
                );
            }
        }
        let mut by_key: HashMap<merge::Key, Vec<SpanRecord>> = HashMap::new();
        for r in rows {
            by_key.entry(merge::key(&r)).or_default().push(r);
        }
        for group in by_key.into_values() {
            if let Some(rec) = merge::merge_group(group) {
                sink(SharedSpan {
                    rec,
                    items: Vec::new(),
                })?;
            }
        }
        Ok(())
    }

    /// Only the digest of a day, when it has a valid one (nothing else is read).
    ///
    /// # Errors
    ///
    /// When the store failed, or what `digest` returns. A damaged digest is skipped.
    pub fn day_digest(&self, project: i64, day: u32, digest: &mut DigestSink<'_>) -> Result<()> {
        let path = {
            let st = self.read_state()?;
            let Some(d) = st.projects.get(&project).and_then(|p| p.days.get(&day)) else {
                return Ok(());
            };
            d.cover().map(|c| c.digest)
        };
        match path.map(|p| Digest::open(&p)) {
            Some(Ok(x)) => digest(&x),
            _ => Ok(()),
        }
    }

    /// The totals of a day (see [`crate::totals`]) when they alone answer for it: the day
    /// has a digest with totals (of its sealed file, or of its part files when it was
    /// never sealed), and holds nothing they do not describe (no other file, no buffered
    /// rows). `None` otherwise (read the digest and rows then), also when the totals file
    /// is damaged.
    ///
    /// # Errors
    ///
    /// When the store failed.
    pub fn day_totals(&self, project: i64, day: u32) -> Result<Option<DayTotals>> {
        let path = {
            let st = self.read_state()?;
            let Some(d) = st.projects.get(&project).and_then(|p| p.days.get(&day)) else {
                return Ok(None);
            };
            match d.cover() {
                Some(c) if c.whole => match c.totals {
                    Some(t) => t,
                    None => return Ok(None),
                },
                _ => return Ok(None),
            }
        };
        Ok(DayTotals::open(&path)
            .ok()
            .filter(|t| t.project == project && t.day == day))
    }

    /// The traces of a day's totals that may also be stored on other days (see
    /// [`DayTotals::multi`]), reading only that part of the file. `None` when the day has
    /// no valid digest with totals.
    ///
    /// # Errors
    ///
    /// When the store failed.
    pub fn day_multi(&self, project: i64, day: u32) -> Result<Option<Vec<[u8; 16]>>> {
        let path = {
            let st = self.read_state()?;
            let Some(d) = st.projects.get(&project).and_then(|p| p.days.get(&day)) else {
                return Ok(None);
            };
            match d.cover().and_then(|c| c.totals) {
                Some(t) => t,
                None => return Ok(None),
            }
        };
        Ok(DayTotals::open_multi(&path)
            .ok()
            .map(|t| t.multi().iter().map(|x| x.1).collect()))
    }

    /// Cross-day candidates recorded at seal time, plus unsealed trace keys
    /// that pass other days' filters. When several later days are still live,
    /// walk this day's keys alone instead of walking every later file.
    ///
    /// # Errors
    ///
    /// On storage errors or cancellation.
    pub fn spanning_keys(
        &self,
        project: i64,
        day: u32,
        all_keys: bool,
    ) -> Result<HashSet<[u8; 16]>> {
        let mut found = HashSet::new();
        crate::cancel::check()?;
        let mut covered = false;
        if !all_keys {
            if let Some(ids) = self.day_multi(project, day)? {
                found.extend(ids);
                covered = true;
            } else {
                self.day_digest(project, day, &mut |d| {
                    found.extend(d.multi_traces());
                    covered = true;
                    Ok(())
                })?;
            }
        }
        let (live, buffered) = {
            let st = self.inner.state();
            let Some(d) = st.projects.get(&project).and_then(|p| p.days.get(&day)) else {
                return Ok(found);
            };
            let cover = d.cover();
            let files: Vec<_> = d
                .files
                .iter()
                .filter(|s| !covered || cover.as_ref().is_none_or(|c| !c.has(s)))
                .cloned()
                .collect();
            let ids: HashSet<_> = d
                .buf
                .iter()
                .flat_map(|b| b.rows.iter().map(|r| r.rec.trace_id))
                .collect();
            (files, ids)
        };
        if !live.is_empty() || !buffered.is_empty() {
            let others = self.other_days(project, day);
            let mut maybe = buffered;
            maybe.retain(|id| others.may_have(id));
            for file in live {
                for group in &file.index()?.groups {
                    crate::cancel::check()?;
                    for key in file.group_keys(group)? {
                        if others.may_have(&key.0) {
                            maybe.insert(key.0);
                        }
                    }
                }
            }
            if !maybe.is_empty() {
                found.extend(others.confirm(&maybe.into_iter().collect::<Vec<_>>())?);
            }
        }
        Ok(found)
    }

    /// Of `ids`, those the files a day's digest describes hold, with their ordinals in
    /// the digest (see [`crate::totals`]). Asks the files' fuse filters first; reads the
    /// digest only when one may be there. Empty when the day has no valid digest.
    ///
    /// # Errors
    ///
    /// When the store failed or the digest is damaged.
    pub fn trace_ordinals(
        &self,
        project: i64,
        day: u32,
        ids: &[[u8; 16]],
    ) -> Result<Vec<(u32, [u8; 16])>> {
        let path = {
            let st = self.inner.state();
            if let Some(f) = &st.failed {
                return Err(Error::Closed(f.clone()));
            }
            let Some(d) = st.projects.get(&project).and_then(|p| p.days.get(&day)) else {
                return Ok(Vec::new());
            };
            let Some(c) = d.cover() else {
                return Ok(Vec::new());
            };
            let mut maybe: Vec<[u8; 16]> = ids
                .iter()
                .filter(|t| {
                    let k = trace_key(t);
                    c.files.iter().any(|f| f.traces().may_contain(k))
                })
                .copied()
                .collect();
            if maybe.is_empty() {
                return Ok(Vec::new());
            }
            maybe.sort_unstable();
            maybe.dedup();
            (c.digest, maybe)
        };
        let (path, maybe) = path;
        let d = Digest::open(&path)?;
        let ords = d.ordinals(&maybe)?;
        Ok(maybe
            .into_iter()
            .zip(ords)
            .filter_map(|(t, o)| o.map(|o| (o, t)))
            .collect())
    }

    /// The gate one heavy reader passes at a time (see [`crate::gate`]): a seal's digest
    /// phase waits for a query that holds it, and the other way round.
    #[must_use]
    pub fn heavy_gate(&self) -> Arc<HeavyGate> {
        Arc::clone(&self.inner.heavy)
    }

    /// Builds the totals of sealed days that have a digest but no totals (days sealed
    /// before totals existed), at most `max` of them. Returns how many were built.
    ///
    /// # Errors
    ///
    /// When the store failed or a totals file cannot be written.
    pub fn build_missing_totals(&self, max: usize) -> Result<usize> {
        super::build_missing_totals(&self.inner, max)
    }

    /// Builds the digest and totals of days that are over, idle for
    /// [`crate::StoreConfig::seal_idle`] and never sealed, from their part files (the
    /// background thread does this before it seals), at most `max` of them. Returns how
    /// many were built.
    ///
    /// # Errors
    ///
    /// When the store failed or a file cannot be written.
    pub fn build_pre_digests(&self, max: usize) -> Result<usize> {
        let mut n = 0;
        let res = (|| {
            while n < max && super::build_pre_digest(&self.inner)? {
                n += 1;
            }
            Ok(n)
        })();
        // The background thread reserves the gate again if days are left.
        self.inner.heavy.reserve(false);
        res
    }

    /// Every stored span of a session without content items (no content block is read).
    ///
    /// # Errors
    ///
    /// On I/O errors and damaged files, or what `sink` returns.
    pub fn session_rows(
        &self,
        project: i64,
        session: &str,
        sink: &mut SharedSink<'_>,
    ) -> Result<()> {
        if session.is_empty() {
            return Ok(());
        }
        let want = Want::Session(session.to_owned());
        self.read_shared(project, None, Some(&want), &|_| true, false, sink)
    }

    /// The days of a project other than `day`, to ask which traces also have spans
    /// there (see [`OtherDays`]). Takes the store's state once; reads nothing.
    #[must_use]
    pub fn other_days(&self, project: i64, day: u32) -> OtherDays {
        other_days_of(&self.inner, project, day)
    }

    /// Of `days`, those a list or usage query reads from their rows: days with no valid
    /// digest (not sealed yet). Reads nothing.
    #[must_use]
    pub fn row_days(&self, project: i64, days: &[u32]) -> Vec<u32> {
        let st = self.inner.state();
        let Some(p) = st.projects.get(&project) else {
            return Vec::new();
        };
        days.iter()
            .copied()
            .filter(|d| p.days.get(d).is_some_and(|x| x.cover().is_none()))
            .collect()
    }

    /// Days of a project that may hold spans of a session (fuse filters of the day's
    /// files, or the write buffer). Nothing is read from disk.
    ///
    /// # Errors
    ///
    /// None today; kept so the method can read more later.
    pub fn session_days(&self, project: i64, session: &str) -> Result<Vec<u32>> {
        let st = self.inner.state();
        let Some(p) = st.projects.get(&project) else {
            return Ok(Vec::new());
        };
        let key = session_key(session);
        Ok(p.days
            .iter()
            .filter(|(_, d)| {
                d.files.iter().any(|f| f.sessions().may_contain(key))
                    || d.buf
                        .as_ref()
                        .is_some_and(|b| b.rows.iter().any(|r| r.rec.session == session))
            })
            .map(|(k, _)| *k)
            .collect())
    }

    fn read_day_with(
        &self,
        project: i64,
        day: u32,
        keep: &Keep<'_>,
        mut digest: Option<&mut DigestSink<'_>>,
        sink: &mut SharedSink<'_>,
    ) -> Result<()> {
        let (dg, files, mem) = {
            let st = self.read_state()?;
            let Some(d) = st.projects.get(&project).and_then(|p| p.days.get(&day)) else {
                return Ok(());
            };
            let dg = d.cover();
            if dg.is_none() {
                self.admit_row_day(day)?;
            }
            let mem: Vec<SpanRecord> = d
                .buf
                .as_ref()
                .map_or_else(Vec::new, |b| b.rows.iter().map(|r| r.rec.clone()).collect());
            (dg, d.files.clone(), mem)
        };
        let mut covered = None;
        if let (Some(c), Some(digest)) = (dg, digest.as_mut()) {
            // A damaged digest is read around: the files it describes are read as rows.
            if let Ok(x) = Digest::open(&c.digest) {
                digest(&x)?;
                covered = Some(c);
            }
        }
        let live: Vec<Arc<Segment>> = files
            .into_iter()
            .filter(|f| covered.as_ref().is_none_or(|c| !c.has(f)))
            .collect();
        merged_rows(&live, mem, keep, sink)
    }

    /// Read the selected roots and optional model inputs for a trace list.
    ///
    /// # Errors
    /// On I/O errors, damaged files or a sink failure.
    pub fn preview_traces(
        &self,
        project: i64,
        day: u32,
        ids: HashSet<[u8; 16]>,
        content: bool,
        sink: &mut SharedSink<'_>,
    ) -> Result<()> {
        self.read_shared(
            project,
            Some(day),
            Some(&Want::Traces(ids)),
            &|r| r.parent_id == [0; 8] || (content && r.kind == "llm"),
            content,
            sink,
        )
    }

    /// Every stored span of a trace, content items shared (see the module notes).
    ///
    /// # Errors
    ///
    /// On I/O errors and damaged files, or what `sink` returns.
    pub fn trace_shared(
        &self,
        project: i64,
        trace_id: &[u8; 16],
        sink: &mut SharedSink<'_>,
    ) -> Result<()> {
        self.read_shared(
            project,
            None,
            Some(&Want::Trace(*trace_id)),
            &|_| true,
            true,
            sink,
        )
    }

    /// Every stored span of a session, content items shared (see the module notes).
    ///
    /// # Errors
    ///
    /// On I/O errors and damaged files, or what `sink` returns.
    pub fn session_shared(
        &self,
        project: i64,
        session: &str,
        sink: &mut SharedSink<'_>,
    ) -> Result<()> {
        if session.is_empty() {
            return Ok(());
        }
        let want = Want::Session(session.to_owned());
        self.read_shared(project, None, Some(&want), &|_| true, true, sink)
    }

    /// Every stored span of a trace without content items (cheap: no content block is
    /// read).
    ///
    /// # Errors
    ///
    /// On I/O errors and damaged files, or what `sink` returns.
    pub fn trace_rows(
        &self,
        project: i64,
        trace_id: &[u8; 16],
        sink: &mut SharedSink<'_>,
    ) -> Result<()> {
        self.read_shared(
            project,
            None,
            Some(&Want::Trace(*trace_id)),
            &|_| true,
            false,
            sink,
        )
    }

    /// Days of a project that may hold spans of a trace: the fuse filters of the day's
    /// files say so (false positives are rare, under 1 %), or the write buffer has it.
    /// Cheap: nothing is read from disk, and the log is not read either, so spans the
    /// log took in since the last read are not seen (a scan or lookup takes them in).
    ///
    /// # Errors
    ///
    /// None today; kept so the method can read more later.
    pub fn trace_days(&self, project: i64, trace_id: &[u8; 16]) -> Result<Vec<u32>> {
        let st = self.inner.state();
        let Some(p) = st.projects.get(&project) else {
            return Ok(Vec::new());
        };
        let key = trace_key(trace_id);
        Ok(p.days
            .iter()
            .filter(|(_, d)| {
                d.files.iter().any(|f| f.traces().may_contain(key))
                    || d.buf
                        .as_ref()
                        .is_some_and(|b| b.rows.iter().any(|r| r.rec.trace_id == *trace_id))
            })
            .map(|(k, _)| *k)
            .collect())
    }

    #[allow(
        clippy::too_many_lines,
        reason = "snapshot, find, merge, then build in one place"
    )]
    fn read_shared(
        &self,
        project: i64,
        only_day: Option<u32>,
        want: Option<&Want>,
        keep: &Keep<'_>,
        content: bool,
        sink: &mut SharedSink<'_>,
    ) -> Result<()> {
        let by_session = matches!(want, Some(Want::Session(_)));
        let (days, dicts) = {
            let st = self.read_state()?;
            let Some(p) = st.projects.get(&project) else {
                return Ok(());
            };
            let dicts: HashMap<u32, Arc<zstd::dict::DecoderDictionary<'static>>> = p
                .dicts
                .iter()
                .map(|(k, d)| (*k, Arc::clone(&d.dec)))
                .collect();
            let mut days = Vec::new();
            for (day, d) in &p.days {
                if only_day.is_some_and(|o| o != *day) {
                    continue;
                }
                let files: Vec<Arc<Segment>> = d
                    .files
                    .iter()
                    .filter(|f| want.is_none_or(|w| w.may_be_in(f)))
                    .cloned()
                    .collect();
                let mut mem_rows = Vec::new();
                let mut mem_items = HashMap::new();
                if let Some(b) = &d.buf {
                    // Session reads also take fragments without a session: they are
                    // kept if their span turns out to be in the session.
                    mem_rows = b
                        .rows
                        .iter()
                        .filter(|r| {
                            want.is_none_or(|w| w.matches(&r.rec.trace_id, &r.rec.session))
                                || (by_session && session_less_fragment(&r.rec))
                        })
                        .cloned()
                        .collect();
                    if content {
                        let mut need: Vec<u32> = mem_rows
                            .iter()
                            .flat_map(|r: &Row| r.refs.iter().copied())
                            .collect();
                        while let Some(o) = need.pop() {
                            if o < b.first_ord || mem_items.contains_key(&o) {
                                continue;
                            }
                            if let Some(it) = b.items.get((o - b.first_ord) as usize) {
                                if it.0 == ITEM_CHUNKED {
                                    need.extend(chunk_ords(&it.1)?);
                                }
                                mem_items.insert(o, it.clone());
                            }
                        }
                    }
                }
                if files.is_empty() && mem_rows.is_empty() && !by_session {
                    continue;
                }
                days.push(DayRead {
                    files,
                    all: d.files.clone(),
                    mem_rows,
                    mem_items,
                });
            }
            (days, dicts)
        };
        let Some(want) = want else {
            // A whole day (exports): rows of one span merged within the day.
            for day in days {
                read_day_rows(day, keep, content, &dicts, sink)?;
            }
            return Ok(());
        };
        // A trace or a session: small enough to hold its rows (without content).
        let keep_ids = |t: &[u8; 16], s: &str| want.matches(t, s);
        let mut rows: Vec<Vec<Row>> = Vec::with_capacity(days.len());
        for day in &days {
            let mut got = Vec::new();
            for f in &day.files {
                let idx = f.index()?;
                for g in idx.groups.iter().filter(|g| want.may_be_in_group(g)) {
                    crate::cancel::check()?;
                    got.extend(f.group(g, &keep_ids)?);
                }
            }
            got.extend(
                day.mem_rows
                    .iter()
                    .filter(|r| want.matches(&r.rec.trace_id, &r.rec.session))
                    .cloned(),
            );
            rows.push(got);
        }
        if by_session {
            // Fragments of the session's spans that carry no session id, on any day.
            let spans: HashSet<merge::Key> =
                rows.iter().flatten().map(|r| merge::key(&r.rec)).collect();
            let traces: HashSet<[u8; 16]> = spans.iter().map(|k| k.0).collect();
            let keys: Vec<u64> = traces.iter().map(trace_key).collect();
            let frag =
                |r: &Row| session_less_fragment(&r.rec) && spans.contains(&merge::key(&r.rec));
            let keep_frag = |t: &[u8; 16], s: &str| s.is_empty() && traces.contains(t);
            if !spans.is_empty() {
                for (day, got) in days.iter().zip(&mut rows) {
                    for f in &day.all {
                        if !keys.iter().any(|k| f.traces().may_contain(*k)) {
                            continue;
                        }
                        let idx = f.index()?;
                        for g in &idx.groups {
                            crate::cancel::check()?;
                            if keys.iter().any(|k| g.traces.may_contain(*k)) {
                                got.extend(f.group(g, &keep_frag)?.into_iter().filter(&frag));
                            }
                        }
                    }
                    got.extend(day.mem_rows.iter().filter(|r| frag(r)).cloned());
                }
            }
        }
        // Rows of one span merged within each day (content ordinals are per day), then
        // records of one span merged across days.
        let mut out: Vec<SharedSpan> = Vec::new();
        for (day, got) in days.iter().zip(rows) {
            let got: Vec<Row> = merge_row_groups(got)
                .into_iter()
                .filter(|r| keep(&r.rec))
                .collect();
            if got.is_empty() {
                continue;
            }
            let mut res = Resolver::new(&day.all, &dicts);
            let mut cache = ShareCache::default();
            emit_shared(
                &mut res,
                got,
                &day.mem_items,
                content,
                &mut cache,
                &mut |s| {
                    out.push(s);
                    Ok(())
                },
            )?;
        }
        for s in merge_shared(out) {
            sink(s)?;
        }
        Ok(())
    }
}

/// A fragment without a session id (its span may still be in a session).
fn session_less_fragment(r: &SpanRecord) -> bool {
    r.session.is_empty() && r.flags & FLAG_FRAGMENT != 0
}

/// Merges the rows of each span (same trace and span id) into one row.
fn merge_row_groups(rows: Vec<Row>) -> Vec<Row> {
    let mut at: HashMap<merge::Key, usize> = HashMap::new();
    let mut groups: Vec<Vec<Row>> = Vec::new();
    for r in rows {
        let k = merge::key(&r.rec);
        if let Some(&i) = at.get(&k) {
            groups[i].push(r);
        } else {
            at.insert(k, groups.len());
            groups.push(vec![r]);
        }
    }
    groups.into_iter().map(super::merge_rows).collect()
}

/// Merges records of one span read from different days, then orders all by start.
fn merge_shared(spans: Vec<SharedSpan>) -> Vec<SharedSpan> {
    let mut at: HashMap<merge::Key, usize> = HashMap::new();
    let mut groups: Vec<Vec<SharedSpan>> = Vec::new();
    for s in spans {
        let k = merge::key(&s.rec);
        if let Some(&i) = at.get(&k) {
            groups[i].push(s);
        } else {
            at.insert(k, groups.len());
            groups.push(vec![s]);
        }
    }
    let mut out: Vec<SharedSpan> = groups
        .into_iter()
        .filter_map(|mut g| {
            g.sort_by_key(|s| merge::order(&s.rec));
            let merged = g.len() > 1;
            let mut it = g.into_iter();
            let mut base = it.next()?;
            for f in it {
                merge::merge_meta(&mut base.rec, &f.rec);
                for item in f.items {
                    if !base
                        .items
                        .iter()
                        .any(|x| Arc::ptr_eq(x, &item) || **x == *item)
                    {
                        base.items.push(item);
                    }
                }
            }
            if merged {
                let drop = merge::echoed_tool_items(&base.items);
                merge::remove_positions(&mut base.items, &drop);
            }
            Some(base)
        })
        .collect();
    out.sort_by_key(|s| (s.rec.start, s.rec.trace_id, s.rec.span_id));
    out
}

/// Hands over one day's spans that `keep` picks, rows of one span merged first.
fn read_day_rows(
    day: DayRead,
    keep: &Keep<'_>,
    content: bool,
    dicts: &HashMap<u32, Arc<zstd::dict::DecoderDictionary<'static>>>,
    sink: &mut SharedSink<'_>,
) -> Result<()> {
    let all_ids = |_: &[u8; 16], _: &str| true;
    let mut hashes: Vec<u64> = day
        .mem_rows
        .iter()
        .map(|r| key_hash(&merge::key(&r.rec)))
        .collect();
    let mut indexes = Vec::with_capacity(day.files.len());
    for f in &day.files {
        let idx = f.index()?;
        for g in &idx.groups {
            crate::cancel::check()?;
            hashes.extend(f.group_keys(g)?.iter().map(key_hash));
        }
        indexes.push(idx);
    }
    // Rows of one span wait until the last of them is read, then go out merged with the
    // group that completed them (as in `merged_rows`), so content is built a row group at
    // a time even when most spans come in several rows.
    let dups = repeated_counts(hashes);
    let mut pending: HashMap<merge::Key, Vec<Row>> = HashMap::new();
    let mut put = |r: Row, rows: &mut Vec<Row>| {
        let k = merge::key(&r.rec);
        if let Ok(i) = dups.binary_search_by_key(&key_hash(&k), |d| d.0) {
            let held = pending.entry(k).or_default();
            held.push(r);
            if held.len() < dups[i].1 as usize {
                return;
            }
            let r = super::merge_rows(pending.remove(&k).unwrap_or_default());
            if keep(&r.rec) {
                rows.push(r);
            }
        } else if keep(&r.rec) {
            rows.push(r);
        }
    };
    let mut res = Resolver::new(&day.all, dicts);
    let mut cache = ShareCache::default();
    for (f, idx) in day.files.iter().zip(&indexes) {
        for g in &idx.groups {
            crate::cancel::check()?;
            let mut rows = Vec::new();
            for r in f.group(g, &all_ids)? {
                put(r, &mut rows);
            }
            if !rows.is_empty() {
                emit_shared(&mut res, rows, &HashMap::new(), content, &mut cache, sink)?;
            }
        }
    }
    let mut rows = Vec::new();
    for r in day.mem_rows {
        put(r, &mut rows);
    }
    // Rows whose hash two spans share, merged at the end. Built with the buffer's items at
    // hand (a row in a file never refers to an item still in the buffer, so either source
    // works).
    let held: Vec<Row> = pending.into_values().flatten().collect();
    rows.extend(merge_row_groups(held).into_iter().filter(|r| keep(&r.rec)));
    if !rows.is_empty() {
        emit_shared(&mut res, rows, &day.mem_items, content, &mut cache, sink)?;
    }
    Ok(())
}

/// Hands over the rows of `files` and `mem`, the rows of one span merged into one record
/// first, without content.
fn merged_rows(
    files: &[Arc<Segment>],
    mem: Vec<SpanRecord>,
    keep: &Keep<'_>,
    sink: &mut SharedSink<'_>,
) -> Result<()> {
    let mut hashes: Vec<u64> = mem.iter().map(|r| key_hash(&merge::key(r))).collect();
    let mut indexes = Vec::with_capacity(files.len());
    for f in files {
        let idx = f.index()?;
        for g in &idx.groups {
            crate::cancel::check()?;
            hashes.extend(f.group_keys(g)?.iter().map(key_hash));
        }
        indexes.push(idx);
    }
    // Rows of one span wait only until the last of them is read (the counts say how many
    // there are), so a day whose spans mostly come in several rows (content sent apart as
    // log records) holds the spans read but not complete yet, not every repeated span.
    let dups = repeated_counts(hashes);
    let mut pending: HashMap<merge::Key, Vec<SpanRecord>> = HashMap::new();
    let mut put = |rec: SpanRecord, sink: &mut SharedSink<'_>| -> Result<()> {
        let k = merge::key(&rec);
        let h = key_hash(&k);
        if let Ok(i) = dups.binary_search_by_key(&h, |d| d.0) {
            let rows = pending.entry(k).or_default();
            rows.push(rec);
            if rows.len() < dups[i].1 as usize {
                return Ok(());
            }
            // Every row with this hash is here (a hash two spans share waits until the
            // end, below).
            let group = pending.remove(&k).unwrap_or_default();
            if let Some(rec) = merge::merge_group(group)
                && keep(&rec)
            {
                sink(SharedSpan {
                    rec,
                    items: Vec::new(),
                })?;
            }
            return Ok(());
        }
        if keep(&rec) {
            sink(SharedSpan {
                rec,
                items: Vec::new(),
            })?;
        }
        Ok(())
    };
    for (f, idx) in files.iter().zip(&indexes) {
        for g in &idx.groups {
            crate::cancel::check()?;
            for r in f.group(g, &|_, _| true)? {
                put(r.rec, sink)?;
            }
        }
    }
    for rec in mem {
        put(rec, sink)?;
    }
    for group in pending.into_values() {
        if let Some(rec) = merge::merge_group(group)
            && keep(&rec)
        {
            sink(SharedSpan {
                rec,
                items: Vec::new(),
            })?;
        }
    }
    Ok(())
}

/// [`merge::tool_results_of`] of items by ordinal, each looked at once.
type ToolInfo = HashMap<u32, Option<(bool, Vec<String>)>>;

/// The positions in `refs` of tool messages another input message of the row carries
/// ([`merge::echoed_tool_positions`]); `of` looks an item up the first time.
fn echoed_refs(
    refs: &[u32],
    info: &mut ToolInfo,
    of: &dyn Fn(u32) -> Option<(bool, Vec<String>)>,
) -> Vec<usize> {
    if refs.len() < 2 {
        return Vec::new();
    }
    for &o in refs {
        info.entry(o).or_insert_with(|| of(o));
    }
    let got: Vec<Option<&(bool, Vec<String>)>> = refs
        .iter()
        .map(|o| info.get(o).and_then(Option::as_ref))
        .collect();
    if got.iter().flatten().count() < 2 {
        return Vec::new();
    }
    merge::echoed_tool_positions(&got)
}

/// Builds the shared items of `rows` (reading each needed block once) and hands the spans
/// over one by one.
fn emit_shared(
    res: &mut Resolver<'_>,
    rows: Vec<Row>,
    extra: &Items,
    content: bool,
    cache: &mut ShareCache,
    sink: &mut SharedSink<'_>,
) -> Result<()> {
    if !content {
        for Row { rec, .. } in rows {
            sink(SharedSpan {
                rec,
                items: Vec::new(),
            })?;
        }
        return Ok(());
    }
    let mut got: Items = HashMap::new();
    // Hold on to the cached items these rows use: the cache may start over halfway.
    let mut hit: HashMap<u32, Arc<[u8]>> = HashMap::new();
    let mut need: HashSet<u32> = HashSet::new();
    for o in rows.iter().flat_map(|r| r.refs.iter().copied()) {
        if let Some(a) = cache.map.get(&o) {
            hit.entry(o).or_insert_with(|| Arc::clone(a));
        } else if !extra.contains_key(&o) {
            need.insert(o);
        }
    }
    // Items first, then the chunks of chunked items (from either source).
    for _ in 0..3 {
        if !need.is_empty() {
            res.fetch(&need, &mut got)?;
        }
        let mut next = HashSet::new();
        for (k, body) in got.values().chain(extra.values()) {
            if *k == ITEM_CHUNKED {
                for c in chunk_ords(body)? {
                    if !got.contains_key(&c) && !extra.contains_key(&c) {
                        next.insert(c);
                    }
                }
            }
        }
        if next.is_empty() {
            break;
        }
        need = next;
    }
    // Which fetched items are still to be turned into shared ones: each raw copy is
    // dropped as soon as it is (an item's chunks once the whole item is built), so the
    // read holds about one copy of the rows' content, not two.
    let mut uses: HashMap<u32, usize> = HashMap::new();
    for o in rows.iter().flat_map(|r| r.refs.iter().copied()) {
        if !hit.contains_key(&o) {
            *uses.entry(o).or_default() += 1;
        }
    }
    let mut made: HashMap<u32, Arc<[u8]>> = HashMap::new();
    // The doubled tool result rule (see `merge::echoed_tool_positions`): rows of one span
    // merged at the seal hold the references of both records. Each item is looked at once.
    let mut tool_info: ToolInfo = HashMap::new();
    for Row { rec, refs } in rows {
        let echoed = echoed_refs(&refs, &mut tool_info, &|o| {
            match hit.get(&o).or_else(|| made.get(&o)) {
                Some(a) => merge::tool_results_of(a),
                None => match got.get(&o).or_else(|| extra.get(&o)) {
                    // A chunked item is a large body, not a tool message.
                    Some((k, body)) if *k != ITEM_CHUNKED => merge::tool_results_of(body),
                    _ => None,
                },
            }
        });
        let mut items = Vec::with_capacity(refs.len());
        for o in refs {
            if let Some(a) = hit.get(&o).or_else(|| made.get(&o)) {
                items.push(Arc::clone(a));
                continue;
            }
            let whole: Arc<[u8]> = {
                let (k, body) = got
                    .get(&o)
                    .or_else(|| extra.get(&o))
                    .ok_or_else(|| Error::Corrupt(format!("content item {o} not found")))?;
                if *k == ITEM_CHUNKED {
                    let mut whole = Vec::new();
                    for c in chunk_ords(body)? {
                        let (_, part) = got
                            .get(&c)
                            .or_else(|| extra.get(&c))
                            .ok_or_else(|| Error::Corrupt(format!("chunk {c} not found")))?;
                        whole.extend_from_slice(part);
                    }
                    whole.into()
                } else {
                    body.as_slice().into()
                }
            };
            if got.get(&o).is_some_and(|(k, _)| *k != ITEM_CHUNKED) {
                got.remove(&o);
            }
            if cache.bytes + whole.len() > SHARE_CACHE_BYTES {
                cache.map.clear();
                cache.bytes = 0;
            }
            cache.bytes += whole.len();
            cache.map.insert(o, Arc::clone(&whole));
            if uses.get(&o).copied().unwrap_or(0) > 1 {
                made.insert(o, Arc::clone(&whole));
            }
            items.push(whole);
        }
        merge::remove_positions(&mut items, &echoed);
        sink(SharedSpan { rec, items })?;
    }
    Ok(())
}

/// See [`Engine::other_days`].
pub(super) fn other_days_of(inner: &super::Inner, project: i64, day: u32) -> OtherDays {
    let st = inner.state();
    let mut o = OtherDays {
        days: Vec::new(),
        buffered: HashSet::new(),
        buffered_sessions: HashMap::new(),
    };
    let Some(p) = st.projects.get(&project) else {
        return o;
    };
    for (d, x) in &p.days {
        if *d == day {
            continue;
        }
        let cover = x.cover();
        let live = x
            .files
            .iter()
            .filter(|f| cover.as_ref().is_none_or(|c| !c.has(f)))
            .cloned()
            .collect();
        let covered = cover.map(|c| (c.files, c.digest));
        o.days.push(OtherDay {
            day: *d,
            live,
            sealed: covered,
        });
        if let Some(b) = &x.buf {
            for r in &b.rows {
                o.buffered.insert(r.rec.trace_id);
                if !r.rec.session.is_empty() {
                    let days = o
                        .buffered_sessions
                        .entry(r.rec.session.clone())
                        .or_default();
                    if !days.contains(d) {
                        days.push(*d);
                    }
                }
            }
        }
    }
    o
}

/// The files a digest describes, with the path of the digest.
type SealedPart = (Vec<Arc<Segment>>, std::path::PathBuf);

/// One other day: its files not covered by a digest, and the files its digest describes
/// (its sealed file, or its part files before the seal), when it has one.
struct OtherDay {
    day: u32,
    live: Vec<Arc<Segment>>,
    sealed: Option<SealedPart>,
}

/// The other days of a project, as [`Engine::other_days`] found them: which traces of a
/// day also have spans on another day.
pub struct OtherDays {
    days: Vec<OtherDay>,
    /// Traces in the write buffers.
    buffered: HashSet<[u8; 16]>,
    /// Sessions in the write buffers, with their days.
    buffered_sessions: HashMap<String, Vec<u32>>,
}

impl OtherDays {
    /// Whether another day may hold spans of the trace, by the fuse filters of its files
    /// and its write buffer (no false negatives; false positives 0.0015 % per file, 0.4 %
    /// per part file written by older versions). Reads nothing but filters not read yet.
    #[must_use]
    pub fn may_have(&self, id: &[u8; 16]) -> bool {
        let k = trace_key(id);
        self.buffered.contains(id)
            || self.days.iter().any(|o| {
                o.live.iter().any(|f| f.traces().may_contain(k))
                    || o.sealed
                        .as_ref()
                        .is_some_and(|(fs, _)| fs.iter().any(|f| f.traces().may_contain(k)))
            })
    }

    /// Whether another day may hold spans of the session (fuse filters and write buffers).
    #[must_use]
    pub fn may_have_session(&self, session: &str) -> bool {
        let k = session_key(session);
        self.buffered_sessions.contains_key(session)
            || self.days.iter().any(|o| {
                o.live.iter().any(|f| f.sessions().may_contain(k))
                    || o.sealed
                        .as_ref()
                        .is_some_and(|(fs, _)| fs.iter().any(|f| f.sessions().may_contain(k)))
            })
    }

    /// The other days `pick` selects that hold spans of each of `sessions` (same order),
    /// checked exactly: candidates come from the files' fuse filters, then a sealed day's
    /// digest decides, and a file not covered by a digest decides by the rows of the row
    /// groups whose filters let a candidate through. So a filter's false positive costs a
    /// read, never a wrong answer. Write buffers are taken at their word.
    ///
    /// # Errors
    ///
    /// On I/O errors and damaged files.
    pub fn session_days(
        &self,
        sessions: &[&str],
        pick: &dyn Fn(u32) -> bool,
    ) -> Result<Vec<Vec<u32>>> {
        let keys: Vec<u64> = sessions.iter().map(|s| session_key(s)).collect();
        let mut out: Vec<Vec<u32>> = sessions
            .iter()
            .map(|s| {
                self.buffered_sessions.get(*s).map_or_else(Vec::new, |d| {
                    d.iter().copied().filter(|d| pick(*d)).collect()
                })
            })
            .collect();
        for o in self.days.iter().filter(|o| pick(o.day)) {
            // Sessions this day may hold and is not known to hold yet.
            let open = |out: &Vec<Vec<u32>>, i: usize| !out[i].contains(&o.day);
            for f in &o.live {
                let want: Vec<usize> = (0..sessions.len())
                    .filter(|&i| open(&out, i) && f.sessions().may_contain(keys[i]))
                    .collect();
                if want.is_empty() {
                    continue;
                }
                let idx = f.index()?;
                for g in &idx.groups {
                    crate::cancel::check()?;
                    let maybe: HashSet<&str> = want
                        .iter()
                        .filter(|&&i| open(&out, i) && g.sessions.may_contain(keys[i]))
                        .map(|&i| sessions[i])
                        .collect();
                    if maybe.is_empty() {
                        continue;
                    }
                    let hit: HashSet<String> = f
                        .group(g, &|_, s| maybe.contains(s))?
                        .into_iter()
                        .map(|r| r.rec.session)
                        .collect();
                    for &i in &want {
                        if hit.contains(sessions[i]) && open(&out, i) {
                            out[i].push(o.day);
                        }
                    }
                }
            }
            let Some((fs, path)) = &o.sealed else {
                continue;
            };
            let want: Vec<usize> = (0..sessions.len())
                .filter(|&i| open(&out, i) && fs.iter().any(|f| f.sessions().may_contain(keys[i])))
                .collect();
            if want.is_empty() {
                continue;
            }
            let names: Vec<&str> = want.iter().map(|&i| sessions[i]).collect();
            // A digest that cannot be read is taken at its filter's word.
            let has = Digest::open(path)
                .map_or_else(|_| vec![true; names.len()], |d| d.has_sessions(&names));
            for (&i, h) in want.iter().zip(has) {
                if h {
                    out[i].push(o.day);
                }
            }
        }
        Ok(out)
    }

    /// Of `ids`, the traces that another day holds spans of. Candidates come from the
    /// files' fuse filters; a sealed day's digest then checks them, and a file not
    /// covered by a digest checks them against the keys of the row groups whose filters
    /// let them through, so the filters' false positives drop out. Write buffers are
    /// taken at their word. Reads each sealed day's digest and each other file's index at
    /// most once, of a digest the blocks that hold a candidate, and of a file the keys of
    /// those row groups.
    ///
    /// # Errors
    ///
    /// None today: a digest or index that cannot be read is taken at its filter's word.
    pub fn confirm(&self, ids: &[[u8; 16]]) -> Result<HashSet<[u8; 16]>> {
        let mut found: HashSet<[u8; 16]> = ids
            .iter()
            .filter(|t| self.buffered.contains(*t))
            .copied()
            .collect();
        // One file at a time, so only one file's candidates are held: with many days not
        // sealed, each id passes the filters of a few dozen part files by chance.
        let live = self.days.iter().flat_map(|d| &d.live);
        for f in live {
            crate::cancel::check()?;
            let want: Vec<[u8; 16]> = ids
                .iter()
                .filter(|t| !found.contains(*t) && f.traces().may_contain(trace_key(t)))
                .copied()
                .collect();
            if want.is_empty() {
                continue;
            }
            // A row group filter can pass the same false candidates as its file's filter
            // (a file of one group written by older versions has the very same filter),
            // so the keys of the groups they let through decide.
            let check = || -> Result<Vec<[u8; 16]>> {
                let idx = f.index()?;
                let mut hit = Vec::new();
                for g in &idx.groups {
                    crate::cancel::check()?;
                    let maybe: Vec<&[u8; 16]> = want
                        .iter()
                        .filter(|t| !hit.contains(*t) && g.traces.may_contain(trace_key(t)))
                        .collect();
                    if maybe.is_empty() {
                        continue;
                    }
                    let keys = f.group_keys(g)?;
                    hit.extend(
                        maybe
                            .into_iter()
                            .filter(|t| keys.iter().any(|k| k.0 == **t))
                            .copied(),
                    );
                }
                Ok(hit)
            };
            match check() {
                Ok(hit) => found.extend(hit),
                Err(_) => found.extend(want),
            }
        }
        let ask_sealed: Vec<Vec<[u8; 16]>> = self
            .days
            .iter()
            .map(|o| {
                o.sealed.as_ref().map_or_else(Vec::new, |(fs, _)| {
                    ids.iter()
                        .filter(|t| {
                            !found.contains(*t)
                                && fs.iter().any(|f| f.traces().may_contain(trace_key(t)))
                        })
                        .copied()
                        .collect()
                })
            })
            .collect();
        for (o, mut want) in self.days.iter().zip(ask_sealed) {
            crate::cancel::check()?;
            let Some((_, path)) = &o.sealed else { continue };
            want.retain(|t| !found.contains(t));
            if want.is_empty() {
                continue;
            }
            want.sort_unstable();
            want.dedup();
            match crate::digest::has_traces_at(path, &want) {
                Ok(h) => found.extend(want.iter().zip(h).filter(|x| x.1).map(|x| *x.0)),
                Err(_) => found.extend(want),
            }
        }
        Ok(found)
    }
}
