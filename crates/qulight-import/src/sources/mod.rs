//! The sources `qulight import` reads, where they live by default, and how their files are
//! found and read.

pub(crate) mod aider;
pub(crate) mod claude;
pub(crate) mod cline;
pub(crate) mod codex;
pub(crate) mod hook;

use std::fs;
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use qulight_hook::Agent;
use serde_json::Value;

use crate::build::{Batch, Ctx};

/// Lines of a JSONL file; `None` for a line that is not JSON.
pub(crate) type Lines = Vec<Option<Value>>;

/// A file untouched for this long is taken as finished: its last turn is sent even if it
/// looks unfinished.
pub(crate) const SETTLE_AFTER: Duration = Duration::from_mins(10);

/// Largest file read; a larger one is skipped with an error. Session logs are rarely more
/// than a few MiB, and a whole file can be held in memory while it is read.
pub(crate) const MAX_FILE_BYTES: u64 = 256 * 1024 * 1024;

/// Longest JSONL line read; a longer one is skipped and counted as unreadable.
pub(crate) const MAX_LINE_BYTES: usize = 16 * 1024 * 1024;

fn too_large(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::FileTooLarge,
        format!(
            "{} is larger than {} MiB; skipped",
            path.display(),
            MAX_FILE_BYTES / 1024 / 1024
        ),
    )
}

/// Opens a file for reading, refusing one larger than [`MAX_FILE_BYTES`]. The reader stops
/// one byte past the cap, so a file that grows while it is read is caught too.
fn open_capped(path: &Path) -> io::Result<io::Take<fs::File>> {
    let file = fs::File::open(path)?;
    if file.metadata()?.len() > MAX_FILE_BYTES {
        return Err(too_large(path));
    }
    Ok(io::Read::take(file, MAX_FILE_BYTES + 1))
}

/// Reads a whole file, refusing one larger than [`MAX_FILE_BYTES`].
pub(crate) fn read_file(path: &Path) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    io::Read::read_to_end(&mut open_capped(path)?, &mut bytes)?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(too_large(path));
    }
    Ok(bytes)
}

/// Reads one line into `buf` (without the newline), keeping at most `max` bytes. Returns
/// `None` at the end of the input, else whether the line was longer than `max`.
fn read_line_capped(
    reader: &mut impl BufRead,
    buf: &mut Vec<u8>,
    max: usize,
) -> io::Result<Option<bool>> {
    buf.clear();
    let mut read_any = false;
    let mut too_long = false;
    loop {
        let chunk = reader.fill_buf()?;
        if chunk.is_empty() {
            return Ok(read_any.then_some(too_long));
        }
        read_any = true;
        let (part, done) = match chunk.iter().position(|&b| b == b'\n') {
            Some(i) => (&chunk[..i], Some(i + 1)),
            None => (chunk, None),
        };
        if !too_long {
            if buf.len() + part.len() > max {
                too_long = true;
                buf.clear();
            } else {
                buf.extend_from_slice(part);
            }
        }
        let used = done.unwrap_or(chunk.len());
        reader.consume(used);
        if done.is_some() {
            return Ok(Some(too_long));
        }
    }
}

/// A source of local files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// Claude Code transcripts.
    ClaudeCode,
    /// Codex CLI rollout files.
    Codex,
    /// Aider analytics log and chat history.
    Aider,
    /// Cline task folders.
    Cline,
    /// Roo Code task folders.
    Roo,
    /// Saved hook payloads of any agent `qulight hook` supports.
    Hook,
}

impl Source {
    /// Every source, in the order help text lists them.
    pub const ALL: [Self; 6] = [
        Self::ClaudeCode,
        Self::Codex,
        Self::Aider,
        Self::Cline,
        Self::Roo,
        Self::Hook,
    ];

    /// Reads a source name as typed on the command line.
    #[must_use]
    pub fn from_arg(name: &str) -> Option<Self> {
        Some(match name.to_ascii_lowercase().as_str() {
            "claude-code" | "claude" | "claudecode" => Self::ClaudeCode,
            "codex" | "codex-cli" => Self::Codex,
            "aider" => Self::Aider,
            "cline" => Self::Cline,
            "roo" | "roo-code" | "roocode" => Self::Roo,
            "hook" | "hooks" => Self::Hook,
            _ => return None,
        })
    }

    /// The canonical command-line name.
    #[must_use]
    pub fn id(self) -> &'static str {
        match self {
            Self::ClaudeCode => "claude-code",
            Self::Codex => "codex",
            Self::Aider => "aider",
            Self::Cline => "cline",
            Self::Roo => "roo",
            Self::Hook => "hook",
        }
    }
}

