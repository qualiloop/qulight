//! `qulight hook`: tracing for coding agents that offer hooks.
//!
//! The agent runs `qulight hook <agent>` for each hook event with the event as JSON on
//! stdin. This crate turns it into OTLP spans (turn, tool call, sub-agent, model request,
//! shaped like the OpenTelemetry `gen_ai` semantic conventions) and one OTLP log record carrying the
//! payload, and posts them to a Qulight server. It never blocks or fails the agent: it
//! always exits 0, prints nothing unless the agent needs an answer, uses a short network
//! budget, and spools to a local folder when the server cannot be reached.
//!
//! `qulight hook install <agent>` writes the hook config for each agent.

mod config;
mod content;
mod event;
mod install;
pub mod otlp;
pub mod private;
pub mod replay;
mod tracker;
pub mod transport;

#[cfg(test)]
#[allow(clippy::panic, reason = "test code fails loudly")]
mod fixture_tests;

use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::time::Duration;

pub use config::{Config, DEFAULT_ENDPOINT, SETTINGS, SettingDoc};
pub use event::Agent;
use install::{Options as InstallOptions, Scope};

use crate::event::Kind;
use crate::otlp::Attrs;
use crate::tracker::StateFile;

/// Crate version, reported as `telemetry.sdk.version`.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Cuts every string inside `value` to at most `max_bytes` bytes (on a character boundary),
/// the limit `qulight hook` applies to content. Returns true when anything was cut.
pub fn limit_strings(value: &mut serde_json::Value, max_bytes: usize) -> bool {
    content::cut_value(value, max_bytes)
}

/// Exit code for a command line that cannot be understood.
const EXIT_USAGE: u8 = 2;

/// Largest payload read from stdin.
const MAX_PAYLOAD: u64 = 32 * 1024 * 1024;

/// State of sessions with no event for this long is deleted.
const STATE_MAX_AGE: Duration = Duration::from_hours(7 * 24);

/// Budget for the network at session end. Codex gives `SessionEnd` hooks at most 3 s.
const SESSION_END_TIMEOUT_MS: u64 = 1000;

fn agent_list() -> String {
    Agent::ALL
        .iter()
        .map(|a| a.id())
        .collect::<Vec<_>>()
        .join(", ")
}

fn help_text() -> String {
    format!(
        "Send coding-agent hook events to Qulight Observability as OTLP traces and logs.

Usage:
  qulight hook <agent> [--event NAME] [PAYLOAD]
  qulight hook install <agent> [--scope user|project] [--project-dir DIR] [--bin PATH] [--within DIR] [--dry-run]
  qulight hook uninstall <agent> [same options as install]
  qulight hook status
  qulight hook flush

Agents: {agents}

qulight hook <agent>
  Reads one hook event as JSON from stdin (or PAYLOAD, as Codex `notify` passes it) and
  sends it. Always exits 0 and prints nothing, so it never blocks or breaks the agent. When
  the server cannot be reached the data goes to a local spool and is sent on a later run.

install / uninstall
  Writes the hook config for the agent, keeping the hooks already there. --scope user (the
  default) changes the user's own config, --scope project the one in --project-dir (default:
  the current folder). --dry-run prints the files instead of writing them. --bin sets the
  program path used in the hooks (default: this program). --home overrides the home folder.
  --within DIR refuses to read or write a settings file whose real place, symlinks
  followed, is outside DIR (`qulight mcp` sets it to its root).

Settings (environment first, then {config}):
{settings}",
        agents = agent_list(),
        config = "hook.toml in the user config folder (see `qulight hook status`)",
        settings = settings_help(),
    )
}

