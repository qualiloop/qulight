//! Back pressure from the write-ahead log: how large the log is, how large it may get, and
//! whether it takes writes at all.
//!
//! The log holds every acknowledged request until the store has taken it in and flushed.
//! When the store falls behind (a backfill faster than it indexes) the log grows; past
//! the limit, requests get 429 (HTTP) or `RESOURCE_EXHAUSTED` with retry info (gRPC) and
//! exporters send again later, instead of the disk filling up. When a write fails anyway
//! (a full disk), the log refuses writes, requests get 503 or `UNAVAILABLE`, and the log
//! tries again by itself (see [`qulight_wal::RETRY_INTERVAL`]), so ingest comes back
//! without a restart once there is room.
//!
//! A task refreshes the numbers every second; requests only read atomics. Each change of
//! state is logged once.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::time::Duration;

use qulight_store::Engine;
use qulight_wal::Wal;

use crate::config::BacklogLimit;
use crate::log;

/// Upper end of the automatic limit: bounds the replay after a crash and the disk taken.
const AUTO_MAX: u64 = 1 << 30;
/// How often the numbers are refreshed.
pub(crate) const REFRESH: Duration = Duration::from_secs(1);
/// While stopped, the log is asked to try again this often, when the disk has room.
const PROBE_EVERY: u32 = 5;
/// Back pressure ends once the log is under this share of the limit (in tenths), so the
/// state does not flip at every segment deleted.
const RESUME_TENTHS: u64 = 9;
/// Seconds clients are asked to wait (`Retry-After`, gRPC `RetryInfo`).
pub(crate) const RETRY_BACKPRESSURE_SECS: u32 = 5;
/// The same while the disk is full.
pub(crate) const RETRY_STOPPED_SECS: u32 = 10;

/// What the log can do right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WalState {
    /// Takes writes.
    Ok,
    /// Over its size limit: requests are refused with 429 until the store catches up.
    Backpressure,
    /// A write failed because the disk is full; it retries by itself.
    StoppedDiskFull,
    /// A write or sync failed for another reason; it retries by itself.
    StoppedError,
}

impl WalState {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Backpressure => "backpressure",
            Self::StoppedDiskFull => "stopped-disk-full",
            Self::StoppedError => "stopped-error",
        }
    }

    fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Backpressure,
            2 => Self::StoppedDiskFull,
            3 => Self::StoppedError,
            _ => Self::Ok,
        }
    }

    fn to_u8(self) -> u8 {
        match self {
            Self::Ok => 0,
            Self::Backpressure => 1,
            Self::StoppedDiskFull => 2,
            Self::StoppedError => 3,
        }
    }

    /// True for the two stopped states.
    pub(crate) fn stopped(self) -> bool {
        matches!(self, Self::StoppedDiskFull | Self::StoppedError)
    }
}

/// A snapshot for `/health` and `/v1/storage`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Report {
    pub(crate) state: WalState,
    /// Bytes of the log on disk.
    pub(crate) backlog_bytes: u64,
    /// The limit in force (`None`: no limit).
    pub(crate) limit_bytes: Option<u64>,
    /// Free bytes on the log's disk at the last check (`None`: unknown).
    pub(crate) free_bytes: Option<u64>,
}

pub(crate) struct Pressure {
    wal: Wal,
    store: Arc<Engine>,
    dir: PathBuf,
    setting: BacklogLimit,
    /// Lower end of the automatic limit: two segments (the store deletes whole segments
    /// before its checkpoint, so the log never shrinks below about one).
    floor: u64,
    /// The limit in force; `u64::MAX` for none.
    limit: AtomicU64,
    /// Free bytes at the last refresh; `u64::MAX` when unknown.
    free: AtomicU64,
    /// The last state seen (and logged).
    state: AtomicU8,
    /// Refreshes since the log stopped.
    stopped_for: AtomicU64,
    /// The largest request the server takes: a probe needs at least this much room.
    probe_room: u64,
    /// Bytes of checked requests on their way into the log (see [`Pressure::room`]).
    pending: AtomicU64,
}

/// Room taken in the log for one request until it is written (see [`Pressure::room`]).
pub(crate) struct Room<'a> {
    p: &'a Pressure,
    len: u64,
}

impl Drop for Room<'_> {
    fn drop(&mut self) {
        self.p.pending.fetch_sub(self.len, Ordering::Relaxed);
    }
}

impl Pressure {
    pub(crate) fn new(
        wal: Wal,
        store: Arc<Engine>,
        setting: BacklogLimit,
        segment_bytes: u64,
        probe_room: u64,
    ) -> Self {
        let dir = wal.dir().to_path_buf();
        let p = Self {
            wal,
            store,
            dir,
            setting,
            floor: segment_bytes.saturating_mul(2),
            limit: AtomicU64::new(u64::MAX),
            free: AtomicU64::new(u64::MAX),
            state: AtomicU8::new(WalState::Ok.to_u8()),
            stopped_for: AtomicU64::new(0),
            probe_room,
            pending: AtomicU64::new(0),
        };
        p.refresh();
        p
    }

    /// The limit for a log of `backlog` bytes with `free` bytes left on its disk.
    fn limit_for(&self, backlog: u64, free: Option<u64>) -> u64 {
        match self.setting {
            BacklogLimit::Off => u64::MAX,
            BacklogLimit::Bytes(n) => n,
            BacklogLimit::Auto => free.map_or(AUTO_MAX, |f| {
                (backlog.saturating_add(f) / 2).clamp(self.floor, AUTO_MAX.max(self.floor))
            }),
        }
    }

