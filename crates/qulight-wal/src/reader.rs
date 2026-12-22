//! Reading the log. Readers open the segment files themselves and need no writer.

use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::format::{
    FRAME_HEADER_LEN, Next, SEGMENT_HEADER_LEN, check_header, list_segments, read_frame,
    segment_path,
};
use crate::{DurableEnd, Position, WalError};

const READ_BUFFER: usize = 64 * 1024;

/// One record read back from the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Where the frame starts.
    pub position: Position,
    /// The payload as appended.
    pub payload: Vec<u8>,
}

impl Entry {
    /// Position of the frame after this one, for resuming a read.
    #[must_use]
    pub fn next_position(&self) -> Position {
        Position {
            segment: self.position.segment,
            offset: self.position.offset + FRAME_HEADER_LEN + self.payload.len() as u64,
        }
    }
}

/// Reads records from a log folder, including one a writer is appending to.
#[derive(Debug, Clone)]
pub struct WalReader {
    dir: PathBuf,
    max_record_bytes: u32,
    limit: Option<DurableEnd>,
}

impl WalReader {
    /// A reader for the log in `dir`. Frames over `max_record_bytes` count as damage.
    pub fn new(dir: impl Into<PathBuf>, max_record_bytes: u32) -> Self {
        Self {
            dir: dir.into(),
            max_record_bytes,
            limit: None,
        }
    }

    /// Stops every read at the writer's durable end (taken when the read starts), so
    /// that records whose append was not acknowledged yet, or failed, are never read.
    #[must_use]
    pub fn with_limit(mut self, limit: DurableEnd) -> Self {
        self.limit = Some(limit);
        self
    }

    /// The log folder.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Iterates over the records at or after `from`, in log order. Use [`Position::START`]
    /// for everything. An incomplete frame at the very end of the last segment is taken as
    /// the end of the data (it is still being written, or it is a torn tail that recovery
    /// will cut); damage anywhere else is returned as [`WalError::Corrupt`].
    ///
    /// # Errors
    ///
    /// Fails when the folder cannot be listed. Errors while reading come from the iterator.
    pub fn iter_from(&self, from: Position) -> Result<WalIter, WalError> {
        let mut segments = list_segments(&self.dir)
            .map_err(|e| WalError::io(format!("listing {}", self.dir.display()), e))?;
        let limit = self.limit.as_ref().map(DurableEnd::get);
        segments.retain(|&seq| seq >= from.segment && limit.is_none_or(|l| seq <= l.segment));
        segments.reverse();
        Ok(WalIter {
            dir: self.dir.clone(),
            max_record_bytes: self.max_record_bytes,
            remaining: segments,
            current: None,
            from,
            limit,
            done: false,
        })
    }

    /// Where the log ends now: the end of its last segment file (`None` when the folder
    /// has no segment or does not exist). A reader started at open uses it to tell the
    /// records already there from those appended later.
    ///
    /// # Errors
    ///
    /// When the folder cannot be listed or the last segment's size read.
    pub fn end(&self) -> Result<Option<Position>, WalError> {
        let segments = match list_segments(&self.dir) {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(WalError::io(format!("listing {}", self.dir.display()), e)),
        };
        let Some(&last) = segments.iter().max() else {
            return Ok(None);
        };
        let path = segment_path(&self.dir, last);
        let len = std::fs::metadata(&path)
            .map_err(|e| WalError::io(format!("reading {}", path.display()), e))?
            .len();
        Ok(Some(Position {
            segment: last,
            offset: len,
        }))
    }

    /// Reads every record from `from` onwards into memory.
    ///
    /// # Errors
    ///
    /// Any I/O error or [`WalError::Corrupt`] met on the way.
    pub fn read_from(&self, from: Position) -> Result<Vec<Entry>, WalError> {
        self.iter_from(from)?.collect()
    }
}

struct OpenSegment {
    seq: u64,
    reader: BufReader<File>,
    offset: u64,
    is_last: bool,
}

/// Iterator returned by [`WalReader::iter_from`].
pub struct WalIter {
    dir: PathBuf,
    max_record_bytes: u32,
    /// Segments still to open, last one first (popped from the end).
    remaining: Vec<u64>,
    current: Option<OpenSegment>,
    from: Position,
    /// Frames starting at or after this position are not read.
    limit: Option<Position>,
    done: bool,
}

impl std::fmt::Debug for WalIter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WalIter")
            .field("dir", &self.dir)
            .finish_non_exhaustive()
    }
}

impl WalIter {
    fn open_next(&mut self) -> Result<bool, WalError> {
        let Some(seq) = self.remaining.pop() else {
            return Ok(false);
        };
        let path = segment_path(&self.dir, seq);
        let ctx = |what: &str| format!("{what} {}", path.display());
        let file = File::open(&path).map_err(|e| WalError::io(ctx("opening"), e))?;
        let mut reader = BufReader::with_capacity(READ_BUFFER, file);
        let is_last = self.remaining.is_empty();
        let mut header = [0u8; 16];
        if let Err(e) = reader.read_exact(&mut header) {
            if is_last && e.kind() == std::io::ErrorKind::UnexpectedEof {
                // A segment being created right now.
                return Ok(false);
            }
            return Err(WalError::io(ctx("reading header of"), e));
        }
        check_header(&header, seq).map_err(|reason| WalError::Corrupt {
            segment: seq,
            offset: 0,
            reason,
        })?;
        let mut offset = SEGMENT_HEADER_LEN;
        if seq == self.from.segment && self.from.offset > offset {
            offset = self.from.offset;
            reader
                .seek(SeekFrom::Start(offset))
                .map_err(|e| WalError::io(ctx("seeking in"), e))?;
        }
        self.current = Some(OpenSegment {
            seq,
            reader,
            offset,
            is_last,
        });
        Ok(true)
    }

    fn next_entry(&mut self) -> Result<Option<Entry>, WalError> {
        loop {
            if self.current.is_none() && !self.open_next()? {
                return Ok(None);
            }
            let Some(seg) = self.current.as_mut() else {
                return Ok(None);
            };
            let here = Position {
                segment: seg.seq,
                offset: seg.offset,
            };
            if self.limit.is_some_and(|l| here >= l) {
                return Ok(None);
            }
            let next = read_frame(&mut seg.reader, self.max_record_bytes).map_err(|e| {
                WalError::io(
                    format!("reading {}", segment_path(&self.dir, seg.seq).display()),
                    e,
                )
            })?;
            match next {
                Next::Frame(payload) => {
                    let position = Position {
                        segment: seg.seq,
                        offset: seg.offset,
                    };
                    seg.offset += FRAME_HEADER_LEN + payload.len() as u64;
                    return Ok(Some(Entry { position, payload }));
                }
                Next::End => {
                    if seg.is_last {
                        return Ok(None);
                    }
                    self.current = None;
                }
                Next::Bad(reason) => {
                    if seg.is_last {
                        return Ok(None);
                    }
                    return Err(WalError::Corrupt {
                        segment: seg.seq,
                        offset: seg.offset,
                        reason,
                    });
                }
            }
        }
    }
}

impl Iterator for WalIter {
    type Item = Result<Entry, WalError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        match self.next_entry() {
            Ok(Some(entry)) => Some(Ok(entry)),
            Ok(None) => {
                self.done = true;
                None
            }
            Err(e) => {
                self.done = true;
                Some(Err(e))
            }
        }
    }
}
