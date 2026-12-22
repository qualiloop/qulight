//! Deleting stored traces on request (by trace id), and whole days.
//!
//! The store is append-only: content is stored once per day and shared between spans, and
//! a day's files are only written again when the day is sealed. So a delete of some
//! traces works in two steps.
//!
//! 1. **Hidden at once.** The engine first takes in the whole write-ahead log and flushes
//!    it, so every span acknowledged before the delete is in a file and none waits in the
//!    log (a replay after a crash then cannot bring one back). It then writes one record
//!    of the delete in the project folder (temporary name, sync, rename): per day, the
//!    trace ids and the files that hold them. From then on those files leave the rows of
//!    these traces out of every read ([`Segment::set_gone`]): lookups, lists, usage,
//!    search, export and the seal itself. A day with a delete waiting is read from its
//!    rows, not from its digest and totals (which still count the deleted traces). Spans
//!    of the same trace ids that arrive after the delete are new data in new files, and
//!    stay.
//! 2. **Gone from disk.** The day is then written again by a seal (see
//!    `super::seal_spans`): it reads the day's files through the same filter, writes the
//!    content items only deleted rows used as empty items with a zero hash, writes a new
//!    digest, totals and text indexes, and deletes the old files (for a tiered day, the
//!    remote copy too). That happens [`crate::StoreConfig::purge_after`] after the delete
//!    (one hour by default, sooner when the cap below is reached), or at once with
//!    [`Engine::purge_day`]. While it runs, new spans of the day are stored without
//!    sharing content with the day's older files, so none can point at an item about to
//!    be emptied.
//!
//! # Crash safety
//!
//! The record is written in one piece before anything is hidden: a crash before its
//! rename deletes nothing (the delete was not acknowledged), a crash after it leaves the
//! delete in force. A seal that took a day's deletes out lists the files it replaced, and
//! recovery deletes those; an entry whose files are all gone is done. Opening the store
//! drops done entries, and deletes a record whose entries are all done.
//!
//! # Memory
//!
//! The trace ids of deletes not purged yet are kept in memory, 16 bytes per trace and
//! day, at most [`MAX_PENDING`] of them (1 MiB): a delete that would pass that first
//! purges the days waiting. A purge holds one bit per content item of its day while it
//! works out which items rows that stay still use.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, MutexGuard, PoisonError};
use std::time::Duration;

use super::{
    Day, Engine, Inner, Project, Recovery, State, Wait, cap, catch_up_step, damaged, dropping,
    flush, install_dedup, load_dedup_of, lock, seal_day, tier,
};
use crate::codec::{Reader, put_var};
use crate::error::{Error, Result};
use crate::files::{read_durable, remove, sync_dir, write_durable};
use crate::filter::trace_key;
use crate::segment::{Gone, Kind};

const MAGIC: [u8; 8] = *b"PLTOMB01";

/// Most trace ids (per day they are stored on) held for deletes not purged yet, over the
/// whole store: 16 bytes each, 1 MiB. A delete that would pass it purges the days waiting
/// first.
pub const MAX_PENDING: usize = 1 << 16;

/// Most trace ids one call of [`Engine::delete_traces`] takes.
pub const MAX_IDS: usize = 1 << 14;

/// One delete's entry for one day: the traces, and the files they are deleted from.
#[derive(Debug, Clone)]
pub(super) struct DayTomb {
    /// The record it is part of.
    pub(super) seq: u64,
    /// When the delete was made (clock ns).
    pub(super) at: u64,
    /// The files of the day when the delete was made.
    pub(super) files: Vec<(Kind, u64)>,
    /// The trace ids, sorted.
    pub(super) ids: Arc<Vec<[u8; 16]>>,
}

/// A delete record of a project (one file per delete).
#[derive(Debug)]
pub(super) struct TombFile {
    pub(super) path: PathBuf,
    pub(super) size: u64,
    /// Days whose entry is not done yet.
    pub(super) days: BTreeSet<u32>,
}

/// What [`Engine::delete_traces`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Deleted {
    /// Trace ids asked for that a file of the project may hold (now hidden).
    pub traces: u64,
    /// The days holding them, written again without them within
    /// [`crate::StoreConfig::purge_after`] (or by [`Engine::purge_day`]).
    pub days: Vec<u32>,
}

