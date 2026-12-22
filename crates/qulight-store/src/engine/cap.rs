//! Retention by size: a cap on the local bytes of the store and of each project.
//!
//! # The running total
//!
//! Every day keeps the bytes it was last counted at ([`Day::booked`]), every project the
//! sum of its days plus its dictionaries ([`Project::booked`]), and the store the sum of
//! its projects ([`State::disk_bytes`]). The sizes come from what the engine already
//! holds in memory for each file (no file system call): a flush adds the size of the
//! files it wrote; a seal, a digest, tiering and dictionary changes count their day (or
//! project) again from its few files; dropping a day takes its count off. Opening the
//! store counts everything once from the day folders it lists anyway. So checking the
//! cap costs a comparison, never a scan of the folders.
//!
//! # Deleting for size
//!
//! After age retention, while a project is over its own cap or the store over its cap,
//! the oldest whole day is deleted through the same code as age retention
//! ([`super::tier::drop_range`]): remote objects of a tiered day first, then the local
//! folder. The current UTC day (and any later one, from a client clock that is ahead) is
//! never deleted; when it alone is over the cap a warning says so.
//!
//! # Crash safety of a deletion
//!
//! A day folder to delete first gets a `DROPPING` marker (temporary name, sync, rename).
//! Its files go next and the marker last, so a crash leaves either a whole day, or a
//! folder with the marker. Opening the store finishes such a folder: remote objects of
//! its stubs first (when that fails the marker goes and the day stays, as in a live
//! pass), then the files. A day is never left half deleted and read as data.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use super::{Day, Inner, Recovery, State, lock, tier};
use crate::day::{self, NS_PER_DAY};
use crate::error::{Error, Result};
use crate::files::{remove, sync_dir, write_durable};
use crate::remote::Remote;

/// Marker of a day folder being deleted.
pub(super) const DROP_MARKER: &str = "DROPPING";
const DROP_MAGIC: [u8; 8] = *b"PLDROP01";
/// Share of the cap at which a warning says the store is near it.
const NEAR_PERCENT: u64 = 90;
/// At most one warning of each kind this often.
const TELL_EVERY: Duration = Duration::from_secs(3600);
/// Deletions for size are told at most this often (with the count since the last line).
const TELL_DROPS_EVERY: Duration = Duration::from_secs(60);
/// `auto` leaves this share of the room (store plus free space at start) free ...
const AUTO_RESERVE_PERCENT: u64 = 10;
/// ... and at least this many bytes.
const AUTO_RESERVE_MIN: u64 = 1 << 30;

/// The cap on the local bytes of the store.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SizeCap {
    /// No cap.
    #[default]
    Off,
    /// A fixed number of bytes.
    Bytes(u64),
    /// Set once, when the store opens: what the store holds plus the free space of its
    /// disk, less a reserve of 10% of that (at least 1 GiB), and never less than what the
    /// store already holds. So a new store may grow until about 90% of the disk it could
    /// use is used, and opening a store never deletes anything by itself. When the free
    /// space cannot be read there is no cap.
    Auto,
}

impl SizeCap {
    /// The setting as written in a config file: `off`, `auto` or a byte count.
    #[must_use]
    pub fn as_setting(&self) -> String {
        match self {
            Self::Off => "off".to_owned(),
            Self::Auto => "auto".to_owned(),
            Self::Bytes(n) => n.to_string(),
        }
    }
}

/// The cap under `auto`, and when the operator was last told about the caps.
#[derive(Debug, Default)]
pub(super) struct CapState {
    /// The `auto` cap has been worked out ...
    auto_known: bool,
    /// ... as this (`None`: the free space could not be read).
    auto: Option<u64>,
    /// Days deleted for size since open.
    pub(super) days_dropped: u64,
    /// Bytes those days held.
    pub(super) bytes_dropped: u64,
    /// Deleted for size since the last line told (days, bytes, newest date).
    untold: (u64, u64, Option<u32>),
    drops_told: Option<u64>,
    near_told: Option<u64>,
    today_told: Option<u64>,
}

fn ns(d: Duration) -> u64 {
    u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)
}

fn due(last: Option<u64>, now: u64, every: Duration) -> bool {
    last.is_none_or(|t| now.saturating_sub(t) >= ns(every))
}

fn warn(inner: &Inner, line: &str) {
    if let Some(w) = &inner.cfg.warn {
        w(line);
    }
}

fn info(inner: &Inner, line: &str) {
    if let Some(i) = &inner.cfg.info {
        i(line);
    }
}

// ---------------------------------------------------------------------------------------
// The running total

