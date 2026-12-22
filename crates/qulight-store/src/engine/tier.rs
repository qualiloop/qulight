//! Tiering sealed days to remote storage, per-project retention, and the storage report.
//!
//! # Tiering, step by step
//!
//! A day is tiered once it has exactly one file, sealed and local, and is older than
//! [`StoreConfig::tier_after_days`](super::StoreConfig::tier_after_days):
//!
//! 1. upload the sealed file under `p<project>/<YYYYMMDD>/seal-<generation>.pls`
//!    (the S3 client sends the body's SHA-256, so the store checks the content);
//! 2. verify: the remote size matches, and the remote footer (index, summary, trailer)
//!    reads back byte for byte the same as the local one;
//! 3. write the stub `seal-<generation>.plt` (temporary name, sync, rename): the object
//!    key, its size, and the footer. Only now is the upload recorded;
//! 4. switch lookups to the stub, then delete the local sealed file.
//!
//! A crash before step 3 leaves the local file in use (a second upload overwrites the
//! same key). A crash after step 3 leaves both files; opening deletes the local one.
//!
//! Removing a tiered file (retention, or a later seal that merged it) deletes the remote
//! object first and the stub after. When the remote delete fails the stub stays, so the
//! next start or retention pass tries again.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use super::{Engine, Inner, Recovery, lock, sort_files};
use crate::codec::{Reader, put_var};
use crate::day::{self, NS_PER_DAY};
use crate::error::{Error, Result};
use crate::files::{read_durable, remove, sync_dir, write_durable};
use crate::remote::Remote;
use crate::segment::{Kind, Segment};
use crate::usage::{DayUsage, ProjectUsage, StorageReport};

const STUB_MAGIC: [u8; 8] = *b"PLTIER01";
/// Wait after a failed upload or seal of a day before trying it again.
const RETRY_AFTER: Duration = Duration::from_secs(300);

/// Counters and back-off of tiering and retention.
#[derive(Debug, Default)]
pub(super) struct TierState {
    /// Days not to try again before this time (ns), after a failure.
    retry_at: HashMap<(i64, u32), u64>,
    uploaded: u64,
    upload_errors: u64,
    days_dropped: u64,
    orphans: u64,
    last_error: Option<String>,
}

/// File name of a tiered stub.
pub(super) fn stub_name(generation: u64) -> String {
    format!("seal-{generation:08}.plt")
}

/// Generation of a stub file name.
pub(super) fn parse_stub_name(name: &str) -> Option<u64> {
    let n = name.strip_prefix("seal-")?.strip_suffix(".plt")?;
    (!n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        .then(|| n.parse().ok())
        .flatten()
}

fn object_key(project: i64, d: u32, generation: u64) -> String {
    format!(
        "p{project}/{}/{}",
        day::folder(d),
        Kind::Sealed.file_name(generation)
    )
}

/// Opens a stub as a tiered segment.
pub(super) fn open_stub(path: &Path, remote: Option<Arc<dyn Remote>>) -> Result<Segment> {
    let body = read_durable(path, STUB_MAGIC)?
        .ok_or_else(|| Error::Corrupt(format!("{} vanished", path.display())))?;
    let mut r = Reader::new(&body, "tier stub");
    let key = r.str()?.to_owned();
    let size = r.var()?;
    let tail_off = r.var()?;
    let header = body.len() - r.remaining();
    drop(body);
    Segment::open_tiered(path, 8 + header as u64, size, tail_off, key, remote)
}

fn now(inner: &Inner) -> u64 {
    (inner.cfg.clock)()
}

fn ns(d: Duration) -> u64 {
    u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)
}

fn note_error(inner: &Inner, e: &Error) {
    let mut t = lock(&inner.tier);
    t.last_error = Some(e.to_string());
}

/// True when the day may be worked on now (no back-off after a failure).
pub(super) fn may_try(inner: &Inner, project: i64, d: u32) -> bool {
    let t = lock(&inner.tier);
    t.retry_at
        .get(&(project, d))
        .is_none_or(|&at| now(inner) >= at)
}

