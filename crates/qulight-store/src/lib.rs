//! Qulight Observability storage engine.
//!
//! Spans arrive through the write-ahead log the ingest server writes (synced before the
//! client gets its 200 OK). The engine tails the log, normalises each request with the
//! span normaliser, and keeps spans per project and per UTC day:
//!
//! - **Content stored once.** Messages, system prompts, tool definitions, tool calls and
//!   free-form inputs and outputs are split out of spans as canonical JSON and stored
//!   once per project and day under their BLAKE3 hash; a span keeps item ordinals. A
//!   k-turn conversation stores k messages, not k^2. Bodies over 64 KiB are cut into
//!   content-defined chunks (`FastCDC`), so a long tool output that changes a little is
//!   mostly shared.
//! - **Columnar span rows.** Rows are stored column by column in row groups (dictionary
//!   codes, deltas, row references for parents, shared-prefix content references).
//! - **Fuse filters.** Each segment has binary fuse filters on trace and session ids in
//!   its summary, and each row group in its index, so lookups skip files and groups.
//! - **Parts, then sealed days.** The write buffer is flushed as part files (fast zstd);
//!   once a day is over, its parts are sealed into one segment, recompressed with zstd
//!   level 9 and a dictionary trained per project. Retention (per project) deletes whole
//!   day folders.
//! - **Tiering.** Optionally, sealed days older than a set age move to an S3-compatible
//!   store ([`Remote`]); a local stub keeps each file's footer and lookups read blocks
//!   with range requests.
//! - **Metrics.** LLM and coding-agent metric points are kept per project and day in
//!   their own small column files (see [`metrics`]).
//! - **Read after write.** Lookups first take in whatever the log holds, then read the
//!   buffer and the files together.
//!
//! See [`engine`] for crash safety and memory bounds, and [`segment`] for the file
//! format.

pub mod cancel;
mod codec;
pub mod day;
mod dedup;
pub mod digest;
pub mod engine;
mod error;
pub mod fault;
mod files;
mod filter;
pub mod gate;
mod handles;
pub mod merge;
pub mod metrics;
pub mod otlp;
mod recent;
pub mod record;
pub mod remote;
mod rows;
pub mod segment;
mod textidx;
pub mod totals;
pub mod usage;
pub mod words;

pub use digest::{Digest, Facet, TraceEntry};
pub use engine::{Engine, FreeSpaceHook, NormalisedHook, Recovery, SizeCap, StoreConfig, WarnHook};
pub use error::{Error, Result};
pub use metrics::MetricPoint;
pub use record::SpanRecord;
pub use remote::Remote;
pub use totals::{DayTotals, TotalsRow};
pub use usage::{DayUsage, ProjectUsage, StorageReport};

/// Receives lookup results one span at a time, so a lookup never holds its whole answer.
/// Returning an error stops the lookup.
pub type Sink<'a> = dyn FnMut(SpanRecord) -> Result<()> + 'a;

/// What a span store offers. The engine is one implementation; tests and tools can
/// supply others.
pub trait SpanStore: Send + Sync {
    /// Takes in everything the write-ahead log holds so far, so it is visible to reads.
    /// Lookups do this themselves; this is for callers that want it without a lookup.
    ///
    /// # Errors
    ///
    /// When reading the log or flushing fails.
    fn sync(&self) -> Result<()>;

    /// Every stored span of a trace, by start time. Fragments (content that arrived
    /// apart from its span) are merged into their span; a fragment whose span was not
    /// found comes as its own record with [`record::FLAG_FRAGMENT`] set.
    ///
    /// # Errors
    ///
    /// On I/O errors and damaged files.
    fn trace(&self, project: i64, trace_id: &[u8; 16], sink: &mut Sink<'_>) -> Result<()>;

    /// Every stored span of a session, by start time, fragments merged as for
    /// [`SpanStore::trace`].
    ///
    /// # Errors
    ///
    /// On I/O errors and damaged files.
    fn session(&self, project: i64, session: &str, sink: &mut Sink<'_>) -> Result<()>;

    /// Deletes whole days before `day` (days since the Unix epoch, UTC). Returns how many
    /// day folders were deleted. Days still being written or sealed are kept.
    ///
    /// # Errors
    ///
    /// When a folder cannot be deleted.
    fn drop_days_before(&self, project: i64, day: u32) -> Result<usize>;

    /// Counters and sizes.
    fn stats(&self) -> Stats;
}

/// Counters and sizes of a store.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Stats {
    /// Log records taken in since open.
    pub log_records: u64,
    /// Log records that did not decode (skipped).
    pub records_skipped: u64,
    /// Spans since open that came with the trace and span id of another, different span
    /// and were kept as one (see [`qulight_normalise::SAME_ID_EVENT`]).
    pub same_id_spans: u64,
    /// Spans taken in since open.
    pub spans: u64,
    /// Spans since open left out because their day is older than the project's
    /// retention keeps (retention would delete them).
    pub spans_past_retention: u64,
    /// Times since open a day's content hashes could not be read from one of its files,
    /// so its new spans were stored without sharing content with that file (see
    /// `DayUsage::damaged`).
    pub hash_lists_unread: u64,
    /// Metric points taken in since open.
    pub metric_points: u64,
    /// Metric points left out since open (series not kept).
    pub metric_points_dropped: u64,
    /// Dictionaries retrained because compression drifted, since open.
    pub dict_retrains: u64,
    /// Dictionaries deleted since open because no file used them any more.
    pub dicts_dropped: u64,
    /// Flushes committed since open.
    pub flushes: u64,
    /// Flushes that failed (retried later).
    pub flush_errors: u64,
    /// Days sealed since open.
    pub seals: u64,
    /// Trace ids deleted since open (each counted once per delete).
    pub traces_deleted: u64,
    /// Days written again without deleted traces since open (counted in `seals` too).
    pub purges: u64,
    /// Files found damaged on open.
    pub damaged_files: u64,
    /// Bytes in the write buffer.
    pub buffer_bytes: u64,
    /// Bytes of the dedup maps of open days.
    pub dedup_bytes: u64,
    /// Bytes of the fuse filters kept in memory.
    pub filter_bytes: u64,
    /// Segment files open.
    pub files: u64,
    /// The last error the background work met.
    pub last_error: Option<String>,
}
