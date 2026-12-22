//! `qulight import`: sends what coding agents leave in local files to a Qulight
//! Observability server.
//!
//! For agents, or past sessions, that were not traced live: Claude Code transcripts,
//! Codex CLI rollout files, Aider's analytics log and chat history, Cline and Roo Code task
//! folders, and saved hook payloads of any agent `qulight hook` supports. Each source is
//! read into OTLP spans shaped like the OpenTelemetry `gen_ai` conventions (the same shape
//! as `qulight hook`) and posted as OTLP/HTTP JSON to the same endpoint, with the same API
//! key settings.
//!
//! Importing is idempotent: ids are derived from the files, and a ledger next to the hook
//! spool records every unit the server accepted, so running an import again sends only
//! what is new. Turns that look unfinished (the agent may still be writing the file) wait
//! for a later run unless the file has not changed for ten minutes or `--all` is given.
//!
//! Formats that are not documented by their agent are read best effort: lines of an
//! unknown shape are counted and skipped, never fatal, and the data is marked
//! `qulight.import.best_effort`.

mod build;
mod ledger;
mod send;
mod sources;
mod time;

#[cfg(test)]
mod fixture_tests;

use std::io::{self, Read as _, Write};
use std::path::PathBuf;

use qulight_hook::{Agent, Config};

pub use sources::Source;

use crate::build::Ctx;
use crate::ledger::Ledger;
use crate::send::{Mode, Stop, Totals};

/// Crate version, reported as `telemetry.sdk.version`.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Exit code for a command line that cannot be understood.
const EXIT_USAGE: u8 = 2;

fn source_list() -> String {
    Source::ALL
        .iter()
        .map(|s| s.id())
        .collect::<Vec<_>>()
        .join(", ")
}

fn help_text() -> String {
    format!(
        "Send coding-agent session files to Qulight Observability as OTLP traces.

Usage:
  qulight import <source> [PATH...] [options]

Sources: {sources}

  claude-code  Claude Code transcripts (default: ~/.claude/projects, or
               $CLAUDE_CONFIG_DIR/projects). Best effort: the format is not documented.
  codex        Codex CLI rollout files (default: ~/.codex/sessions, or $CODEX_HOME/sessions).
               Best effort.
  aider        Aider analytics log (--analytics-log, JSONL: tokens and cost) and chat history
               (.aider.chat.history.md: prompts and answers, best effort). Default: the chat
               history in this folder and $AIDER_ANALYTICS_LOG.
  cline, roo   Cline or Roo Code task folders (default: the extension's VS Code storage).
               Best effort.
  hook         Saved hook payloads (.jsonl, or .json files in a folder, read in name order),
               replayed as `qulight hook` would have sent them. PATH is required.

PATH may be a file or a folder (searched recursively).

Options:
  --dry-run              Read and count, send nothing, change nothing
  --all                  Also send turns that look unfinished (by default they wait until
                         the file has not changed for 10 minutes)
  --no-content           Leave out prompts, responses and tool input and output
  --agent <agent>        For `hook`: the agent that wrote the payloads ({agents}); guessed
                         from the payload keys when not given
  --endpoint <url>       Server URL (default: as `qulight hook`, {endpoint})
  --api-key-stdin        Read the API key from stdin (default: QULIGHT_API_KEY or api_key
                         in the hook config file, as `qulight hook`)
  --api-key <key>        API key on the command line; avoid it: it is kept in shell history
                         and other local users can see it in the process list
  --state-dir <dir>      Folder for the import ledger (default: <hook data folder>/import)

Running an import again sends only what is new: a ledger records what the server accepted.
Settings QULIGHT_ENDPOINT, QULIGHT_API_KEY, QULIGHT_HOOK_CAPTURE_CONTENT,
QULIGHT_HOOK_MAX_CONTENT_BYTES and QULIGHT_HOOK_DIR apply as for `qulight hook`.
",
        sources = source_list(),
        agents = Agent::ALL
            .iter()
            .map(|a| a.id())
            .collect::<Vec<_>>()
            .join(", "),
        endpoint = qulight_hook::DEFAULT_ENDPOINT,
    )
}

/// A parsed command line.
#[derive(Debug, Default, PartialEq, Eq)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent command-line flags"
)]
struct Args {
    source: Option<Source>,
    paths: Vec<PathBuf>,
    dry_run: bool,
    all: bool,
    no_content: bool,
    agent: Option<Agent>,
    endpoint: Option<String>,
    api_key: Option<String>,
    api_key_stdin: bool,
    state_dir: Option<PathBuf>,
    help: bool,
}