/// Adds `bytes` (a file just written) to the day's count and the totals above it.
pub(super) fn book(st: &mut State, project: i64, d: u32, bytes: u64) {
    let Some(p) = st.projects.get_mut(&project) else {
        return;
    };
    let Some(day) = p.days.get_mut(&d) else {
        return;
    };
    day.booked += bytes;
    p.booked += bytes;
    st.disk_bytes += bytes;
}

/// Counts a day again from its files (after a seal, a digest, tiering).
pub(super) fn rebook(st: &mut State, project: i64, d: u32) {
    let Some(p) = st.projects.get_mut(&project) else {
        return;
    };
    let Some(day) = p.days.get_mut(&d) else {
        return;
    };
    let now = day.local_bytes();
    let was = std::mem::replace(&mut day.booked, now);
    p.booked = p.booked.saturating_sub(was) + now;
    st.disk_bytes = st.disk_bytes.saturating_sub(was) + now;
}

/// Counts a project's dictionaries again.
pub(super) fn rebook_dicts(st: &mut State, project: i64) {
    let Some(p) = st.projects.get_mut(&project) else {
        return;
    };
    let now = p.dict_bytes();
    let was = std::mem::replace(&mut p.dict_booked, now);
    p.booked = p.booked.saturating_sub(was) + now;
    st.disk_bytes = st.disk_bytes.saturating_sub(was) + now;
}

/// Takes a removed day's count off its project and the store.
pub(super) fn unbook(st: &mut State, project: i64, day: &Day) {
    if let Some(p) = st.projects.get_mut(&project) {
        p.booked = p.booked.saturating_sub(day.booked);
    }
    st.disk_bytes = st.disk_bytes.saturating_sub(day.booked);
}

/// Counts everything from scratch: on open, once the day folders are listed.
pub(super) fn book_all(st: &mut State) {
    let mut total = 0;
    for p in st.projects.values_mut() {
        p.dict_booked = p.dict_bytes();
        p.booked = p.dict_booked;
        for day in p.days.values_mut() {
            day.booked = day.local_bytes();
            p.booked += day.booked;
        }
        total += p.booked;
    }
    st.disk_bytes = total;
}

/// The totals counted again from the files in memory, and whether they match the running
/// ones (for tests).
pub(super) fn recount(st: &State) -> (u64, bool) {
    let mut total = 0;
    let mut same = true;
    for p in st.projects.values() {
        let mut sum = p.dict_bytes();
        same &= p.dict_booked == sum;
        for day in p.days.values() {
            let n = day.local_bytes();
            same &= day.booked == n;
            sum += n;
        }
        same &= p.booked == sum;
        total += sum;
    }
    (total, same && st.disk_bytes == total)
}

// ---------------------------------------------------------------------------------------
// The caps

/// The store's cap now, `None` for no cap.
pub(super) fn store_cap(inner: &Inner) -> Option<u64> {
    match inner.cfg.retention_max_bytes {
        SizeCap::Off => None,
        SizeCap::Bytes(n) => Some(n),
        SizeCap::Auto => auto_cap(inner),
    }
}

/// A project's own cap, `None` for none.
pub(super) fn project_cap(inner: &Inner, project: i64) -> Option<u64> {
    inner
        .cfg
        .project_retention_max_bytes
        .get(&project)
        .copied()
        .filter(|n| *n > 0)
}

fn auto_cap(inner: &Inner) -> Option<u64> {
    {
        let c = lock(&inner.cap);
        if c.auto_known {
            return c.auto;
        }
    }
    // Worked out once, from what the store holds when its folders are open.
    let held = inner.state().disk_bytes;
    let free = match &inner.cfg.free_space {
        Some(f) => f(&inner.cfg.dir),
        None => qulight_wal::free_space(&inner.cfg.dir).ok(),
    };
    let cap = free.map(|free| {
        let room = held.saturating_add(free);
        let reserve = (room / 100 * AUTO_RESERVE_PERCENT).max(AUTO_RESERVE_MIN);
        room.saturating_sub(reserve).max(held)
    });
    let mut c = lock(&inner.cap);
    if !c.auto_known {
        c.auto_known = true;
        c.auto = cap;
        drop(c);
        match cap {
            Some(n) => info(
                inner,
                &format!(
                    "store size cap (auto): {n} bytes (the store holds {held} bytes, {} bytes free); oldest days are deleted past it",
                    free.unwrap_or(0)
                ),
            ),
            None => warn(
                inner,
                "store size cap (auto): the free disk space could not be read, so there is no cap; set retention_max_bytes to a size",
            ),
        }
        return cap;
    }
    c.auto
}

