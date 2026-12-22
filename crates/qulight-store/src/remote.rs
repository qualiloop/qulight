//! Remote object storage for sealed days (tiering).
//!
//! The engine only needs four operations, so any S3-compatible store (or a test double)
//! fits behind [`Remote`]. A tiered day keeps a small local stub with the file's index,
//! summary and trailer (the footer); blocks and row groups are read from the remote copy
//! with range reads when a lookup needs them.

use std::path::Path;

use crate::error::Result;

/// An object store the engine can move sealed days to.
pub trait Remote: Send + Sync {
    /// Uploads a local file under `key`, checking its content on the way (for S3, the
    /// signed SHA-256 of the body). Returns the bytes stored.
    ///
    /// # Errors
    ///
    /// When the upload fails; nothing is recorded then.
    fn put_file(&self, key: &str, path: &Path) -> Result<u64>;

    /// Size of the object, `None` when it does not exist.
    ///
    /// # Errors
    ///
    /// When the store cannot be asked.
    fn size(&self, key: &str) -> Result<Option<u64>>;

    /// Reads `len` bytes at `offset`.
    ///
    /// # Errors
    ///
    /// When the read fails or comes back short.
    fn read(&self, key: &str, offset: u64, len: usize) -> Result<Vec<u8>>;

    /// Deletes the object; a missing object counts as deleted.
    ///
    /// # Errors
    ///
    /// When the store cannot be reached or refuses.
    fn delete(&self, key: &str) -> Result<()>;

    /// Where objects go, for status output (no credentials), like `s3://bucket/prefix/`.
    fn location(&self) -> String;
}
