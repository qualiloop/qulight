//! The engine: tails the write-ahead log into a bounded write buffer, flushes it as part
//! files per project and day, seals each finished day into one recompressed segment, and
//! answers trace and session lookups from the buffer and the files together.
//!
//! # Crash safety
//!
//! - The write-ahead log is the source of truth until a flush is committed. A flush
//!   writes one part file per project and day (temporary name, sync, rename), then the
//!   checkpoint (log position and flush number, same way). Recovery deletes parts newer
//!   than the checkpoint and replays the log from the checkpoint position, so a crash at
//!   any step neither loses nor doubles a span.
//! - A sealed file lists the files it replaces. It is synced and renamed before they are
//!   deleted, and recovery deletes whatever a sealed file lists, so a crash during
//!   sealing leaves either the inputs or the sealed file, never both in use.
//! - Temporary files are deleted on open. Every block, row group, index and summary has
//!   a CRC, so damage is reported instead of returned as data.
//!
//! # Memory
//!
//! The write buffer is capped by bytes ([`StoreConfig::buffer_bytes`]); a log record is
//! taken in span by span and the buffer is flushed between its spans when full (the
//! checkpoint then records which spans of that record are done, by trace and span id, so
//! a replay by another normaliser version that cuts the record into spans in another
//! order or number neither loses nor doubles one), so the cap is passed by at most one
//! span. Dedup maps cost about 20 bytes per distinct item of the open
//! days; sealing streams its inputs through a bounded sort buffer and one content block
//! at a time; lookups hold a small entry per matching row, then build results in windows
//! of 128 records.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use qulight_normalise::Normaliser;
use qulight_wal::{Position, WalReader};

use crate::codec::{Reader, put_var};
use crate::day::{self, NS_PER_DAY};
use crate::dedup::Dedup;
use crate::digest::{self, DigestBuilder};
use crate::error::{Error, Result};
use crate::fault::Faults;
use crate::files::{read_durable, remove, sync_dir, write_durable};
use crate::filter::{session_key, trace_key};
use crate::gate::HeavyGate;
use crate::merge::{self, Key};
use crate::metrics::{MKind, MetricFile, MetricPoint, MetricWriteOptions, MetricWriter};
use crate::record::{FLAG_FRAGMENT, Hash, SpanRecord, hash};
use crate::remote::Remote;
use crate::rows::Row;
use crate::segment::{
    ITEM_BODY, ITEM_CHUNK, ITEM_CHUNKED, Kind, Segment, SegmentWriter, WriteOptions, block_items,
};
use crate::textidx;
use crate::totals;
use crate::{Sink, SpanStore, Stats};

mod cap;
mod delete;
mod scan;
mod search;
mod tier;
pub use cap::SizeCap;
pub use delete::{Deleted, MAX_IDS, MAX_PENDING, PendingDelete};
pub use scan::{DigestSink, Keep, OtherDays, SharedSink, SharedSpan};
pub use search::{DayScanPos, DaySearch, Needle, contains_ci};

const CHECKPOINT: &str = "CHECKPOINT";
const CHECKPOINT_MAGIC: [u8; 8] = *b"PLCKPT01";
const DICT_MAGIC_V1: [u8; 8] = *b"PLDICT01";
/// Dictionary files since retraining: the held-out ratio (f64), then the dictionary.
const DICT_MAGIC: [u8; 8] = *b"PLDICT02";
/// A seal merges fragments of at most this many spans (lookups merge the rest).
const MAX_MERGE_KEYS: usize = 1 << 16;
/// How long one tick goes on building digests of days not sealed yet, one after another.
const PRE_DIGEST_TICK: Duration = Duration::from_secs(3);
/// Lookups build and hand over this many results at a time.
const LOOKUP_WINDOW: usize = 128;
/// Decoded row groups a lookup keeps for its next window.
const LOOKUP_CACHE_BYTES: usize = 4 << 20;
const LOCK: &str = "LOCK";

/// Settings of the engine. [`StoreConfig::new`] gives the defaults.
#[derive(Clone)]
pub struct StoreConfig {
    /// Folder of the engine's files.
    pub dir: PathBuf,
    /// Folder of the write-ahead log to tail.
    pub wal_dir: PathBuf,
    /// The log writer's durable end, when the writer runs in this process: the engine
    /// then never reads a record before its append was acknowledged (a record whose sync
    /// failed is cut, and must not be stored).
    pub wal_limit: Option<qulight_wal::DurableEnd>,
    /// Largest log record accepted (as configured for the log writer).
    pub max_record_bytes: u32,
    /// The write buffer is flushed to part files once it holds this many bytes.
    pub buffer_bytes: usize,
    /// ... or once its oldest span is this old.
    pub flush_after: Duration,
    /// ... or once this many log bytes were read since the last flush (bounds replay).
    pub flush_log_bytes: u64,
    /// A day is sealed once it ended this long ago (UTC) ...
    pub seal_after: Duration,
    /// ... and got no new span for this long.
    pub seal_idle: Duration,
    /// ... or, for a day that keeps getting a few late spans and so is never idle, once
    /// its oldest span not sealed yet waited this long (counted from when the day was due,
    /// and never shorter than `seal_idle`). The same cap applies to the digest built
    /// before the seal. Spans that come after the seal go to part files and are sealed
    /// into the day again, by the same rules.
    pub seal_max_wait: Duration,
    /// A day's dedup map (hashes of its stored content) is forgotten once the day got no
    /// new span for this long (or `seal_idle`, if shorter), and read back from the day's
    /// files when it gets one.
    pub dedup_idle: Duration,
    /// When the dedup maps of all days hold more than this, those of the days written
    /// longest ago are forgotten (the newest is kept).
    pub dedup_bytes: usize,
    /// A seal builds the day digest in passes over trace id ranges of about this many
    /// rows each, so its trace entries stay small (a few hundred bytes per trace).
    pub digest_pass_rows: usize,
    /// Content block size in sealed files (before compression).
    pub sealed_block_bytes: usize,
    /// zstd level of sealed files.
    pub sealed_level: i32,
    /// zstd window log of sealed files, also the cap of its match tables, to bound
    /// compressor memory (0: zstd's choice).
    pub sealed_window_log: u32,
    /// Content block size in part files.
    pub part_block_bytes: usize,
    /// zstd level of part files.
    pub part_level: i32,
    /// Row group size cap (rows encoded, before compression).
    pub group_bytes: usize,
    /// Row group row cap.
    pub group_rows: usize,
    /// Sealing sorts rows by session, trace and start in runs of this many bytes.
    pub sort_bytes: usize,
    /// Size of the per-project zstd dictionary.
    pub dict_bytes: usize,
    /// Sample bytes the dictionary is trained on.
    pub train_bytes: usize,
    /// Bodies over this size are split into content-defined chunks (`FastCDC`).
    pub chunk_threshold: usize,
    /// Days older than this many days are deleted (0 keeps everything).
    pub retention_days: u32,
    /// Per-project retention in days, by project id, over `retention_days` (0 keeps
    /// everything).
    pub project_retention_days: BTreeMap<i64, u32>,
    /// Most bytes the store keeps on local disk; past it, whole days are deleted, oldest
    /// first, never the current UTC day (see [`SizeCap`]). The write-ahead log does not
    /// count: it has its own cap.
    pub retention_max_bytes: SizeCap,
    /// Most local bytes per project, by project id, checked as well as
    /// `retention_max_bytes`.
    pub project_retention_max_bytes: BTreeMap<i64, u64>,
    /// Remote storage for sealed days (tiering); `None` keeps everything local.
    pub remote: Option<Arc<dyn Remote>>,
    /// Sealed days older than this many days move to `remote`.
    pub tier_after_days: u32,
    /// Background sealing and tiering run only while this returns true (the server
    /// uses it to hold them back while many request bytes are in memory).
    pub may_work: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    /// A project's dictionary is retrained when a day's content compresses this much
    /// worse with it than the held-out sample did when it was trained (0.2: 20% worse).
    pub dict_drift: f64,
    /// A day with deleted traces is written again without them (purged) this long after
    /// the first delete waiting (see [`Engine::delete_traces`]).
    pub purge_after: Duration,
    /// Keep every metric series, not only the LLM and coding-agent ones (see
    /// [`crate::metrics`]).
    pub keep_all_metrics: bool,
    /// Run the background thread (tail, flush, seal, retention). Without it the owner
    /// calls [`Engine::tick`].
    pub background: bool,
    /// With the background thread: open the day folders on it, after [`Engine::open`]
    /// returned, so a server can take writes (into its log) at once; every read waits
    /// until they are open. [`Engine::recovery`] tells what opening them found.
    pub open_days_in_background: bool,
    /// Current time in ns since the Unix epoch.
    pub clock: Arc<dyn Fn() -> u64 + Send + Sync>,
    /// Fault injection (tests).
    pub faults: Arc<Faults>,
    /// Told about things the operator should know of, as one line of plain text (the
    /// server logs them as warnings). Called from the store's threads, rarely.
    pub warn: Option<WarnHook>,
    /// Told about normal events worth a line in the log (the server logs them as info),
    /// like the size cap `auto` worked out.
    pub info: Option<WarnHook>,
    /// For tests: free space of the store's folder in place of the file system's (for
    /// [`SizeCap::Auto`]).
    #[doc(hidden)]
    pub free_space: Option<FreeSpaceHook>,
    /// For tests: changes what the normaliser made of a log record before it is stored,
    /// to stand in for another normaliser version.
    #[doc(hidden)]
    pub normalised_hook: Option<NormalisedHook>,
}

/// See [`StoreConfig::warn`].
pub type WarnHook = Arc<dyn Fn(&str) + Send + Sync>;

/// See [`StoreConfig::free_space`].
pub type FreeSpaceHook = Arc<dyn Fn(&Path) -> Option<u64> + Send + Sync>;

/// See [`StoreConfig::normalised_hook`].
pub type NormalisedHook = Arc<dyn Fn(&mut Vec<qulight_normalise::Span>) + Send + Sync>;

impl std::fmt::Debug for StoreConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoreConfig")
            .field("dir", &self.dir)
            .field("wal_dir", &self.wal_dir)
            .field("buffer_bytes", &self.buffer_bytes)
            .finish_non_exhaustive()
    }
}

fn system_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
}

impl StoreConfig {
    /// Defaults for an engine in `dir` tailing the log in `wal_dir`.
    pub fn new(dir: impl Into<PathBuf>, wal_dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            wal_dir: wal_dir.into(),
            wal_limit: None,
            max_record_bytes: qulight_wal::DEFAULT_MAX_RECORD_BYTES,
            buffer_bytes: 4 << 20,
            flush_after: Duration::from_secs(300),
            flush_log_bytes: 256 << 20,
            seal_after: Duration::from_secs(3600),
            seal_idle: Duration::from_secs(600),
            seal_max_wait: Duration::from_secs(3600),
            dedup_idle: Duration::from_secs(60),
            dedup_bytes: 8 << 20,
            digest_pass_rows: 1 << 17,
            sealed_block_bytes: 1 << 20,
            // Level 9, not 19: sealing one 10M day (333,000 spans) took 72 s instead of
            // 815 s (measured, one thread), for a sealed file 6.4% larger. At 19, sealing
            // fell hours behind a 10M month with queries running.
            sealed_level: 9,
            // 512 KiB: measured on the synthetic corpora, the seal peak drops from 26.8
            // to 18.7 MiB (5 KB spans) and 24.6 to 16.3 MiB (50 KB spans) for 0.5% and
            // 0.2% more bytes on disk.
            sealed_window_log: 19,
            part_block_bytes: 256 << 10,
            part_level: 3,
            group_bytes: 1 << 20,
            group_rows: 4096,
            // 1 MiB runs instead of 4 MiB: 4.6 MiB less at the seal peak, same size.
            sort_bytes: 1 << 20,
            dict_bytes: 64 << 10,
            train_bytes: 1 << 20,
            chunk_threshold: 64 << 10,
            retention_days: 0,
            project_retention_days: BTreeMap::new(),
            retention_max_bytes: SizeCap::Off,
            project_retention_max_bytes: BTreeMap::new(),
            remote: None,
            tier_after_days: 7,
            may_work: None,
            dict_drift: 0.2,
            purge_after: Duration::from_secs(3600),
            keep_all_metrics: false,
            background: true,
            open_days_in_background: false,
            clock: Arc::new(system_now),
            faults: Arc::new(Faults::none()),
            warn: None,
            info: None,
            free_space: None,
            normalised_hook: None,
        }
    }
}

/// What opening the engine found and cleaned up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recovery {
    /// Log position replay starts from.
    pub checkpoint: Position,
    /// Last committed flush.
    pub flush_seq: u64,
    /// Temporary files deleted (writes cut short by a crash).
    pub temp_files_deleted: usize,
    /// Part files deleted because their flush was not committed (replayed from the log).
    pub uncommitted_parts_deleted: usize,
    /// Files deleted because a sealed file already replaces them.
    pub merged_inputs_deleted: usize,
    /// Files that do not check out, renamed to `*.damaged` and left out.
    pub damaged: Vec<PathBuf>,
    /// Day folders whose deletion (by retention) a crash cut short, finished on open.
    pub drops_finished: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Checkpoint {
    pos: Position,
    flush_seq: u64,
    /// Spans of the log record at `pos` that are already in committed parts (a large
    /// record is flushed span by span, so the buffer never passes its cap by a whole
    /// record).
    skip: u64,
    /// The [`span_key`] of each of those spans. Empty in a checkpoint written before
    /// keys were kept: then the first `skip` spans are the ones done.
    done: Vec<u64>,
}

impl Default for Checkpoint {
    fn default() -> Self {
        Self {
            pos: Position::START,
            flush_seq: 0,
            skip: 0,
            done: Vec::new(),
        }
    }
}

/// Identifies a span within a log record: its trace and span id. Kept in the checkpoint
/// for spans of a record cut short by a flush, so that the replay finds them again even
/// when a newer normaliser turns the record into spans in another order or number.
fn span_key(span: &qulight_normalise::Span) -> u64 {
    let mut h = blake3::Hasher::new();
    h.update(span.trace_id.as_bytes());
    h.update(&[0]);
    h.update(span.span_id.as_bytes());
    let mut k = [0u8; 8];
    k.copy_from_slice(&h.finalize().as_bytes()[..8]);
    u64::from_le_bytes(k)
}

/// Which spans of the record a replay starts in are already in committed parts.
struct Resume {
    /// From an old checkpoint without keys: the first this many spans.
    first: u64,
    /// Keys still to be met, with how many spans of each are done.
    keys: HashMap<u64, u32>,
}

impl Resume {
    fn new(skip: u64, done: &[u64]) -> Self {
        let mut keys = HashMap::new();
        if done.len() as u64 == skip {
            for &k in done {
                *keys.entry(k).or_insert(0) += 1;
            }
            Self { first: 0, keys }
        } else {
            Self { first: skip, keys }
        }
    }

    /// Whether span `i` (with `key`) of the record is already in committed parts.
    fn done(&mut self, i: u64, key: u64) -> bool {
        if i < self.first {
            return true;
        }
        match self.keys.get_mut(&key) {
            Some(n) if *n > 0 => {
                *n -= 1;
                true
            }
            _ => false,
        }
    }
}

struct DayBuf {
    first_ord: u32,
    hashes: Vec<Hash>,
    items: Vec<(u8, Vec<u8>)>,
    rows: Vec<Row>,
}

/// The digest file of a day's sealed file (see [`crate::digest`]).
#[derive(Debug, Clone)]
struct DayDigest {
    generation: u64,
    path: PathBuf,
    size: u64,
}

/// The digest and totals of a day not sealed yet: they describe its part files up to
/// sequence `seq` (all of them when built).
#[derive(Debug, Clone)]
struct PreDigest {
    seq: u64,
    digest: PathBuf,
    totals: PathBuf,
    size: u64,
}

/// Parsed names of the digest and totals of part files up to a sequence.
fn pre_name(kind: &str, seq: u64) -> String {
    format!("p{kind}-{seq:016}.pld")
}

fn parse_pre_name(name: &str) -> Option<(bool, u64)> {
    let (digest, rest) = if let Some(r) = name.strip_prefix("pdigest-") {
        (true, r)
    } else {
        (false, name.strip_prefix("ptotals-")?)
    };
    let n = rest.strip_suffix(".pld")?;
    if n.len() != 16 || !n.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    n.parse().ok().map(|s| (digest, s))
}

/// What a day's digest describes: its files, and whether they are all the day holds.
pub(crate) struct Cover {
    /// The digest file.
    pub(crate) digest: PathBuf,
    /// The totals file, when there is one.
    pub(crate) totals: Option<PathBuf>,
    /// The files the digest describes: the sealed file, or the part files up to the
    /// sequence it was built at.
    pub(crate) files: Vec<Arc<Segment>>,
    /// No other file and no buffered row: digest and totals answer for the whole day.
    pub(crate) whole: bool,
}

impl Cover {
    /// Whether the digest describes file `f`.
    pub(crate) fn has(&self, f: &Arc<Segment>) -> bool {
        self.files.iter().any(|c| Arc::ptr_eq(c, f))
    }
}

struct Day {
    /// Committed files, ordered by first ordinal.
    files: Vec<Arc<Segment>>,
    /// Digest of the sealed file, when it has one.
    digest: Option<DayDigest>,
    /// Totals of the sealed file (see [`crate::totals`]), when it has them.
    totals: Option<DayDigest>,
    /// Digest and totals of the day's part files, built once the day is over and before
    /// it is sealed (see [`build_pre_digest`]).
    pre: Option<PreDigest>,
    /// Newest part sequence a digest before the seal failed for: not tried again until
    /// newer parts come.
    pre_failed: Option<u64>,
    /// Committed metric files.
    metric_files: Vec<Arc<MetricFile>>,
    next_ord: u32,
    dedup: Option<Dedup>,
    buf: Option<DayBuf>,
    /// Metric points not flushed yet.
    mbuf: Vec<MetricPoint>,
    last_write: u64,
    /// When the oldest write not sealed yet came (clock ns); `None` after a seal took
    /// every write in, and after open (the day then counts as idle until a new write).
    waiting_since: Option<u64>,
    sealing: bool,
    /// Dictionaries that segment files of the day renamed to `*.damaged` were written
    /// with ([`UNKNOWN_DICT`] when a file's dictionary could not be read), found on open.
    damaged_dicts: Vec<u32>,
    /// The content hashes of one of its files could not be read (a damaged hash list, a
    /// tiered file while the remote is down): spans were stored without deduplicating
    /// their content against that file. Reported as damaged; cleared when the day is
    /// sealed again or the store reopens.
    hashes_unread: bool,
    /// Bytes of the day's text search index file.
    search_bytes: u64,
    /// Bytes of files of the day renamed `*.damaged` (kept for inspection).
    damaged_bytes: u64,
    /// The day's local bytes as counted in the running totals ([`Project::booked`],
    /// [`State::disk_bytes`]).
    booked: u64,
    /// Deletes of traces stored in the day's files, not purged yet (see [`delete`]).
    tombs: Vec<delete::DayTomb>,
    /// A seal is writing the day again without deleted traces: new spans of the day do
    /// not share content with its older files meanwhile.
    purging: bool,
}