/// A day with deletes not purged yet (see [`Engine::pending_deletes`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingDelete {
    /// Project id.
    pub project: i64,
    /// Day (days since the Unix epoch, UTC).
    pub day: u32,
    /// Trace ids hidden on the day.
    pub traces: u64,
    /// When the day is due to be written again without them (clock ns).
    pub purge_at: u64,
}

/// Name of a delete record file.
pub(super) fn file_name(seq: u64) -> String {
    format!("delete-{seq:016}.plt")
}

/// Parses [`file_name`].
pub(super) fn parse_name(name: &str) -> Option<u64> {
    let n = name.strip_prefix("delete-")?.strip_suffix(".plt")?;
    if n.len() != 16 || !n.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    n.parse().ok()
}

type Plan = BTreeMap<u32, (Vec<(Kind, u64)>, Vec<[u8; 16]>)>;

fn encode(at: u64, plan: &Plan) -> Vec<u8> {
    let mut b = Vec::new();
    put_var(&mut b, at);
    put_var(&mut b, plan.len() as u64);
    for (d, (files, ids)) in plan {
        put_var(&mut b, u64::from(*d));
        put_var(&mut b, files.len() as u64);
        for (k, s) in files {
            b.push(k.code());
            put_var(&mut b, *s);
        }
        put_var(&mut b, ids.len() as u64);
        for t in ids {
            b.extend_from_slice(t);
        }
    }
    b
}

fn decode(body: &[u8]) -> Result<(u64, Plan)> {
    let mut r = Reader::new(body, "delete record");
    let at = r.var()?;
    let n = r.len(1 << 24)?;
    let mut plan = Plan::new();
    for _ in 0..n {
        let d = r.u32()?;
        let nf = r.len(1 << 24)?;
        let mut files = Vec::with_capacity(nf.min(1024));
        for _ in 0..nf {
            let k = Kind::from_code(r.byte()?)?;
            files.push((k, r.var()?));
        }
        let ni = r.len(MAX_PENDING * 4)?;
        let mut ids = Vec::with_capacity(ni.min(MAX_PENDING));
        for _ in 0..ni {
            ids.push(r.array::<16>()?);
        }
        ids.sort_unstable();
        plan.insert(d, (files, ids));
    }
    if !r.is_empty() {
        return Err(Error::Corrupt("delete record: trailing bytes".to_owned()));
    }
    Ok((at, plan))
}

/// Sets on each file of the day the traces deleted from it (none for most files).
pub(super) fn apply_gone(day: &Day) {
    for f in &day.files {
        let id = (f.summary.kind, f.summary.seq);
        let lists: Vec<Arc<Vec<[u8; 16]>>> = day
            .tombs
            .iter()
            .filter(|t| t.files.contains(&id))
            .map(|t| Arc::clone(&t.ids))
            .collect();
        f.set_gone((!lists.is_empty()).then(|| Arc::new(Gone(lists))));
    }
}

/// Trace ids held for deletes not purged yet, over the store.
fn pending(st: &State) -> usize {
    st.projects
        .values()
        .flat_map(|p| p.days.values())
        .flat_map(|d| d.tombs.iter())
        .map(|t| t.ids.len())
        .sum()
}

/// Sorts the delete records found in a project folder onto its days, once the days are
/// open. An entry keeps the files of its day that are still there; an entry with none
/// left is done (a seal wrote the day again without its traces), and a record with
/// every entry done is deleted. A record that does not check out is renamed `.damaged`.
pub(super) fn load_records(
    p: &mut Project,
    found: Vec<(u64, PathBuf, u64)>,
    rec: &mut Recovery,
) -> Result<()> {
    for (seq, path, size) in found {
        let plan = match read_durable(&path, MAGIC).and_then(|b| match b {
            Some(b) => decode(&b).map(Some),
            None => Ok(None),
        }) {
            Ok(Some(x)) => x,
            Ok(None) => continue,
            Err(Error::Corrupt(_)) => {
                damaged(&path, rec);
                continue;
            }
            Err(e) => return Err(e),
        };
        let (at, plan) = plan;
        let mut days = BTreeSet::new();
        for (d, (mut files, ids)) in plan {
            let Some(day) = p.days.get_mut(&d) else {
                continue;
            };
            files.retain(|f| {
                day.files
                    .iter()
                    .any(|x| (x.summary.kind, x.summary.seq) == *f)
            });
            if files.is_empty() || ids.is_empty() {
                continue;
            }
            day.tombs.push(DayTomb {
                seq,
                at,
                files,
                ids: Arc::new(ids),
            });
            days.insert(d);
        }
        if days.is_empty() {
            remove(&path)?;
            rec.merged_inputs_deleted += 1;
        } else {
            p.tombs.insert(seq, TombFile { path, size, days });
        }
    }
    for day in p.days.values() {
        if !day.tombs.is_empty() {
            apply_gone(day);
        }
    }
    Ok(())
}