/// The settings part of `--help`, from [`SETTINGS`], wrapped at 92 columns.
fn settings_help() -> String {
    const NAME: usize = 34;
    const WIDTH: usize = 92;
    let mut out = String::new();
    for s in SETTINGS {
        let text = format!("{} (default {})", s.help, s.default);
        let mut line = format!("  {:<NAME$}", s.env);
        let mut first = true;
        for word in text.split(' ') {
            if !first && line.len() + 1 + word.len() > WIDTH {
                out.push_str(line.trim_end());
                out.push('\n');
                line = " ".repeat(NAME + 2);
                first = true;
            }
            if !first {
                line.push(' ');
            }
            line.push_str(word);
            first = false;
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

/// Runs `qulight hook ...` with the arguments after `hook`. Returns the exit code.
/// `stdin_is_terminal` stops a hook run from waiting on a terminal when run by hand.
///
/// # Errors
/// Only when writing to `out` or `err` fails.
pub fn run<I>(
    args: I,
    stdin: &mut dyn Read,
    stdin_is_terminal: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> io::Result<u8>
where
    I: IntoIterator<Item = OsString>,
{
    let Ok(args) = args
        .into_iter()
        .map(OsString::into_string)
        .collect::<Result<Vec<String>, _>>()
    else {
        writeln!(err, "error: arguments must be valid UTF-8")?;
        return Ok(EXIT_USAGE);
    };
    let Some(first) = args.first() else {
        out.write_all(help_text().as_bytes())?;
        return Ok(0);
    };
    match first.as_str() {
        "-h" | "--help" | "help" => {
            out.write_all(help_text().as_bytes())?;
            Ok(0)
        }
        "install" | "uninstall" => run_install(&args[1..], first == "uninstall", out, err),
        "status" => status(&Config::load(), out).map(|()| 0),
        "flush" => flush(&Config::load(), out),
        name => {
            if let Some(agent) = Agent::from_arg(name) {
                // A hook run always exits 0: it must never fail the agent.
                run_hook_command(agent, &args[1..], stdin, stdin_is_terminal, out, err);
                return Ok(0);
            }
            writeln!(
                err,
                "error: unknown agent or command '{name}' (agents: {})\n",
                agent_list()
            )?;
            err.write_all(help_text().as_bytes())?;
            Ok(EXIT_USAGE)
        }
    }
}

// ---------------------------------------------------------------------------------------
// The hook itself.

fn run_hook_command(
    agent: Agent,
    args: &[String],
    stdin: &mut dyn Read,
    stdin_is_terminal: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) {
    let mut event = None;
    let mut payload = None;
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--event" => event = rest.next().cloned(),
            other if other.starts_with("--event=") => {
                event = Some(other["--event=".len()..].to_owned());
            }
            other if other.trim_start().starts_with('{') => payload = Some(other.to_owned()),
            other => {
                // Unknown arguments are ignored: a newer hook config must not break an
                // older qulight, and the agent must never see a failure.
                let _ = writeln!(err, "qulight hook: ignoring argument '{other}'");
            }
        }
    }
    let config = Config::load();
    let input = if let Some(p) = payload {
        p
    } else {
        if stdin_is_terminal {
            let _ = writeln!(
                err,
                "qulight hook {agent}: expects a hook event as JSON on stdin; the agent runs this command for you. See `qulight hook --help`."
            );
            return;
        }
        let mut bytes = Vec::new();
        if let Err(e) = stdin.take(MAX_PAYLOAD).read_to_end(&mut bytes) {
            transport::log_line(&config.dir, &format!("{agent}: cannot read stdin: {e}"));
            return;
        }
        String::from_utf8_lossy(&bytes).into_owned()
    };
    // A bug must not fail the agent either: a panic is logged and the run still exits 0.
    let reply = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        handle(&config, agent, event.as_deref(), &input)
    }))
    .unwrap_or_else(|_| {
        transport::log_line(
            &config.dir,
            &format!("{agent}: internal error (panic); event dropped"),
        );
        event.as_deref().and_then(|e| reply_for(agent, e))
    });
    if let Some(reply) = reply {
        // The agent may have stopped reading; that is not our problem to report.
        let _ = out.write_all(reply.as_bytes());
        let _ = out.flush();
    }
}

/// What the agent expects on stdout, if anything. Only hooks that must answer get one;
/// all others print nothing.
fn reply_for(agent: Agent, native: &str) -> Option<String> {
    match (agent, native) {
        (Agent::Cursor, "beforeSubmitPrompt") => Some("{\"continue\":true}\n".to_owned()),
        _ => None,
    }
}