/// In [`Day::damaged_dicts`]: a damaged file whose dictionary is not known.
const UNKNOWN_DICT: u32 = u32::MAX;

impl Day {
    fn new() -> Self {
        Self {
            files: Vec::new(),
            digest: None,
            totals: None,
            pre: None,
            pre_failed: None,
            metric_files: Vec::new(),
            next_ord: 0,
            dedup: None,
            buf: None,
            mbuf: Vec::new(),
            last_write: 0,
            waiting_since: None,
            sealing: false,
            damaged_dicts: Vec::new(),
            hashes_unread: false,
            search_bytes: 0,
            damaged_bytes: 0,
            booked: 0,
            tombs: Vec::new(),
            purging: false,
        }
    }

    /// When the day is due to be written again without its deleted traces: `after` past
    /// the oldest delete waiting. `None` without one.
    fn purge_at(&self, after: Duration) -> Option<u64> {
        let after = u64::try_from(after.as_nanos()).unwrap_or(u64::MAX);
        self.tombs.iter().map(|t| t.at.saturating_add(after)).min()
    }

    /// Local bytes of the day's files, from what is known in memory (no file system
    /// call): segment files or stubs, metric files, digests, totals, the text index and
    /// damaged files.
    fn local_bytes(&self) -> u64 {
        self.files.iter().map(|f| f.local_size).sum::<u64>()
            + self.metric_files.iter().map(|m| m.size).sum::<u64>()
            + self.digest.as_ref().map_or(0, |g| g.size)
            + self.totals.as_ref().map_or(0, |g| g.size)
            + self.pre.as_ref().map_or(0, |g| g.size)
            + self.search_bytes
            + self.damaged_bytes
    }

    /// The day's valid digest and what it describes: the digest of its sealed file, or,
    /// for a day never sealed, the digest of its part files built before the seal.
    fn cover(&self) -> Option<Cover> {
        // A digest written before a delete still counts the deleted traces.
        if !self.tombs.is_empty() {
            return None;
        }
        let whole = |n: usize| self.buf.is_none() && n == self.files.len();
        if let Some(g) = &self.digest {
            let f = self
                .files
                .iter()
                .find(|f| f.summary.kind == Kind::Sealed && f.summary.seq == g.generation)?;
            return Some(Cover {
                digest: g.path.clone(),
                totals: self
                    .totals
                    .as_ref()
                    .filter(|t| t.generation == g.generation)
                    .map(|t| t.path.clone()),
                files: vec![Arc::clone(f)],
                whole: whole(1),
            });
        }
        let p = self.pre.as_ref()?;
        if self.files.iter().any(|f| f.summary.kind == Kind::Sealed) {
            return None;
        }
        let files: Vec<Arc<Segment>> = self
            .files
            .iter()
            .filter(|f| f.summary.kind == Kind::Part && f.summary.seq <= p.seq)
            .cloned()
            .collect();
        if files.is_empty() {
            return None;
        }
        Some(Cover {
            digest: p.digest.clone(),
            totals: Some(p.totals.clone()),
            whole: whole(files.len()),
            files,
        })
    }

    fn has_span_parts(&self) -> bool {
        self.files.iter().any(|f| f.summary.kind == Kind::Part)
    }

    fn has_metric_parts(&self) -> bool {
        self.metric_files.iter().any(|f| f.kind == MKind::Part)
    }

    fn has_parts(&self) -> bool {
        self.has_span_parts() || self.has_metric_parts()
    }

    fn buffered(&self) -> bool {
        self.buf.is_some() || !self.mbuf.is_empty()
    }

    /// Whether the day waited long enough at `now` for work that may start at `due`
    /// (clock ns): it got no new span for `seal_idle`, or its oldest write not sealed yet
    /// waited `seal_max_wait` (at least `seal_idle`) since `due` or since that write,
    /// whichever is later.
    fn waited(&self, cfg: &StoreConfig, now: u64, due: u64) -> bool {
        let ns = |d: Duration| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX);
        if now.saturating_sub(self.last_write) >= ns(cfg.seal_idle) {
            return true;
        }
        let cap = ns(cfg.seal_max_wait.max(cfg.seal_idle));
        self.waiting_since
            .is_some_and(|w| now.saturating_sub(w.max(due)) >= cap)
    }
}

struct Dict {
    bytes: Arc<Vec<u8>>,
    dec: Arc<zstd::dict::DecoderDictionary<'static>>,
    /// Compression ratio of the held-out sample when trained (None for dictionaries
    /// written before this was recorded: the first check sets it).
    baseline: Option<f64>,
}

struct Project {
    dir: PathBuf,
    days: BTreeMap<u32, Day>,
    dicts: BTreeMap<u32, Dict>,
    /// Dictionaries `*.damaged` files were written with (see [`Day::damaged_dicts`]):
    /// kept, so the files can still be read by hand.
    damaged_dicts: HashSet<u32>,
    /// Local bytes of the project as counted in the running total: its days' `booked`
    /// plus its dictionaries.
    booked: u64,
    /// Dictionary bytes in `booked`.
    dict_booked: u64,
    /// Days being deleted (see [`tier::drop_range`]), from the moment they are claimed
    /// until their folder is gone. A span for one of them waits in the log (or, from
    /// [`Engine::append`], waits for the deletion): taken in, it would be deleted with
    /// the folder or be deduplicated against files about to go.
    dropping: BTreeSet<u32>,
    /// Records of deletes not purged on every day yet, by sequence (see [`delete`]).
    tombs: BTreeMap<u64, delete::TombFile>,
}

impl Project {
    /// Bytes of the project's own files: dictionaries and delete records.
    fn dict_bytes(&self) -> u64 {
        self.dicts
            .values()
            .map(|d| d.bytes.len() as u64)
            .sum::<u64>()
            + self.tombs.values().map(|t| t.size).sum::<u64>()
    }
}

struct State {
    applied: Position,
    /// Spans of the record at `applied` already taken in.
    applied_skip: u64,
    /// Their [`span_key`]s.
    applied_done: Vec<u64>,
    committed: Checkpoint,
    projects: BTreeMap<i64, Project>,
    buf_bytes: usize,
    buf_since: Option<u64>,
    log_bytes_since: u64,
    /// The log record a span stopped at to read content hashes from remote storage.
    fetch_at: Option<Position>,
    /// Model calls stored lately, by response id (one call sent twice by two
    /// instrumentations in separate requests is counted once).
    recent_calls: crate::recent::RecentCalls,
    stats: Stats,
    /// When the last warning about spans sharing ids was given (clock ns).
    same_id_told: Option<u64>,
    /// When spans past retention were last told to the operator (clock ns).
    past_retention_told: Option<u64>,
    /// Where the log ended when the engine opened: records before it are replayed without
    /// telling the observer (`None` once passed).
    quiet_until: Option<Position>,
    failed: Option<String>,
    /// The day folders are open (see [`StoreConfig::open_days_in_background`]).
    loaded: bool,
    /// Local bytes of the whole store (the log and the catalog not included), kept up to
    /// date as files are written and deleted and counted once from the day folders on
    /// open (see [`cap`]).
    disk_bytes: u64,
}

struct Inner {
    cfg: StoreConfig,
    wal: WalReader,
    norm: Normaliser,
    state: Mutex<State>,
    wake: Condvar,
    stop: AtomicBool,
    /// Set by [`Engine::request_flush`]: flush (and trim the log) on the next round.
    flush_wanted: AtomicBool,
    seal_lock: Mutex<()>,
    /// One heavy reader at a time: a seal's digest phase or a query reading several days
    /// from their rows.
    heavy: Arc<HeavyGate>,
    tier: Mutex<tier::TierState>,
    /// The size cap: its value under `auto`, and when the operator was last told.
    cap: Mutex<cap::CapState>,
    observer: RwLock<Option<Observer>>,
    /// Signalled once the day folders are open.
    loaded: Condvar,
    /// Signalled when a deletion of days ends (see [`Project::dropping`]).
    dropped: Condvar,
    /// What opening found.
    recovery: Mutex<Recovery>,
    _lock: fs::File,
}

impl Inner {
    /// The state, once the day folders are open.
    fn state(&self) -> MutexGuard<'_, State> {
        let st = lock(&self.state);
        if st.loaded {
            return st;
        }
        self.loaded
            .wait_while(st, |s| !s.loaded)
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Opens the day folders (on the background thread, when opening was put off).
    fn open_days(&self) {
        let (flush_seq, done) = {
            let st = lock(&self.state);
            (st.committed.flush_seq, st.loaded)
        };
        if done {
            return;
        }
        let mut rec = lock(&self.recovery).clone();
        let res = load_projects(&self.cfg.dir, flush_seq, self.cfg.remote.as_ref(), &mut rec);
        let mut st = lock(&self.state);
        match res {
            Ok(projects) => {
                st.projects = projects;
                cap::book_all(&mut st);
                st.stats.damaged_files = rec.damaged.len() as u64;
            }
            Err(e) => st.failed = Some(format!("opening the store: {e}")),
        }
        st.loaded = true;
        *lock(&self.recovery) = rec;
        drop(st);
        self.loaded.notify_all();
    }
}

/// Called with each span as it is added (project, span), from the thread that adds it,
/// while the engine is locked: it must return quickly and must not call the engine.
pub type Observer = Arc<dyn Fn(i64, &SpanRecord) + Send + Sync>;

/// The storage engine. Cheap to share behind an [`Arc`]; all methods take `&self`.
pub struct Engine {
    inner: Arc<Inner>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

/// A single query whose acknowledged log records were applied before it took
/// a query slot. Later arrivals need not be replayed while that slot is held.
/// Other threads may still update the store, so this is not a frozen snapshot.
#[derive(Debug)]
pub struct PreparedRead(Arc<Engine>);

#[derive(Clone, Copy)]
struct ReadScope {
    // Only compare identity, never dereference. PreparedRead owns the engine
    // for the entire scope, including while nested reads run.
    engine: *const Engine,
    single_row_day: bool,
    first: Option<u32>,
}

thread_local! {
    static PREPARED: std::cell::Cell<Option<ReadScope>> = const { std::cell::Cell::new(None) };
}

impl PreparedRead {
    /// Runs one synchronous read on this thread without chasing new log arrivals.
    /// Without the heavy permit, set `single_row_day` to guard against days
    /// losing their digests during the read.
    pub fn run<R>(self, single_row_day: bool, f: impl FnOnce(&Engine) -> R) -> R {
        struct Reset(Option<ReadScope>);
        impl Drop for Reset {
            fn drop(&mut self) {
                PREPARED.set(self.0);
            }
        }
        let _reset = Reset(PREPARED.replace(Some(ReadScope {
            engine: Arc::as_ptr(&self.0),
            single_row_day,
            first: None,
        })));
        f(&self.0)
    }
}

impl Engine {
    /// Take in the log once, ahead of admission to the query pool.
    ///
    /// # Errors
    ///
    /// When the log cannot be applied or the request was cancelled.
    pub fn prepare_read(self: &Arc<Self>) -> Result<PreparedRead> {
        drop(delete::catch_up_all(&self.inner, self.inner.state())?);
        Ok(PreparedRead(Arc::clone(self)))
    }

    fn read_scope(&self) -> Option<ReadScope> {
        PREPARED.get().filter(|s| std::ptr::eq(s.engine, self))
    }

    // Check the same state that supplies the rows: a concurrent deletion
    // can invalidate several digests after the query has chosen its days.
    fn admit_row_day(&self, day: u32) -> Result<()> {
        if let Some(mut scope) = self.read_scope().filter(|s| s.single_row_day) {
            if *scope.first.get_or_insert(day) != day {
                return Err(Error::RowLimit);
            }
            PREPARED.set(Some(scope));
        }
        Ok(())
    }

    fn read_state(&self) -> Result<MutexGuard<'_, State>> {
        crate::cancel::check()?;
        let st = self.inner.state();
        if let Some(f) = &st.failed {
            return Err(Error::Closed(f.clone()));
        }
        if self.read_scope().is_some() {
            Ok(st)
        } else {
            catch_up(&self.inner, st)
        }
    }
}

impl std::fmt::Debug for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Engine")
            .field("dir", &self.inner.cfg.dir)
            .finish_non_exhaustive()
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn io(ctx: impl Into<String>) -> impl FnOnce(std::io::Error) -> Error {
    let ctx = ctx.into();
    move |e| Error::io(ctx, e)
}

impl Engine {
    /// Opens (or creates) the engine in `cfg.dir`, cleans up after a crash, and starts the
    /// background thread when `cfg.background` is set. Spans in the log after the
    /// checkpoint are replayed by the thread, or by the first lookup, whichever comes
    /// first.
    ///
    /// # Errors
    ///
    /// When the folder cannot be created or locked (another process has it open), or the
    /// checkpoint is damaged.
    pub fn open(cfg: StoreConfig) -> Result<(Self, Recovery)> {
        Self::open_with(cfg, Normaliser::new())
    }

    /// [`Engine::open`] with a given normaliser (for example one with the server's price
    /// table).
    ///
    /// # Errors
    ///
    /// As for [`Engine::open`].
    #[allow(clippy::too_many_lines, reason = "the opening steps in order")]
    pub fn open_with(cfg: StoreConfig, norm: Normaliser) -> Result<(Self, Recovery)> {
        qulight_wal::create_private_dir_all(&cfg.dir)
            .map_err(io(format!("creating {}", cfg.dir.display())))?;
        let lock_path = cfg.dir.join(LOCK);
        let lock_file = qulight_wal::private_open_options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock_path)
            .map_err(io(format!("opening {}", lock_path.display())))?;
        match lock_file.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => {
                return Err(Error::Invalid(format!(
                    "storage folder {} is in use by another process",
                    cfg.dir.display()
                )));
            }
            Err(fs::TryLockError::Error(e)) => {
                return Err(Error::io(format!("locking {}", lock_path.display()), e));
            }
        }
        let committed = read_checkpoint(&cfg.dir)?;
        // A checkpoint write a crash cut short (the next write would replace it anyway).
        let ckpt_tmp = cfg.dir.join(CHECKPOINT).with_extension("tmp");
        let stale_ckpt = ckpt_tmp.exists();
        if stale_ckpt {
            remove(&ckpt_tmp)?;
        }
        let mut rec = Recovery {
            checkpoint: committed.pos,
            flush_seq: committed.flush_seq,
            temp_files_deleted: usize::from(stale_ckpt),
            uncommitted_parts_deleted: 0,
            merged_inputs_deleted: 0,
            damaged: Vec::new(),
            drops_finished: 0,
        };
        let later = cfg.background && cfg.open_days_in_background;
        let projects = if later {
            BTreeMap::new()
        } else {
            load_projects(&cfg.dir, committed.flush_seq, cfg.remote.as_ref(), &mut rec)?
        };
        let stats = Stats {
            damaged_files: rec.damaged.len() as u64,
            ..Stats::default()
        };
        let shared = State {
            applied: committed.pos,
            applied_skip: committed.skip,
            applied_done: committed.done.clone(),
            committed,
            projects,
            buf_bytes: 0,
            buf_since: None,
            log_bytes_since: 0,
            fetch_at: None,
            recent_calls: crate::recent::RecentCalls::default(),
            stats,
            same_id_told: None,
            past_retention_told: None,
            quiet_until: None,
            failed: None,
            loaded: !later,
            disk_bytes: 0,
        };
        let mut shared = shared;
        cap::book_all(&mut shared);
        shared.quiet_until = log_end_at_open(&cfg, shared.applied);
        let inner = Arc::new(Inner {
            wal: match &cfg.wal_limit {
                Some(limit) => {
                    WalReader::new(&cfg.wal_dir, cfg.max_record_bytes).with_limit(limit.clone())
                }
                None => WalReader::new(&cfg.wal_dir, cfg.max_record_bytes),
            },
            norm,
            state: Mutex::new(shared),
            wake: Condvar::new(),
            stop: AtomicBool::new(false),
            flush_wanted: AtomicBool::new(false),
            seal_lock: Mutex::new(()),
            heavy: Arc::new(HeavyGate::default()),
            tier: Mutex::new(tier::TierState::default()),
            cap: Mutex::new(cap::CapState::default()),
            observer: RwLock::new(None),
            loaded: Condvar::new(),
            dropped: Condvar::new(),
            recovery: Mutex::new(rec.clone()),
            _lock: lock_file,
            cfg,
        });
        let thread = if inner.cfg.background {
            let i = Arc::clone(&inner);
            Some(
                std::thread::Builder::new()
                    .name("qulight-store".to_owned())
                    .spawn(move || run(&i))
                    .map_err(io("starting the storage thread"))?,
            )
        } else {
            None
        };
        Ok((
            Self {
                inner,
                thread: Mutex::new(thread),
            },
            rec,
        ))
    }

    /// Nonblocking readiness for upgrade probes. A busy store can be probed again.
    #[must_use]
    pub fn ready(&self) -> bool {
        self.inner
            .state
            .try_lock()
            .is_ok_and(|st| st.loaded && st.failed.is_none())
    }

    /// What opening the engine found and cleaned up. When the day folders open in the
    /// background (see [`StoreConfig::open_days_in_background`]), waits until they are.
    #[must_use]
    pub fn recovery(&self) -> Recovery {
        drop(self.inner.state());
        lock(&self.inner.recovery).clone()
    }

    /// Sets (or with `None` removes) the function told about each span as it is added,
    /// for live views. Spans of records the log already held when the engine opened are
    /// not told: they were stored, and told, before the restart.
    pub fn set_observer(&self, observer: Option<Observer>) {
        *self
            .inner
            .observer
            .write()
            .unwrap_or_else(PoisonError::into_inner) = observer;
    }

    /// Tells the background thread that the log has new records.
    pub fn notify(&self) {
        self.inner.wake.notify_one();
    }

    /// Asks the background thread to flush on its next round, whatever the buffer holds,
    /// so the log before the checkpoint can be deleted. The server calls it while the log
    /// is over its size limit.
    pub fn request_flush(&self) {
        self.inner.flush_wanted.store(true, Ordering::SeqCst);
        self.inner.wake.notify_one();
    }

    /// One round of background work: tail the log, flush when due, seal one due day,
    /// apply retention. The background thread calls this; without it, call it yourself.
    ///
    /// # Errors
    ///
    /// The first error met.
    pub fn tick(&self) -> Result<()> {
        tick(&self.inner)
    }

    /// Adds span records directly, bypassing the log: they are visible at once but only
    /// durable after the next flush. For tools and benchmarks; the server goes through
    /// the log.
    ///
    /// # Errors
    ///
    /// When a flush the buffer needed fails.
    pub fn append(&self, project: i64, received: u64, spans: Vec<SpanRecord>) -> Result<()> {
        let mut st = self.inner.state();
        // Not from the log, so the buffer can be flushed between any two spans: a large
        // batch never holds more than the buffer cap plus one span.
        for span in spans {
            let mut span = span;
            while let Some((w, back)) = apply(&self.inner, &mut st, project, received, span, true)?
            {
                match w {
                    Wait::Fetch(f) => {
                        drop(st);
                        let loaded = load_dedup_of(&f.files);
                        st = self.inner.state();
                        install_dedup(&self.inner, &mut st, &f, loaded);
                    }
                    Wait::Drop { project, day } => {
                        st = self
                            .inner
                            .dropped
                            .wait_while(st, |s| dropping(s, project, day))
                            .unwrap_or_else(PoisonError::into_inner);
                    }
                }
                span = back;
            }
            maybe_flush(&self.inner, &mut st, false)?;
        }
        Ok(())
    }

    /// Writes the buffer to part files now.
    ///
    /// # Errors
    ///
    /// When the flush fails.
    pub fn flush(&self) -> Result<()> {
        let mut st = catch_up(&self.inner, self.inner.state())?;
        flush(&self.inner, &mut st)
    }

    /// Seals one day of a project now (flushing first), whether or not it is due.
    /// Returns false when there was nothing to seal.
    ///
    /// # Errors
    ///
    /// When writing the sealed file fails; the day's files are left as they were.
    pub fn seal(&self, project: i64, day: u32) -> Result<bool> {
        seal_day(&self.inner, project, day)
    }

    /// Seals every day that has part files, now.
    ///
    /// # Errors
    ///
    /// The first seal that fails.
    pub fn seal_all(&self) -> Result<usize> {
        let days: Vec<(i64, u32)> = {
            let mut st = catch_up(&self.inner, self.inner.state())?;
            flush(&self.inner, &mut st)?;
            st.projects
                .iter()
                .flat_map(|(p, pr)| {
                    pr.days
                        .iter()
                        .filter(|(_, d)| d.has_parts())
                        .map(|(d, _)| (*p, *d))
                })
                .collect()
        };
        let mut n = 0;
        for (p, d) in days {
            if seal_day(&self.inner, p, d)? {
                n += 1;
            }
        }
        Ok(n)
    }

    /// Days a project has data for, as far as the log was taken in: call
    /// [`SpanStore::sync`] first to include what it confirmed since.
    #[must_use]
    pub fn days(&self, project: i64) -> Vec<u32> {
        let st = self.inner.state();
        st.projects
            .get(&project)
            .map_or_else(Vec::new, |p| p.days.keys().copied().collect())
    }

    /// Stops the background thread, takes in what the log holds and flushes it. Further
    /// calls fail with [`Error::Closed`].
    ///
    /// # Errors
    ///
    /// When the last catch-up or flush fails (the log still has the spans).
    pub fn close(&self) -> Result<()> {
        self.stop_thread();
        let st = self.inner.state();
        if st.failed.is_some() {
            return Ok(());
        }
        let res = catch_up(&self.inner, st);
        let mut st = match res {
            Ok(st) => st,
            Err(e) => {
                self.inner.state().failed = Some("closed".to_owned());
                return Err(e);
            }
        };
        let res = flush(&self.inner, &mut st);
        st.failed = Some("closed".to_owned());
        res
    }

    fn stop_thread(&self) {
        self.inner.stop.store(true, Ordering::SeqCst);
        self.inner.wake.notify_all();
        if let Some(t) = lock(&self.thread).take() {
            let _ = t.join();
        }
    }

    /// Metric points of a project with `from <= time < to` (ns since the Unix epoch),
    /// the unflushed ones included, day by day. Points the log holds are taken in first.
    ///
    /// # Errors
    ///
    /// On I/O errors and damaged files, or what `sink` returns.
    pub fn metrics(
        &self,
        project: i64,
        from: u64,
        to: u64,
        sink: &mut dyn FnMut(MetricPoint) -> Result<()>,
    ) -> Result<()> {
        let days: Vec<(Vec<Arc<MetricFile>>, Vec<MetricPoint>)> = {
            let st = self.read_state()?;
            let Some(p) = st.projects.get(&project) else {
                return Ok(());
            };
            p.days
                .values()
                .map(|d| {
                    let mem = d
                        .mbuf
                        .iter()
                        .filter(|x| (from..to).contains(&x.time))
                        .cloned()
                        .collect();
                    (d.metric_files.clone(), mem)
                })
                .filter(|(f, m): &(Vec<Arc<MetricFile>>, Vec<MetricPoint>)| {
                    !f.is_empty() || !m.is_empty()
                })
                .collect()
        };
        for (files, mem) in days {
            for f in &files {
                for g in &f.groups {
                    if g.max_time < from || g.min_time >= to {
                        continue;
                    }
                    for x in f.group(g)? {
                        if (from..to).contains(&x.time) {
                            sink(x)?;
                        }
                    }
                }
            }
            for x in mem {
                sink(x)?;
            }
        }
        Ok(())
    }

    fn lookup(&self, project: i64, want: &Want, sink: &mut Sink<'_>) -> Result<()> {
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
            let by_session = matches!(want, Want::Session(_));
            for d in p.days.values() {
                let files: Vec<usize> = (0..d.files.len())
                    .filter(|&i| want.may_be_in(&d.files[i]))
                    .collect();
                let mut mem_rows = Vec::new();
                let mut mem_items = HashMap::new();
                if let Some(b) = &d.buf {
                    for r in &b.rows {
                        // Session lookups also take fragments without a session: they
                        // are kept if their span turns out to be in the session.
                        let candidate = by_session
                            && r.rec.session.is_empty()
                            && r.rec.flags & FLAG_FRAGMENT != 0;
                        if candidate || want.matches(&r.rec.trace_id, &r.rec.session) {
                            mem_rows.push(r.clone());
                        }
                    }
                    // Items the buffered rows need (and the chunks of chunked ones).
                    let mut need: Vec<u32> = mem_rows
                        .iter()
                        .flat_map(|r| r.refs.iter().copied())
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
                if files.is_empty() && mem_rows.is_empty() && !by_session {
                    continue;
                }
                // Content of matching rows may sit in any file of the day.
                days.push(DaySnap {
                    files,
                    all: d.files.clone(),
                    mem_rows,
                    mem_items,
                });
            }
            (days, dicts)
        };
        emit_in_order(&days, &dicts, want, sink)
    }
}