/// Marks day `d`'s entries done in their records (the day was written again without
/// them, or deleted). Returns the record files with no entry left, for the caller to
/// delete once the day's old files are gone.
pub(super) fn day_done(p: &mut Project, d: u32, seqs: &[u64]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for s in seqs {
        if let Some(t) = p.tombs.get_mut(s) {
            t.days.remove(&d);
            if t.days.is_empty() {
                out.push(t.path.clone());
                p.tombs.remove(s);
            }
        }
    }
    out
}

/// Every record of a project that still has an entry for day `d`.
pub(super) fn records_of(p: &Project, d: u32) -> Vec<u64> {
    p.tombs
        .iter()
        .filter(|(_, t)| t.days.contains(&d))
        .map(|(s, _)| *s)
        .collect()
}

/// [`super::catch_up`] to the end of the log: a span for a day being deleted waits for
/// that deletion instead of stopping the read.
pub(super) fn catch_up_all<'a>(
    inner: &'a Inner,
    mut st: MutexGuard<'a, State>,
) -> Result<MutexGuard<'a, State>> {
    while let Some(w) = catch_up_step(inner, &mut st)? {
        match w {
            Wait::Fetch(f) => {
                drop(st);
                let loaded = load_dedup_of(&f.files);
                st = inner.state();
                install_dedup(inner, &mut st, &f, loaded);
            }
            Wait::Drop { project, day } => {
                while dropping(&st, project, day) {
                    crate::cancel::check()?;
                    st = inner
                        .dropped
                        .wait_timeout(st, Duration::from_millis(100))
                        .unwrap_or_else(PoisonError::into_inner)
                        .0;
                }
            }
        }
    }
    Ok(st)
}

/// Takes in the whole log and flushes it, so every span acknowledged so far is in a file.
fn settle(inner: &Inner) -> Result<MutexGuard<'_, State>> {
    let st = inner.state();
    if let Some(f) = &st.failed {
        return Err(Error::Closed(f.clone()));
    }
    let mut st = catch_up_all(inner, st)?;
    flush(inner, &mut st)?;
    Ok(st)
}

/// Per day of `project`, the files and those of `ids` the day's files may hold.
fn plan(st: &State, project: i64, ids: &[[u8; 16]]) -> Plan {
    let mut plan = Plan::new();
    let Some(p) = st.projects.get(&project) else {
        return plan;
    };
    let keys: Vec<u64> = ids.iter().map(trace_key).collect();
    for (d, day) in &p.days {
        if p.dropping.contains(d) || day.files.is_empty() {
            continue;
        }
        let hit: Vec<[u8; 16]> = ids
            .iter()
            .zip(&keys)
            .filter(|(_, k)| day.files.iter().any(|f| f.traces().may_contain(**k)))
            .map(|(t, _)| *t)
            .collect();
        if hit.is_empty() {
            continue;
        }
        let files = day
            .files
            .iter()
            .map(|f| (f.summary.kind, f.summary.seq))
            .collect();
        plan.insert(*d, (files, hit));
    }
    plan
}