/// Processes one payload: parse, track, send or spool. Returns the stdout reply.
/// Every failure is written to the hook log, never returned.
pub(crate) fn handle(
    config: &Config,
    agent: Agent,
    event: Option<&str>,
    input: &str,
) -> Option<String> {
    if config.disabled {
        return None;
    }
    let raw: serde_json::Value = match serde_json::from_str(input.trim()) {
        Ok(v) => v,
        Err(e) => {
            transport::log_line(&config.dir, &format!("{agent}: payload is not JSON: {e}"));
            return event.and_then(|e| reply_for(agent, e));
        }
    };
    let mut ev = event::parse(agent, event, raw);
    let reply = reply_for(agent, &ev.native);
    let prepared = content::prepare(&mut ev, config.capture_content, config.max_content_bytes);
    let now = transport::now_ns();
    let session = ev
        .session_id
        .clone()
        .unwrap_or_else(|| "unknown".to_owned());

    let mut output = if let Some(file) = StateFile::open(&config.dir, agent, &session) {
        let mut state = file.load();
        let output = tracker::apply(&mut state, &ev, now);
        if output.session_over {
            file.remove();
        } else if let Err(e) = file.save(&state) {
            transport::log_line(
                &config.dir,
                &format!("{agent}: cannot save session state: {e}"),
            );
        }
        output
    } else {
        transport::log_line(
            &config.dir,
            &format!("{agent}: session state busy or unavailable; event sent without it"),
        );
        tracker::apply(&mut tracker::State::default(), &ev, now)
    };
    if ev.kind == Kind::SessionStart {
        tracker::sweep_old_state(&config.dir, STATE_MAX_AGE);
    }
    if prepared.truncated {
        output.log.attrs.bool("qulight.hook.truncated", true);
    }
    if prepared.redacted {
        output.log.attrs.bool("qulight.hook.content_redacted", true);
    }

    let resource = resource(&ev);
    let mut bodies = Vec::new();
    if !output.spans.is_empty() {
        bodies.push(("traces", otlp::traces_request(&resource, &output.spans)));
    }
    bodies.push((
        "logs",
        otlp::logs_request(&resource, std::slice::from_ref(&output.log)),
    ));
    let bodies: Vec<(&str, Vec<u8>)> = bodies
        .into_iter()
        .filter_map(|(signal, body)| serde_json::to_vec(&body).ok().map(|b| (signal, b)))
        .collect();

    let mut send_config = config.clone();
    if ev.kind == Kind::SessionEnd {
        send_config.timeout_ms = send_config.timeout_ms.min(SESSION_END_TIMEOUT_MS);
    }
    deliver(&send_config, &bodies);
    reply
}

fn resource(ev: &event::HookEvent) -> Attrs {
    let mut a = Attrs::new();
    a.str("service.name", Some(ev.agent.service_name()))
        .str("service.version", ev.agent_version.as_deref())
        .str("telemetry.sdk.name", Some("qulight-hook"))
        .str("telemetry.sdk.version", Some(VERSION))
        .str("telemetry.sdk.language", Some("rust"))
        .str("os.type", Some(os_type()))
        .str("qulight.source", Some("hook"));
    a
}

fn os_type() -> &'static str {
    match std::env::consts::OS {
        "macos" => "darwin",
        other => other,
    }
}

fn spool_or_log(config: &Config, signal: &str, body: &[u8]) {
    match transport::spool(config, signal, body) {
        Ok(true) => {}
        Ok(false) => transport::log_line(
            &config.dir,
            &format!(
                "spool is full ({} bytes); {signal} request dropped",
                config.spool_max_bytes
            ),
        ),
        Err(e) => transport::log_line(&config.dir, &format!("cannot spool {signal} request: {e}")),
    }
}

/// Sends the bodies, spooling what cannot be sent; flushes the spool after a success.
fn deliver(config: &Config, bodies: &[(&str, Vec<u8>)]) {
    if transport::backoff_left(&config.dir).is_some() {
        for (signal, body) in bodies {
            spool_or_log(config, signal, body);
        }
        return;
    }
    let sender = transport::Sender::new(config);
    let mut reachable = true;
    for (signal, body) in bodies {
        if !reachable {
            spool_or_log(config, signal, body);
            continue;
        }
        match sender.post(signal, body) {
            Ok(()) => {}
            Err(transport::SendError::Retry(e)) => {
                reachable = false;
                transport::set_backoff(&config.dir);
                transport::log_line(&config.dir, &format!("send failed, spooled: {e}"));
                spool_or_log(config, signal, body);
            }
            Err(transport::SendError::Rejected(e)) => {
                transport::log_line(&config.dir, &format!("server refused the request: {e}"));
            }
        }
    }
    if reachable {
        transport::clear_backoff(&config.dir);
        if transport::spool_stats(&config.dir).0 > 0 && sender.has_time() {
            let flushed = transport::flush(config, &sender);
            if let Some(e) = flushed.error {
                transport::set_backoff(&config.dir);
                transport::log_line(&config.dir, &format!("spool flush stopped: {e}"));
            }
        }
    }
}