/// Reads a JSONL file. Blank lines are skipped; lines that are not JSON, or longer than
/// [`MAX_LINE_BYTES`], are kept as `None`. A file over [`MAX_FILE_BYTES`] is an error.
pub(crate) fn read_lines(path: &Path) -> io::Result<Lines> {
    let mut reader = BufReader::new(open_capped(path)?);
    let mut out = Vec::new();
    let mut line = Vec::new();
    while let Some(too_long) = read_line_capped(&mut reader, &mut line, MAX_LINE_BYTES)? {
        if too_long {
            out.push(None);
            continue;
        }
        let text = String::from_utf8_lossy(&line);
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        out.push(
            serde_json::from_str::<Value>(text)
                .ok()
                .filter(Value::is_object),
        );
    }
    // The reader stops one byte past the cap: none left means the file grew past it.
    if reader.get_ref().limit() == 0 {
        return Err(too_large(path));
    }
    Ok(out)
}

/// File name without its extension.
pub(crate) fn file_stem(path: &Path) -> &str {
    path.file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
}

/// Files under `dir` (recursively) that `keep` accepts, sorted by path. Symbolic links are
/// not followed.
pub(crate) fn walk(dir: &Path, keep: &dyn Fn(&Path) -> bool) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = fs::read_dir(&d) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if kind.is_dir() {
                stack.push(path);
            } else if kind.is_file() && keep(&path) {
                out.push(path);
            }
        }
    }
    out.sort();
    out
}

fn has_ext(path: &Path, ext: &str) -> bool {
    path.extension()
        .is_some_and(|e| e.eq_ignore_ascii_case(ext))
}

/// Whether the file has not changed for `SETTLE_AFTER`.
pub(crate) fn settled(path: &Path) -> bool {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| SystemTime::now().duration_since(t).ok())
        .is_some_and(|age| age >= SETTLE_AFTER)
}

/// Modification time in nanoseconds since the Unix epoch.
pub(crate) fn modified_ns(path: &Path) -> Option<u64> {
    let t = fs::metadata(path).and_then(|m| m.modified()).ok()?;
    let d = t.duration_since(SystemTime::UNIX_EPOCH).ok()?;
    u64::try_from(d.as_nanos()).ok()
}

// ---------------------------------------------------------------------------------------
// Default locations.

/// The environment the default locations are read from.
pub(crate) struct Env<'a> {
    pub(crate) get: &'a dyn Fn(&str) -> Option<String>,
    pub(crate) cwd: PathBuf,
}

impl Env<'_> {
    fn var(&self, name: &str) -> Option<PathBuf> {
        (self.get)(name)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    }

    fn home(&self) -> Option<PathBuf> {
        if cfg!(windows) {
            self.var("USERPROFILE").or_else(|| self.var("HOME"))
        } else {
            self.var("HOME")
        }
    }

    /// VS Code's global storage folders (stable and Insiders) for an extension.
    fn vscode_storage(&self, extension: &str) -> Vec<PathBuf> {
        let base = if cfg!(windows) {
            self.var("APPDATA")
        } else if cfg!(target_os = "macos") {
            self.home()
                .map(|h| h.join("Library").join("Application Support"))
        } else {
            self.var("XDG_CONFIG_HOME")
                .or_else(|| self.home().map(|h| h.join(".config")))
        };
        let Some(base) = base else {
            return Vec::new();
        };
        ["Code", "Code - Insiders"]
            .iter()
            .map(|app| {
                base.join(app)
                    .join("User")
                    .join("globalStorage")
                    .join(extension)
                    .join("tasks")
            })
            .collect()
    }
}

/// Where a source's files are when no path is given. Empty when there is no default.
pub(crate) fn default_paths(source: Source, env: &Env<'_>) -> Vec<PathBuf> {
    match source {
        Source::ClaudeCode => env
            .var("CLAUDE_CONFIG_DIR")
            .or_else(|| env.home().map(|h| h.join(".claude")))
            .map_or_default(|d| vec![d.join("projects")]),
        Source::Codex => env
            .var("CODEX_HOME")
            .or_else(|| env.home().map(|h| h.join(".codex")))
            .map_or_default(|d| vec![d.join("sessions")]),
        Source::Aider => {
            let mut v = vec![env.cwd.join(".aider.chat.history.md")];
            v.extend(env.var("AIDER_ANALYTICS_LOG"));
            v
        }
        Source::Cline => env.vscode_storage("saoudrizwan.claude-dev"),
        Source::Roo => env.vscode_storage("rooveterinaryinc.roo-cline"),
        Source::Hook => Vec::new(),
    }
}