/// What a lookup needs of one day, taken under the lock.
struct DaySnap {
    /// Files (indexes into `all`) that may hold matching rows.
    files: Vec<usize>,
    /// Every file of the day (content can sit in any).
    all: Vec<Arc<Segment>>,
    mem_rows: Vec<Row>,
    mem_items: HashMap<u32, (u8, Vec<u8>)>,
}

/// Where a matching row is: the k-th match of a row group (`frag`: in the search for
/// fragments of a session's spans), or a buffered row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Src {
    Group {
        file: usize,
        group: usize,
        k: usize,
        frag: bool,
    },
    Mem(usize),
}

/// A matching row, without its content.
#[derive(Debug, Clone, Copy)]
struct Hit {
    start: u64,
    key: Key,
    order: (bool, u64),
    day: usize,
    src: Src,
}

impl Hit {
    fn of(r: &Row, day: usize, src: Src) -> Self {
        Self {
            start: r.rec.start,
            key: merge::key(&r.rec),
            order: merge::order(&r.rec),
            day,
            src,
        }
    }
}

/// Finds every matching row, merges the rows of each span, and hands the records over
/// by start time, building content for [`LOOKUP_WINDOW`] records at a time. Memory: one
/// small entry per match, plus the rows and content of one window.
#[allow(
    clippy::too_many_lines,
    reason = "one pass: find, order, then build in windows"
)]
fn emit_in_order(
    days: &[DaySnap],
    dicts: &HashMap<u32, Arc<zstd::dict::DecoderDictionary<'static>>>,
    want: &Want,
    sink: &mut Sink<'_>,
) -> Result<()> {
    let keep = |t: &[u8; 16], s: &str| want.matches(t, s);
    let mut hits = Vec::new();
    let mut indexes: HashMap<(usize, usize), crate::segment::Index> = HashMap::new();
    for (di, d) in days.iter().enumerate() {
        for &fi in &d.files {
            let f = &d.all[fi];
            let idx = f.index()?;
            for (gi, g) in idx.groups.iter().enumerate() {
                if !want.may_be_in_group(g) {
                    continue;
                }
                for (k, r) in f.group(g, &keep)?.iter().enumerate() {
                    hits.push(Hit::of(
                        r,
                        di,
                        Src::Group {
                            file: fi,
                            group: gi,
                            k,
                            frag: false,
                        },
                    ));
                }
            }
            indexes.insert((di, fi), idx);
        }
        for (k, r) in d.mem_rows.iter().enumerate() {
            if want.matches(&r.rec.trace_id, &r.rec.session) {
                hits.push(Hit::of(r, di, Src::Mem(k)));
            }
        }
    }
    // A session's spans may have fragments that carry no session id: look for them by
    // the spans' trace ids.
    let spans: HashSet<Key> = hits.iter().map(|h| h.key).collect();
    let traces: Vec<[u8; 16]> = {
        let t: HashSet<[u8; 16]> = spans.iter().map(|k| k.0).collect();
        t.into_iter().collect()
    };
    let is_frag = |r: &Row| r.rec.flags & FLAG_FRAGMENT != 0 && spans.contains(&merge::key(&r.rec));
    let trace_set: HashSet<[u8; 16]> = traces.iter().copied().collect();
    let keep_frag = |t: &[u8; 16], s: &str| s.is_empty() && trace_set.contains(t);
    if matches!(want, Want::Session(_)) && !spans.is_empty() {
        let any = |f: &crate::filter::KeyFilter| traces.iter().any(|t| f.may_contain(trace_key(t)));
        for (di, d) in days.iter().enumerate() {
            for (fi, f) in d.all.iter().enumerate() {
                if !any(f.traces()) {
                    continue;
                }
                if let std::collections::hash_map::Entry::Vacant(e) = indexes.entry((di, fi)) {
                    e.insert(f.index()?);
                }
                let idx = &indexes[&(di, fi)];
                for (gi, g) in idx.groups.iter().enumerate() {
                    if !any(&g.traces) {
                        continue;
                    }
                    for (k, r) in f.group(g, &keep_frag)?.iter().enumerate() {
                        if is_frag(r) {
                            hits.push(Hit::of(
                                r,
                                di,
                                Src::Group {
                                    file: fi,
                                    group: gi,
                                    k,
                                    frag: true,
                                },
                            ));
                        }
                    }
                }
            }
            for (k, r) in d.mem_rows.iter().enumerate() {
                if !want.matches(&r.rec.trace_id, &r.rec.session) && is_frag(r) {
                    hits.push(Hit::of(r, di, Src::Mem(k)));
                }
            }
        }
    }
    // The rows of one span next to each other, the span itself first.
    hits.sort_by_key(|h| (h.key, h.order));
    let mut outs: Vec<(u64, Key, std::ops::Range<usize>)> = Vec::new();
    let mut i = 0;
    while i < hits.len() {
        let mut j = i + 1;
        while j < hits.len() && hits[j].key == hits[i].key {
            j += 1;
        }
        let start = if hits[i].start != 0 {
            hits[i].start
        } else {
            hits[i..j]
                .iter()
                .map(|h| h.start)
                .filter(|&s| s != 0)
                .min()
                .unwrap_or(0)
        };
        outs.push((start, hits[i].key, i..j));
        i = j;
    }
    outs.sort_by_key(|o| (o.0, o.1));
    let mut cache: HashMap<(usize, Src), Vec<Row>> = HashMap::new();
    let mut cache_bytes = 0usize;
    let mut resolvers: HashMap<usize, Resolver<'_>> = HashMap::new();
    for window in outs.chunks(LOOKUP_WINDOW) {
        let mut rows: HashMap<usize, Row> = HashMap::new();
        for (_, _, range) in window {
            for h in range.clone() {
                let hit = hits[h];
                let d = &days[hit.day];
                let row = match hit.src {
                    Src::Mem(k) => d.mem_rows[k].clone(),
                    Src::Group {
                        file,
                        group,
                        k,
                        frag,
                    } => {
                        let at = (
                            hit.day,
                            Src::Group {
                                file,
                                group,
                                k: 0,
                                frag,
                            },
                        );
                        if !cache.contains_key(&at) {
                            let g = indexes
                                .get(&(hit.day, file))
                                .and_then(|i| i.groups.get(group))
                                .ok_or_else(|| Error::Corrupt("lookup group missing".to_owned()))?;
                            let got = if frag {
                                d.all[file].group(g, &keep_frag)?
                            } else {
                                d.all[file].group(g, &keep)?
                            };
                            let n: usize = got.iter().map(Row::approx_bytes).sum();
                            if cache_bytes + n > LOOKUP_CACHE_BYTES {
                                cache.clear();
                                cache_bytes = 0;
                            }
                            cache_bytes += n;
                            cache.insert(at, got);
                        }
                        cache
                            .get(&at)
                            .and_then(|g| g.get(k))
                            .cloned()
                            .ok_or_else(|| {
                                Error::Corrupt("row group changed during a lookup".to_owned())
                            })?
                    }
                };
                rows.insert(h, row);
            }
        }
        let mut by_day: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
        for (_, _, range) in window {
            for h in range.clone() {
                by_day.entry(hits[h].day).or_default().push(h);
            }
        }
        let mut got: HashMap<usize, HashMap<u32, (u8, Vec<u8>)>> = HashMap::new();
        for (day, hs) in by_day {
            let res = resolvers
                .entry(day)
                .or_insert_with(|| Resolver::new(&days[day].all, dicts));
            let need: Vec<&Row> = hs.iter().filter_map(|h| rows.get(h)).collect();
            got.insert(day, res.load(&need, &days[day].mem_items)?);
        }
        for (_, _, range) in window {
            let mut recs = Vec::with_capacity(range.len());
            for h in range.clone() {
                let day = hits[h].day;
                let row = rows
                    .remove(&h)
                    .ok_or_else(|| Error::Corrupt("lookup row missing".to_owned()))?;
                let empty = HashMap::new();
                recs.push(build(
                    row,
                    got.get(&day).unwrap_or(&empty),
                    &days[day].mem_items,
                )?);
            }
            if let Some(r) = merge::merge_group(recs) {
                sink(r)?;
            }
        }
    }
    Ok(())
}

impl Drop for Engine {
    /// Stops the background thread without flushing (the log keeps everything); call
    /// [`Engine::close`] for a clean stop.
    fn drop(&mut self) {
        self.stop_thread();
    }
}

impl SpanStore for Engine {
    fn sync(&self) -> Result<()> {
        self.read_state().map(drop)
    }

    fn trace(&self, project: i64, trace_id: &[u8; 16], sink: &mut Sink<'_>) -> Result<()> {
        self.lookup(project, &Want::Trace(*trace_id), sink)
    }

    fn session(&self, project: i64, session: &str, sink: &mut Sink<'_>) -> Result<()> {
        if session.is_empty() {
            return Ok(());
        }
        self.lookup(project, &Want::Session(session.to_owned()), sink)
    }

    fn drop_days_before(&self, project: i64, day: u32) -> Result<usize> {
        drop_days(&self.inner, project, day)
    }

    fn stats(&self) -> Stats {
        let st = self.inner.state();
        let mut s = st.stats.clone();
        s.buffer_bytes = st.buf_bytes as u64;
        s.dedup_bytes = st
            .projects
            .values()
            .flat_map(|p| p.days.values())
            .filter_map(|d| d.dedup.as_ref())
            .map(|d| d.heap_bytes() as u64)
            .sum();
        s.filter_bytes = st
            .projects
            .values()
            .flat_map(|p| p.days.values())
            .flat_map(|d| &d.files)
            .map(|f| f.filter_bytes() as u64)
            .sum();
        s.files = st
            .projects
            .values()
            .flat_map(|p| p.days.values())
            .map(|d| d.files.len() as u64)
            .sum();
        s
    }
}

enum Want {
    Trace([u8; 16]),
    Traces(HashSet<[u8; 16]>),
    Session(String),
}

impl Want {
    fn matches(&self, t: &[u8; 16], s: &str) -> bool {
        match self {
            Self::Trace(id) => id == t,
            Self::Traces(ids) => ids.contains(t),
            Self::Session(id) => id == s,
        }
    }

    fn may_be_in(&self, f: &Segment) -> bool {
        match self {
            Self::Trace(id) => f.traces().may_contain(trace_key(id)),
            Self::Traces(ids) => ids.iter().any(|id| f.traces().may_contain(trace_key(id))),
            Self::Session(s) => f.sessions().may_contain(session_key(s)),
        }
    }

    fn may_be_in_group(&self, g: &crate::segment::GroupRef) -> bool {
        match self {
            Self::Trace(id) => g.traces.may_contain(trace_key(id)),
            Self::Traces(ids) => ids.iter().any(|id| g.traces.may_contain(trace_key(id))),
            Self::Session(s) => g.sessions.may_contain(session_key(s)),
        }
    }
}

/// Orders a day's files by the item ordinals they hold. Files without items (a flush of
/// spans whose content was all stored before) sort before others at the same start, so
/// a search by ordinal stays monotonic.
/// File names of the text search index and the word index of sealed generation
/// `generation`.
fn index_names(generation: u64) -> [String; 2] {
    [
        textidx::file_name(generation),
        textidx::word_file_name(generation),
    ]
}

fn sort_files(files: &mut [Arc<Segment>]) {
    files.sort_by_key(|f| {
        (
            f.summary.first_ord,
            f.summary.end_ord(),
            f.summary.kind,
            f.summary.seq,
        )
    });
}

fn chunk_ords(manifest: &[u8]) -> Result<Vec<u32>> {
    let mut r = Reader::new(manifest, "chunk list");
    let n = r.len(manifest.len())?;
    (0..n).map(|_| r.u32()).collect()
}

/// Fetches content items of one day by ordinal, reading each needed block once.
struct Resolver<'a> {
    files: &'a [Arc<Segment>],
    dicts: &'a HashMap<u32, Arc<zstd::dict::DecoderDictionary<'static>>>,
    indexes: HashMap<usize, crate::segment::Index>,
}

impl<'a> Resolver<'a> {
    fn new(
        files: &'a [Arc<Segment>],
        dicts: &'a HashMap<u32, Arc<zstd::dict::DecoderDictionary<'static>>>,
    ) -> Self {
        Self {
            files,
            dicts,
            indexes: HashMap::new(),
        }
    }

    fn file_of(&self, o: u32) -> Option<usize> {
        let i = self.files.partition_point(|f| f.summary.end_ord() <= o);
        (i < self.files.len() && self.files[i].summary.first_ord <= o).then_some(i)
    }

    /// Reads the items `ords` into `got`.
    fn fetch(&mut self, ords: &HashSet<u32>, got: &mut HashMap<u32, (u8, Vec<u8>)>) -> Result<()> {
        let mut by_block: BTreeMap<(usize, usize), Vec<u32>> = BTreeMap::new();
        for &o in ords {
            let fi = self
                .file_of(o)
                .ok_or_else(|| Error::Corrupt(format!("content item {o} is in no file")))?;
            if let std::collections::hash_map::Entry::Vacant(e) = self.indexes.entry(fi) {
                e.insert(self.files[fi].index()?);
            }
            let idx = &self.indexes[&fi];
            let b = idx
                .blocks
                .partition_point(|b| b.first <= o)
                .saturating_sub(1);
            by_block.entry((fi, b)).or_default().push(o);
        }
        for ((fi, b), want) in by_block {
            let f = &self.files[fi];
            let br = self.indexes[&fi].blocks[b];
            let dict = match f.summary.dict {
                0 => None,
                id => Some(self.dicts.get(&id).ok_or_else(|| {
                    Error::Corrupt(format!("{}: dictionary {id} is missing", f.path.display()))
                })?),
            };
            let raw = f.block(&br, dict.map(AsRef::as_ref))?;
            let items = block_items(&raw)?;
            for o in want {
                let (k, body) = items.get((o - br.first) as usize).ok_or_else(|| {
                    Error::Corrupt(format!("content item {o} is not in its block"))
                })?;
                got.insert(o, (*k, body.to_vec()));
            }
        }
        Ok(())
    }