// ---------------------------------------------------------------------------------------
// status and flush.

fn status(config: &Config, out: &mut dyn Write) -> io::Result<()> {
    let (files, bytes) = transport::spool_stats(&config.dir);
    let config_file = config.file.clone().map_or_else(
        || match config_file_hint() {
            Some(p) => format!("{} (not found)", p.display()),
            None => "none".to_owned(),
        },
        |p| p.display().to_string(),
    );
    writeln!(out, "Qulight Observability hook {VERSION}")?;
    writeln!(
        out,
        "  endpoint:         {}",
        transport::without_userinfo(&config.endpoint)
    )?;
    writeln!(
        out,
        "  api key:          {}",
        if config.api_key.is_some() {
            "set"
        } else {
            "not set"
        }
    )?;
    if let Some(why) = config.insecure_endpoint() {
        writeln!(out, "  WARNING:          {why}")?;
    }
    writeln!(out, "  config file:      {config_file}")?;
    writeln!(out, "  data folder:      {}", config.dir.display())?;
    writeln!(
        out,
        "  capture content:  {}",
        if config.capture_content { "on" } else { "off" }
    )?;
    writeln!(out, "  network budget:   {} ms", config.timeout_ms)?;
    writeln!(
        out,
        "  disabled:         {}",
        if config.disabled { "yes" } else { "no" }
    )?;
    writeln!(out, "  spool:            {files} requests, {bytes} bytes")?;
    match transport::backoff_left(&config.dir) {
        Some(left) => writeln!(
            out,
            "  back-off:         {} s left (server was unreachable)",
            left.as_secs() + 1
        )?,
        None => writeln!(out, "  back-off:         none")?,
    }
    let log = transport::log_path(&config.dir);
    writeln!(out, "  log:              {}", log.display())?;
    if let Ok(text) = std::fs::read_to_string(&log) {
        let lines: Vec<&str> = text.lines().collect();
        let tail = &lines[lines.len().saturating_sub(5)..];
        if !tail.is_empty() {
            writeln!(out, "Last log lines:")?;
            for line in tail {
                writeln!(out, "  {line}")?;
            }
        }
    }
    Ok(())
}

/// Where the config file would be, from the real environment.
fn config_file_hint() -> Option<PathBuf> {
    let probe = Config::load_from(&|name| {
        if name == "QULIGHT_HOOK_CONFIG" {
            std::env::var(name).ok()
        } else if name.starts_with("QULIGHT_") {
            None
        } else {
            std::env::var(name).ok()
        }
    });
    probe.file.or_else(|| {
        std::env::var("QULIGHT_HOOK_CONFIG")
            .ok()
            .map(PathBuf::from)
            .or_else(|| {
                let get = |n: &str| std::env::var(n).ok();
                let base = if cfg!(windows) {
                    get("APPDATA").map(PathBuf::from)
                } else {
                    get("XDG_CONFIG_HOME")
                        .map(PathBuf::from)
                        .or_else(|| config::home_dir(&get).map(|h| h.join(".config")))
                }?;
                Some(base.join("qulight").join("hook.toml"))
            })
    })
}

fn flush(config: &Config, out: &mut dyn Write) -> io::Result<u8> {
    let (before, _) = transport::spool_stats(&config.dir);
    if before == 0 {
        writeln!(out, "Spool is empty.")?;
        return Ok(0);
    }
    // A manual flush gets a longer budget than a hook run.
    let mut manual = config.clone();
    manual.timeout_ms = manual.timeout_ms.max(10_000);
    let sender = transport::Sender::new(&manual);
    let result = transport::flush(&manual, &sender);
    let (left, _) = transport::spool_stats(&config.dir);
    writeln!(
        out,
        "Sent {} spooled requests, {} refused by the server, {left} left.",
        result.sent, result.rejected
    )?;
    if let Some(e) = result.error {
        writeln!(out, "Stopped: {e}")?;
        transport::set_backoff(&config.dir);
        return Ok(1);
    }
    transport::clear_backoff(&config.dir);
    Ok(0)
}

// ---------------------------------------------------------------------------------------
// install and uninstall.