/// The oldest day before `today` that may be deleted, of `project` or (with `None`) of
/// any project, and not in `skip`.
fn oldest(st: &State, project: Option<i64>, today: u32, skip: &[(i64, u32)]) -> Option<(i64, u32)> {
    let mut best: Option<(u32, i64)> = None;
    for (pid, p) in &st.projects {
        if project.is_some_and(|x| x != *pid) {
            continue;
        }
        let first = p
            .days
            .range(..today)
            .find(|(d, day)| !day.sealing && !skip.contains(&(*pid, **d)))
            .map(|(d, _)| *d);
        if let Some(d) = first
            && best.is_none_or(|b| (d, *pid) < b)
        {
            best = Some((d, *pid));
        }
    }
    best.map(|(d, p)| (p, d))
}

/// Deletes whole days, oldest first, while a project is over its cap or the store over
/// its cap. Never the current UTC day.
///
/// # Errors
///
/// When a day folder cannot be deleted.
pub(super) fn apply(inner: &Inner) -> Result<()> {
    let now = (inner.cfg.clock)();
    let today = u32::try_from(now / NS_PER_DAY).unwrap_or(u32::MAX);
    let mut skip: Vec<(i64, u32)> = Vec::new();
    let capped: Vec<(i64, u64)> = {
        let st = inner.state();
        st.projects
            .keys()
            .filter_map(|p| project_cap(inner, *p).map(|c| (*p, c)))
            .collect()
    };
    for (p, cap) in capped {
        cut(inner, Some(p), cap, today, now, &mut skip)?;
    }
    if let Some(cap) = store_cap(inner) {
        cut(inner, None, cap, today, now, &mut skip)?;
    }
    tell_drops(inner, now, false);
    Ok(())
}

/// Bytes of `project` (or the store) as counted.
fn used(st: &State, project: Option<i64>) -> u64 {
    match project {
        Some(p) => st.projects.get(&p).map_or(0, |x| x.booked),
        None => st.disk_bytes,
    }
}

fn cut(
    inner: &Inner,
    project: Option<i64>,
    cap: u64,
    today: u32,
    now: u64,
    skip: &mut Vec<(i64, u32)>,
) -> Result<()> {
    loop {
        let (bytes, pick) = {
            let st = inner.state();
            let bytes = used(&st, project);
            if bytes <= cap {
                break;
            }
            (bytes, oldest(&st, project, today, skip))
        };
        let Some((p, d)) = pick else {
            // Only the current day (or days still being sealed or tiered) left.
            let mut c = lock(&inner.cap);
            if due(c.today_told, now, TELL_EVERY) {
                c.today_told = Some(now);
                drop(c);
                let whose =
                    project.map_or_else(|| "the store".to_owned(), |p| format!("project {p}"));
                warn(
                    inner,
                    &format!(
                        "{whose} holds {bytes} bytes, over its size cap of {cap} bytes, and only the current day (or days being sealed) is left to delete; the current day is never deleted, so raise the cap or free disk space"
                    ),
                );
            }
            return Ok(());
        };
        let before = inner
            .state()
            .projects
            .get(&p)
            .and_then(|x| x.days.get(&d))
            .map_or(0, |x| x.booked);
        if tier::drop_range(inner, p, d, d.saturating_add(1))?.is_empty() {
            // Being worked on, or its remote copy could not be deleted: the next pass
            // tries again.
            skip.push((p, d));
            continue;
        }
        let mut c = lock(&inner.cap);
        c.days_dropped += 1;
        c.bytes_dropped += before;
        c.untold.0 += 1;
        c.untold.1 += before;
        c.untold.2 = Some(c.untold.2.map_or(d, |x| x.max(d)));
    }
    near(inner, project, cap, now);
    Ok(())
}

/// Warns (at most once an hour) when the store is at 90% of its cap or more.
fn near(inner: &Inner, project: Option<i64>, cap: u64, now: u64) {
    if project.is_some() {
        return;
    }
    let bytes = inner.state().disk_bytes;
    if cap == 0 || bytes.saturating_mul(100) < cap.saturating_mul(NEAR_PERCENT) {
        return;
    }
    let mut c = lock(&inner.cap);
    if !due(c.near_told, now, TELL_EVERY) {
        return;
    }
    c.near_told = Some(now);
    drop(c);
    warn(
        inner,
        &format!(
            "the store holds {bytes} bytes, {}% of its size cap of {cap} bytes; past the cap the oldest days are deleted",
            bytes.saturating_mul(100) / cap
        ),
    );
}

/// Tells the days deleted for size since the last line (at most once a minute, or now
/// with `force`).
fn tell_drops(inner: &Inner, now: u64, force: bool) {
    let mut c = lock(&inner.cap);
    if c.untold.0 == 0 || !(force || due(c.drops_told, now, TELL_DROPS_EVERY)) {
        return;
    }
    let (n, bytes, newest) = std::mem::take(&mut c.untold);
    c.drops_told = Some(now);
    drop(c);
    warn(
        inner,
        &format!(
            "deleted {n} day(s) ({bytes} bytes, up to {}) to keep the store under its size cap",
            newest.map_or_else(String::new, day::folder)
        ),
    );
}