// ---------------------------------------------------------------------------------------
// Running a source.

/// What the run tells the caller besides the batches.
#[derive(Debug, Default)]
pub(crate) struct Found {
    pub(crate) files: usize,
    /// Files or folders that could not be read, with the reason.
    pub(crate) errors: Vec<String>,
}

/// Settings for one run.
pub(crate) struct Run<'a> {
    pub(crate) ctx: Ctx,
    /// Send unfinished turns too.
    pub(crate) all: bool,
    pub(crate) agent: Option<Agent>,
    /// Base time for files without times, by key (kept in the ledger).
    pub(crate) base: &'a mut dyn FnMut(&str, u64) -> u64,
}

impl Run<'_> {
    fn ctx_for(&self, path: &Path) -> Ctx {
        Ctx {
            settled: self.all || settled(path),
            ..self.ctx
        }
    }
}

/// Reads every input of `source` and hands each batch to `sink`, which returns false to
/// stop. Inputs are files or folders.
#[allow(clippy::too_many_lines, reason = "one arm per source")]
pub(crate) fn run(
    source: Source,
    inputs: &[PathBuf],
    run: &mut Run<'_>,
    sink: &mut dyn FnMut(Batch) -> bool,
) -> Found {
    let mut found = Found::default();
    let missing = |p: &Path, found: &mut Found| {
        found.errors.push(format!("{}: not found", p.display()));
    };
    match source {
        Source::ClaudeCode => {
            let mut files = Vec::new();
            for p in inputs {
                if p.is_dir() {
                    files.extend(walk(p, &|f| has_ext(f, "jsonl")));
                } else if p.is_file() {
                    files.push(p.clone());
                } else {
                    missing(p, &mut found);
                }
            }
            for session in claude::group(files) {
                let first = session
                    .main
                    .clone()
                    .or_else(|| session.agents.first().cloned());
                let Some(first) = first else { continue };
                // The whole session waits while any of its files is still being written.
                let mut ctx = run.ctx_for(&first);
                ctx.settled = run.all
                    || session
                        .main
                        .iter()
                        .chain(&session.agents)
                        .all(|p| settled(p));
                found.files += usize::from(session.main.is_some()) + session.agents.len();
                let errors = std::cell::RefCell::new(Vec::new());
                let read = |p: &Path| match read_lines(p) {
                    Ok(l) => Some(l),
                    Err(e) => {
                        errors.borrow_mut().push(format!("{}: {e}", p.display()));
                        None
                    }
                };
                let batch = claude::import(&session, &ctx, &read);
                found.errors.extend(errors.into_inner());
                if !sink(batch) {
                    break;
                }
            }
        }
        Source::Codex => {
            for file in expand(inputs, &mut found, &|f| has_ext(f, "jsonl")) {
                found.files += 1;
                match read_lines(&file) {
                    Ok(lines) => {
                        if !sink(codex::import(&file, lines, &run.ctx_for(&file))) {
                            break;
                        }
                    }
                    Err(e) => found.errors.push(format!("{}: {e}", file.display())),
                }
            }
        }
        Source::Cline | Source::Roo => {
            let flavor = if source == Source::Cline {
                cline::Flavor::Cline
            } else {
                cline::Flavor::Roo
            };
            let mut tasks = Vec::new();
            for p in inputs {
                if p.is_file() && p.file_name().is_some_and(|n| n == "ui_messages.json") {
                    tasks.extend(p.parent().map(Path::to_path_buf));
                } else if p.is_dir() {
                    tasks.extend(
                        walk(p, &|f| {
                            f.file_name().is_some_and(|n| n == "ui_messages.json")
                        })
                        .into_iter()
                        .filter_map(|f| f.parent().map(Path::to_path_buf)),
                    );
                } else {
                    missing(p, &mut found);
                }
            }
            for task in tasks {
                found.files += 1;
                let ctx = run.ctx_for(&task.join("ui_messages.json"));
                if !sink(cline::import(&task, flavor, &ctx)) {
                    break;
                }
            }
        }
        Source::Aider => {
            let files = expand(inputs, &mut found, &|f| {
                f.file_name().is_some_and(|n| n == ".aider.chat.history.md") || has_ext(f, "jsonl")
            });
            for file in files {
                found.files += 1;
                let ctx = run.ctx_for(&file);
                let is_markdown = has_ext(&file, "md")
                    || read_file(&file)
                        .ok()
                        .and_then(|b| b.iter().copied().find(|c| !c.is_ascii_whitespace()))
                        == Some(b'#');
                let batch = if is_markdown {
                    match read_file(&file) {
                        Ok(bytes) => aider::import_history(&String::from_utf8_lossy(&bytes), &ctx),
                        Err(e) => {
                            found.errors.push(format!("{}: {e}", file.display()));
                            continue;
                        }
                    }
                } else {
                    match read_lines(&file) {
                        Ok(lines) => aider::import_analytics(lines, &ctx),
                        Err(e) => {
                            found.errors.push(format!("{}: {e}", file.display()));
                            continue;
                        }
                    }
                };
                if !sink(batch) {
                    break;
                }
            }
        }
        Source::Hook => {
            // Each input (a file, or a folder read as one stream in name order) is one
            // replay, so a session split over many files keeps its open turns.
            for input in inputs {
                let files = expand(std::slice::from_ref(input), &mut found, &|f| {
                    has_ext(f, "json") || has_ext(f, "jsonl")
                });
                let mut records = Vec::new();
                let mut unknown = 0;
                let mut newest = 0;
                for file in &files {
                    found.files += 1;
                    newest = newest.max(modified_ns(file).unwrap_or(0));
                    match read_records(file) {
                        Ok((r, u)) => {
                            records.extend(r);
                            unknown += u;
                        }
                        Err(e) => found.errors.push(format!("{}: {e}", file.display())),
                    }
                }
                if records.is_empty() && unknown == 0 {
                    continue;
                }
                let ctx = run.ctx;
                let base = &mut *run.base;
                let mut base_for = |key: &str| base(key, newest);
                let mut batches = hook::import(records, run.agent, &ctx, &mut base_for);
                if let Some(first) = batches.first_mut() {
                    first.unknown += unknown;
                } else {
                    batches.push(Batch {
                        unknown,
                        ..Batch::default()
                    });
                }
                for batch in batches {
                    if !sink(batch) {
                        return found;
                    }
                }
            }
        }
    }
    found
}