fn parse_args(args: &[String]) -> Result<Args, String> {
    let mut out = Args::default();
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f, Some(v.to_owned())),
            _ => (arg.as_str(), None),
        };
        let mut value = || {
            inline
                .clone()
                .or_else(|| rest.next().cloned())
                .ok_or(format!("{flag} needs a value"))
        };
        match flag {
            "-h" | "--help" => out.help = true,
            "help" if out.source.is_none() => out.help = true,
            "--dry-run" | "-n" => out.dry_run = true,
            "--all" => out.all = true,
            "--no-content" => out.no_content = true,
            "--agent" => {
                let name = value()?;
                out.agent =
                    Some(Agent::from_arg(&name).ok_or_else(|| format!("unknown agent '{name}'"))?);
            }
            "--endpoint" => out.endpoint = Some(value()?),
            "--api-key" => out.api_key = Some(value()?),
            "--api-key-stdin" => out.api_key_stdin = true,
            "--state-dir" => out.state_dir = Some(PathBuf::from(value()?)),
            "--" => out.paths.extend(rest.by_ref().map(PathBuf::from)),
            other if other.starts_with('-') && other.len() > 1 => {
                return Err(format!("unknown option '{other}'"));
            }
            name if out.source.is_none() => {
                out.source = Some(Source::from_arg(name).ok_or_else(|| {
                    format!("unknown source '{name}' (sources: {})", source_list())
                })?);
            }
            path => out.paths.push(PathBuf::from(path)),
        }
    }
    if out.api_key.is_some() && out.api_key_stdin {
        return Err("give --api-key or --api-key-stdin, not both".to_owned());
    }
    Ok(out)
}

