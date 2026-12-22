//! What every candidate store implements, and the shared dedup state.

use std::collections::HashSet;
use std::io;
use std::path::Path;

use crate::rec::{Hash, Rec};

/// How content is laid out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layout {
    /// Content items inline in every span, as received after normalisation.
    Raw,
    /// Content items split out, hashed with BLAKE3 and stored once; spans keep hashes.
    Dedup,
}

impl Layout {
    /// Short name.
    pub fn name(self) -> &'static str {
        match self {
            Self::Raw => "raw",
            Self::Dedup => "dedup",
        }
    }
}

/// Writes one store. Days arrive in order; records within a day arrive sorted by session,
/// trace and start time.
pub trait Writer {
    /// Starts a day.
    fn begin_day(&mut self, day: u64) -> io::Result<()>;
    /// Adds a record to the current day.
    fn push(&mut self, rec: &Rec) -> io::Result<()>;
    /// Seals the current day.
    fn end_day(&mut self) -> io::Result<()>;
    /// Finishes the store (indexes, footers, compaction). Returns notes for the report.
    fn finish(&mut self) -> io::Result<serde_json::Value>;
}

/// Receives lookup results one record at a time.
pub type Sink<'a> = dyn FnMut(Rec) -> io::Result<()> + 'a;

/// Reads one store. Lookups stream whole records with their content to a sink, so a
/// store only has to hold what it needs to build the next record.
pub trait Query {
    /// Every span of a trace.
    fn trace(&mut self, id: &[u8; 16], sink: &mut Sink<'_>) -> io::Result<()>;
    /// Every span of a session.
    fn session(&mut self, id: &str, sink: &mut Sink<'_>) -> io::Result<()>;
}

/// Streams records that a store built as a whole.
#[cfg(any(feature = "sqlite", feature = "vortex"))]
pub fn emit(recs: Vec<Rec>, sink: &mut Sink<'_>) -> io::Result<()> {
    recs.into_iter().try_for_each(sink)
}

/// Content hashes seen so far, shared by every dedup layout so they all store the same
/// set of items.
#[derive(Default)]
pub struct Seen(HashSet<Hash>);

impl Seen {
    /// Marks `h` seen; true when it is new.
    pub fn insert(&mut self, h: Hash) -> bool {
        self.0.insert(h)
    }

    /// Number of distinct items.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Forgets every hash and frees the memory: dedup scope is one project and one day,
    /// so retention can drop whole day files.
    pub fn reset(&mut self) {
        self.0 = HashSet::new();
    }
}

/// Total size of the files under `dir`.
pub fn dir_bytes(dir: &Path) -> io::Result<u64> {
    let mut n = 0;
    for e in std::fs::read_dir(dir)? {
        let e = e?;
        let m = e.metadata()?;
        n += if m.is_dir() {
            dir_bytes(&e.path())?
        } else {
            m.len()
        };
    }
    Ok(n)
}

/// Trains a zstd dictionary from `samples`, `None` when there is too little data.
pub fn train_dict<S: AsRef<[u8]>>(samples: &[S], size: usize) -> Option<Vec<u8>> {
    let total: usize = samples.iter().map(|s| s.as_ref().len()).sum();
    if samples.len() < 64 || total < 64 * 1024 {
        return None;
    }
    zstd::dict::from_samples(samples, size).ok()
}