    /// Re-reads the log size and the free space, works out the limit, and updates (and
    /// logs) the state. While over the limit the store is asked to flush, so the log
    /// before its checkpoint can go. While stopped, the log is asked every few seconds to
    /// try again, once the disk has room for a request.
    pub(crate) fn refresh(&self) {
        let backlog = self.wal.rescan().unwrap_or_else(|_| self.wal.disk_bytes());
        let free = qulight_wal::free_space(&self.dir).ok();
        self.free.store(free.unwrap_or(u64::MAX), Ordering::Relaxed);
        self.limit
            .store(self.limit_for(backlog, free), Ordering::Relaxed);
        let state = self.state();
        if state == WalState::Backpressure {
            self.store.request_flush();
        }
        if state.stopped() {
            let n = self.stopped_for.fetch_add(1, Ordering::Relaxed) + 1;
            let room = free.is_none_or(|f| f >= self.probe_room);
            if room && n.is_multiple_of(u64::from(PROBE_EVERY)) {
                // An empty append: the writer cuts what was not synced and takes writes
                // again. The next request tells whether the disk really has room.
                let probe = self.wal.append_all(Vec::new());
                tokio::spawn(async move {
                    let _ = probe.await;
                });
            }
        } else {
            self.stopped_for.store(0, Ordering::Relaxed);
        }
    }

    /// Room in the log for a checked request of `len` bytes, right before it is written:
    /// `None` when the log plus the requests on their way in would pass the limit. A
    /// request is admitted while the log is under its limit, but its body may take a while
    /// to arrive, and many may be admitted at once; checking again here keeps the log
    /// under its limit plus one request (the first one on its way in passes while the log
    /// is under its limit, so a request larger than the room left is not refused forever).
    pub(crate) fn room(&self, len: u64) -> Option<Room<'_>> {
        let before = self.pending.fetch_add(len, Ordering::Relaxed);
        let room = Room { p: self, len };
        let limit = self.limit.load(Ordering::Relaxed);
        if limit == u64::MAX {
            return Some(room);
        }
        let backlog = self.wal.disk_bytes();
        let fits = if before == 0 {
            backlog < limit
        } else {
            backlog.saturating_add(before).saturating_add(len) <= limit
        };
        fits.then_some(room)
    }

    /// The state now, from the log's own flag and the size estimate (no system call).
    /// Logs a change of state.
    pub(crate) fn state(&self) -> WalState {
        let prev = WalState::from_u8(self.state.load(Ordering::Relaxed));
        let now = match self.wal.stopped() {
            Some(s) if s.disk_full => WalState::StoppedDiskFull,
            Some(_) => WalState::StoppedError,
            None => {
                let backlog = self.wal.disk_bytes();
                let limit = self.limit.load(Ordering::Relaxed);
                let resume = limit / 10 * RESUME_TENTHS;
                if backlog > limit || (prev == WalState::Backpressure && backlog > resume) {
                    WalState::Backpressure
                } else {
                    WalState::Ok
                }
            }
        };
        if now != prev
            && self
                .state
                .compare_exchange(
                    prev.to_u8(),
                    now.to_u8(),
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                )
                .is_ok()
        {
            self.log_change(prev, now);
        }
        now
    }

    fn log_change(&self, prev: WalState, now: WalState) {
        let r = self.report_with(now);
        let limit = r
            .limit_bytes
            .map_or_else(|| "none".to_owned(), |l| l.to_string());
        let free = r
            .free_bytes
            .map_or_else(|| "unknown".to_owned(), |f| f.to_string());
        let reason = self.wal.stopped().map_or_else(String::new, |s| s.reason);
        match now {
            WalState::Ok => log::info(format_args!(
                "write-ahead log: {} -> ok, taking requests again (log {} bytes, limit {limit}, free {free})",
                prev.as_str(),
                r.backlog_bytes
            )),
            WalState::Backpressure => log::warn(format_args!(
                "write-ahead log: over its size limit, answering 429 until the store catches up (log {} bytes, limit {limit}, free {free})",
                r.backlog_bytes
            )),
            WalState::StoppedDiskFull => log::error(format_args!(
                "write-ahead log: the disk is full, answering 503 and retrying by itself once there is room (log {} bytes, free {free}): {reason}",
                r.backlog_bytes
            )),
            WalState::StoppedError => log::error(format_args!(
                "write-ahead log: a write failed, answering 503 and retrying by itself (log {} bytes): {reason}",
                r.backlog_bytes
            )),
        }
    }

    fn report_with(&self, state: WalState) -> Report {
        let limit = self.limit.load(Ordering::Relaxed);
        let free = self.free.load(Ordering::Relaxed);
        Report {
            state,
            backlog_bytes: self.wal.disk_bytes(),
            limit_bytes: (limit != u64::MAX).then_some(limit),
            free_bytes: (free != u64::MAX).then_some(free),
        }
    }

    /// The numbers and state now.
    pub(crate) fn report(&self) -> Report {
        let state = self.state();
        self.report_with(state)
    }
}

/// Refreshes `pressure` every [`REFRESH`] until `shutdown` changes.
pub(crate) async fn run(pressure: Arc<Pressure>, mut shutdown: tokio::sync::watch::Receiver<bool>) {
    let mut tick = tokio::time::interval(REFRESH);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = tick.tick() => pressure.refresh(),
            _ = shutdown.changed() => break,
        }
    }
}