/// Runs `qulight import ...` with the arguments after `import`, reading settings from the
/// process environment. Returns the exit code: 0 when everything found was sent (or was
/// already), 1 when something could not be sent or read, 2 for a bad command line.
///
/// # Errors
/// Only when writing to `out` or `err` fails.
pub fn run(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> io::Result<u8> {
    let get = |name: &str| std::env::var(name).ok();
    run_with(args, &get, &mut io::stdin().lock(), out, err)
}

/// [`run`] with the environment read through `get_env` and stdin from `stdin` (read only
/// for `--api-key-stdin`).
///
/// # Errors
/// Only when writing to `out` or `err` fails.
#[allow(clippy::too_many_lines, reason = "one command, read top to bottom")]
pub fn run_with(
    args: &[String],
    get_env: &dyn Fn(&str) -> Option<String>,
    stdin: &mut dyn io::Read,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> io::Result<u8> {
    let args = match parse_args(args) {
        Ok(a) => a,
        Err(message) => {
            writeln!(err, "error: {message}\n")?;
            err.write_all(help_text().as_bytes())?;
            return Ok(EXIT_USAGE);
        }
    };
    if args.help || args.source.is_none() {
        out.write_all(help_text().as_bytes())?;
        return Ok(if args.help { 0 } else { EXIT_USAGE });
    }
    let Some(source) = args.source else {
        return Ok(EXIT_USAGE);
    };

    let mut config = Config::load_from(get_env);
    if let Some(e) = &args.endpoint {
        e.trim()
            .trim_end_matches('/')
            .clone_into(&mut config.endpoint);
    }
    if let Some(k) = &args.api_key {
        writeln!(
            err,
            "warning: --api-key leaves the key in shell history and the process list;              use QULIGHT_API_KEY, api_key in the hook config file, or --api-key-stdin"
        )?;
        config.api_key = Some(k.trim().to_owned()).filter(|k| !k.is_empty());
    }
    if args.api_key_stdin {
        let mut text = String::new();
        // A key is short; read a little more than any key, never an endless stream.
        if let Err(e) = io::Read::take(stdin, 64 * 1024).read_to_string(&mut text) {
            writeln!(err, "error: cannot read the API key from stdin: {e}")?;
            return Ok(1);
        }
        let key = text.lines().next().unwrap_or_default().trim();
        if key.is_empty() {
            writeln!(err, "error: --api-key-stdin: stdin held no key")?;
            return Ok(EXIT_USAGE);
        }
        config.api_key = Some(key.to_owned());
    }
    let state_dir = args
        .state_dir
        .clone()
        .unwrap_or_else(|| config.dir.join("import"));

    let env = sources::Env {
        get: get_env,
        cwd: std::env::current_dir().unwrap_or_default(),
    };
    let paths = if args.paths.is_empty() {
        let defaults = sources::default_paths(source, &env);
        if defaults.is_empty() {
            writeln!(
                err,
                "error: `qulight import {}` needs a PATH\n",
                source.id()
            )?;
            err.write_all(help_text().as_bytes())?;
            return Ok(EXIT_USAGE);
        }
        let existing: Vec<PathBuf> = defaults.iter().filter(|p| p.exists()).cloned().collect();
        if existing.is_empty() {
            writeln!(
                out,
                "Nothing to import: no {} files at {}.",
                source.id(),
                defaults
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            )?;
            return Ok(0);
        }
        existing
    } else {
        args.paths.clone()
    };

    let mut ledger = match Ledger::open(&state_dir, source.id(), args.dry_run) {
        Ok(l) => l,
        Err(e) => {
            writeln!(
                err,
                "error: cannot open the import ledger in {}: {e}",
                state_dir.display()
            )?;
            return Ok(1);
        }
    };
    let mode = if args.dry_run {
        Mode::DryRun
    } else {
        Mode::Send(&config)
    };

    let ctx = Ctx {
        capture_content: config.capture_content && !args.no_content,
        max_content_bytes: config.max_content_bytes,
        settled: false,
    };
    let mut totals = Totals::default();
    let mut refusals = Vec::new();
    let mut unknown = 0;
    let mut open = 0;
    let mut stop: Option<Stop> = None;
    let mut base_error: Option<io::Error> = None;
    // The ledger is shared by the sink (recording sends) and the base-time lookups (hook
    // files without times), which never run at the same moment.
    let ledger_cell = std::cell::RefCell::new(&mut ledger);
    let mut base = |key: &str, fallback: u64| -> u64 {
        match ledger_cell.borrow_mut().base_time(key, fallback) {
            Ok(t) => t,
            Err(e) => {
                base_error.get_or_insert(e);
                fallback
            }
        }
    };
    let mut run = sources::Run {
        ctx,
        all: args.all,
        agent: args.agent,
        base: &mut base,
    };
    let found = sources::run(source, &paths, &mut run, &mut |batch| {
        unknown += batch.unknown;
        open += batch.open;
        if batch.units.is_empty() {
            return true;
        }
        let mut ledger = ledger_cell.borrow_mut();
        match send::send_batch(&batch, &mut ledger, &mode, &mut totals, &mut refusals) {
            Ok(()) => true,
            Err(e) => {
                stop = Some(e);
                false
            }
        }
    });
    let ledger_path = ledger_cell.borrow().path().to_path_buf();

    // Report.
    let verb = if args.dry_run { "Would send" } else { "Sent" };
    writeln!(
        out,
        "qulight import {}: read {} files.",
        source.id(),
        found.files
    )?;
    writeln!(
        out,
        "{verb} {} spans and {} log records to {}; {} items were already imported.",
        totals.spans,
        totals.logs,
        if args.dry_run {
            "the server"
        } else {
            config.endpoint.as_str()
        },
        totals.already
    )?;
    if open > 0 {
        writeln!(
            out,
            "{open} items look unfinished and wait for a later run (or pass --all)."
        )?;
    }
    if unknown > 0 {
        writeln!(
            out,
            "{unknown} lines or records had an unknown shape and were skipped."
        )?;
    }
    let mut code = 0;
    for e in &found.errors {
        writeln!(err, "cannot read {e}")?;
        code = 1;
    }
    if totals.refused > 0 {
        writeln!(
            err,
            "The server refused {} items: {}",
            totals.refused,
            refusals.first().map_or("", String::as_str)
        )?;
        code = 1;
    }
    if let Some(e) = base_error {
        writeln!(
            err,
            "cannot write the ledger {}: {e}",
            ledger_path.display()
        )?;
        code = 1;
    }
    match stop {
        Some(Stop::Unreachable(e)) => {
            writeln!(
                err,
                "Stopped: the server cannot be reached ({e}). Nothing is lost: run the import again to send the rest."
            )?;
            code = 1;
        }
        Some(Stop::Ledger(e)) => {
            writeln!(
                err,
                "Stopped: cannot write the ledger {}: {e}",
                ledger_path.display()
            )?;
            code = 1;
        }
        None => {}
    }
    Ok(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn parses_the_command_line() {
        let a = parse_args(&strings(&[
            "codex",
            "a.jsonl",
            "--dry-run",
            "--endpoint=http://x:1",
            "--api-key",
            "k",
            "dir",
        ]))
        .unwrap_or_else(|e| unreachable!("{e}"));
        assert_eq!(a.source, Some(Source::Codex));
        assert_eq!(
            a.paths,
            vec![PathBuf::from("a.jsonl"), PathBuf::from("dir")]
        );
        assert!(a.dry_run);
        assert_eq!(a.endpoint.as_deref(), Some("http://x:1"));
        assert_eq!(a.api_key.as_deref(), Some("k"));
        let h = parse_args(&strings(&["hook", "x", "--agent", "cursor"]))
            .unwrap_or_else(|e| unreachable!("{e}"));
        assert_eq!(h.agent, Some(Agent::Cursor));
        assert!(parse_args(&strings(&["nope"])).is_err());
        assert!(parse_args(&strings(&["codex", "--bogus"])).is_err());
        assert!(parse_args(&strings(&["codex", "--endpoint"])).is_err());
    }
}
