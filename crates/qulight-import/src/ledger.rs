//! The import ledger: which units were already sent, so running an import again never
//! sends anything twice.
//!
//! One append-only text file per source, `<state dir>/<source>.ledger`, one line per sent
//! unit and signal: a 128-bit hash of the unit key, as 32 hex characters. A line is
//! appended and synced only after the server answered 2xx. The only window for a duplicate
//! is a crash between the server's answer and that write.
//!
//! Lines starting with `base ` hold the time chosen for a file with no timestamps of its
//! own, so its synthetic times stay the same on every run.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use qulight_hook::otlp::trace_id;
use qulight_hook::private;

/// The signals a unit can carry; each is recorded on its own, so a unit whose spans were
/// sent but whose log records were not only resends the log records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Signal {
    Traces,
    Logs,
}

impl Signal {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Traces => "traces",
            Self::Logs => "logs",
        }
    }
}

fn hash(key: &str, signal: Signal) -> String {
    trace_id(&["qulight-import-ledger", key, signal.name()])
}

/// The ledger of one source, held open (and locked) for the run.
#[derive(Debug)]
pub(crate) struct Ledger {
    path: PathBuf,
    sent: HashSet<String>,
    bases: HashMap<String, u64>,
    file: Option<File>,
    /// Held for the whole run so two imports of the same source cannot interleave.
    #[allow(dead_code, reason = "held only for its lock, released on drop")]
    lock: Option<File>,
}

impl Ledger {
    /// Opens the ledger for `source` in `dir`, taking its lock. With `read_only` (a dry
    /// run) nothing is created or locked.
    pub(crate) fn open(dir: &Path, source: &str, read_only: bool) -> io::Result<Self> {
        let path = dir.join(format!("{source}.ledger"));
        let mut ledger = Self {
            path: path.clone(),
            sent: HashSet::new(),
            bases: HashMap::new(),
            file: None,
            lock: None,
        };
        if !read_only {
            // The ledger names every session sent, and sits next to the user's own data:
            // owner-only on Unix, like the hook's spool.
            private::create_dir_all(dir)?;
            let lock = private::options()
                .create(true)
                .truncate(false)
                .write(true)
                .open(dir.join(format!("{source}.lock")))?;
            match lock.try_lock() {
                Ok(()) => {}
                Err(fs::TryLockError::WouldBlock) => {
                    return Err(io::Error::other(format!(
                        "another `qulight import {source}` is running (lock {})",
                        dir.join(format!("{source}.lock")).display()
                    )));
                }
                Err(fs::TryLockError::Error(e)) => return Err(e),
            }
            ledger.lock = Some(lock);
        }
        match fs::read_to_string(&path) {
            Ok(text) => {
                for line in text.lines() {
                    let line = line.trim();
                    if let Some(rest) = line.strip_prefix("base ") {
                        if let Some((key, ns)) = rest.split_once(' ')
                            && let Ok(ns) = ns.parse()
                        {
                            ledger.bases.insert(key.to_owned(), ns);
                        }
                    } else if line.len() == 32 {
                        ledger.sent.insert(line.to_owned());
                    }
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        if !read_only {
            ledger.file = Some(private::options().create(true).append(true).open(&path)?);
        }
        Ok(ledger)
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn contains(&self, key: &str, signal: Signal) -> bool {
        self.sent.contains(&hash(key, signal))
    }

    /// Records units as sent and syncs the file.
    pub(crate) fn record<'a>(
        &mut self,
        keys: impl IntoIterator<Item = &'a str>,
        signal: Signal,
    ) -> io::Result<()> {
        let mut text = String::new();
        for key in keys {
            let h = hash(key, signal);
            text.push_str(&h);
            text.push('\n');
            self.sent.insert(h);
        }
        self.append(&text)
    }

    fn append(&mut self, text: &str) -> io::Result<()> {
        if let Some(file) = self.file.as_mut() {
            file.write_all(text.as_bytes())?;
            file.sync_data()?;
        }
        Ok(())
    }

    /// The base time stored for `key`, or `fallback`, stored for next time.
    pub(crate) fn base_time(&mut self, key: &str, fallback: u64) -> io::Result<u64> {
        let key = trace_id(&["qulight-import-base", key]);
        if let Some(ns) = self.bases.get(&key) {
            return Ok(*ns);
        }
        self.bases.insert(key.clone(), fallback);
        self.append(&format!("base {key} {fallback}\n"))?;
        Ok(fallback)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_survive_reopen_and_bases_stay_fixed() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| unreachable!("{e}"));
        {
            let mut l =
                Ledger::open(dir.path(), "codex", false).unwrap_or_else(|e| unreachable!("{e}"));
            assert!(!l.contains("a", Signal::Traces));
            l.record(["a", "b"], Signal::Traces)
                .unwrap_or_else(|e| unreachable!("{e}"));
            assert!(l.contains("a", Signal::Traces));
            assert!(!l.contains("a", Signal::Logs));
            assert_eq!(l.base_time("f", 5).ok(), Some(5));
            assert_eq!(l.base_time("f", 9).ok(), Some(5));
            // A second run of the same source waits for the first.
            let second = Ledger::open(dir.path(), "codex", false);
            assert!(second.is_err());
        }
        let mut l = Ledger::open(dir.path(), "codex", true).unwrap_or_else(|e| unreachable!("{e}"));
        assert!(l.contains("b", Signal::Traces));
        assert_eq!(l.base_time("f", 9).ok(), Some(5));
        let other = Ledger::open(dir.path(), "aider", true).unwrap_or_else(|e| unreachable!("{e}"));
        assert!(
            !other.contains("a", Signal::Traces),
            "ledgers are per source"
        );
    }

    #[cfg(unix)]
    #[test]
    fn ledger_and_lock_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap_or_else(|e| unreachable!("{e}"));
        let dir = tmp.path().join("state");
        let mut l = Ledger::open(&dir, "codex", false).unwrap_or_else(|e| unreachable!("{e}"));
        l.record(["a"], Signal::Traces)
            .unwrap_or_else(|e| unreachable!("{e}"));
        let mode = |p: &Path| {
            let m = fs::metadata(p).unwrap_or_else(|e| unreachable!("{e}"));
            m.permissions().mode() & 0o777
        };
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&dir.join("codex.ledger")), 0o600);
        assert_eq!(mode(&dir.join("codex.lock")), 0o600);
    }
}