/// Remembers a failure of `project`/`d`, so it is not retried for a while.
pub(super) fn failed(inner: &Inner, project: i64, d: u32, e: &Error) {
    let mut t = lock(&inner.tier);
    t.retry_at
        .insert((project, d), now(inner).saturating_add(ns(RETRY_AFTER)));
    t.last_error = Some(e.to_string());
}

/// Deletes a file the day no longer uses: for a tiered file the remote object first.
/// When that fails the stub is kept (and left out of the day), so the next start finds
/// it among the inputs of the newer sealed file and tries again.
pub(super) fn remove_segment(inner: &Inner, seg: &Segment) -> Result<()> {
    if let Some(key) = seg.remote_key() {
        let res = match &inner.cfg.remote {
            Some(r) => r.delete(key),
            None => Err(Error::Remote(format!(
                "cannot delete {key}: no remote storage is set up"
            ))),
        };
        if let Err(e) = res {
            let mut t = lock(&inner.tier);
            t.orphans += 1;
            t.last_error = Some(e.to_string());
            return Ok(());
        }
    }
    inner.cfg.faults.check("tier.remove")?;
    remove(&seg.path)
}

/// Recovery: a stub replaced by a newer sealed file. Deletes its remote object (when the
/// remote store is set up and answers) and the stub.
pub(super) fn remove_merged_stub(seg: &Segment, remote: Option<&Arc<dyn Remote>>) -> Result<bool> {
    if let Some(key) = seg.remote_key() {
        match remote.map(|r| r.delete(key)) {
            Some(Ok(())) => {}
            _ => return Ok(false),
        }
    }
    remove(&seg.path)?;
    Ok(true)
}

/// Recovery for one day folder: when a stub and its local sealed file both exist, the
/// upload was recorded, so the local file goes.
pub(super) fn drop_uploaded_locals(dir: &Path, rec: &mut Recovery) -> Result<()> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Ok(());
    };
    let mut stubs = Vec::new();
    for e in entries.flatten() {
        if let Some(g) = e.file_name().to_str().and_then(parse_stub_name) {
            stubs.push(g);
        }
    }
    for g in stubs {
        let local = dir.join(Kind::Sealed.file_name(g));
        if local.exists() {
            remove(&local)?;
            rec.merged_inputs_deleted += 1;
        }
    }
    Ok(())
}

/// Uploads one due day, if any. Returns true when a day was tiered.
pub(super) fn tier_one(inner: &Inner) -> Result<bool> {
    let Some(remote) = inner.cfg.remote.clone() else {
        return Ok(false);
    };
    let today = u32::try_from(now(inner) / NS_PER_DAY).unwrap_or(u32::MAX);
    let after = inner.cfg.tier_after_days;
    let candidates: Vec<(i64, u32)> = {
        let st = inner.state();
        st.projects
            .iter()
            .flat_map(|(pid, p)| {
                p.days.iter().filter_map(move |(d, day)| {
                    let one_sealed_local = day.files.len() == 1
                        && day.files[0].summary.kind == Kind::Sealed
                        && day.files[0].remote_key().is_none();
                    // A day with deletes waiting is written again first.
                    (one_sealed_local
                        && !day.sealing
                        && day.tombs.is_empty()
                        && day.buf.is_none()
                        && u64::from(*d) + u64::from(after) < u64::from(today))
                    .then_some((*pid, *d))
                })
            })
            .collect()
    };
    let Some((project, d)) = candidates.into_iter().find(|(p, d)| may_try(inner, *p, *d)) else {
        return Ok(false);
    };
    // Claim the day: sealing, retention and other tiering leave it alone meanwhile.
    let seg = {
        let mut st = inner.state();
        let Some(day) = st
            .projects
            .get_mut(&project)
            .and_then(|p| p.days.get_mut(&d))
        else {
            return Ok(false);
        };
        if day.sealing || day.buf.is_some() || day.files.len() != 1 {
            return Ok(false);
        }
        day.sealing = true;
        Arc::clone(&day.files[0])
    };
    let res = upload(inner, &remote, project, d, &seg);
    let mut st = inner.state();
    let day = st
        .projects
        .get_mut(&project)
        .and_then(|p| p.days.get_mut(&d));
    let stub = match res {
        Ok(stub) => stub,
        Err(e) => {
            if let Some(day) = day {
                day.sealing = false;
            }
            drop(st);
            failed(inner, project, d, &e);
            lock(&inner.tier).upload_errors += 1;
            return Err(e);
        }
    };
    let Some(day) = day else {
        // Dropped meanwhile (cannot happen while claimed; be safe).
        return Ok(false);
    };
    day.files.retain(|f| !Arc::ptr_eq(f, &seg));
    day.files.push(Arc::new(stub));
    sort_files(&mut day.files);
    super::delete::apply_gone(day);
    day.sealing = false;
    super::cap::rebook(&mut st, project, d);
    drop(st);
    {
        let mut t = lock(&inner.tier);
        t.uploaded += 1;
        t.retry_at.remove(&(project, d));
    }
    let dir = seg
        .path
        .parent()
        .map_or_else(PathBuf::new, Path::to_path_buf);
    inner.cfg.faults.check("tier.local_remove")?;
    remove(&seg.path)?;
    sync_dir(&dir)?;
    Ok(true)
}