/// Reads the `install` / `uninstall` arguments. Returns the options and the dry-run flag.
fn parse_install_args(args: &[String], uninstall: bool) -> Result<(InstallOptions, bool), String> {
    let mut agent = None;
    let mut scope = Scope::User;
    let mut project_dir = None;
    let mut within = None;
    let mut home = None;
    let mut bin = None;
    let mut dry_run = false;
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
            "--dry-run" | "-n" => dry_run = true,
            "--scope" => {
                scope = match value()?.as_str() {
                    "user" => Scope::User,
                    "project" => Scope::Project,
                    other => return Err(format!("--scope must be user or project, not '{other}'")),
                }
            }
            "--project-dir" => project_dir = Some(PathBuf::from(value()?)),
            "--within" => within = Some(PathBuf::from(value()?)),
            "--home" => home = Some(PathBuf::from(value()?)),
            "--bin" => bin = Some(value()?),
            name if agent.is_none() && !name.starts_with('-') => {
                agent =
                    Some(Agent::from_arg(name).ok_or_else(|| {
                        format!("unknown agent '{name}' (agents: {})", agent_list())
                    })?);
            }
            other => return Err(format!("unexpected argument '{other}'")),
        }
    }
    let agent = agent.ok_or_else(|| format!("name the agent (agents: {})", agent_list()))?;

    let get = |n: &str| std::env::var(n).ok().filter(|v| !v.is_empty());
    // With --home everything is resolved under it, so a test never reaches a real config.
    let home_given = home.is_some();
    let home = home
        .or_else(|| config::home_dir(&get))
        .ok_or("cannot find the home folder; pass --home")?;
    let from_env = |name: &str| {
        if home_given {
            None
        } else {
            get(name).map(PathBuf::from)
        }
    };
    let bin = bin.unwrap_or_else(|| {
        std::env::current_exe().map_or_else(|_| "qulight".to_owned(), |p| p.display().to_string())
    });
    let opts = InstallOptions {
        agent,
        scope,
        home,
        project_dir: project_dir.unwrap_or_else(|| std::env::current_dir().unwrap_or_default()),
        codex_home: from_env("CODEX_HOME"),
        copilot_home: from_env("COPILOT_HOME"),
        config_home: from_env("XDG_CONFIG_HOME").filter(|p| p.is_absolute()),
        bin,
        uninstall,
        within,
    };
    Ok((opts, dry_run))
}

fn run_install(
    args: &[String],
    uninstall: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> io::Result<u8> {
    let (opts, dry_run) = match parse_install_args(args, uninstall) {
        Ok(parsed) => parsed,
        Err(message) => {
            writeln!(err, "error: {message}\n")?;
            err.write_all(help_text().as_bytes())?;
            return Ok(EXIT_USAGE);
        }
    };
    let agent = opts.agent;
    let plan = match install::plan(&opts) {
        Ok(plan) => plan,
        Err(e) => {
            writeln!(err, "error: {e}")?;
            return Ok(1);
        }
    };
    let verb = if uninstall { "uninstall" } else { "install" };
    if dry_run {
        writeln!(
            out,
            "qulight hook {verb} {agent}: dry run, nothing written."
        )?;
        out.write_all(install::render(&plan).as_bytes())?;
    } else {
        match install::apply(&plan) {
            Ok(lines) if lines.is_empty() => writeln!(out, "Nothing to change for {agent}.")?,
            Ok(lines) => {
                for line in lines {
                    writeln!(out, "{line}")?;
                }
            }
            Err(e) => {
                writeln!(err, "error: {e}")?;
                return Ok(1);
            }
        }
    }
    for note in &plan.notes {
        writeln!(out, "Note: {note}")?;
    }
    if !uninstall {
        let config = Config::load();
        for line in capture_notice(&config) {
            writeln!(out, "{line}")?;
        }
    }
    Ok(0)
}

/// What `install` tells the user about what the hook will send.
fn capture_notice(config: &Config) -> Vec<String> {
    let mut lines = Vec::new();
    let file = config.file.as_ref().map_or_else(
        || "hook.toml (see `qulight hook status`)".to_owned(),
        |p| p.display().to_string(),
    );
    if config.capture_content {
        lines.push(format!(
            "Content capture is ON: prompts, responses, tool input and output, error text and              file paths are sent to {}. To send only names, ids, timings and token counts, set              QULIGHT_HOOK_CAPTURE_CONTENT=false or capture_content = false in {file}.",
            transport::without_userinfo(&config.endpoint)
        ));
    } else {
        lines.push(
            "Content capture is off: only names, ids, timings and token counts are sent."
                .to_owned(),
        );
    }
    if let Some(why) = config.insecure_endpoint() {
        lines.push(format!("WARNING: {why}."));
    }
    lines
}
