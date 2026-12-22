//! The storage report: disk use, remote use and retention per project and day.

/// One stored day of a project.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent yes-or-no facts of a day in a report"
)]
pub struct DayUsage {
    /// Days since 1970-01-01 (UTC).
    pub day: u32,
    /// The same day as `YYYYMMDD`.
    pub date: String,
    /// Files of the day (parts, sealed file or stub).
    pub files: u64,
    /// Bytes on local disk: span files (or the stub of a tiered file), metric files,
    /// digests, totals, the text index and damaged files kept for inspection.
    pub local_bytes: u64,
    /// Bytes in remote storage.
    pub remote_bytes: u64,
    /// Sealed into one file.
    pub sealed: bool,
    /// Moved to remote storage (a local stub keeps the footer).
    pub tiered: bool,
    /// Has spans in the write buffer, not flushed yet.
    pub buffered: bool,
    /// A file's content hashes could not be read when new spans came for the day: they
    /// were stored without sharing content with that file.
    pub damaged: bool,
}

/// One project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectUsage {
    /// Project id (as in the catalog).
    pub project: i64,
    /// Days kept (0 keeps everything).
    pub retention_days: u32,
    /// The project's own cap on its local bytes, `None` for none.
    pub retention_max_bytes: Option<u64>,
    /// Local bytes, dictionaries included.
    pub local_bytes: u64,
    /// Remote bytes.
    pub remote_bytes: u64,
    /// Stored days, oldest first.
    pub days: Vec<DayUsage>,
}

/// Disk use, remote use, retention and tiering status of the whole store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageReport {
    /// Local bytes over all projects (the write-ahead log not included), as kept by the
    /// running total. What counts toward the size cap.
    pub local_bytes: u64,
    /// The store's size cap now, `None` for no cap.
    pub retention_max_bytes: Option<u64>,
    /// How the cap is set (`off`, `auto` or a size).
    pub retention_max_bytes_setting: crate::engine::SizeCap,
    /// Days deleted since start to keep a project or the store under its size cap.
    pub days_dropped_for_size: u64,
    /// Bytes those days held.
    pub bytes_dropped_for_size: u64,
    /// Remote bytes over all projects.
    pub remote_bytes: u64,
    /// Retention of projects without their own setting (0 keeps everything).
    pub default_retention_days: u32,
    /// Where tiered days go (no credentials), `None` when tiering is off.
    pub remote: Option<String>,
    /// Sealed days older than this many days are tiered; `None` when tiering is off.
    pub tier_after_days: Option<u32>,
    /// Days uploaded since start.
    pub days_tiered: u64,
    /// Uploads that failed since start (retried later).
    pub tier_errors: u64,
    /// Days deleted by retention (age or size) since start.
    pub days_dropped: u64,
    /// Remote objects that could not be deleted (retried on the next start).
    pub remote_orphans: u64,
    /// The last tiering or retention error.
    pub last_error: Option<String>,
    /// Spans since start that came with the trace and span id of another, different
    /// span and were kept as one (see `Stats::same_id_spans`).
    pub same_id_spans: u64,
    /// Spans since start not stored because their day was past retention.
    pub spans_past_retention: u64,
    /// Times since start a day's content hashes could not be read from one of its files
    /// (see `Stats::hash_lists_unread` and [`DayUsage::damaged`]).
    pub hash_lists_unread: u64,
    /// Per project.
    pub projects: Vec<ProjectUsage>,
}