fn upload(
    inner: &Inner,
    remote: &Arc<dyn Remote>,
    project: i64,
    d: u32,
    seg: &Segment,
) -> Result<Segment> {
    let faults = &inner.cfg.faults;
    let generation = seg.summary.seq;
    let key = object_key(project, d, generation);
    faults.check("tier.put")?;
    let sent = remote.put_file(&key, &seg.path)?;
    if sent != seg.size {
        return Err(Error::Remote(format!(
            "{key}: sent {sent} bytes, the file has {}",
            seg.size
        )));
    }
    faults.check("tier.verify")?;
    match remote.size(&key)? {
        Some(n) if n == seg.size => {}
        other => {
            return Err(Error::Remote(format!(
                "{key}: stored size {other:?} does not match {}",
                seg.size
            )));
        }
    }
    let foot = seg.footer_offset();
    let len = usize::try_from(seg.size - foot)
        .map_err(|_| Error::Invalid("footer too large".to_owned()))?;
    let local = seg.read(foot, len)?;
    if remote.read(&key, foot, len)? != local {
        return Err(Error::Remote(format!(
            "{key}: the stored footer does not match the local file"
        )));
    }
    let mut body = Vec::with_capacity(len + key.len() + 24);
    put_var(&mut body, key.len() as u64);
    body.extend_from_slice(key.as_bytes());
    put_var(&mut body, seg.size);
    put_var(&mut body, foot);
    body.extend_from_slice(&local);
    drop(local);
    let dir = seg
        .path
        .parent()
        .map_or_else(PathBuf::new, Path::to_path_buf);
    let path = dir.join(stub_name(generation));
    write_durable(&path, STUB_MAGIC, &body, faults, "tier.stub")?;
    open_stub(&path, Some(Arc::clone(remote)))
}

/// Effective retention of a project, in days (0 keeps everything).
pub(super) fn retention_days(inner: &Inner, project: i64) -> u32 {
    inner
        .cfg
        .project_retention_days
        .get(&project)
        .copied()
        .unwrap_or(inner.cfg.retention_days)
}

/// Deletes whole days of `project` before `before`. Remote objects of tiered files go
/// first (outside the state lock); a day whose remote delete fails is kept for the next
/// pass.
pub(super) fn drop_days(inner: &Inner, project: i64, before: u32) -> Result<usize> {
    Ok(drop_range(inner, project, 0, before)?.len())
}