    /// Reads the content `rows` need that `extra` does not hold (chunks of chunked items
    /// included).
    fn load(
        &mut self,
        rows: &[&Row],
        extra: &HashMap<u32, (u8, Vec<u8>)>,
    ) -> Result<HashMap<u32, (u8, Vec<u8>)>> {
        let mut got: HashMap<u32, (u8, Vec<u8>)> = HashMap::new();
        let mut need: HashSet<u32> = rows
            .iter()
            .flat_map(|r| r.refs.iter().copied())
            .filter(|o| !extra.contains_key(o))
            .collect();
        // Items first, then the chunks of chunked items (from either source).
        for _ in 0..3 {
            if !need.is_empty() {
                self.fetch(&need, &mut got)?;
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
        Ok(got)
    }
}

/// A row with its content, from `got` or `extra`.
fn build(
    row: Row,
    got: &HashMap<u32, (u8, Vec<u8>)>,
    extra: &HashMap<u32, (u8, Vec<u8>)>,
) -> Result<SpanRecord> {
    let item = |o: u32| -> Option<&(u8, Vec<u8>)> { got.get(&o).or_else(|| extra.get(&o)) };
    let Row { mut rec, refs } = row;
    rec.items = Vec::with_capacity(refs.len());
    for o in refs {
        let (k, body) =
            item(o).ok_or_else(|| Error::Corrupt(format!("content item {o} not found")))?;
        if *k == ITEM_CHUNKED {
            let mut whole = Vec::new();
            for c in chunk_ords(body)? {
                let (_, part) =
                    item(c).ok_or_else(|| Error::Corrupt(format!("chunk {c} not found")))?;
                whole.extend_from_slice(part);
            }
            rec.items.push(whole);
        } else {
            rec.items.push(body.clone());
        }
    }
    Ok(rec)
}

// ---------------------------------------------------------------------------------------
// Opening and recovery

fn read_checkpoint(dir: &Path) -> Result<Checkpoint> {
    let Some(b) = read_durable(&dir.join(CHECKPOINT), CHECKPOINT_MAGIC)? else {
        return Ok(Checkpoint::default());
    };
    let mut r = Reader::new(&b, "checkpoint");
    Ok(Checkpoint {
        pos: Position {
            segment: r.var()?,
            offset: r.var()?,
        },
        flush_seq: r.var()?,
        skip: if r.is_empty() { 0 } else { r.var()? },
        done: if r.is_empty() {
            Vec::new()
        } else {
            let n = r.len(1 << 28)?;
            (0..n)
                .map(|_| r.array::<8>().map(u64::from_le_bytes))
                .collect::<Result<_>>()?
        },
    })
}

fn write_checkpoint(dir: &Path, c: &Checkpoint, faults: &Faults) -> Result<()> {
    let mut b = Vec::with_capacity(32 + 8 * c.done.len());
    put_var(&mut b, c.pos.segment);
    put_var(&mut b, c.pos.offset);
    put_var(&mut b, c.flush_seq);
    put_var(&mut b, c.skip);
    put_var(&mut b, c.done.len() as u64);
    for k in &c.done {
        b.extend_from_slice(&k.to_le_bytes());
    }
    write_durable(
        &dir.join(CHECKPOINT),
        CHECKPOINT_MAGIC,
        &b,
        faults,
        "checkpoint",
    )
}

fn project_dir(root: &Path, project: i64) -> PathBuf {
    root.join(format!("p{project}"))
}

fn parse_project(name: &str) -> Option<i64> {
    name.strip_prefix('p')?.parse().ok()
}

fn dict_name(id: u32) -> String {
    format!("dict-{id:08}.zd")
}

fn load_dict(path: &Path) -> Result<Dict> {
    let vanished = || Error::Corrupt(format!("{} vanished", path.display()));
    let (b, baseline) = match read_durable(path, DICT_MAGIC) {
        Ok(Some(b)) if b.len() >= 8 => {
            let mut r = Reader::new(&b, "dictionary");
            let ratio = f64::from_le_bytes(r.array()?);
            (
                b[8..].to_vec(),
                Some(ratio).filter(|x| x.is_finite() && *x > 0.0),
            )
        }
        Ok(Some(_)) => return Err(Error::Corrupt(format!("{}: too short", path.display()))),
        Ok(None) => return Err(vanished()),
        Err(Error::Corrupt(_)) => (
            read_durable(path, DICT_MAGIC_V1)?.ok_or_else(vanished)?,
            None,
        ),
        Err(e) => return Err(e),
    };
    Ok(Dict {
        dec: Arc::new(zstd::dict::DecoderDictionary::copy(&b)),
        bytes: Arc::new(b),
        baseline,
    })
}

/// Renames a file that does not check out to `*.damaged`; returns its size.
fn damaged(path: &Path, rec: &mut Recovery) -> u64 {
    let size = fs::metadata(path).map_or(0, |m| m.len());
    let mut to = path.as_os_str().to_owned();
    to.push(".damaged");
    let _ = fs::rename(path, &to);
    rec.damaged.push(PathBuf::from(to));
    size
}

fn load_projects(
    root: &Path,
    committed: u64,
    remote: Option<&Arc<dyn Remote>>,
    rec: &mut Recovery,
) -> Result<BTreeMap<i64, Project>> {
    let mut projects = BTreeMap::new();
    for e in fs::read_dir(root).map_err(io(format!("listing {}", root.display())))? {
        let e = e.map_err(io(format!("listing {}", root.display())))?;
        let name = e.file_name();
        let Some(id) = name.to_str().and_then(parse_project) else {
            continue;
        };
        let dir = e.path();
        let mut p = Project {
            dir: dir.clone(),
            days: BTreeMap::new(),
            dicts: BTreeMap::new(),
            damaged_dicts: HashSet::new(),
            booked: 0,
            dict_booked: 0,
            dropping: BTreeSet::new(),
            tombs: BTreeMap::new(),
        };
        let mut folders = Vec::new();
        let mut records = Vec::new();
        for e in fs::read_dir(&dir).map_err(io(format!("listing {}", dir.display())))? {
            let e = e.map_err(io(format!("listing {}", dir.display())))?;
            let path = e.path();
            let name = e.file_name().to_string_lossy().into_owned();
            if Path::new(&name)
                .extension()
                .is_some_and(|x| x.eq_ignore_ascii_case("tmp"))
            {
                remove(&path)?;
                rec.temp_files_deleted += 1;
            } else if let Some(id) = name
                .strip_prefix("dict-")
                .and_then(|n| n.strip_suffix(".zd"))
                .and_then(|n| n.parse::<u32>().ok())
            {
                match load_dict(&path) {
                    Ok(d) => {
                        p.dicts.insert(id, d);
                    }
                    Err(_) => {
                        damaged(&path, rec);
                    }
                }
            } else if let Some(seq) = delete::parse_name(&name) {
                records.push((seq, path, e.metadata().map_or(0, |m| m.len())));
            } else if let Some(d) = day::parse_folder(&name) {
                // A deletion by retention that a crash cut short is finished first.
                if cap::finish_drop(&path, remote, rec)? {
                    continue;
                }
                folders.push((d, path));
            }
        }
        for (d, mut day) in load_days(&folders, id, committed, remote, rec)? {
            p.damaged_dicts.extend(day.damaged_dicts.drain(..));
            if !day.files.is_empty() || !day.metric_files.is_empty() {
                p.days.insert(d, day);
            }
        }
        records.sort_unstable_by_key(|r| r.0);
        delete::load_records(&mut p, records, rec)?;
        projects.insert(id, p);
    }
    Ok(projects)
}

/// Opens the day folders of a project, several at a time: a store with many days not
/// sealed yet holds thousands of files, and opening each one is a few small reads.
fn load_days(
    folders: &[(u32, PathBuf)],
    project: i64,
    committed: u64,
    remote: Option<&Arc<dyn Remote>>,
    rec: &mut Recovery,
) -> Result<Vec<(u32, Day)>> {
    let threads = std::thread::available_parallelism()
        .map_or(1, std::num::NonZero::get)
        .clamp(1, 8)
        .min(folders.len());
    if threads <= 1 {
        return folders
            .iter()
            .map(|(d, path)| Ok((*d, load_day(path, project, *d, committed, remote, rec)?)))
            .collect();
    }
    let (checkpoint, flush_seq) = (rec.checkpoint, rec.flush_seq);
    let next = std::sync::atomic::AtomicUsize::new(0);
    let results: Vec<Vec<(usize, Result<Day>, Recovery)>> = std::thread::scope(|s| {
        let workers: Vec<_> = (0..threads)
            .map(|_| {
                s.spawn(|| {
                    let mut out = Vec::new();
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some((d, path)) = folders.get(i) else {
                            break;
                        };
                        let mut r = Recovery {
                            checkpoint,
                            flush_seq,
                            temp_files_deleted: 0,
                            uncommitted_parts_deleted: 0,
                            merged_inputs_deleted: 0,
                            damaged: Vec::new(),
                            drops_finished: 0,
                        };
                        let day = load_day(path, project, *d, committed, remote, &mut r);
                        out.push((i, day, r));
                    }
                    out
                })
            })
            .collect();
        workers
            .into_iter()
            .map(|w| w.join().unwrap_or_default())
            .collect()
    });
    let mut all: Vec<_> = results.into_iter().flatten().collect();
    if all.len() != folders.len() {
        return Err(Error::Invalid(
            "a thread opening day folders failed".to_owned(),
        ));
    }
    all.sort_by_key(|(i, ..)| *i);
    let mut days = Vec::with_capacity(all.len());
    for (i, day, r) in all {
        rec.temp_files_deleted += r.temp_files_deleted;
        rec.uncommitted_parts_deleted += r.uncommitted_parts_deleted;
        rec.merged_inputs_deleted += r.merged_inputs_deleted;
        rec.damaged.extend(r.damaged);
        rec.drops_finished += r.drops_finished;
        days.push((folders[i].0, day?));
    }
    Ok(days)
}

#[allow(clippy::too_many_lines, reason = "one pass over a day folder")]
fn load_day(
    dir: &Path,
    project: i64,
    day: u32,
    committed: u64,
    remote: Option<&Arc<dyn Remote>>,
    rec: &mut Recovery,
) -> Result<Day> {
    tier::drop_uploaded_locals(dir, rec)?;
    let mut damaged_dicts = Vec::new();
    let mut segs = Vec::new();
    let mut mfiles = Vec::new();
    let mut digests: Vec<(u64, PathBuf, u64)> = Vec::new();
    let mut totals_files: Vec<(u64, PathBuf, u64)> = Vec::new();
    let mut pre_files: Vec<(bool, u64, PathBuf, u64)> = Vec::new();
    let mut search_files: Vec<(u64, PathBuf, u64)> = Vec::new();
    let mut damaged_bytes = 0u64;
    for e in fs::read_dir(dir).map_err(io(format!("listing {}", dir.display())))? {
        let e = e.map_err(io(format!("listing {}", dir.display())))?;
        let path = e.path();
        let name = e.file_name().to_string_lossy().into_owned();
        if Path::new(&name)
            .extension()
            .is_some_and(|x| x.eq_ignore_ascii_case("tmp"))
        {
            remove(&path)?;
            rec.temp_files_deleted += 1;
            continue;
        }
        if let Some(g) = digest::parse_name(&name) {
            let size = e.metadata().map_or(0, |m| m.len());
            digests.push((g, path, size));
            continue;
        }
        if let Some(g) = totals::parse_name(&name) {
            let size = e.metadata().map_or(0, |m| m.len());
            totals_files.push((g, path, size));
            continue;
        }
        if let Some(g) = textidx::parse_name(&name).or_else(|| textidx::parse_word_name(&name)) {
            let size = e.metadata().map_or(0, |m| m.len());
            search_files.push((g, path, size));
            continue;
        }
        if let Some((is_digest, seq)) = parse_pre_name(&name) {
            let size = e.metadata().map_or(0, |m| m.len());
            pre_files.push((is_digest, seq, path, size));
            continue;
        }
        if let Some(stem) = name.strip_suffix(".damaged") {
            damaged_bytes += e.metadata().map_or(0, |m| m.len());
            // Left from an earlier open: its dictionary stays while it is there.
            if tier::parse_stub_name(stem).is_some() {
                damaged_dicts.push(match tier::open_stub(&path, None) {
                    Ok(s) => s.summary.dict,
                    Err(_) => UNKNOWN_DICT,
                });
            } else if Kind::parse_name(stem).is_some() {
                damaged_dicts.push(match Segment::open(&path) {
                    Ok(s) => s.summary.dict,
                    Err(_) => UNKNOWN_DICT,
                });
            }
            continue;
        }
        if tier::parse_stub_name(&name).is_some() {
            match tier::open_stub(&path, remote.cloned()) {
                Ok(s) if s.summary.project != project || s.summary.day != day => {
                    damaged_dicts.push(s.summary.dict);
                    drop(s);
                    damaged_bytes += damaged(&path, rec);
                }
                Ok(s) => segs.push(s),
                Err(Error::Corrupt(_)) => {
                    damaged_dicts.push(UNKNOWN_DICT);
                    damaged_bytes += damaged(&path, rec);
                }
                Err(e) => return Err(e),
            }
            continue;
        }
        if let Some((kind, seq)) = MKind::parse_name(&name) {
            if kind == MKind::Part && seq > committed {
                remove(&path)?;
                rec.uncommitted_parts_deleted += 1;
                continue;
            }
            match MetricFile::open(&path) {
                Ok(m) if m.project != project || m.day != day => {
                    drop(m);
                    damaged_bytes += damaged(&path, rec);
                }
                Ok(m) => mfiles.push(m),
                Err(Error::Corrupt(_)) => damaged_bytes += damaged(&path, rec),
                Err(e) => return Err(e),
            }
            continue;
        }
        let Some((kind, seq)) = Kind::parse_name(&name) else {
            continue;
        };
        if kind == Kind::Part && seq > committed {
            remove(&path)?;
            rec.uncommitted_parts_deleted += 1;
            continue;
        }
        match Segment::open(&path) {
            Ok(s) if s.summary.project != project || s.summary.day != day => {
                damaged_dicts.push(s.summary.dict);
                drop(s);
                damaged_bytes += damaged(&path, rec);
            }
            Ok(s) => segs.push(s),
            Err(Error::Corrupt(_)) => {
                damaged_dicts.push(UNKNOWN_DICT);
                damaged_bytes += damaged(&path, rec);
            }
            Err(e) => return Err(e),
        }
    }
    // Files a sealed file replaces are deleted (a crash hit between rename and delete).
    let merged: HashSet<(Kind, u64)> = segs
        .iter()
        .filter(|s| s.summary.kind == Kind::Sealed)
        .flat_map(|s| s.summary.inputs.iter().copied())
        .collect();
    let mut files = Vec::new();
    for s in segs {
        if merged.contains(&(s.summary.kind, s.summary.seq)) {
            if s.remote_key().is_some() {
                // A tiered file a newer seal replaced: remote object first, then stub.
                // When the remote store does not answer, the stub waits for next time.
                if tier::remove_merged_stub(&s, remote)? {
                    rec.merged_inputs_deleted += 1;
                }
                continue;
            }
            let p = s.path.clone();
            drop(s);
            remove(&p)?;
            rec.merged_inputs_deleted += 1;
        } else {
            files.push(Arc::new(s));
        }
    }
    sort_files(&mut files);
    let next_ord = files.iter().map(|f| f.summary.end_ord()).max().unwrap_or(0);
    // The digest of the newest sealed file is kept; others are left over from earlier
    // seals or from a seal a crash cut short.
    let sealed = files
        .iter()
        .filter(|f| f.summary.kind == Kind::Sealed)
        .map(|f| f.summary.seq)
        .max();
    // The text and word indexes of the newest sealed file are kept; others are left over.
    let mut d = Day::new();
    for (g, path, size) in search_files {
        if Some(g) == sealed {
            d.search_bytes += size;
        } else {
            remove(&path)?;
            rec.merged_inputs_deleted += 1;
        }
    }
    d.damaged_bytes = damaged_bytes;
    for (g, path, size) in digests {
        if Some(g) == sealed {
            d.digest = Some(DayDigest {
                generation: g,
                path,
                size,
            });
        } else {
            remove(&path)?;
            rec.merged_inputs_deleted += 1;
        }
    }
    // Totals go with the digest of the same generation.
    let with_digest = d.digest.as_ref().map(|g| g.generation);
    for (g, path, size) in totals_files {
        if Some(g) == with_digest {
            d.totals = Some(DayDigest {
                generation: g,
                path,
                size,
            });
        } else {
            remove(&path)?;
            rec.merged_inputs_deleted += 1;
        }
    }
    // The digest of the part files is kept when the day was never sealed and both of its
    // files are there (the totals are written last); others are left over.
    let pre_seq = (sealed.is_none())
        .then(|| {
            pre_files
                .iter()
                .filter(|x| !x.0 && pre_files.iter().any(|y| y.0 && y.1 == x.1))
                .map(|x| x.1)
                .max()
        })
        .flatten();
    for (is_digest, seq, path, size) in pre_files {
        if Some(seq) != pre_seq {
            remove(&path)?;
            rec.merged_inputs_deleted += 1;
            continue;
        }
        let pre = d.pre.get_or_insert_with(|| PreDigest {
            seq,
            digest: PathBuf::new(),
            totals: PathBuf::new(),
            size: 0,
        });
        pre.size += size;
        if is_digest {
            pre.digest = path;
        } else {
            pre.totals = path;
        }
    }
    d.files = files;
    d.damaged_dicts = damaged_dicts;
    d.metric_files = keep_metric_files(mfiles, rec)?;
    d.next_ord = next_ord;
    Ok(d)
}

/// Deletes the metric files a sealed metric file replaces (a crash hit between rename and
/// delete) and returns the rest, sealed first.
fn keep_metric_files(mfiles: Vec<MetricFile>, rec: &mut Recovery) -> Result<Vec<Arc<MetricFile>>> {
    let replaced_metrics: HashSet<(MKind, u64)> = mfiles
        .iter()
        .filter(|m| m.kind == MKind::Sealed)
        .flat_map(|m| m.inputs.iter().copied())
        .collect();
    let mut metric_files = Vec::new();
    for m in mfiles {
        if replaced_metrics.contains(&(m.kind, m.seq)) {
            let p = m.path.clone();
            drop(m);
            remove(&p)?;
            rec.merged_inputs_deleted += 1;
        } else {
            metric_files.push(Arc::new(m));
        }
    }
    metric_files.sort_by_key(|m| (m.kind == MKind::Part, m.seq));
    Ok(metric_files)
}

// ---------------------------------------------------------------------------------------
// Write path

fn catch_up<'a>(inner: &'a Inner, mut st: MutexGuard<'a, State>) -> Result<MutexGuard<'a, State>> {
    while let Some(w) = catch_up_step(inner, &mut st)? {
        match w {
            // Content hashes in remote storage are read without the engine locked; the
            // log goes on from the span that needed them.
            Wait::Fetch(f) => {
                drop(st);
                let loaded = load_dedup_of(&f.files);
                st = inner.state();
                install_dedup(inner, &mut st, &f, loaded);
            }
            // The day is being deleted: the log stays at this span (so a flush keeps it in
            // the log) and goes on at the next round after the deletion, which wakes it.
            Wait::Drop { .. } => break,
        }
    }
    Ok(st)
}

/// True while `day` of `project` is being deleted.
fn dropping(st: &State, project: i64, day: u32) -> bool {
    st.projects
        .get(&project)
        .is_some_and(|p| p.dropping.contains(&day))
}

/// Why a span was not added yet.
enum Wait {
    /// Its day's content hashes are in remote storage: read them first.
    Fetch(Fetch),
    /// Its day is being deleted: add it once the deletion ends, to the new day.
    Drop {
        /// The project.
        project: i64,
        /// The day being deleted.
        day: u32,
    },
}

/// [`catch_up`] until the log ends or a span must wait: for content hashes read from
/// remote storage, or for its day's deletion to end. Then the place in the log is set to
/// that span (or record) and the reason returned.
#[allow(
    clippy::too_many_lines,
    reason = "the place-in-the-log protocol reads best in one place"
)]
fn catch_up_step(inner: &Inner, st: &mut State) -> Result<Option<Wait>> {
    crate::cancel::check()?;
    if let Some(f) = &st.failed {
        return Err(Error::Closed(f.clone()));
    }
    // A full buffer whose flush failed (a full disk, say) is flushed before anything else
    // is read, so the buffer does not grow while the flush keeps failing.
    if st.buf_bytes >= inner.cfg.buffer_bytes {
        flush(inner, st)?;
    }
    let iter = match inner.wal.iter_from(st.applied) {
        Ok(it) => it,
        Err(qulight_wal::WalError::Io { source, .. })
            if source.kind() == std::io::ErrorKind::NotFound =>
        {
            return Ok(None);
        }
        Err(e) => return Err(e.into()),
    };
    for entry in iter {
        let mut entry = entry?;
        let here = entry.position;
        let next = entry.next_position();
        // A record read again after a remote read (see `fetch_at`) is counted once, and
        // its metric points were taken in the first time.
        let again = st.fetch_at.take() == Some(here);
        let len = entry.payload.len() as u64;
        let payload = std::mem::take(&mut entry.payload);
        drop(entry);
        let decoded = crate::otlp::decode_raw(&inner.norm, payload, inner.cfg.keep_all_metrics);
        if !again
            && let Ok(d) = &decoded
            && let Some(day) = metrics_wait(st, d.project, d.received, &d.metrics)
        {
            // Metric points for a day being deleted: the whole record waits (nothing of it
            // was taken in yet, so `applied` and the spans done stay as they are).
            return Ok(Some(Wait::Drop {
                project: d.project,
                day,
            }));
        }
        if !again {
            st.log_bytes_since += len;
        }
        // Spans of this record already in committed parts (a flush cut it short).
        let (mut resume, mut done) = if here == st.applied && st.applied_skip > 0 {
            let r = Resume::new(st.applied_skip, &st.applied_done);
            // Keys from the checkpoint stay done even if this normaliser does not make
            // those spans again; from an old checkpoint they are added as they are met.
            let carried = if r.first == 0 {
                std::mem::take(&mut st.applied_done)
            } else {
                Vec::new()
            };
            (r, carried)
        } else {
            (Resume::new(0, &[]), Vec::new())
        };
        // Records the log held when the engine opened were stored (and shown live)
        // before: they are read again without telling the observer.
        let tell = st.quiet_until.is_none_or(|q| here >= q);
        if tell {
            st.quiet_until = None;
        }
        match decoded {
            Ok(d) => {
                if !again {
                    st.stats.metric_points_dropped += d.metrics_dropped;
                    apply_metrics(inner, st, d.project, d.received, d.metrics);
                }
                let mut spans = d.spans;
                if let Some(hook) = &inner.cfg.normalised_hook {
                    hook(&mut spans);
                }
                let n = spans.len() as u64;
                let legacy = resume.first > 0;
                // One span at a time: each is converted, buffered, and the buffer is
                // flushed as soon as it is full, so it never passes its cap by more
                // than one span, however large the request.
                for (i, span) in (0u64..).zip(spans) {
                    let key = span_key(&span);
                    if resume.done(i, key) {
                        if legacy {
                            done.push(key);
                        }
                        continue;
                    }
                    let same = span
                        .events
                        .iter()
                        .filter(|e| e.name == qulight_normalise::SAME_ID_EVENT)
                        .count() as u64;
                    let mut rec = SpanRecord::from_span(&span);
                    mark_seen_call(st, d.project, d.received, &span, &mut rec);
                    drop(span);
                    if let Some((wait, _)) = apply(inner, st, d.project, d.received, rec, tell)? {
                        // Go on from this span once the hashes are read or the day is
                        // deleted: the spans before it are in the buffer, as after a flush
                        // cut the record short.
                        st.applied = here;
                        st.applied_skip = done.len() as u64;
                        st.applied_done = done;
                        st.fetch_at = Some(here);
                        return Ok(Some(wait));
                    }
                    if same > 0 {
                        same_id_in(inner, st, same);
                    }
                    done.push(key);
                    if i + 1 < n && st.buf_bytes >= inner.cfg.buffer_bytes {
                        st.applied = here;
                        st.applied_skip = done.len() as u64;
                        st.applied_done.clone_from(&done);
                        flush(inner, st)?;
                    }
                }
            }
            Err(_) => st.stats.records_skipped += 1,
        }
        st.stats.log_records += 1;
        st.applied = next;
        st.applied_skip = 0;
        st.applied_done = Vec::new();
        maybe_flush(inner, st, false)?;
        // A long replay (a restart, or a log that ran ahead of the store) touches many
        // days with no tick in between: keep their dedup maps under the cap meanwhile.
        if st.stats.log_records.is_multiple_of(256) {
            forget_dedup(inner, st, (inner.cfg.clock)())?;
        }
        // Finish a started record before honouring cancellation. The checkpoint
        // and the observer then agree on where a later reader can resume.
        crate::cancel::check()?;
    }
    Ok(None)
}