/// Files of the inputs: files as given, folders walked with `keep`.
fn expand(inputs: &[PathBuf], found: &mut Found, keep: &dyn Fn(&Path) -> bool) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for p in inputs {
        if p.is_dir() {
            out.extend(walk(p, keep));
        } else if p.is_file() {
            out.push(p.clone());
        } else {
            found.errors.push(format!("{}: not found", p.display()));
        }
    }
    out
}

/// Reads saved hook records from a `.json` (object or array) or `.jsonl` file. Returns the
/// records and the number of entries that could not be read.
fn read_records(path: &Path) -> io::Result<(Vec<hook::Record>, usize)> {
    if has_ext(path, "json") {
        let bytes = read_file(path)?;
        let records = match serde_json::from_slice::<Value>(&bytes) {
            Ok(Value::Array(items)) => items,
            Ok(v) => vec![v],
            Err(_) => return Ok((Vec::new(), 1)),
        };
        let total = records.len();
        let out: Vec<_> = records.into_iter().filter_map(hook::record).collect();
        let bad = total - out.len();
        return Ok((out, bad));
    }
    let lines = read_lines(path)?;
    let total = lines.len();
    let out: Vec<_> = lines
        .into_iter()
        .flatten()
        .filter_map(hook::record)
        .collect();
    let bad = total - out.len();
    Ok((out, bad))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_lines_are_skipped_not_held() {
        let input = b"short
xxxxxxxxxx

last";
        let mut reader = BufReader::with_capacity(4, &input[..]);
        let mut buf = Vec::new();
        let mut lines = Vec::new();
        while let Some(too_long) = read_line_capped(&mut reader, &mut buf, 5).unwrap() {
            lines.push((String::from_utf8_lossy(&buf).into_owned(), too_long));
        }
        assert_eq!(
            lines,
            [
                ("short".to_owned(), false),
                (String::new(), true),
                (String::new(), false),
                ("last".to_owned(), false),
            ]
        );
    }

    #[test]
    fn files_over_the_cap_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let big = dir.path().join("big.jsonl");
        // Sparse on most file systems: nothing is written.
        fs::File::create(&big)
            .unwrap()
            .set_len(MAX_FILE_BYTES + 1)
            .unwrap();
        let e = read_lines(&big).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::FileTooLarge);
        assert!(e.to_string().contains("256 MiB"), "{e}");
        assert_eq!(
            read_file(&big).unwrap_err().kind(),
            io::ErrorKind::FileTooLarge
        );

        let ok = dir.path().join("ok.jsonl");
        fs::write(
            &ok,
            "{\"a\":1}
not json
",
        )
        .unwrap();
        let lines = read_lines(&ok).unwrap();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].is_some() && lines[1].is_none());
        assert_eq!(read_file(&ok).unwrap().len(), 17);
    }
}