/// Writes the record of a delete and hides its traces.
fn record(inner: &Inner, st: &mut State, project: i64, plan: Plan) -> Result<Deleted> {
    let now = (inner.cfg.clock)();
    let Some(p) = st.projects.get_mut(&project) else {
        return Ok(Deleted::default());
    };
    if plan.is_empty() {
        return Ok(Deleted::default());
    }
    let seq = p.tombs.keys().next_back().map_or(1, |s| s + 1);
    let path = p.dir.join(file_name(seq));
    let body = encode(now, &plan);
    write_durable(&path, MAGIC, &body, &inner.cfg.faults, "delete.record")?;
    let mut traces: Vec<[u8; 16]> = plan.values().flat_map(|x| x.1.iter().copied()).collect();
    traces.sort_unstable();
    traces.dedup();
    let days: Vec<u32> = plan.keys().copied().collect();
    for (d, (files, ids)) in plan {
        if let Some(day) = p.days.get_mut(&d) {
            day.tombs.push(DayTomb {
                seq,
                at: now,
                files,
                ids: Arc::new(ids),
            });
            apply_gone(day);
        }
    }
    p.tombs.insert(
        seq,
        TombFile {
            path,
            size: body.len() as u64 + 12,
            days: days.iter().copied().collect(),
        },
    );
    cap::rebook_dicts(st, project);
    st.stats.traces_deleted += traces.len() as u64;
    Ok(Deleted {
        traces: traces.len() as u64,
        days,
    })
}

/// Purges every day that has deletes waiting, now. Returns how many were written again.
fn purge_waiting(inner: &Inner) -> Result<usize> {
    let days: Vec<(i64, u32)> = {
        let st = inner.state();
        st.projects
            .iter()
            .flat_map(|(pid, p)| {
                p.days
                    .iter()
                    .filter(|(_, d)| !d.tombs.is_empty())
                    .map(move |(d, _)| (*pid, *d))
            })
            .collect()
    };
    let mut n = 0;
    for (p, d) in days {
        if seal_day(inner, p, d)? {
            n += 1;
        }
    }
    Ok(n)
}

impl Engine {
    /// Deletes traces of a project by id (at most [`MAX_IDS`] per call): every span of
    /// them stored so far, on every day, is hidden from every read when this returns, and
    /// physically removed when its day is next written again (see the module notes).
    /// Spans of these ids that arrive later are kept.
    ///
    /// # Errors
    ///
    /// When the log cannot be taken in, the flush or the record write fails (then nothing
    /// is deleted), or a purge needed to make room fails.
    pub fn delete_traces(&self, project: i64, ids: &[[u8; 16]]) -> Result<Deleted> {
        let inner = &*self.inner;
        let mut ids = ids.to_vec();
        ids.sort_unstable();
        ids.dedup();
        if ids.len() > MAX_IDS {
            return Err(Error::Invalid(format!(
                "at most {MAX_IDS} trace ids per delete"
            )));
        }
        if ids.is_empty() {
            return Ok(Deleted::default());
        }
        for round in 0..2 {
            {
                // No seal starts meanwhile: one that began before would write the day
                // again with the traces in it.
                let _seal = lock(&inner.seal_lock);
                let mut st = settle(inner)?;
                let plan = plan(&st, project, &ids);
                let pairs: usize = plan.values().map(|x| x.1.len()).sum();
                let waiting = pending(&st);
                if round == 1 || waiting == 0 || waiting + pairs <= MAX_PENDING {
                    return record(inner, &mut st, project, plan);
                }
            }
            purge_waiting(inner)?;
        }
        Ok(Deleted::default())
    }