/// Where the log ends as the engine opens, when that is past `applied`: records before it
/// were stored (and told to the observer) before.
fn log_end_at_open(cfg: &StoreConfig, applied: Position) -> Option<Position> {
    match &cfg.wal_limit {
        Some(limit) => Some(limit.get()),
        None => WalReader::new(&cfg.wal_dir, cfg.max_record_bytes)
            .end()
            .ok()
            .flatten(),
    }
    .filter(|end| *end > applied)
}

/// [`SpanRecord::usage_role`] of a record whose usage another record counts.
const USAGE_DUPLICATE: u8 = 2;

/// Marks `rec` (made from `span`) as a duplicate when it counts a model call that another
/// span with the same provider response id, stored lately from another request, counts.
fn mark_seen_call(
    st: &mut State,
    project: i64,
    received: u64,
    span: &qulight_normalise::model::Span,
    rec: &mut SpanRecord,
) {
    use qulight_normalise::model::UsageRole;
    let counts = span.usage_role == UsageRole::Billable
        && span.usage.as_ref().is_some_and(|u| !u.is_empty());
    let Some(id) = span
        .correlation
        .request_id
        .as_deref()
        .filter(|s| counts && !s.is_empty())
    else {
        return;
    };
    let scope = qulight_normalise::model::CallScope::of(span);
    if st
        .recent_calls
        .seen_other(project, id, scope, &rec.trace_id, rec.span_id, received)
    {
        rec.usage_role = USAGE_DUPLICATE;
    }
}

/// Counts `n` spans dropped for being older than their project keeps (days before `cutoff`),
/// and tells the operator: the first time, then at most once a minute.
fn past_retention(inner: &Inner, st: &mut State, project: i64, cutoff: u32, now: u64, n: u64) {
    st.stats.spans_past_retention += n;
    let due = st
        .past_retention_told
        .is_none_or(|t| now.saturating_sub(t) >= 60_000_000_000);
    if !due {
        return;
    }
    st.past_retention_told = Some(now);
    if let Some(w) = &inner.cfg.warn {
        w(&format!(
            "{} span(s) since start were older than their project keeps and were not stored \
             (project {project} keeps days from {}; a log replayed after a long stop, or a \
             backfill of old data)",
            st.stats.spans_past_retention,
            day::folder(cutoff)
        ));
    }
}

/// Counts spans that shared their trace and span id with a different span (see
/// [`qulight_normalise::SAME_ID_EVENT`]), and tells the operator: the first time, then
/// at most once a minute.
fn same_id_in(inner: &Inner, st: &mut State, n: u64) {
    st.stats.same_id_spans += n;
    let now = (inner.cfg.clock)();
    let due = st
        .same_id_told
        .is_none_or(|t| now.saturating_sub(t) >= 60_000_000_000);
    if !due {
        return;
    }
    st.same_id_told = Some(now);
    if let Some(w) = &inner.cfg.warn {
        w(&format!(
            "{} span(s) since start came with the trace and span id of another, different span; \
             each was kept as one span with the other's name, parent and attributes in a \
             '{}' event (the sender should give every span its own id)",
            st.stats.same_id_spans,
            qulight_normalise::SAME_ID_EVENT
        ));
    }
}

/// [`same_id_in`] for the merge at a seal.
fn note_same_id(inner: &Inner, n: u64) {
    let mut st = inner.state();
    same_id_in(inner, &mut st, n);
}

fn apply_metrics(
    inner: &Inner,
    st: &mut State,
    project: i64,
    received: u64,
    pts: Vec<MetricPoint>,
) {
    if pts.is_empty() {
        return;
    }
    let now = (inner.cfg.clock)();
    let root = inner.cfg.dir.clone();
    let p = st.projects.entry(project).or_insert_with(|| Project {
        dir: project_dir(&root, project),
        days: BTreeMap::new(),
        dicts: BTreeMap::new(),
        damaged_dicts: HashSet::new(),
        booked: 0,
        dict_booked: 0,
        dropping: BTreeSet::new(),
        tombs: BTreeMap::new(),
    });
    let mut added = 0;
    st.stats.metric_points += pts.len() as u64;
    let cutoff = retention_cutoff(inner, project, now);
    for pt in pts {
        let d = day::day_of(pt.time, received);
        if d < cutoff {
            continue;
        }
        let day = p.days.entry(d).or_insert_with(Day::new);
        added += pt.approx_bytes();
        day.mbuf.push(pt);
        day.last_write = now;
        day.waiting_since.get_or_insert(now);
    }
    st.buf_bytes += added;
    st.buf_since.get_or_insert(now);
}

/// The first day being deleted that one of `pts` is for, if any.
fn metrics_wait(st: &State, project: i64, received: u64, pts: &[MetricPoint]) -> Option<u32> {
    let p = st.projects.get(&project)?;
    if p.dropping.is_empty() {
        return None;
    }
    pts.iter()
        .map(|pt| day::day_of(pt.time, received))
        .find(|d| p.dropping.contains(d))
}

/// The first day `project` keeps at clock time `now` (ns): days before it are past
/// retention (0 when it keeps everything).
fn retention_cutoff(inner: &Inner, project: i64, now: u64) -> u32 {
    let keep = tier::retention_days(inner, project);
    if keep == 0 {
        return 0;
    }
    u32::try_from(now / NS_PER_DAY)
        .unwrap_or(u32::MAX)
        .saturating_sub(keep)
}

/// A day whose content hashes must be read before spans can be added to it, from files
/// in remote storage: read without the engine locked (see [`catch_up`]).
struct Fetch {
    project: i64,
    day: u32,
    files: Vec<Arc<Segment>>,
}

/// Adds a span record to its day's write buffer, telling the observer when `tell`. When
/// the day's content hashes are in remote storage and not read yet, the span is not
/// added: the record comes back with what to read first.
fn apply(
    inner: &Inner,
    st: &mut State,
    project: i64,
    received: u64,
    rec: SpanRecord,
    tell: bool,
) -> Result<Option<(Wait, SpanRecord)>> {
    let spans = [rec];
    let now = (inner.cfg.clock)();
    let observer = if tell {
        inner
            .observer
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    } else {
        None
    };
    let root = inner.cfg.dir.clone();
    let p = st.projects.entry(project).or_insert_with(|| Project {
        dir: project_dir(&root, project),
        days: BTreeMap::new(),
        dicts: BTreeMap::new(),
        damaged_dicts: HashSet::new(),
        booked: 0,
        dict_booked: 0,
        dropping: BTreeSet::new(),
        tombs: BTreeMap::new(),
    });
    let mut added = 0usize;
    let mut dropped = 0;
    let cutoff = retention_cutoff(inner, project, now);
    for mut rec in spans {
        rec.settle_times(received);
        let d = day::day_of(rec.start, received);
        if d < cutoff {
            // Older than the project keeps: retention would delete it, so it is not
            // taken in (a log replayed after a long stop, or a backfill).
            dropped += 1;
            continue;
        }
        if p.dropping.contains(&d) {
            return Ok(Some((Wait::Drop { project, day: d }, rec)));
        }
        let day = p.days.entry(d).or_insert_with(Day::new);
        if day.dedup.is_none() && day.purging {
            // Items of the older files may be emptied by the purge running: new content
            // is stored again rather than pointed at them.
            day.dedup = Some(Dedup::from_entries(Vec::new()));
        }
        if day.dedup.is_none() && day.files.iter().any(|f| f.remote_key().is_some()) {
            // A remote read must not hold the engine: the caller reads the hashes first.
            let files = day.files.clone();
            return Ok(Some((
                Wait::Fetch(Fetch {
                    project,
                    day: d,
                    files,
                }),
                rec,
            )));
        }
        if let Some(f) = &observer {
            f(project, &rec);
        }
        if day.dedup.is_none() {
            let (dedup, unread) = load_dedup(day);
            day.dedup = Some(dedup);
            if let Some(e) = unread {
                // One bad day must not stop the log: its new spans are stored without
                // deduplicating against the file that cannot be read.
                day.hashes_unread = true;
                st.stats.hash_lists_unread += 1;
                if let Some(w) = &inner.cfg.warn {
                    w(&format!(
                        "project {project}, day {}: {e}; new spans of the day are stored without sharing content with that file",
                        day::folder(d)
                    ));
                }
            }
        }
        let first_ord = day.next_ord;
        day.buf.get_or_insert_with(|| DayBuf {
            first_ord,
            hashes: Vec::new(),
            items: Vec::new(),
            rows: Vec::new(),
        });
        let items = std::mem::take(&mut rec.items);
        let mut refs = Vec::with_capacity(items.len());
        for it in &items {
            let (o, n) = add_item(day, ITEM_BODY, it, inner.cfg.chunk_threshold)?;
            refs.push(o);
            added += n;
        }
        let row = Row { rec, refs };
        added += row.approx_bytes();
        day.last_write = now;
        day.waiting_since.get_or_insert(now);
        if let Some(b) = day.buf.as_mut() {
            b.rows.push(row);
        }
        st.stats.spans += 1;
    }
    st.buf_bytes += added;
    st.buf_since.get_or_insert(now);
    if dropped > 0 {
        past_retention(inner, st, project, cutoff, now, dropped);
    }
    Ok(None)
}

/// Sets the content hashes of a day read by [`load_dedup_of`] without the engine locked,
/// when the day still needs them and its files did not change meanwhile (otherwise the
/// next span asks again).
fn install_dedup(inner: &Inner, st: &mut State, f: &Fetch, loaded: (Dedup, Option<Error>)) {
    let Some(day) = st
        .projects
        .get_mut(&f.project)
        .and_then(|p| p.days.get_mut(&f.day))
    else {
        return;
    };
    let same = day.files.len() == f.files.len()
        && day
            .files
            .iter()
            .zip(&f.files)
            .all(|(a, b)| Arc::ptr_eq(a, b));
    if day.dedup.is_some() || !same {
        return;
    }
    let (dedup, unread) = loaded;
    day.dedup = Some(dedup);
    if let Some(e) = unread {
        day.hashes_unread = true;
        st.stats.hash_lists_unread += 1;
        if let Some(w) = &inner.cfg.warn {
            w(&format!(
                "project {}, day {}: {e}; new spans of the day are stored without sharing content with that file",
                f.project,
                day::folder(f.day)
            ));
        }
    }
}

/// The content hashes of a day's files, by ordinal. A file whose hashes cannot be read
/// is left out (its content is then stored again rather than shared); the first such
/// error is returned with the map.
fn load_dedup(day: &Day) -> (Dedup, Option<Error>) {
    load_dedup_of(&day.files)
}

/// [`load_dedup`] of a list of files.
fn load_dedup_of(files: &[Arc<Segment>]) -> (Dedup, Option<Error>) {
    let mut entries = Vec::new();
    let mut unread = None;
    for f in files {
        let first = f.summary.first_ord;
        match f.hashes() {
            Ok(hs) => {
                for (i, h) in hs.into_iter().enumerate() {
                    // A zero hash is an item a purge emptied: nothing may point at it.
                    if h != [0; crate::record::HASH_LEN] {
                        entries.push((h, first + u32::try_from(i).unwrap_or(u32::MAX)));
                    }
                }
            }
            Err(e) => {
                unread.get_or_insert(e);
            }
        }
    }
    (Dedup::from_entries(entries), unread)
}

/// Stores `body` once per day; returns its ordinal and the bytes added to the buffer.
fn add_item(day: &mut Day, kind: u8, body: &[u8], chunk_threshold: usize) -> Result<(u32, usize)> {
    let h = hash(body);
    if let Some(o) = day.dedup.as_ref().and_then(|d| d.get(&h)) {
        return Ok((o, 0));
    }
    if kind == ITEM_BODY && body.len() > chunk_threshold {
        let min = u32::try_from(chunk_threshold / 4)
            .unwrap_or(16 << 10)
            .max(64);
        let avg = min * 2;
        let max = min * 4;
        let mut manifest = Vec::new();
        let mut ords = Vec::new();
        let mut added = 0;
        for c in fastcdc::v2020::FastCDC::new(body, min, avg, max) {
            let (o, n) = add_item(
                day,
                ITEM_CHUNK,
                &body[c.offset..c.offset + c.length],
                chunk_threshold,
            )?;
            ords.push(o);
            added += n;
        }
        put_var(&mut manifest, ords.len() as u64);
        for o in ords {
            put_var(&mut manifest, u64::from(o));
        }
        let o = new_item(day, h, ITEM_CHUNKED, manifest)?;
        return Ok((o, added + 64));
    }
    let o = new_item(day, h, kind, body.to_vec())?;
    Ok((o, body.len() + 40))
}

fn new_item(day: &mut Day, h: Hash, kind: u8, body: Vec<u8>) -> Result<u32> {
    let o = day.next_ord;
    day.next_ord = o
        .checked_add(1)
        .ok_or_else(|| Error::Invalid("over 4 billion content items in one day".to_owned()))?;
    let first_ord = o;
    let b = day.buf.get_or_insert_with(|| DayBuf {
        first_ord,
        hashes: Vec::new(),
        items: Vec::new(),
        rows: Vec::new(),
    });
    b.hashes.push(h);
    b.items.push((kind, body));
    if let Some(d) = day.dedup.as_mut() {
        d.insert(h, o);
    }
    Ok(o)
}