/// Deletes whole days `from <= day < before` of `project`: age retention and the size
/// cap both come here. Each day folder is marked first (see [`super::cap`]), so a crash
/// leaves the day whole or marked, and opening finishes a marked one. Remote objects of
/// tiered files go next (outside the state lock); a day whose remote delete fails loses
/// its mark and is kept for the next pass. Then the day leaves the engine and its files
/// are deleted. Days being sealed or tiered are left for the next pass. Returns the days
/// deleted.
///
/// From the claim until the folder is gone the day is in [`super::Project::dropping`]: a
/// late span for it waits in the log meanwhile, then goes to a new day (a span taken in
/// before the claim goes with the day, as it was buffered for it).
#[allow(
    clippy::too_many_lines,
    reason = "the deletion protocol reads best in one place"
)]
pub(super) fn drop_range(inner: &Inner, project: i64, from: u32, before: u32) -> Result<Vec<u32>> {
    if from >= before {
        return Ok(Vec::new());
    }
    let faults = &inner.cfg.faults;
    let (pdir, old): (PathBuf, Vec<(u32, Vec<String>)>) = {
        let mut guard = inner.state();
        let st = &mut *guard;
        let Some(p) = st.projects.get_mut(&project) else {
            return Ok(Vec::new());
        };
        let mut old = Vec::new();
        for (d, day) in p.days.range_mut(from..before) {
            if day.sealing {
                continue;
            }
            // Spans not flushed yet (taken in before the day passed retention) go with
            // the day: they are not written, and the log they came from is let go at the
            // next flush as usual.
            if let Some(b) = day.buf.take() {
                let n: usize = b
                    .rows
                    .iter()
                    .map(crate::rows::Row::approx_bytes)
                    .sum::<usize>()
                    + b.items.iter().map(|(_, i)| i.len()).sum::<usize>();
                st.buf_bytes = st.buf_bytes.saturating_sub(n);
            }
            let m: usize = day.mbuf.drain(..).map(|p| p.approx_bytes()).sum();
            st.buf_bytes = st.buf_bytes.saturating_sub(m);
            day.sealing = true;
            p.dropping.insert(*d);
            let keys = day
                .files
                .iter()
                .filter_map(|f| f.remote_key().map(str::to_owned))
                .collect();
            old.push((*d, keys));
        }
        (p.dir.clone(), old)
    };
    let mut gone = Vec::new();
    let mut kept = Vec::new();
    let mut failure = None;
    let mut records_done = Vec::new();
    for (d, keys) in old {
        if failure.is_some() {
            kept.push(d);
            continue;
        }
        let path = pdir.join(day::folder(d));
        let marked = match super::cap::mark_drop(&path, faults) {
            Ok(m) => m,
            Err(e) => {
                failure = Some(e);
                kept.push(d);
                continue;
            }
        };
        let mut ok = true;
        for k in &keys {
            let res = faults
                .check("drop.remote")
                .and_then(|()| match &inner.cfg.remote {
                    Some(r) => r.delete(k),
                    None => Err(Error::Remote(format!(
                        "cannot delete {k}: no remote storage is set up"
                    ))),
                });
            if let Err(e) = res {
                if matches!(e, Error::Fault(_)) {
                    failure = Some(e);
                } else {
                    note_error(inner, &e);
                }
                ok = false;
                break;
            }
        }
        if ok {
            gone.push(d);
        } else {
            // The day stays; when its mark cannot be taken away, the next open finishes
            // the deletion instead. Either way the days collected above are released.
            if marked
                && failure.is_none()
                && let Err(e) = super::cap::unmark_drop(&path)
            {
                failure = Some(e);
            }
            kept.push(d);
        }
    }
    {
        let mut guard = inner.state();
        let st = &mut *guard;
        let mut removed = Vec::new();
        if let Some(p) = st.projects.get_mut(&project) {
            for d in &kept {
                if let Some(day) = p.days.get_mut(d) {
                    day.sealing = false;
                }
                p.dropping.remove(d);
            }
            for d in &gone {
                if let Some(day) = p.days.remove(d) {
                    removed.push(day);
                }
                // Deletes waiting on the day go with it.
                let seqs = super::delete::records_of(p, *d);
                records_done.extend(super::delete::day_done(p, *d, &seqs));
            }
        }
        for day in &removed {
            super::cap::unbook(st, project, day);
        }
        super::cap::rebook_dicts(st, project);
    }
    // Days that only ever lived in the buffer have no folder (and the project may have
    // none yet): the project folder is synced only when a day folder left it.
    let mut folders_gone = false;
    let deleted = gone.iter().try_for_each(|d| -> Result<()> {
        folders_gone |= super::cap::delete_marked(&pdir.join(day::folder(*d)), faults)?;
        Ok(())
    });
    if !gone.is_empty() || !kept.is_empty() {
        // Spans that waited for these days go on (to a new day for the deleted ones). A
        // folder whose deletion failed keeps its marker: the next flush into it, or the
        // next open, finishes the deletion first.
        if let Some(p) = inner.state().projects.get_mut(&project) {
            for d in &gone {
                p.dropping.remove(d);
            }
        }
        inner.dropped.notify_all();
        inner.wake.notify_one();
    }
    deleted?;
    for r in &records_done {
        remove(r)?;
    }
    if folders_gone || !records_done.is_empty() {
        sync_dir(&pdir)?;
    }
    if !gone.is_empty() {
        let mut t = lock(&inner.tier);
        t.days_dropped += gone.len() as u64;
        for d in &gone {
            t.retry_at.remove(&(project, *d));
        }
    }
    if let Some(e) = failure {
        return Err(e);
    }
    Ok(gone)
}

