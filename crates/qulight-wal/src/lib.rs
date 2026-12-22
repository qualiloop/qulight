//! CRC-framed write-ahead log for Qulight Observability.
//!
//! The log is a folder of segment files named `<sequence>.wal` (20 digits). Each segment
//! starts with a 16-byte header (magic and sequence number) followed by frames:
//!
//! ```text
//! +-----------------+-----------------+----------------------+
//! | length: u32 LE  | crc32: u32 LE   | payload: length bytes |
//! +-----------------+-----------------+----------------------+
//! ```
//!
//! The CRC-32 (IEEE) covers the four length bytes and the payload, so a damaged length is
//! caught as well as a damaged payload.
//!
//! One writer thread owns the active segment. Appends from any number of threads or tasks
//! are queued, written as one group and made durable with a single `fdatasync` before any of
//! them is acknowledged (group commit). A frame is visible to readers as soon as it is
//! written, so a record is readable by the time its append returns.
//!
//! On open, the last segment is scanned and a torn tail (a frame cut short by a crash, or
//! one whose CRC does not match) is truncated away. Earlier segments were synced before the
//! writer moved past them and are not rescanned on start; readers report damage in them as
//! [`WalError::Corrupt`].
//!
//! A failed write or sync (a full disk, say) cuts the active segment back to what was
//! synced and refuses appends; the first append [`RETRY_INTERVAL`] later tries again, so
//! the log carries on by itself once there is room. Nothing past the synced length was
//! acknowledged, and a reader given [`Wal::durable_end`] as its limit never reads past it.

mod format;
mod reader;
pub mod record;
mod space;
mod writer;

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

pub use format::segment_path;
pub use reader::{Entry, WalIter, WalReader};
pub use space::free_space;
pub use writer::{Appended, DurableEnd, RETRY_INTERVAL, Recovery, Stopped, Wal, WalStats};

/// Creates `dir` and any missing parents. On Unix the folders it creates are private to
/// the owner (0700): the log holds prompts and responses. Folders that already exist are
/// left as they are. Elsewhere the folders inherit the parent's access rules.
///
/// # Errors
///
/// As for [`std::fs::create_dir_all`].
pub fn create_private_dir_all(dir: &Path) -> io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)
}

/// Open options that create files readable and writable by the owner only (0600 on Unix).
#[must_use]
pub fn private_open_options() -> std::fs::OpenOptions {
    #[cfg_attr(not(unix), allow(unused_mut, reason = "only Unix sets a mode"))]
    let mut options = std::fs::OpenOptions::new();
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options
}

/// Deletes the segment files in `dir` whose sequence number is below `segment`: once a
/// consumer has made everything before a position durable elsewhere, the log before it
/// is not needed. Never pass a segment above the one a writer is appending to. Returns
/// how many files were deleted.
///
/// # Errors
///
/// When the folder cannot be listed or a file cannot be deleted.
pub fn remove_segments_before(dir: &Path, segment: u64) -> io::Result<usize> {
    let mut n = 0;
    for seq in format::list_segments(dir)? {
        if seq < segment {
            std::fs::remove_file(segment_path(dir, seq))?;
            n += 1;
        }
    }
    if n > 0 {
        format::sync_dir(dir)?;
    }
    Ok(n)
}

/// Default size at which the writer starts a new segment.
pub const DEFAULT_SEGMENT_BYTES: u64 = 64 * 1024 * 1024;

/// Default upper bound for one payload. Frames claiming more are treated as damage.
pub const DEFAULT_MAX_RECORD_BYTES: u32 = 64 * 1024 * 1024;

/// Largest frame recovery and readers ever accept, whatever `max_record_bytes` is now.
/// The limit for new records can be lowered between runs; frames written under the old
/// limit were acknowledged and must still be read, not cut as a torn tail. The CRC still
/// catches damage, and a reader only allocates what the file actually holds.
pub const MAX_FRAME_BYTES: u32 = 1 << 31;

/// Where a frame starts: segment sequence number and byte offset in that segment.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Position {
    /// Segment sequence number (the file name).
    pub segment: u64,
    /// Byte offset of the frame header inside the segment file.
    pub offset: u64,
}

impl Position {
    /// The first possible position: reading from here returns the whole log.
    pub const START: Self = Self {
        segment: 0,
        offset: 0,
    };
}

impl fmt::Display for Position {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.segment, self.offset)
    }
}

/// Settings for opening a log.
#[derive(Debug, Clone)]
pub struct WalConfig {
    /// Folder holding the segment files. Created when missing.
    pub dir: PathBuf,
    /// A new segment is started once the active one would grow past this size. Segments
    /// change only between requests, so one multi-record request may go past it.
    pub segment_bytes: u64,
    /// Largest payload accepted by [`Wal::append`] and by readers.
    pub max_record_bytes: u32,
    /// Injected failures, for tests.
    pub faults: Option<Arc<WalFaults>>,
}

/// Switches that make the writer fail like a full or broken disk, for tests.
#[derive(Debug, Default)]
pub struct WalFaults {
    /// Writes fail with "storage full" after part of the frame was written.
    pub disk_full: AtomicBool,
    /// Syncs fail.
    pub sync_error: AtomicBool,
}

impl WalConfig {
    /// Settings with default sizes for the given folder.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            segment_bytes: DEFAULT_SEGMENT_BYTES,
            max_record_bytes: DEFAULT_MAX_RECORD_BYTES,
            faults: None,
        }
    }
}

/// Errors from the log.
#[derive(Debug)]
pub enum WalError {
    /// An I/O error, with what was being done.
    Io {
        /// What the log was doing.
        context: String,
        /// The underlying error.
        source: io::Error,
    },
    /// Another process holds the log folder.
    Locked(PathBuf),
    /// A segment file is damaged where damage cannot be a torn tail.
    Corrupt {
        /// Segment sequence number.
        segment: u64,
        /// Byte offset of the damaged frame or header.
        offset: u64,
        /// What is wrong.
        reason: String,
    },
    /// The payload is larger than `max_record_bytes`.
    TooLarge {
        /// Payload size.
        len: u64,
        /// Configured limit.
        max: u32,
    },
    /// An earlier write or sync failed; the writer refuses appends until a retry works
    /// (see [`RETRY_INTERVAL`]).
    Failed(String),
    /// As [`WalError::Failed`], and the failure was a full disk or quota.
    DiskFull(String),
    /// The writer has shut down.
    Closed,
}

impl WalError {
    pub(crate) fn io(context: impl Into<String>, source: io::Error) -> Self {
        Self::Io {
            context: context.into(),
            source,
        }
    }
}

impl fmt::Display for WalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { context, source } => write!(f, "{context}: {source}"),
            Self::Locked(dir) => write!(
                f,
                "write-ahead log {} is in use by another process",
                dir.display()
            ),
            Self::Corrupt {
                segment,
                offset,
                reason,
            } => write!(
                f,
                "write-ahead log segment {segment} is damaged at byte {offset}: {reason}"
            ),
            Self::TooLarge { len, max } => {
                write!(f, "record of {len} bytes is over the {max} byte limit")
            }
            Self::Failed(reason) => write!(
                f,
                "write-ahead log stopped after an earlier error: {reason}"
            ),
            Self::DiskFull(reason) => write!(
                f,
                "write-ahead log stopped: the disk is full ({reason}); it retries by itself once there is room"
            ),
            Self::Closed => f.write_str("write-ahead log is closed"),
        }
    }
}

impl std::error::Error for WalError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}