fn maybe_flush(inner: &Inner, st: &mut State, idle_check: bool) -> Result<()> {
    let cfg = &inner.cfg;
    let now = (cfg.clock)();
    let old = st.buf_since.is_some_and(|t| {
        now.saturating_sub(t) >= u64::try_from(cfg.flush_after.as_nanos()).unwrap_or(u64::MAX)
    });
    if st.buf_bytes >= cfg.buffer_bytes
        || st.log_bytes_since >= cfg.flush_log_bytes
        || (idle_check && old)
    {
        flush(inner, st)?;
    }
    Ok(())
}

#[allow(
    clippy::too_many_lines,
    reason = "the commit protocol reads best in one place"
)]
fn flush(inner: &Inner, st: &mut State) -> Result<()> {
    let cfg = &inner.cfg;
    let faults = &cfg.faults;
    let has_data = st
        .projects
        .values()
        .any(|p| p.days.values().any(Day::buffered));
    if !has_data {
        // Nothing buffered: still move the checkpoint so the log can be trimmed.
        if st.applied != st.committed.pos
            || st.applied_skip != st.committed.skip
            || st.applied_done != st.committed.done
        {
            let c = Checkpoint {
                pos: st.applied,
                flush_seq: st.committed.flush_seq,
                skip: st.applied_skip,
                done: st.applied_done.clone(),
            };
            write_checkpoint(&cfg.dir, &c, faults)?;
            st.committed = c;
            st.log_bytes_since = 0;
            trim_log(inner, st);
        }
        return Ok(());
    }
    let seq = st.committed.flush_seq + 1;
    let mut written: Vec<(i64, u32, Arc<Segment>)> = Vec::new();
    let mut mwritten: Vec<(i64, u32, Arc<MetricFile>)> = Vec::new();
    let res = (|| -> Result<()> {
        for (pid, p) in &mut st.projects {
            for (d, day) in &mut p.days {
                if !day.buffered() {
                    continue;
                }
                let dir = p.dir.join(day::folder(*d));
                if day.files.is_empty() && day.metric_files.is_empty() {
                    // A new day in memory may have a folder left marked by a deletion
                    // that failed half way: it is finished before the folder is used.
                    cap::finish_marked(&dir, faults)?;
                }
                faults.check("part.dir")?;
                qulight_wal::create_private_dir_all(&dir)
                    .map_err(io(format!("creating {}", dir.display())))?;
                if day.files.is_empty() && day.metric_files.is_empty() {
                    sync_dir(&p.dir)?;
                    sync_dir(&cfg.dir)?;
                }
                if !day.mbuf.is_empty() {
                    let mut w = MetricWriter::create(
                        &dir,
                        MetricWriteOptions {
                            kind: MKind::Part,
                            project: *pid,
                            day: *d,
                            seq,
                            inputs: Vec::new(),
                            level: cfg.part_level,
                        },
                    )?;
                    for pt in &day.mbuf {
                        w.push(pt.clone())?;
                    }
                    let path = w.finish(faults)?;
                    sync_dir(&dir)?;
                    mwritten.push((*pid, *d, Arc::new(MetricFile::open(&path)?)));
                }
                let Some(b) = day.buf.as_mut() else { continue };
                b.rows.sort_by(|a, c| a.sort_key().cmp(&c.sort_key()));
                let mut w = SegmentWriter::create(
                    &dir,
                    WriteOptions {
                        kind: Kind::Part,
                        project: *pid,
                        day: *d,
                        seq,
                        inputs: Vec::new(),
                        level: cfg.part_level,
                        dict: None,
                        first_ord: b.first_ord,
                        block_bytes: cfg.part_block_bytes,
                        group_bytes: cfg.group_bytes,
                        group_rows: cfg.group_rows,
                        window_log: 0,
                        text_index: false,
                    },
                )?;
                w.push_hashes(&b.hashes)?;
                for (k, body) in &b.items {
                    w.item(*k, body)?;
                }
                for r in &b.rows {
                    w.row(r.clone())?;
                }
                let path = w.finish(faults)?;
                sync_dir(&dir)?;
                written.push((*pid, *d, Arc::new(Segment::open(&path)?)));
            }
        }
        write_checkpoint(
            &cfg.dir,
            &Checkpoint {
                pos: st.applied,
                flush_seq: seq,
                skip: st.applied_skip,
                done: st.applied_done.clone(),
            },
            faults,
        )
    })();
    if let Err(e) = res {
        // Not committed: the files go, the buffer stays for the next try.
        for (_, _, s) in written {
            let _ = remove(&s.path);
        }
        for (_, _, m) in mwritten {
            let _ = remove(&m.path);
        }
        st.stats.flush_errors += 1;
        st.stats.last_error = Some(e.to_string());
        return Err(e);
    }
    for (pid, d, seg) in written {
        cap::book(st, pid, d, seg.local_size);
        if let Some(day) = st.projects.get_mut(&pid).and_then(|p| p.days.get_mut(&d)) {
            day.files.push(seg);
            sort_files(&mut day.files);
            day.buf = None;
            if let Some(dd) = day.dedup.as_mut() {
                dd.compact();
            }
        }
    }
    for (pid, d, m) in mwritten {
        cap::book(st, pid, d, m.size);
        if let Some(day) = st.projects.get_mut(&pid).and_then(|p| p.days.get_mut(&d)) {
            day.metric_files.push(m);
            day.mbuf = Vec::new();
        }
    }
    st.committed = Checkpoint {
        pos: st.applied,
        flush_seq: seq,
        skip: st.applied_skip,
        done: st.applied_done.clone(),
    };
    st.buf_bytes = 0;
    st.buf_since = None;
    st.log_bytes_since = 0;
    st.stats.flushes += 1;
    trim_log(inner, st);
    Ok(())
}

/// Deletes log segments before the checkpoint (best effort; a failure only costs disk).
/// When the checkpoint is at the very end of its segment and a newer segment exists
/// (the writer moved on, so nothing more comes to it), that segment goes too: a delete
/// starts a new segment so that the log of the deleted spans can go at once.
fn trim_log(inner: &Inner, st: &mut State) {
    let pos = st.committed.pos;
    let mut before = pos.segment;
    let next = qulight_wal::segment_path(&inner.cfg.wal_dir, pos.segment + 1);
    let cur = qulight_wal::segment_path(&inner.cfg.wal_dir, pos.segment);
    if next.exists() && fs::metadata(&cur).is_ok_and(|m| m.len() <= pos.offset) {
        before = pos.segment + 1;
    }
    if let Err(e) = qulight_wal::remove_segments_before(&inner.cfg.wal_dir, before) {
        st.stats.last_error = Some(format!("trimming the write-ahead log: {e}"));
    }
}

// ---------------------------------------------------------------------------------------
// Sealing

fn seal_day(inner: &Inner, project: i64, d: u32) -> Result<bool> {
    let _one = lock(&inner.seal_lock);
    // Writes from here on wait for the next seal.
    let waited = inner
        .state()
        .projects
        .get_mut(&project)
        .and_then(|p| p.days.get_mut(&d))
        .and_then(|day| day.waiting_since.take());
    let res = seal_spans(inner, project, d)
        .and_then(|spans| Ok(seal_metrics(inner, project, d)? || spans));
    // Failed, or skipped (another seal or digest had the day): the wait goes on.
    if !matches!(res, Ok(true))
        && let Some(w) = waited
        && let Some(day) = inner
            .state()
            .projects
            .get_mut(&project)
            .and_then(|p| p.days.get_mut(&d))
            .filter(|day| day.has_parts())
    {
        day.waiting_since = Some(day.waiting_since.map_or(w, |x| x.min(w)));
    }
    res
}

#[allow(
    clippy::too_many_lines,
    reason = "the seal protocol reads best in one place"
)]
fn seal_spans(inner: &Inner, project: i64, d: u32) -> Result<bool> {
    let cfg = &inner.cfg;
    let faults = &cfg.faults;
    let (inputs, dir, generation, dict, reuse, purge) = {
        let mut st = inner.state();
        if let Some(f) = &st.failed {
            return Err(Error::Closed(f.clone()));
        }
        let busy = st
            .projects
            .get(&project)
            .and_then(|p| p.days.get(&d))
            .is_some_and(Day::buffered);
        if busy {
            flush(inner, &mut st)?;
        }
        let Some(p) = st.projects.get_mut(&project) else {
            return Ok(false);
        };
        let pdir = p.dir.clone();
        let dict = p
            .dicts
            .iter()
            .next_back()
            .map(|(id, x)| (*id, Arc::clone(&x.bytes), x.baseline));
        let Some(day) = p.days.get_mut(&d) else {
            return Ok(false);
        };
        let purge = !day.tombs.is_empty();
        if (!day.has_span_parts() && !purge) || day.sealing {
            return Ok(false);
        }
        day.sealing = true;
        if purge {
            // From here new spans of the day do not point at content of its files: some
            // of it is about to be emptied (see `delete`).
            day.purging = true;
            day.dedup = Some(Dedup::from_entries(Vec::new()));
        }
        let generation = day
            .files
            .iter()
            .filter(|f| f.summary.kind == Kind::Sealed)
            .map(|f| f.summary.seq)
            .max()
            .unwrap_or(0)
            + 1;
        // The digest built before the seal, when it describes every input.
        let reuse = day.pre.clone().filter(|p| {
            !purge
                && generation == 1
                && day
                    .files
                    .iter()
                    .all(|f| f.summary.kind == Kind::Part && f.summary.seq <= p.seq)
        });
        (
            day.files.clone(),
            pdir.join(day::folder(d)),
            generation,
            dict,
            reuse,
            purge,
        )
    };
    let res = (|| -> Result<Arc<Segment>> {
        let dict = match dict {
            // A purge trains no dictionary: samples could hold deleted content.
            Some((id, bytes, _)) if purge => Some((id, bytes)),
            None if purge => None,
            Some((id, bytes, baseline)) => {
                check_drift(inner, project, &inputs, (id, bytes), baseline)?
            }
            None => sample_items(inner, project, &inputs)?
                .and_then(|s| train_dict(inner, project, &s).transpose())
                .transpose()?,
        };
        let path = write_sealed(
            inner,
            project,
            d,
            generation,
            &dir,
            &inputs,
            dict,
            reuse.as_ref(),
            purge,
        )?;
        sync_dir(&dir)?;
        Ok(Arc::new(Segment::open(&path)?))
    })();
    let digest_path = dir.join(digest::file_name(generation));
    let totals_path = dir.join(totals::file_name(generation));
    let mut st = inner.state();
    let day = st
        .projects
        .get_mut(&project)
        .and_then(|p| p.days.get_mut(&d));
    let seg = match res {
        Ok(seg) => seg,
        Err(e) => {
            if let Some(day) = day {
                day.sealing = false;
                if purge {
                    day.purging = false;
                    day.dedup = None;
                }
                if reuse.is_some() {
                    // Its files may be renamed already: built again before the next try.
                    day.pre = None;
                }
            }
            cap::rebook(&mut st, project, d);
            let _ = remove(&dir.join(format!("{}.tmp", Kind::Sealed.file_name(generation))));
            for name in index_names(generation) {
                let _ = remove(&dir.join(format!("{name}.tmp")));
                let _ = remove(&dir.join(name));
            }
            let _ = remove(&digest_path);
            let _ = remove(&totals_path);
            st.stats.last_error = Some(e.to_string());
            return Err(e);
        }
    };
    let Some(day) = day else {
        // The day was dropped meanwhile.
        let _ = remove(&seg.path);
        for name in index_names(generation) {
            let _ = remove(&dir.join(name));
        }
        let _ = remove(&digest_path);
        let _ = remove(&totals_path);
        return Ok(false);
    };
    let gone: HashSet<(Kind, u64)> = inputs
        .iter()
        .map(|f| (f.summary.kind, f.summary.seq))
        .collect();
    day.files
        .retain(|f| !gone.contains(&(f.summary.kind, f.summary.seq)));
    day.files.insert(0, seg);
    sort_files(&mut day.files);
    day.sealing = false;
    // Deletes whose files were all inputs are done: the new file holds none of their
    // rows. (No delete starts during a seal, so that is all of them.)
    let done: Vec<u64> = day
        .tombs
        .iter()
        .filter(|t| t.files.iter().all(|f| gone.contains(f)))
        .map(|t| t.seq)
        .collect();
    day.tombs.retain(|t| !done.contains(&t.seq));
    delete::apply_gone(day);
    if purge {
        day.purging = false;
        // Read again from the files: emptied items are not in it.
        day.dedup = None;
    }
    // The seal read every input whole: they are readable again.
    day.hashes_unread = false;
    let old_digest = day.digest.replace(DayDigest {
        generation,
        size: fs::metadata(&digest_path).map_or(0, |m| m.len()),
        path: digest_path,
    });
    let new_totals = fs::metadata(&totals_path).ok().map(|m| DayDigest {
        generation,
        size: m.len(),
        path: totals_path,
    });
    let old_totals = std::mem::replace(&mut day.totals, new_totals);
    // Taken over, or describes parts that are gone.
    let old_pre = day.pre.take().filter(|_| reuse.is_none());
    day.search_bytes = index_names(generation)
        .iter()
        .map(|n| fs::metadata(dir.join(n)).map_or(0, |m| m.len()))
        .sum();
    st.stats.seals += 1;
    if purge {
        st.stats.purges += 1;
    }
    cap::rebook(&mut st, project, d);
    let records_done = match st.projects.get_mut(&project) {
        Some(p) if !done.is_empty() => delete::day_done(p, d, &done),
        _ => Vec::new(),
    };
    cap::rebook_dicts(&mut st, project);
    drop(st);
    if let Some(old) = old_pre {
        remove(&old.digest)?;
        remove(&old.totals)?;
    }
    if let Some(old) = old_digest {
        remove(&old.path)?;
    }
    if let Some(old) = old_totals {
        remove(&old.path)?;
    }
    for f in &inputs {
        faults.check("seal.remove")?;
        if f.summary.kind == Kind::Sealed {
            for name in index_names(f.summary.seq) {
                remove(&dir.join(name))?;
            }
        }
        if f.remote_key().is_some() {
            tier::remove_segment(inner, f)?;
        } else {
            remove(&f.path)?;
        }
    }
    sync_dir(&dir)?;
    // Records of deletes done on every day go last: until the old files are gone, the
    // record is what keeps their deleted rows hidden after a restart.
    for r in &records_done {
        faults.check("purge.record")?;
        remove(r)?;
    }
    if !records_done.is_empty() {
        sync_dir(&pdir_of(&dir))?;
    }
    Ok(true)
}

/// The project folder of a day folder.
fn pdir_of(day_dir: &Path) -> PathBuf {
    day_dir
        .parent()
        .map_or_else(PathBuf::new, Path::to_path_buf)
}

#[allow(clippy::too_many_lines, reason = "content, rows, digest in one pass")]
#[allow(
    clippy::too_many_arguments,
    reason = "the seal's inputs and what it may take over"
)]
fn write_sealed(
    inner: &Inner,
    project: i64,
    d: u32,
    generation: u64,
    dir: &Path,
    inputs: &[Arc<Segment>],
    dict: Option<(u32, Arc<Vec<u8>>)>,
    reuse: Option<&PreDigest>,
    purge: bool,
) -> Result<PathBuf> {
    let cfg = &inner.cfg;
    let dicts = input_dicts(inner, project, inputs)?;
    let first_ord = inputs
        .iter()
        .map(|f| f.summary.first_ord)
        .min()
        .unwrap_or(0);
    let end_ord = inputs
        .iter()
        .map(|f| f.summary.end_ord())
        .max()
        .unwrap_or(first_ord);
    let mut w = SegmentWriter::create(
        dir,
        WriteOptions {
            kind: Kind::Sealed,
            project,
            day: d,
            seq: generation,
            inputs: inputs
                .iter()
                .map(|f| (f.summary.kind, f.summary.seq))
                .collect(),
            level: cfg.sealed_level,
            dict,
            first_ord,
            block_bytes: cfg.sealed_block_bytes,
            group_bytes: cfg.group_bytes,
            group_rows: cfg.group_rows,
            window_log: cfg.sealed_window_log,
            text_index: true,
        },
    )?;
    // Inputs hold consecutive ordinal ranges; check before writing.
    let mut expect = first_ord;
    for f in inputs {
        if f.summary.first_ord != expect {
            return Err(Error::Corrupt(format!(
                "{}: content items start at {}, expected {expect}",
                f.path.display(),
                f.summary.first_ord
            )));
        }
        expect = f.summary.end_ord();
    }
    // A purge empties the items no row that stays refers to (see `delete`).
    let kept = if purge {
        Some(kept_items(inputs, &dicts, first_ord, end_ord)?)
    } else {
        None
    };
    let keeps = |o: u32| kept.as_ref().is_none_or(|k| k.has(o));
    for f in inputs {
        let mut hs = f.hashes()?;
        if kept.is_some() {
            for (o, h) in (f.summary.first_ord..).zip(hs.iter_mut()) {
                if !keeps(o) {
                    *h = [0; crate::record::HASH_LEN];
                }
            }
        }
        w.push_hashes(&hs)?;
    }
    let mut indexes = Vec::with_capacity(inputs.len());
    for f in inputs {
        let idx = f.index()?;
        let dd = dicts.get(&f.summary.dict).map(AsRef::as_ref);
        let mut o = f.summary.first_ord;
        for b in &idx.blocks {
            let raw = f.block(b, dd)?;
            for (k, body) in block_items(&raw)? {
                if keeps(o) {
                    w.item(k, body)?;
                } else {
                    w.item(ITEM_BODY, &[])?;
                }
                o += 1;
            }
        }
        indexes.push(idx);
    }
    // Spans stored as more than one row (fragments, or a span sent again): their rows
    // are held back until all are seen, then merged into one row.
    let (mut merge_counts, nrows) = repeated_keys(inputs, &indexes)?;
    // A large day's digest is built in passes over trace id ranges, so it holds about
    // `digest_pass_rows` rows' worth of traces at a time; a small day's in this pass.
    let passes = nrows.div_ceil(cfg.digest_pass_rows.max(1)).clamp(1, 256);
    // Sorted pairs (half the memory of the map) for the passes after the rows.
    let counts_again: Option<Vec<(Key, usize)>> = (passes > 1 && reuse.is_none()).then(|| {
        let mut v: Vec<(Key, usize)> = merge_counts.iter().map(|(k, n)| (*k, *n)).collect();
        v.sort_unstable_by_key(|x| x.0);
        v
    });
    let mut pending: HashMap<Key, Vec<Row>> = HashMap::new();
    let mut same_id = 0u64;
    let mut dg = DigestBuilder::new();
    // Rows: sorted in runs of `sort_bytes`.
    let mut run: Vec<Row> = Vec::new();
    let mut run_bytes = 0usize;
    for (f, idx) in inputs.iter().zip(&indexes) {
        for g in &idx.groups {
            for r in f.group(g, &|_, _| true)? {
                let k = merge::key(&r.rec);
                let r = match merge_counts.get(&k) {
                    None => r,
                    Some(&want) => {
                        let rows = pending.entry(k).or_default();
                        rows.push(r);
                        if rows.len() < want {
                            continue;
                        }
                        merge_counts.remove(&k);
                        merge_rows_counted(pending.remove(&k).unwrap_or_default(), &mut same_id)
                    }
                };
                if passes == 1 && reuse.is_none() {
                    dg.add(&r.rec);
                }
                run_bytes += r.approx_bytes();
                run.push(r);
                if run_bytes >= cfg.sort_bytes {
                    run.sort_by(|a, b| a.sort_key().cmp(&b.sort_key()));
                    for r in run.drain(..) {
                        w.row(r)?;
                    }
                    run_bytes = 0;
                }
            }
        }
    }
    for rows in pending.into_values() {
        let r = merge_rows_counted(rows, &mut same_id);
        if passes == 1 && reuse.is_none() {
            dg.add(&r.rec);
        }
        run.push(r);
    }
    drop(merge_counts);
    if same_id > 0 {
        note_same_id(inner, same_id);
    }
    run.sort_by(|a, b| a.sort_key().cmp(&b.sort_key()));
    for r in run {
        w.row(r)?;
    }
    if let Some(pre) = reuse {
        // The digest and totals built before the seal describe exactly these inputs.
        fs::rename(&pre.digest, dir.join(digest::file_name(generation)))
            .map_err(io(format!("renaming {}", pre.digest.display())))?;
        fs::rename(&pre.totals, dir.join(totals::file_name(generation)))
            .map_err(io(format!("renaming {}", pre.totals.display())))?;
        sync_dir(dir)?;
    } else {
        // The digest goes first: a digest without its sealed file is deleted on open.
        let path = dir.join(digest::file_name(generation));
        digest_of(
            inner,
            project,
            d,
            generation,
            inputs,
            &indexes,
            counts_again.as_deref(),
            passes,
            dg,
            &path,
        )?;
        drop(indexes);
        write_totals(&path, &dir.join(totals::file_name(generation)), &cfg.faults)?;
    }
    w.finish(&cfg.faults)
}