/// Applies retention to every project.
pub(super) fn apply_retention(inner: &Inner) -> Result<()> {
    let today = u32::try_from(now(inner) / NS_PER_DAY).unwrap_or(u32::MAX);
    let projects: Vec<i64> = inner.state().projects.keys().copied().collect();
    for p in projects {
        let keep = retention_days(inner, p);
        if keep > 0 {
            drop_days(inner, p, today.saturating_sub(keep))?;
        }
    }
    super::cap::apply(inner)
}

impl Engine {
    /// Disk use, remote use and retention per project and day, for status output.
    #[must_use]
    pub fn storage_report(&self) -> StorageReport {
        let inner = &self.inner;
        let st = inner.state();
        let projects = st
            .projects
            .iter()
            .map(|(pid, p)| {
                let days = p
                    .days
                    .iter()
                    .map(|(d, day)| {
                        let mut u = DayUsage {
                            day: *d,
                            date: day::folder(*d),
                            files: (day.files.len() + day.metric_files.len()) as u64,
                            local_bytes: day.booked,
                            remote_bytes: 0,
                            sealed: (!day.files.is_empty() || !day.metric_files.is_empty())
                                && !day.has_parts(),
                            tiered: false,
                            buffered: day.buffered(),
                            damaged: day.hashes_unread,
                        };
                        for f in &day.files {
                            if f.remote_key().is_some() {
                                u.remote_bytes += f.size;
                                u.tiered = true;
                            }
                        }
                        u
                    })
                    .collect::<Vec<_>>();
                ProjectUsage {
                    project: *pid,
                    retention_days: retention_days(inner, *pid),
                    retention_max_bytes: super::cap::project_cap(inner, *pid),
                    local_bytes: p.booked,
                    remote_bytes: days.iter().map(|d| d.remote_bytes).sum(),
                    days,
                }
            })
            .collect::<Vec<_>>();
        let same_id_spans = st.stats.same_id_spans;
        let spans_past_retention = st.stats.spans_past_retention;
        let hash_lists_unread = st.stats.hash_lists_unread;
        let local_bytes = st.disk_bytes;
        drop(st);
        let retention_max_bytes = super::cap::store_cap(inner);
        let (days_dropped_for_size, bytes_dropped_for_size) = self.dropped_for_size();
        let t = lock(&inner.tier);
        StorageReport {
            same_id_spans,
            spans_past_retention,
            hash_lists_unread,
            local_bytes,
            retention_max_bytes,
            retention_max_bytes_setting: inner.cfg.retention_max_bytes,
            days_dropped_for_size,
            bytes_dropped_for_size,
            remote_bytes: projects.iter().map(|p| p.remote_bytes).sum(),
            default_retention_days: inner.cfg.retention_days,
            remote: inner.cfg.remote.as_ref().map(|r| r.location()),
            tier_after_days: inner.cfg.remote.as_ref().map(|_| inner.cfg.tier_after_days),
            days_tiered: t.uploaded,
            tier_errors: t.upload_errors,
            days_dropped: t.days_dropped,
            remote_orphans: t.orphans,
            last_error: t.last_error.clone(),
            projects,
        }
    }

    /// Uploads one due day to remote storage now, if any. Returns true when a day was
    /// tiered. The background thread does this on its own.
    ///
    /// # Errors
    ///
    /// When the upload or its check fails; the day stays local.
    pub fn tier_once(&self) -> Result<bool> {
        tier_one(&self.inner)
    }

    /// Applies retention (per-project days, else the default) now.
    ///
    /// # Errors
    ///
    /// When a day folder cannot be deleted.
    pub fn apply_retention(&self) -> Result<()> {
        apply_retention(&self.inner)
    }
}
