//! Minimal logging to stderr, as the server's own: one line per event, the service
//! manager adds timestamps. Errors a client must not see in full (file paths, object
//! store messages) are logged here under a short id the client gets instead.

use std::fmt::{self, Write as _};
use std::io::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};

/// Logs a failure under a new error id and returns the id.
pub(crate) fn error_with_id(args: fmt::Arguments<'_>) -> String {
    let id = error_id();
    let mut err = std::io::stderr().lock();
    let _ = writeln!(err, "qulight error: [{id}] {args}");
    id
}

/// A short id for one error: 8 hex digits, different for each error of a run and unlikely
/// to repeat across runs.
fn error_id() -> String {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let mut h = blake3::Hasher::new();
    h.update(&crate::now().to_le_bytes());
    h.update(&n.to_le_bytes());
    h.update(&std::process::id().to_le_bytes());
    let b = h.finalize();
    let mut id = String::with_capacity(8);
    for x in &b.as_bytes()[..4] {
        let _ = write!(id, "{x:02x}");
    }
    id
}