/// One bit per content item of a day, from its first ordinal.
struct ItemBits {
    first: u32,
    bits: Vec<u64>,
}

impl ItemBits {
    fn set(&mut self, o: u32) {
        if let Some(i) = o.checked_sub(self.first).map(|i| i as usize)
            && let Some(w) = self.bits.get_mut(i / 64)
        {
            *w |= 1 << (i % 64);
        }
    }

    fn has(&self, o: u32) -> bool {
        o.checked_sub(self.first)
            .map(|i| i as usize)
            .and_then(|i| self.bits.get(i / 64).map(|w| w >> (i % 64) & 1 == 1))
            .unwrap_or(false)
    }
}

/// The content items of a purge's inputs that rows staying refer to: directly, or as a
/// chunk of a large body that stays. Rows of deleted traces are not read (the files
/// leave them out). One bit per item of the day.
fn kept_items(
    inputs: &[Arc<Segment>],
    dicts: &HashMap<u32, Arc<zstd::dict::DecoderDictionary<'static>>>,
    first: u32,
    end: u32,
) -> Result<ItemBits> {
    let n = end.saturating_sub(first) as usize;
    let mut k = ItemBits {
        first,
        bits: vec![0; n.div_ceil(64)],
    };
    for f in inputs {
        let idx = f.index()?;
        for g in &idx.groups {
            for r in f.group(g, &|_, _| true)? {
                for o in r.refs {
                    k.set(o);
                }
            }
        }
    }
    for f in inputs {
        let idx = f.index()?;
        let dd = dicts.get(&f.summary.dict).map(AsRef::as_ref);
        let mut o = f.summary.first_ord;
        for b in &idx.blocks {
            let raw = f.block(b, dd)?;
            for (kind, body) in block_items(&raw)? {
                if kind == ITEM_CHUNKED && k.has(o) {
                    for c in chunk_ords(body)? {
                        k.set(c);
                    }
                }
                o += 1;
            }
        }
    }
    Ok(k)
}

/// Writes the totals (see `crate::totals`) of the digest just written at `digest`.
fn write_totals(digest: &Path, path: &Path, faults: &Faults) -> Result<()> {
    let t = totals::build(&digest::Digest::open(digest)?)?;
    totals::write(path, &t, faults)
}

/// Writes the digest of a day's `inputs` (see `crate::digest`) to `path`. With `counts`
/// (repeated span keys, sorted) the rows are read again in `passes` passes over trace id
/// ranges, rows of one span merged, so about `digest_pass_rows` rows' worth of traces is
/// held at a time; without, `dg` already holds every row. The compressed blocks of the
/// passes wait in a file next to the digest, not in memory. Waits for the store's heavy
/// gate: a query reading several days from their rows and this phase take turns.
#[allow(
    clippy::too_many_arguments,
    reason = "the inputs and their indexes, read once by the caller"
)]
fn digest_of(
    inner: &Inner,
    project: i64,
    d: u32,
    generation: u64,
    inputs: &[Arc<Segment>],
    indexes: &[crate::segment::Index],
    counts: Option<&[(Key, usize)]>,
    passes: usize,
    mut dg: DigestBuilder,
    path: &Path,
) -> Result<()> {
    let _heavy = inner.heavy.enter();
    let others = scan::other_days_of(inner, project, d);
    let multi_of = |dg: &DigestBuilder| -> Result<Vec<[u8; 16]>> {
        let maybe: Vec<[u8; 16]> = dg
            .trace_ids()
            .filter(|t| others.may_have(t))
            .copied()
            .collect();
        let mut m: Vec<[u8; 16]> = others.confirm(&maybe)?.into_iter().collect();
        m.sort_unstable();
        Ok(m)
    };
    let mut multi = Vec::new();
    // A day read in one pass has few blocks.
    let mut blocks = if counts.is_some() && passes > 1 {
        digest::Blocks::beside(path)?
    } else {
        digest::Blocks::in_memory()
    };
    if let Some(counts) = counts {
        for p in 0..passes {
            let (lo, hi) = (256 * p / passes, 256 * (p + 1) / passes);
            let in_range = |t: &[u8; 16]| (lo..hi).contains(&usize::from(t[0]));
            let mut pending: HashMap<Key, Vec<Row>> = HashMap::new();
            for (f, idx) in inputs.iter().zip(indexes) {
                for g in &idx.groups {
                    for r in f.group(g, &|t, _| in_range(t))? {
                        let k = merge::key(&r.rec);
                        let Some(want) = counts
                            .binary_search_by_key(&k, |x| x.0)
                            .ok()
                            .map(|i| counts[i].1)
                        else {
                            dg.add(&r.rec);
                            continue;
                        };
                        let rows = pending.entry(k).or_default();
                        rows.push(r);
                        if rows.len() == want {
                            let rows = pending.remove(&k).unwrap_or_default();
                            dg.add(&merge_rows(rows).rec);
                        }
                    }
                }
            }
            for r in pending.into_values().map(merge_rows) {
                dg.add(&r.rec);
            }
            let m = multi_of(&dg)?;
            dg.take_blocks(&m, &mut blocks)?;
            multi.extend(m);
        }
    } else {
        multi = multi_of(&dg)?;
        dg.take_blocks(&multi, &mut blocks)?;
    }
    let sessions: Vec<String> = dg
        .sessions()
        .filter(|s| others.may_have_session(s))
        .map(str::to_owned)
        .collect();
    let sessions: Vec<&str> = sessions.iter().map(String::as_str).collect();
    dg.write(
        path,
        project,
        d,
        generation,
        &multi,
        &sessions,
        &blocks,
        &inner.cfg.faults,
    )
}

/// Builds the digest and totals of the part files of one day that is over, idle and
/// never sealed, so lists and usage read it like a sealed day until it is sealed (the
/// seal then takes them over). One day per call; returns whether it built one.
#[allow(
    clippy::too_many_lines,
    reason = "pick, build, then record, in one place"
)]
fn build_pre_digest(inner: &Inner) -> Result<bool> {
    let cfg = &inner.cfg;
    let now = (cfg.clock)();
    let pick = {
        let mut st = inner.state();
        if let Some(f) = &st.failed {
            return Err(Error::Closed(f.clone()));
        }
        let mut pick = None;
        'find: for (pid, p) in &mut st.projects {
            // Newest first: a list of the last few days stops reading rows (and waiting
            // for this backlog) once those days have their digests.
            for (d, day) in p.days.iter_mut().rev() {
                let ended = (u64::from(*d) + 1) * NS_PER_DAY;
                let parts: Vec<Arc<Segment>> = day
                    .files
                    .iter()
                    .filter(|f| f.summary.kind == Kind::Part)
                    .cloned()
                    .collect();
                let Some(top) = parts.iter().map(|f| f.summary.seq).max() else {
                    continue;
                };
                // A day with deletes waiting is written again soon anyway.
                if day.sealing
                    || day.buf.is_some()
                    || !day.tombs.is_empty()
                    || parts.len() != day.files.len()
                    || now < ended
                    || !day.waited(cfg, now, ended)
                    || day.pre.as_ref().is_some_and(|x| x.seq >= top)
                    || day.pre_failed.is_some_and(|x| x >= top)
                {
                    continue;
                }
                day.sealing = true;
                pick = Some((*pid, *d, parts, top, p.dir.join(day::folder(*d))));
                break 'find;
            }
        }
        pick
    };
    let Some((project, d, inputs, top, dir)) = pick else {
        inner.heavy.reserve(false);
        return Ok(false);
    };
    // Queries that read unsealed days from their rows wait until the backlog is digested.
    inner.heavy.reserve(true);
    let dpath = dir.join(pre_name("digest", top));
    let tpath = dir.join(pre_name("totals", top));
    let res = (|| -> Result<u64> {
        let mut indexes = Vec::with_capacity(inputs.len());
        for f in &inputs {
            indexes.push(f.index()?);
        }
        let (counts, nrows) = repeated_keys(&inputs, &indexes)?;
        let passes = nrows.div_ceil(cfg.digest_pass_rows.max(1)).clamp(1, 256);
        let mut counts: Vec<(Key, usize)> = counts.into_iter().collect();
        counts.sort_unstable_by_key(|x| x.0);
        // Generation 1: what the day's first seal takes it over as.
        digest_of(
            inner,
            project,
            d,
            1,
            &inputs,
            &indexes,
            Some(&counts),
            passes,
            DigestBuilder::new(),
            &dpath,
        )?;
        drop(indexes);
        drop(counts);
        write_totals(&dpath, &tpath, &cfg.faults)?;
        Ok(fs::metadata(&dpath).map_or(0, |m| m.len())
            + fs::metadata(&tpath).map_or(0, |m| m.len()))
    })();
    let mut st = inner.state();
    let day = st
        .projects
        .get_mut(&project)
        .and_then(|p| p.days.get_mut(&d));
    let Some(day) = day else {
        drop(st);
        let _ = remove(&dpath);
        let _ = remove(&tpath);
        return Ok(true);
    };
    day.sealing = false;
    match res {
        Ok(size) => {
            let old = day.pre.replace(PreDigest {
                seq: top,
                digest: dpath,
                totals: tpath,
                size,
            });
            cap::rebook(&mut st, project, d);
            drop(st);
            if let Some(old) = old {
                remove(&old.digest)?;
                remove(&old.totals)?;
            }
            Ok(true)
        }
        Err(e) => {
            day.pre_failed = Some(top);
            drop(st);
            let _ = remove(&dpath);
            let _ = remove(&tpath);
            inner.heavy.reserve(false);
            Err(e)
        }
    }
}

/// Hash of a span key, for counting repeats in little memory.
fn key_hash(k: &Key) -> u64 {
    let mut s = [0u8; 8];
    s.copy_from_slice(&k.1);
    trace_key(&k.0)
        ^ u64::from_le_bytes(s)
            .rotate_left(17)
            .wrapping_mul(0x9e37_79b9_7f4a_7c15)
}

/// How many rows each span stored as more than one row has in `inputs` (up to
/// [`MAX_MERGE_KEYS`] spans). Memory: 8 bytes per row while counting.
fn repeated_keys(
    inputs: &[Arc<Segment>],
    indexes: &[crate::segment::Index],
) -> Result<(HashMap<Key, usize>, usize)> {
    let mut hashes: Vec<u64> = Vec::new();
    for (f, idx) in inputs.iter().zip(indexes) {
        for g in &idx.groups {
            hashes.extend(f.group_keys(g)?.iter().map(key_hash));
        }
    }
    let rows = hashes.len();
    let dups = repeated_hashes(hashes);
    let mut counts: HashMap<Key, usize> = HashMap::new();
    if dups.is_empty() {
        return Ok((counts, rows));
    }
    for (f, idx) in inputs.iter().zip(indexes) {
        for g in &idx.groups {
            for k in f.group_keys(g)? {
                if dups.contains(&key_hash(&k))
                    && (counts.len() < MAX_MERGE_KEYS || counts.contains_key(&k))
                {
                    *counts.entry(k).or_default() += 1;
                }
            }
        }
    }
    counts.retain(|_, n| *n > 1);
    Ok((counts, rows))
}

/// The values that occur more than once.
fn repeated_hashes(mut hashes: Vec<u64>) -> HashSet<u64> {
    hashes.sort_unstable();
    let mut dups = HashSet::new();
    for w in hashes.windows(2) {
        if w[0] == w[1] {
            dups.insert(w[0]);
        }
    }
    dups
}

/// The values that occur more than once, sorted, each with how often it occurs.
/// Memory: 12 bytes per repeated value.
fn repeated_counts(mut hashes: Vec<u64>) -> Vec<(u64, u32)> {
    hashes.sort_unstable();
    let mut out: Vec<(u64, u32)> = Vec::new();
    let mut i = 0;
    while i < hashes.len() {
        let mut j = i + 1;
        while j < hashes.len() && hashes[j] == hashes[i] {
            j += 1;
        }
        if j - i > 1 {
            out.push((hashes[i], u32::try_from(j - i).unwrap_or(u32::MAX)));
        }
        i = j;
    }
    out.shrink_to_fit();
    out
}

/// Merges the rows of one span: fields as [`merge::merge_meta`], content references
/// added once.
fn merge_rows(rows: Vec<Row>) -> Row {
    merge_rows_counted(rows, &mut 0)
}

/// [`merge_rows`], adding to `same_id` the rows that were another span with the same ids.
fn merge_rows_counted(mut rows: Vec<Row>, same_id: &mut u64) -> Row {
    rows.sort_by_key(|r| merge::order(&r.rec));
    let mut it = rows.into_iter();
    let mut base = it.next().unwrap_or_default();
    for f in it {
        if merge::merge_meta(&mut base.rec, &f.rec) {
            *same_id += 1;
        }
        for o in f.refs {
            if !base.refs.contains(&o) {
                base.refs.push(o);
            }
        }
    }
    base
}

fn input_dicts(
    inner: &Inner,
    project: i64,
    inputs: &[Arc<Segment>],
) -> Result<HashMap<u32, Arc<zstd::dict::DecoderDictionary<'static>>>> {
    let st = inner.state();
    let mut out = HashMap::new();
    for f in inputs {
        let id = f.summary.dict;
        if id == 0 || out.contains_key(&id) {
            continue;
        }
        let d = st
            .projects
            .get(&project)
            .and_then(|p| p.dicts.get(&id))
            .ok_or_else(|| {
                Error::Corrupt(format!("{}: dictionary {id} is missing", f.path.display()))
            })?;
        out.insert(id, Arc::clone(&d.dec));
    }
    Ok(out)
}

/// A spread sample of `inputs`' content items (every k-th item, up to
/// [`StoreConfig::train_bytes`]), or `None` when there is too little content.
fn sample_items(
    inner: &Inner,
    project: i64,
    inputs: &[Arc<Segment>],
) -> Result<Option<Vec<Vec<u8>>>> {
    let cfg = &inner.cfg;
    let dicts = input_dicts(inner, project, inputs)?;
    let mut total = 0u64;
    let mut indexes = Vec::new();
    for f in inputs {
        let idx = f.index()?;
        total += idx
            .blocks
            .iter()
            .map(|b| u64::from(b.raw_len()))
            .sum::<u64>();
        indexes.push(idx);
    }
    let budget = cfg.train_bytes as u64;
    if total < 64 * 1024 {
        return Ok(None);
    }
    // Take every k-th item so the sample spreads over the day.
    let step = total.div_ceil(budget).max(1);
    let mut samples: Vec<Vec<u8>> = Vec::new();
    let mut taken = 0u64;
    let mut i = 0u64;
    'outer: for (f, idx) in inputs.iter().zip(&indexes) {
        let dd = dicts.get(&f.summary.dict).map(AsRef::as_ref);
        for b in &idx.blocks {
            let raw = f.block(b, dd)?;
            for (k, body) in block_items(&raw)? {
                if k == ITEM_CHUNKED {
                    continue;
                }
                i += 1;
                if !i.is_multiple_of(step) {
                    continue;
                }
                let s = &body[..body.len().min(16 * 1024)];
                taken += s.len() as u64;
                samples.push(s.to_vec());
                if taken >= budget {
                    break 'outer;
                }
            }
        }
    }
    Ok((samples.len() >= 32).then_some(samples))
}

/// How well `dict` compresses `samples` one by one (raw bytes over compressed bytes),
/// at a fast level so the check stays cheap.
fn sample_ratio(samples: &[&Vec<u8>], dict: &[u8]) -> Result<f64> {
    let mut c = zstd::bulk::Compressor::with_dictionary(3, dict)
        .map_err(io("starting zstd for a dictionary check"))?;
    let (mut raw, mut z) = (0usize, 0usize);
    for s in samples {
        raw += s.len();
        z += c
            .compress(s)
            .map_err(io("compressing a dictionary sample"))?
            .len();
    }
    #[allow(clippy::cast_precision_loss, reason = "a ratio")]
    Ok(raw as f64 / z.max(1) as f64)
}

/// Keeps the project's dictionary for this seal, or trains a new one when the day's
/// content compresses clearly worse with it than the held-out sample did at training.
fn check_drift(
    inner: &Inner,
    project: i64,
    inputs: &[Arc<Segment>],
    current: (u32, Arc<Vec<u8>>),
    baseline: Option<f64>,
) -> Result<Option<(u32, Arc<Vec<u8>>)>> {
    let Some(samples) = sample_items(inner, project, inputs)? else {
        return Ok(Some(current));
    };
    let all: Vec<&Vec<u8>> = samples.iter().collect();
    let now = sample_ratio(&all, &current.1)?;
    let Some(base) = baseline else {
        // A dictionary from before ratios were recorded: today sets its baseline.
        let mut st = inner.state();
        if let Some(d) = st
            .projects
            .get_mut(&project)
            .and_then(|p| p.dicts.get_mut(&current.0))
        {
            d.baseline = Some(now);
        }
        return Ok(Some(current));
    };
    if now >= base * (1.0 - inner.cfg.dict_drift) {
        return Ok(Some(current));
    }
    let new = train_dict(inner, project, &samples)?;
    if new.is_some() {
        inner.state().stats.dict_retrains += 1;
    }
    Ok(new.or(Some(current)))
}