// ---------------------------------------------------------------------------------------
// Deleting a day folder

/// Marks a day folder as being deleted (durable before anything is deleted).
pub(super) fn mark_drop(dir: &Path, faults: &crate::fault::Faults) -> Result<bool> {
    if !dir.is_dir() {
        return Ok(false);
    }
    write_durable(&dir.join(DROP_MARKER), DROP_MAGIC, &[], faults, "drop.mark")?;
    Ok(true)
}

/// Takes the marker away again (the day stays).
pub(super) fn unmark_drop(dir: &Path) -> Result<()> {
    remove(&dir.join(DROP_MARKER))?;
    sync_dir(dir)
}

/// Finishes the local deletion of `dir` when it still holds a deletion marker (one stat
/// otherwise). Its remote objects went before the folder was marked for good.
pub(super) fn finish_marked(dir: &Path, faults: &crate::fault::Faults) -> Result<()> {
    if dir.join(DROP_MARKER).exists() {
        delete_marked(dir, faults)?;
    }
    Ok(())
}

/// Deletes a marked day folder: every file, the marker last, then the folder. Returns
/// true when a folder was deleted, so the caller syncs its parent only then (a day that
/// never reached disk has no folder, and may have no project folder either).
pub(super) fn delete_marked(dir: &Path, faults: &crate::fault::Faults) -> Result<bool> {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(Error::io(format!("listing {}", dir.display()), e)),
    };
    for e in entries {
        let e = e.map_err(|e| Error::io(format!("listing {}", dir.display()), e))?;
        if e.file_name() == DROP_MARKER {
            continue;
        }
        faults.check("drop.file")?;
        let path = e.path();
        if e.file_type().is_ok_and(|t| t.is_dir()) {
            std::fs::remove_dir_all(&path)
                .map_err(|e| Error::io(format!("deleting {}", path.display()), e))?;
        } else {
            remove(&path)?;
        }
    }
    faults.check("drop.marker")?;
    remove(&dir.join(DROP_MARKER))?;
    match std::fs::remove_dir(dir) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(Error::io(format!("deleting {}", dir.display()), e)),
    }
}

/// On open: finishes the deletion of a day folder a crash cut short. Returns true when
/// the folder is gone; false when it holds no marker, or when the remote copy of a
/// tiered file could not be deleted (the marker is taken away and the day stays).
pub(super) fn finish_drop(
    dir: &Path,
    remote: Option<&Arc<dyn Remote>>,
    rec: &mut Recovery,
) -> Result<bool> {
    if !dir.join(DROP_MARKER).exists() {
        return Ok(false);
    }
    let mut keys = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if tier::parse_stub_name(&name).is_some()
                && let Ok(s) = tier::open_stub(&e.path(), None)
                && let Some(k) = s.remote_key()
            {
                keys.push(k.to_owned());
            }
        }
    }
    for k in &keys {
        let ok = remote.is_some_and(|r| r.delete(k).is_ok());
        if !ok {
            unmark_drop(dir)?;
            return Ok(false);
        }
    }
    delete_marked(dir, &crate::fault::Faults::none())?;
    if let Some(parent) = dir.parent() {
        sync_dir(parent)?;
    }
    rec.drops_finished += 1;
    Ok(true)
}

impl super::Engine {
    /// Deletes whole days, oldest first, while a project or the store is over its size
    /// cap (see [`SizeCap`]); never the current UTC day. The background thread does this
    /// after age retention.
    ///
    /// # Errors
    ///
    /// When a day folder cannot be deleted.
    pub fn apply_size_cap(&self) -> Result<()> {
        apply(&self.inner)
    }

    /// Local bytes of the store as kept by the running total (the log not included).
    #[must_use]
    pub fn disk_bytes(&self) -> u64 {
        self.inner.state().disk_bytes
    }

    /// For tests: the local bytes counted again from the files the engine holds, and
    /// whether every running total (day, project, store) matches that count.
    #[doc(hidden)]
    #[must_use]
    pub fn recount_disk_bytes(&self) -> (u64, bool) {
        recount(&self.inner.state())
    }

    /// The store's size cap now (`None`: no cap). Under `auto` it is worked out the
    /// first time it is asked for.
    #[must_use]
    pub fn size_cap(&self) -> Option<u64> {
        store_cap(&self.inner)
    }

    /// Days deleted for size since open, and the bytes they held.
    #[must_use]
    pub fn dropped_for_size(&self) -> (u64, u64) {
        let c = lock(&self.inner.cap);
        (c.days_dropped, c.bytes_dropped)
    }
}