    /// Deletes whole days `from <= day < before` of a project, after taking in the whole
    /// log (so a span acknowledged before the delete is not stored again from it), the
    /// same way retention deletes days. `delete_days(p, 0, u32::MAX)` deletes all of a
    /// project's data, and then its dictionaries too. Returns the days that were deleted.
    ///
    /// # Errors
    ///
    /// When the log cannot be taken in, a folder cannot be deleted, or a day stays busy
    /// (being tiered) for over 10 seconds.
    pub fn delete_days(&self, project: i64, from: u32, before: u32) -> Result<BTreeSet<u32>> {
        let inner = &*self.inner;
        if from >= before {
            return Ok(BTreeSet::new());
        }
        let _seal = lock(&inner.seal_lock);
        drop(settle(inner)?);
        let mut gone = BTreeSet::new();
        for _ in 0..100 {
            gone.extend(tier::drop_range(inner, project, from, before)?);
            let left = inner
                .state()
                .projects
                .get(&project)
                .is_some_and(|p| p.days.range(from..before).next().is_some());
            if !left {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let (left, dicts) = {
            let mut st = inner.state();
            let Some(p) = st.projects.get_mut(&project) else {
                return Ok(gone);
            };
            let left = p.days.range(from..before).next().is_some();
            // A project with no data left keeps no dictionary either: dictionaries are
            // trained on samples of its content.
            let whole = from == 0 && before == u32::MAX && p.days.is_empty();
            let dicts: Vec<PathBuf> = if whole && !left {
                let ids: Vec<u32> = p.dicts.keys().copied().collect();
                p.dicts.clear();
                ids.into_iter()
                    .map(|id| p.dir.join(super::dict_name(id)))
                    .collect()
            } else {
                Vec::new()
            };
            cap::rebook_dicts(&mut st, project);
            (left, dicts)
        };
        for d in &dicts {
            remove(d)?;
        }
        if let (false, Some(d)) = (dicts.is_empty(), dicts.first().and_then(|d| d.parent())) {
            sync_dir(d)?;
        }
        if left {
            return Err(Error::Invalid(
                "some days were busy (being tiered); try again".to_owned(),
            ));
        }
        Ok(gone)
    }

    /// Writes one day of a project again now, without the traces deleted from it (see
    /// [`Engine::delete_traces`]), instead of waiting for
    /// [`crate::StoreConfig::purge_after`]: for a leaked secret. A day with nothing to
    /// purge but part files is sealed. Returns false when there was nothing to do.
    ///
    /// # Errors
    ///
    /// When writing the day fails; its files are left as they were.
    pub fn purge_day(&self, project: i64, day: u32) -> Result<bool> {
        seal_day(&self.inner, project, day)
    }

    /// Writes every day with deletes waiting again now. Returns how many.
    ///
    /// # Errors
    ///
    /// The first purge that fails.
    pub fn purge_all(&self) -> Result<usize> {
        purge_waiting(&self.inner)
    }

    /// Whether any content item stored for a day, in its files or the write buffer, holds
    /// `needle` (deleted or not): for tests that check a purge emptied deleted content.
    ///
    /// # Errors
    ///
    /// On I/O errors and damaged files.
    #[doc(hidden)]
    pub fn day_content_has(&self, project: i64, day: u32, needle: &[u8]) -> Result<bool> {
        let has = |b: &[u8]| !needle.is_empty() && b.windows(needle.len()).any(|w| w == needle);
        let files = {
            let st = self.inner.state();
            let Some(d) = st.projects.get(&project).and_then(|p| p.days.get(&day)) else {
                return Ok(false);
            };
            if d.buf
                .as_ref()
                .is_some_and(|b| b.items.iter().any(|i| has(&i.1)))
            {
                return Ok(true);
            }
            d.files.clone()
        };
        let dicts = super::input_dicts(&self.inner, project, &files)?;
        for f in &files {
            let dd = dicts.get(&f.summary.dict).map(AsRef::as_ref);
            for b in &f.index()?.blocks {
                let raw = f.block(b, dd)?;
                if crate::segment::block_items(&raw)?
                    .iter()
                    .any(|(_, i)| has(i))
                {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// Days with deletes not purged yet.
    #[must_use]
    pub fn pending_deletes(&self) -> Vec<PendingDelete> {
        let st = self.inner.state();
        let after = &self.inner.cfg.purge_after;
        st.projects
            .iter()
            .flat_map(|(pid, p)| {
                p.days.iter().filter_map(move |(d, day)| {
                    Some(PendingDelete {
                        project: *pid,
                        day: *d,
                        traces: day.tombs.iter().map(|t| t.ids.len() as u64).sum(),
                        purge_at: day.purge_at(*after)?,
                    })
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_round_trip() {
        let mut plan = Plan::new();
        plan.insert(
            7,
            (
                vec![(Kind::Part, 3), (Kind::Sealed, 1)],
                vec![[1; 16], [2; 16]],
            ),
        );
        plan.insert(9, (vec![(Kind::Sealed, 2)], vec![[5; 16]]));
        let (at, back) = decode(&encode(42, &plan)).unwrap_or_default();
        assert_eq!(at, 42);
        assert_eq!(back.len(), 2);
        assert_eq!(back[&7].0, plan[&7].0);
        assert_eq!(back[&9].1, plan[&9].1);
        assert!(decode(&encode(42, &plan)[..5]).is_err());
        assert_eq!(parse_name(&file_name(12)), Some(12));
        assert_eq!(parse_name("delete-12.plt"), None);
    }
}