/// Trains a dictionary on three quarters of `samples`, measures it on the other
/// quarter (the baseline for drift checks) and stores it as the project's newest.
fn train_dict(
    inner: &Inner,
    project: i64,
    samples: &[Vec<u8>],
) -> Result<Option<(u32, Arc<Vec<u8>>)>> {
    let cfg = &inner.cfg;
    let mut train: Vec<&[u8]> = Vec::new();
    let mut held: Vec<&Vec<u8>> = Vec::new();
    for (i, x) in samples.iter().enumerate() {
        if i % 4 == 0 {
            held.push(x);
        } else {
            train.push(x);
        }
    }
    if train.len() < 32 {
        return Ok(None);
    }
    let Ok(dict) = zstd::dict::from_samples(&train, cfg.dict_bytes) else {
        return Ok(None);
    };
    drop(train);
    let baseline = sample_ratio(&held, &dict)?;
    let pdir = {
        let st = inner.state();
        st.projects.get(&project).map(|p| p.dir.clone())
    };
    let Some(pdir) = pdir else { return Ok(None) };
    let id = {
        let st = inner.state();
        st.projects
            .get(&project)
            .and_then(|p| p.dicts.keys().next_back().copied())
            .unwrap_or(0)
            + 1
    };
    qulight_wal::create_private_dir_all(&pdir)
        .map_err(io(format!("creating {}", pdir.display())))?;
    let mut body = Vec::with_capacity(dict.len() + 8);
    body.extend_from_slice(&baseline.to_le_bytes());
    body.extend_from_slice(&dict);
    write_durable(
        &pdir.join(dict_name(id)),
        DICT_MAGIC,
        &body,
        &cfg.faults,
        "dict",
    )?;
    let entry = Dict {
        dec: Arc::new(zstd::dict::DecoderDictionary::copy(&dict)),
        bytes: Arc::new(dict),
        baseline: Some(baseline),
    };
    let bytes = Arc::clone(&entry.bytes);
    let mut st = inner.state();
    if let Some(p) = st.projects.get_mut(&project) {
        p.dicts.insert(id, entry);
    }
    cap::rebook_dicts(&mut st, project);
    Ok(Some((id, bytes)))
}

/// Merges a day's metric parts (and its earlier sealed metric file) into one sealed
/// metric file at the sealed zstd level.
#[allow(
    clippy::too_many_lines,
    reason = "inputs, points by time, swap in one pass"
)]
fn seal_metrics(inner: &Inner, project: i64, d: u32) -> Result<bool> {
    let cfg = &inner.cfg;
    let (inputs, dir, generation) = {
        let mut st = inner.state();
        if let Some(f) = &st.failed {
            return Err(Error::Closed(f.clone()));
        }
        let busy = st
            .projects
            .get(&project)
            .and_then(|p| p.days.get(&d))
            .is_some_and(|day| !day.mbuf.is_empty());
        if busy {
            flush(inner, &mut st)?;
        }
        let Some(p) = st.projects.get_mut(&project) else {
            return Ok(false);
        };
        let dir = p.dir.join(day::folder(d));
        let Some(day) = p.days.get_mut(&d) else {
            return Ok(false);
        };
        if !day.has_metric_parts() || day.sealing {
            return Ok(false);
        }
        day.sealing = true;
        let generation = day
            .metric_files
            .iter()
            .filter(|m| m.kind == MKind::Sealed)
            .map(|m| m.seq)
            .max()
            .unwrap_or(0)
            + 1;
        (day.metric_files.clone(), dir, generation)
    };
    let res = (|| -> Result<Arc<MetricFile>> {
        let mut w = MetricWriter::create(
            &dir,
            MetricWriteOptions {
                kind: MKind::Sealed,
                project,
                day: d,
                seq: generation,
                inputs: inputs.iter().map(|m| (m.kind, m.seq)).collect(),
                level: cfg.sealed_level,
            },
        )?;
        // By time, in runs of `sort_bytes` (a whole day of LLM series usually fits one).
        let mut run: Vec<MetricPoint> = Vec::new();
        let mut run_bytes = 0usize;
        let mut put = |run: &mut Vec<MetricPoint>| -> Result<()> {
            run.sort_by_key(|p| p.time);
            for p in run.drain(..) {
                w.push(p)?;
            }
            Ok(())
        };
        for m in &inputs {
            for g in &m.groups {
                for p in m.group(g)? {
                    run_bytes += p.approx_bytes();
                    run.push(p);
                    if run_bytes >= cfg.sort_bytes {
                        put(&mut run)?;
                        run_bytes = 0;
                    }
                }
            }
        }
        put(&mut run)?;
        drop(put);
        let path = w.finish(&cfg.faults)?;
        sync_dir(&dir)?;
        Ok(Arc::new(MetricFile::open(&path)?))
    })();
    let mut st = inner.state();
    let day = st
        .projects
        .get_mut(&project)
        .and_then(|p| p.days.get_mut(&d));
    let m = match res {
        Ok(m) => m,
        Err(e) => {
            if let Some(day) = day {
                day.sealing = false;
            }
            let _ = remove(&dir.join(format!("{}.tmp", MKind::Sealed.file_name(generation))));
            st.stats.last_error = Some(e.to_string());
            return Err(e);
        }
    };
    let Some(day) = day else {
        let _ = remove(&m.path);
        return Ok(false);
    };
    let gone: HashSet<(MKind, u64)> = inputs.iter().map(|m| (m.kind, m.seq)).collect();
    day.metric_files
        .retain(|x| !gone.contains(&(x.kind, x.seq)));
    day.metric_files.insert(0, m);
    day.sealing = false;
    cap::rebook(&mut st, project, d);
    drop(st);
    for m in &inputs {
        cfg.faults.check("mseal.remove")?;
        remove(&m.path)?;
    }
    sync_dir(&dir)?;
    Ok(true)
}

// ---------------------------------------------------------------------------------------
// Retention and the background thread

fn drop_days(inner: &Inner, project: i64, before: u32) -> Result<usize> {
    tier::drop_days(inner, project, before)
}

/// Deletes dictionaries no file refers to any more (their days were sealed again with a
/// newer one, or dropped), keeping each project's newest. Run on the background thread,
/// after the day folders are open. A reader that took a dictionary before keeps its copy.
fn drop_unused_dicts(inner: &Inner) -> Result<()> {
    let gone: Vec<(PathBuf, PathBuf)> = {
        let mut st = inner.state();
        let mut gone = Vec::new();
        for p in st.projects.values_mut() {
            if p.dicts.len() < 2 {
                continue;
            }
            // A damaged file whose dictionary is not known may need any of them.
            if p.damaged_dicts.contains(&UNKNOWN_DICT) {
                continue;
            }
            let newest = p.dicts.keys().next_back().copied();
            let used: HashSet<u32> = p
                .days
                .values()
                .flat_map(|d| d.files.iter().map(|f| f.summary.dict))
                .chain(p.damaged_dicts.iter().copied())
                .collect();
            let unused: Vec<u32> = p
                .dicts
                .keys()
                .copied()
                .filter(|id| Some(*id) != newest && !used.contains(id))
                .collect();
            for id in unused {
                p.dicts.remove(&id);
                gone.push((p.dir.join(dict_name(id)), p.dir.clone()));
            }
        }
        let ids: Vec<i64> = st.projects.keys().copied().collect();
        for p in ids {
            cap::rebook_dicts(&mut st, p);
        }
        gone
    };
    for (path, dir) in &gone {
        remove(path)?;
        sync_dir(dir)?;
    }
    if !gone.is_empty() {
        inner.state().stats.dicts_dropped += gone.len() as u64;
    }
    Ok(())
}

/// Forgets the dedup maps of days nobody wrote to for [`StoreConfig::dedup_idle`]
/// (whether or not sealing is held back), then, while the maps of the other days hold
/// more than [`StoreConfig::dedup_bytes`], those of the days written longest ago. A
/// forgotten map is read back from the day's files when the day gets a new span.
fn forget_dedup(inner: &Inner, st: &mut State, now: u64) -> Result<()> {
    let cfg = &inner.cfg;
    let idle = u64::try_from(cfg.dedup_idle.min(cfg.seal_idle).as_nanos()).unwrap_or(u64::MAX);
    let mut held: Vec<(u64, i64, u32, usize)> = Vec::new();
    for (pid, p) in &mut st.projects {
        for (d, day) in &mut p.days {
            if day.buffered() {
                if let Some(m) = &day.dedup {
                    held.push((u64::MAX, *pid, *d, m.heap_bytes()));
                }
                continue;
            }
            if now.saturating_sub(day.last_write) >= idle {
                day.dedup = None;
            } else if let Some(m) = &day.dedup {
                held.push((day.last_write, *pid, *d, m.heap_bytes()));
            }
        }
    }
    let mut total: usize = held.iter().map(|h| h.3).sum();
    // The newest map always stays, so with one map there is nothing to drop.
    if total <= cfg.dedup_bytes || held.len() < 2 {
        return Ok(());
    }
    // Over the cap: write the buffer out so every map can go, then keep the newest.
    flush(inner, st)?;
    held.sort_by_key(|h| h.0);
    let newest = held.last().map(|h| (h.1, h.2));
    for (_, pid, d, bytes) in held {
        if total <= cfg.dedup_bytes || Some((pid, d)) == newest {
            break;
        }
        if let Some(day) = st.projects.get_mut(&pid).and_then(|p| p.days.get_mut(&d)) {
            day.dedup = None;
            total -= bytes;
        }
    }
    Ok(())
}

/// Builds the totals of up to `max` sealed days that have a digest of their sealed file
/// but no totals (sealed before totals existed). Queries read such days from their
/// digest until then.
fn build_missing_totals(inner: &Inner, max: usize) -> Result<usize> {
    let mut built = 0;
    while built < max {
        let next = {
            let st = inner.state();
            if let Some(f) = &st.failed {
                return Err(Error::Closed(f.clone()));
            }
            st.projects.iter().find_map(|(pid, p)| {
                p.days.iter().find_map(|(d, day)| {
                    let g = day.digest.as_ref()?;
                    let sealed = day
                        .files
                        .iter()
                        .any(|f| f.summary.kind == Kind::Sealed && f.summary.seq == g.generation);
                    (sealed
                        && !day.sealing
                        && day
                            .totals
                            .as_ref()
                            .is_none_or(|t| t.generation != g.generation))
                    .then(|| (*pid, *d, g.clone(), p.dir.join(day::folder(*d))))
                })
            })
        };
        let Some((project, d, g, dir)) = next else {
            break;
        };
        let _heavy = inner.heavy.enter();
        let path = dir.join(totals::file_name(g.generation));
        let made = digest::Digest::open(&g.path).and_then(|x| totals::build(&x));
        let made = match made {
            Ok(body) => totals::write(&path, &body, &inner.cfg.faults).map(|()| true),
            // A damaged digest gets no totals: queries read around it.
            Err(Error::Corrupt(_)) => Ok(false),
            Err(e) => Err(e),
        };
        let mut st = inner.state();
        let day = st
            .projects
            .get_mut(&project)
            .and_then(|p| p.days.get_mut(&d));
        let current = day.as_ref().is_some_and(|x| {
            x.digest
                .as_ref()
                .is_some_and(|y| y.generation == g.generation)
        });
        let mut stale = None;
        match (made?, day) {
            (true, Some(day)) if current => {
                day.totals = Some(DayDigest {
                    generation: g.generation,
                    size: fs::metadata(&path).map_or(0, |m| m.len()),
                    path,
                });
            }
            // Sealed again or dropped meanwhile.
            (true, _) => stale = Some(path),
            (false, Some(day)) if current => {
                // Not tried again until the next start.
                day.totals = Some(DayDigest {
                    generation: g.generation,
                    size: 0,
                    path,
                });
            }
            (false, _) => {}
        }
        if current {
            cap::rebook(&mut st, project, d);
        }
        drop(st);
        if let Some(path) = stale {
            let _ = remove(&path);
        }
        built += 1;
    }
    Ok(built)
}

fn tick(inner: &Inner) -> Result<()> {
    let cfg = &inner.cfg;
    let now = (cfg.clock)();
    let ns = |d: Duration| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX);
    let due: Vec<(i64, u32)> = {
        let mut st = catch_up(inner, inner.state())?;
        if inner.flush_wanted.swap(false, Ordering::SeqCst) {
            flush(inner, &mut st)?;
        } else {
            maybe_flush(inner, &mut st, true)?;
        }
        forget_dedup(inner, &mut st, now)?;
        st.recent_calls.expire(now);
        st.projects
            .iter()
            .flat_map(|(pid, p)| {
                p.days.iter().filter_map(move |(d, day)| {
                    let due = ((u64::from(*d) + 1) * NS_PER_DAY).saturating_add(ns(cfg.seal_after));
                    let seal = day.has_parts() && now >= due && day.waited(cfg, now, due);
                    // Deleted traces are taken out of the files `purge_after` after the
                    // delete, whether the day is over or not.
                    let purge = day.purge_at(cfg.purge_after).is_some_and(|t| now >= t);
                    ((seal || purge) && !day.sealing && tier::may_try(inner, *pid, *d))
                        .then_some((*pid, *d))
                })
            })
            .take(1)
            .collect()
    };
    // Sealing and tiering wait while the owner says memory is busy.
    let may_work = cfg.may_work.as_ref().is_none_or(|f| f());
    if !may_work {
        inner.heavy.reserve(false);
    }
    // Days that are over get their digest before any seal: it is quicker than a seal,
    // and the seal takes it over. Several per tick, so a backlog of days is quickly
    // readable, but not so long that flushes wait.
    if may_work && build_pre_digest(inner)? {
        let began = Instant::now();
        while began.elapsed() < PRE_DIGEST_TICK
            && cfg.may_work.as_ref().is_none_or(|f| f())
            && build_pre_digest(inner)?
        {}
        return tier::apply_retention(inner);
    }
    if may_work {
        for (p, d) in due {
            if let Err(e) = seal_day(inner, p, d) {
                if matches!(e, Error::Fault(_)) {
                    return Err(e);
                }
                tier::failed(inner, p, d, &e);
                return Err(e);
            }
        }
        tier::tier_one(inner)?;
        build_missing_totals(inner, 1)?;
    }
    tier::apply_retention(inner)?;
    drop_unused_dicts(inner)
}

fn run(inner: &Arc<Inner>) {
    inner.open_days();
    loop {
        {
            let st = inner.state();
            if inner.stop.load(Ordering::SeqCst) {
                return;
            }
            // With days left to digest (the gate reserved), the next tick starts at once.
            if !inner.heavy.is_reserved() {
                let _ = inner
                    .wake
                    .wait_timeout(st, Duration::from_secs(1))
                    .unwrap_or_else(PoisonError::into_inner);
            }
        }
        if inner.stop.load(Ordering::SeqCst) {
            return;
        }
        if let Err(e) = tick(inner) {
            // Waits a second before the next try, with queries let in.
            inner.heavy.reserve(false);
            let mut st = inner.state();
            st.stats.last_error = Some(e.to_string());
            if matches!(e, Error::Fault(_)) {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows_on_disk(e: &Engine, project: i64, d: u32) -> usize {
        let st = e.inner.state();
        let day = &st.projects[&project].days[&d];
        day.files
            .iter()
            .map(|f| {
                let idx = f.index().unwrap_or_default();
                idx.groups
                    .iter()
                    .map(|g| f.group(g, &|_, _| true).map_or(0, |r| r.len()))
                    .sum::<usize>()
            })
            .sum()
    }

    #[test]
    fn sealing_merges_fragments_into_one_row() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = StoreConfig::new(dir.path().join("s"), dir.path().join("w"));
        cfg.background = false;
        let (e, _) = Engine::open(cfg).unwrap();
        let t0 = 20_000 * NS_PER_DAY;
        let span = SpanRecord {
            trace_id: [1; 16],
            span_id: [2; 8],
            session: "s".into(),
            start: t0 + 10,
            end: t0 + 20,
            attrs: "{}".into(),
            items: vec![b"a".to_vec()],
            ..SpanRecord::default()
        };
        let frag = SpanRecord {
            flags: FLAG_FRAGMENT,
            session: String::new(),
            start: t0 + 15,
            items: vec![b"a".to_vec(), b"b".to_vec()],
            ..span.clone()
        };
        let other = SpanRecord {
            span_id: [3; 8],
            ..span.clone()
        };
        // In separate flushes, so the seal sees them in different files.
        e.append(1, t0, vec![frag]).unwrap();
        e.flush().unwrap();
        e.append(1, t0, vec![span, other]).unwrap();
        e.flush().unwrap();
        assert_eq!(rows_on_disk(&e, 1, 20_000), 3);
        assert!(e.seal(1, 20_000).unwrap_or(false));
        assert_eq!(rows_on_disk(&e, 1, 20_000), 2);
        let mut got = Vec::new();
        e.session(1, "s", &mut |r| {
            got.push(r);
            Ok(())
        })
        .unwrap();
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].items, vec![b"a".to_vec(), b"b".to_vec()]);
        assert_eq!(got[0].flags & FLAG_FRAGMENT, 0);
        e.close().unwrap();
    }

    #[test]
    fn idle_and_surplus_dedup_maps_are_forgotten() {
        use std::sync::atomic::{AtomicU64, Ordering};
        let dir = tempfile::tempdir().unwrap();
        let now = Arc::new(AtomicU64::new(30_000 * NS_PER_DAY));
        let mut cfg = StoreConfig::new(dir.path().join("s"), dir.path().join("w"));
        cfg.background = false;
        cfg.dedup_bytes = 1;
        let clock = Arc::clone(&now);
        cfg.clock = Arc::new(move || clock.load(Ordering::Relaxed));
        let (e, _) = Engine::open(cfg).unwrap();
        let t0 = 20_000 * NS_PER_DAY;
        let span = |d: u64, s: u8| SpanRecord {
            trace_id: [s; 16],
            span_id: [s; 8],
            start: t0 + d * NS_PER_DAY + 10,
            attrs: "{}".into(),
            items: vec![b"same".to_vec()],
            ..SpanRecord::default()
        };
        let held = |e: &Engine| {
            let st = e.inner.state();
            st.projects[&1]
                .days
                .iter()
                .filter(|(_, d)| d.dedup.is_some())
                .map(|(k, _)| *k)
                .collect::<Vec<u32>>()
        };
        for d in 0..3 {
            e.append(1, t0 + d * NS_PER_DAY, vec![span(d, 1)]).unwrap();
            e.flush().unwrap();
            now.fetch_add(1, Ordering::Relaxed);
        }
        assert_eq!(held(&e).len(), 3);
        // Over the cap: all but the day written last go.
        e.tick().unwrap();
        assert_eq!(held(&e), vec![20_002]);
        // A forgotten day reloads its map: the same item is still stored once.
        e.append(1, t0, vec![span(0, 2)]).unwrap();
        e.flush().unwrap();
        let st = e.inner.state();
        let day = &st.projects[&1].days[&20_000];
        assert_eq!(day.files.iter().map(|f| f.summary.items).sum::<u32>(), 1);
        drop(st);
        // Idle: every map goes.
        now.fetch_add(3_600 * 1_000_000_000, Ordering::Relaxed);
        e.tick().unwrap();
        assert_eq!(held(&e), Vec::<u32>::new());
        e.close().unwrap();
    }
}
