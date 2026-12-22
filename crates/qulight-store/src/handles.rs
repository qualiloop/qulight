//! Open handles of store files, at most [`MAX_OPEN`] at a time for the whole process.
//!
//! Every part, sealed file, stub and metric file used to keep a handle for its life. A day
//! takes a part per flush until it is sealed (thousands under a steady 1 MiB/s, and a
//! backfill with sealing held back keeps every day's parts), so the process could run into
//! the open file limit (1,024 in a plain shell or a systemd service) and stop flushing.
//! Now a file is opened when it is first read and its handle kept in a shared cache; past
//! [`MAX_OPEN`] the handle used longest ago is closed, and opened again when needed. Below
//! the cap nothing changes: every handle stays open, as before.
//!
//! A handle is an id (8 bytes); the file's owner keeps its path and passes it when the
//! file has to be opened again, so a file held costs no more memory than before.
//!
//! A read holds its handle (an `Arc`) only while it reads. A file deleted while its handle
//! was closed (a part merged by a seal) cannot be opened again: a query that still holds
//! the old list of the day's files then gets an error for that read. That needs more than
//! [`MAX_OPEN`] files in use and a seal at the same moment.

use std::collections::HashMap;
use std::fs::File;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

/// Most store files open at once.
pub(crate) const MAX_OPEN: usize = 512;

#[derive(Default)]
struct Cache {
    /// Handle by file id, with the tick of its last use.
    open: HashMap<u64, (Arc<File>, u64)>,
    tick: u64,
}

fn cache() -> &'static Mutex<Cache> {
    static C: OnceLock<Mutex<Cache>> = OnceLock::new();
    C.get_or_init(Mutex::default)
}

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// A store file that is opened on demand (from the path its owner keeps).
#[derive(Debug)]
pub(crate) struct Handle {
    id: u64,
}

impl Handle {
    /// A file already opened (by whoever checked it): its handle goes in the cache.
    pub(crate) fn new(file: File) -> Self {
        let h = Self {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
        };
        put(h.id, Arc::new(file));
        h
    }

    /// The open file, opened again from `path` (where it was opened first) when its
    /// handle was closed.
    pub(crate) fn file(&self, path: &Path) -> std::io::Result<Arc<File>> {
        {
            let mut c = cache().lock().unwrap_or_else(PoisonError::into_inner);
            c.tick += 1;
            let t = c.tick;
            if let Some(e) = c.open.get_mut(&self.id) {
                e.1 = t;
                return Ok(Arc::clone(&e.0));
            }
        }
        let f = Arc::new(File::open(path)?);
        put(self.id, Arc::clone(&f));
        Ok(f)
    }
}

fn put(id: u64, f: Arc<File>) {
    let mut c = cache().lock().unwrap_or_else(PoisonError::into_inner);
    c.tick += 1;
    let t = c.tick;
    c.open.insert(id, (f, t));
    if c.open.len() > MAX_OPEN {
        // Rare (only past the cap): a scan of at most MAX_OPEN entries.
        if let Some(old) = c
            .open
            .iter()
            .filter(|(k, _)| **k != id)
            .min_by_key(|(_, v)| v.1)
            .map(|(k, _)| *k)
        {
            c.open.remove(&old);
        }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        let mut c = cache().lock().unwrap_or_else(PoisonError::into_inner);
        c.open.remove(&self.id);
    }
}

/// Handles open now.
#[cfg(test)]
pub(crate) fn open_count() -> usize {
    cache()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .open
        .len()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "test code fails loudly")]
    use super::*;

    #[test]
    fn handles_past_the_cap_are_closed_and_opened_again() {
        let dir = tempfile::tempdir().unwrap();
        let hs: Vec<(Handle, std::path::PathBuf)> = (0..MAX_OPEN + 40)
            .map(|i| {
                let p = dir.path().join(format!("f{i}"));
                std::fs::write(&p, i.to_string()).unwrap();
                (Handle::new(File::open(&p).unwrap()), p)
            })
            .collect();
        // Other tests may hold a few; this test's alone pass the cap.
        assert!(open_count() <= MAX_OPEN);
        for (i, (h, p)) in hs.iter().enumerate() {
            let f = h.file(p).unwrap();
            let mut s = String::new();
            std::io::Read::read_to_string(&mut &*f, &mut s).unwrap();
            assert_eq!(s, i.to_string());
        }
        assert!(open_count() <= MAX_OPEN);
        drop(hs);
    }
}
