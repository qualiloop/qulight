//! `qulight-demo`: a Qulight Observability server on this machine filled with made-up
//! data, so every view of the web UI has something in it. For development and screenshots
//! only: it is its own binary, never part of the `qulight` release binary or image.
//!
//! The data comes from the test corpus generator (`qulight-corpus`, volume mode, four of
//! its sources: OpenTelemetry `GenAI` 1.37 applications, Claude Code, Codex CLI and Gemini
//! CLI) with agents, tool calls, errors, tokens and cost, spread over the past days. It is
//! made at start and sent as OTLP/HTTP protobuf over loopback, the same path any exporter
//! takes (write-ahead log, normaliser, span store).
//!
//! By default it starts its own server in a separate folder (`<temp>/qulight-demo-<user>`)
//! marked with a file, never the folder of `qulight serve`, and seals the days before
//! today, as the server would do on its own an hour after midnight, so lists read them
//! from day digests. With `--target` it sends to a server that is already running on this
//! machine instead. Settings from the environment and the config file are not read.

use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use prost::Message as _;
use qulight_catalog::Catalog;
use qulight_corpus::emit::Payload;
use qulight_corpus::otlp::{
    ExportLogsServiceRequest, ExportMetricsServiceRequest, ExportTraceServiceRequest,
};
use qulight_corpus::sources::Source;
use qulight_corpus::volume::{self, VolumeOpts};
use qulight_corpus::workload::Workload;
use qulight_ingest::server::{self, CATALOG_FILE, DEFAULT_PROJECT, Running};
use qulight_ingest::{Config, StartError};
use qulight_store::Engine;

/// File that marks a folder as a demo folder; only such a folder is ever emptied.
pub const MARKER_FILE: &str = "QULIGHT-DEMO.txt";
/// Default folder name inside the system temp folder; the user name is added to it.
pub const DEFAULT_DIR_PREFIX: &str = "qulight-demo";
/// Default address. Not 4318, so the demo does not take data meant for a real server.
pub const DEFAULT_LISTEN: &str = "127.0.0.1:4320";
/// Default amount of data, in spans plus log records.
pub const DEFAULT_SPANS: u64 = 5_000;
/// Default length of the made-up text, in percent of typical sizes.
pub const DEFAULT_TEXT_SCALE: u64 = 25;
/// Default number of days the data covers, up to now (the API lists the last 7 by default).
pub const DEFAULT_DAYS: u64 = 6;

const EXIT_USAGE: u8 = 2;
const NS_PER_DAY: u64 = 86_400 * 1_000_000_000;
const NS_PER_MIN: u64 = 60 * 1_000_000_000;
/// Requests are batched up to about this size, as an OpenTelemetry batch exporter would.
const BATCH_BYTES: usize = 1 << 20;
/// Connections that send at once.
const SENDERS: usize = 4;
/// Fixed seed: every demo shows the same sessions, at times relative to now.
const SEED: u64 = 20_261_201;
/// The newest stretch of application data, made busier and from short sessions only, so
/// the first screen of the trace list shows many sessions and kinds of traces instead of
/// one long chat or one coding session. Coding sessions still run up to the end.
const RECENT_NS: u64 = 90 * NS_PER_MIN;
/// Share of coding sessions that send their content (prompts, tool input), in percent.
const CODING_CONTENT_PERCENT: u64 = 97;
/// Share of the data in that stretch, in percent.
const RECENT_PERCENT: u64 = 8;

/// Help for `qulight-demo`.
#[must_use]
pub fn help() -> String {
    format!(
        "Run a Qulight Observability server with made-up data, for development and screenshots.

Usage: qulight-demo [OPTIONS]

Makes about {DEFAULT_SPANS} spans and log records of synthetic LLM calls, agent runs and
coding-agent sessions (Claude Code, Codex CLI, Gemini CLI style) over the past {DEFAULT_DAYS}
days, sends them to the server over OTLP/HTTP like any exporter, and prints the web UI
address. Names, prompts, replies and ids are all generated; no model is called.

By default it starts its own server on this machine only, with no key. Its data goes to
its own folder, never to the folder 'qulight serve' uses, and is made again on each run.

Options:
  --keep           Reuse the data of the last demo instead of making it again
  --spans N        About how many spans and log records to make [default: {DEFAULT_SPANS}]
  --days N         Spread them over this many days up to now, 1 to 30 [default: {DEFAULT_DAYS}]
  --text-scale PCT Length of prompts and replies, in percent of typical sizes
                   [default: {DEFAULT_TEXT_SCALE}]
  --listen ADDR    Loopback address to listen on [default: {DEFAULT_LISTEN}, or a free
                   port when that one is taken]
  --data-dir DIR   Folder for the demo data [default: {DEFAULT_DIR_PREFIX}-<user> in the
                   system temp folder]. It must be missing, empty or an earlier demo folder.
  --target URL     Send the data to a server that is already running on this machine
                   (for example http://127.0.0.1:4318) instead of starting one, then exit.
                   The server must take data without a key (loopback, auth=auto).
  -h, --help       Print this help

Stop it with Ctrl-C. Delete the folder to remove the data.
"
    )
}

/// Where the data goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mode {
    /// Start a server of our own.
    Own {
        /// Data folder.
        data_dir: PathBuf,
        /// Listen address (loopback).
        listen: SocketAddr,
        /// Take a free port when `listen` is taken.
        port_fallback: bool,
        /// Reuse existing demo data.
        keep: bool,
    },
    /// Send to a running server at this loopback address.
    Target(SocketAddr),
}

/// Settings for one demo run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DemoOpts {
    /// Where the data goes.
    pub mode: Mode,
    /// Target spans plus log records.
    pub spans: u64,
    /// Days of data up to now.
    pub days: u64,
    /// Length of the made-up text, in percent of typical sizes.
    pub text_scale: u64,
}

impl Default for DemoOpts {
    fn default() -> Self {
        Self {
            mode: Mode::Own {
                data_dir: default_dir(),
                listen: SocketAddr::from(([127, 0, 0, 1], 4320)),
                port_fallback: true,
                keep: false,
            },
            spans: DEFAULT_SPANS,
            days: DEFAULT_DAYS,
            text_scale: DEFAULT_TEXT_SCALE,
        }
    }
}

/// `<temp>/qulight-demo-<user>`. The user name keeps users of a shared `/tmp` apart; on
/// Unix the demo also refuses a folder that another user owns or can write to.
#[must_use]
pub fn default_dir() -> PathBuf {
    std::env::temp_dir().join(format!("{DEFAULT_DIR_PREFIX}-{}", user_name()))
}

/// The user name from the environment, reduced to characters safe in a file name.
fn user_name() -> String {
    for var in ["USER", "LOGNAME", "USERNAME"] {
        let Ok(v) = std::env::var(var) else { continue };
        let name: String = v
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
            .take(32)
            .collect();
        if !name.is_empty() && name.chars().any(|c| c != '.') {
            return name;
        }
    }
    "user".to_owned()
}

/// Parses `--target`: `http://host:port`, `host:port`; the host must be this machine.
fn parse_target(v: &str) -> Result<SocketAddr, String> {
    let bad = || {
        format!("--target must be a server on this machine, like http://127.0.0.1:4318, not '{v}'")
    };
    let rest = v.strip_prefix("http://").unwrap_or(v);
    if rest.contains("://") {
        return Err(format!(
            "--target must be a plain http:// address on this machine, not '{v}'"
        ));
    }
    let hostport = rest.trim_end_matches('/');
    if hostport.contains('/') {
        return Err(bad());
    }
    let addrs: Vec<SocketAddr> = hostport.to_socket_addrs().map_err(|_| bad())?.collect();
    match addrs.first() {
        Some(a) if addrs.iter().all(|a| a.ip().is_loopback()) => Ok(*a),
        _ => Err(format!(
            "--target must be a loopback address (127.0.0.1, [::1] or localhost), not '{v}': the demo sends without a key"
        )),
    }
}

/// Parses the command line (without the program name).
///
/// # Errors
///
/// A message for the user.
pub fn parse_args(args: &[String]) -> Result<DemoOpts, String> {
    let mut o = DemoOpts::default();
    let mut data_dir = None;
    let mut listen = None;
    let mut keep = false;
    let mut target = None;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f, Some(v.to_owned())),
            _ => (arg.as_str(), None),
        };
        let mut value = || {
            inline
                .clone()
                .or_else(|| it.next().cloned())
                .ok_or_else(|| format!("{flag} needs a value"))
        };
        match flag {
            "--keep" if inline.is_none() => keep = true,
            "--spans" => {
                let v = value()?;
                o.spans = v
                    .replace('_', "")
                    .parse()
                    .ok()
                    .filter(|n| (1..=10_000_000).contains(n))
                    .ok_or_else(|| {
                        format!("--spans must be a whole number from 1 to 10000000, not '{v}'")
                    })?;
            }
            "--days" => {
                let v = value()?;
                o.days = v
                    .parse()
                    .ok()
                    .filter(|n| (1..=30).contains(n))
                    .ok_or_else(|| {
                        format!("--days must be a whole number from 1 to 30, not '{v}'")
                    })?;
            }
            "--text-scale" => {
                let v = value()?;
                o.text_scale = v
                    .parse()
                    .ok()
                    .filter(|n| (1..=100).contains(n))
                    .ok_or_else(|| {
                        format!("--text-scale must be a whole number from 1 to 100, not '{v}'")
                    })?;
            }
            "--listen" => {
                let v = value()?;
                let addr: SocketAddr = v.parse().map_err(|_| {
                    format!("--listen must be an address like 127.0.0.1:4320, not '{v}'")
                })?;
                if !addr.ip().is_loopback() {
                    return Err(format!(
                        "--listen must be a loopback address (127.0.0.1 or [::1]), not '{v}': the demo takes data without a key"
                    ));
                }
                listen = Some(addr);
            }
            "--data-dir" => data_dir = Some(PathBuf::from(value()?)),
            "--target" => target = Some(parse_target(&value()?)?),
            _ => return Err(format!("unexpected argument '{arg}'")),
        }
    }
    if let Some(addr) = target {
        if keep || listen.is_some() || data_dir.is_some() {
            return Err(
                "--target sends to a running server; --keep, --listen and --data-dir do not apply"
                    .to_owned(),
            );
        }
        o.mode = Mode::Target(addr);
    } else if let Mode::Own {
        data_dir: d,
        listen: l,
        port_fallback,
        keep: k,
    } = &mut o.mode
    {
        if let Some(dir) = data_dir {
            *d = dir;
        }
        if let Some(addr) = listen {
            *l = addr;
            *port_fallback = false;
        }
        *k = keep;
    }
    Ok(o)
}

/// What [`prepare_dir`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DirState {
    /// Empty or new: make data.
    Fresh,
    /// An earlier demo's data, kept.
    Kept,
}

/// Makes sure `dir` is a demo folder: creates it, or empties an earlier demo folder (unless
/// `keep`), and refuses any other folder that has files in it. On Unix it also refuses a
/// folder (or a link in its place) that belongs to another user or that others can write
/// to, so on a shared `/tmp` nobody can hand the demo a folder of theirs.
fn prepare_dir(dir: &Path, keep: bool) -> Result<DirState, String> {
    let marker = dir.join(MARKER_FILE);
    let shown = dir.display();
    if fs::symlink_metadata(dir).is_ok() {
        check_owner(dir)?;
    }
    if marker.is_file() {
        if keep {
            return Ok(DirState::Kept);
        }
        fs::remove_dir_all(dir)
            .map_err(|e| format!("cannot delete the old demo data in {shown}: {e}"))?;
    } else if dir.exists() {
        let mut entries =
            fs::read_dir(dir).map_err(|e| format!("cannot read the folder {shown}: {e}"))?;
        if entries.next().is_some() {
            return Err(format!(
                "{shown} has files in it and is not a demo folder ({MARKER_FILE} is missing); pick an empty or new folder with --data-dir"
            ));
        }
    }
    qulight_wal::create_private_dir_all(dir)
        .map_err(|e| format!("cannot create the folder {shown}: {e}"))?;
    // Created by someone else between the check and here: check again before writing.
    check_owner(dir)?;
    fs::write(
        &marker,
        "This folder holds made-up data from `qulight-demo`. It is safe to delete.\n\
         `qulight-demo` empties it on each run unless it is given --keep.\n",
    )
    .map_err(|e| format!("cannot write {}: {e}", marker.display()))?;
    Ok(DirState::Fresh)
}

/// Refuses a link, a folder of another user, or a folder that group or others can write to.
#[cfg(unix)]
fn check_owner(dir: &Path) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt as _;
    let shown = dir.display();
    let meta =
        fs::symlink_metadata(dir).map_err(|e| format!("cannot read the folder {shown}: {e}"))?;
    if !meta.is_dir() {
        return Err(format!(
            "{shown} is not a folder (or is a link); pick another folder with --data-dir"
        ));
    }
    let me = current_uid(dir)?;
    if meta.uid() != me {
        return Err(format!(
            "{shown} belongs to another user; pick another folder with --data-dir"
        ));
    }
    if meta.mode() & 0o022 != 0 {
        return Err(format!(
            "{shown} can be written by other users; make it private (chmod 700) or pick another folder with --data-dir"
        ));
    }
    Ok(())
}

#[cfg(not(unix))]
#[allow(
    clippy::unnecessary_wraps,
    reason = "same signature as the Unix version; Windows temp folders are per user"
)]
fn check_owner(_dir: &Path) -> Result<(), String> {
    Ok(())
}

/// This process's user id, read from a file it creates in the temp folder (no libc needed).
#[cfg(unix)]
fn current_uid(dir: &Path) -> Result<u32, String> {
    use std::os::unix::fs::MetadataExt as _;
    let probe = std::env::temp_dir().join(format!(
        ".qulight-demo-probe-{}-{}",
        std::process::id(),
        now_ns()
    ));
    let made = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
        .and_then(|f| f.metadata());
    let _ = fs::remove_file(&probe);
    made.map(|m| m.uid())
        .map_err(|e| format!("cannot check who owns {}: {e}", dir.display()))
}

/// What a fill sent.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Filled {
    /// Sessions generated.
    pub sessions: u64,
    /// Spans sent.
    pub spans: u64,
    /// Log records sent.
    pub log_records: u64,
    /// Metric data points sent.
    pub metric_points: u64,
    /// OTLP requests sent.
    pub requests: u64,
    /// Request bytes sent (protobuf, uncompressed).
    pub bytes: u64,
    /// Time spent generating and sending, ms.
    pub send_ms: u64,
    /// Time spent writing the store's buffer to disk after sending, ms.
    pub flush_ms: u64,
    /// First UTC day (days since 1970-01-01) of the data.
    pub first_day: u32,
}

/// A started demo server, not filled yet.
#[derive(Debug)]
pub struct Demo {
    /// The server.
    pub running: Running,
    /// Its data folder.
    pub data_dir: PathBuf,
    /// Whether the data of an earlier demo was kept (nothing to make).
    pub kept: bool,
    project: i64,
}

impl Demo {
    /// A job that makes the data and sends it to this server, then writes the store's
    /// buffer to disk, so the first queries do not wait for that flush. Run it on a
    /// blocking thread. `stop` ends it early (Ctrl-C).
    pub fn fill_job(
        &self,
        o: &DemoOpts,
        stop: Arc<AtomicBool>,
    ) -> impl FnOnce() -> Result<Filled, String> + Send + 'static {
        let store = Arc::clone(self.running.store());
        let addr = self.running.http_addr();
        let o = o.clone();
        move || {
            let addr = addr.ok_or_else(|| "the server has no HTTP listener".to_owned())?;
            let mut f = fill(addr, &o, &stop)?;
            let flushing = Instant::now();
            store.flush().map_err(|e| e.to_string())?;
            f.flush_ms = u64::try_from(flushing.elapsed().as_millis()).unwrap_or(u64::MAX);
            Ok(f)
        }
    }

    /// A job that seals the days from `first_day` to yesterday now, instead of an hour
    /// after midnight, so lists read them from day digests as on a server that has run for
    /// a while. Run it on its own thread: it takes seconds per day (zstd at a high level),
    /// and lists answer the same before and after. It stops between days once `stop` is
    /// set, and returns the days sealed and the time taken, or the first seal that failed
    /// (that day stays readable from its part files).
    pub fn seal_job(
        &self,
        first_day: u32,
        stop: Arc<AtomicBool>,
    ) -> impl FnOnce() -> Result<(u64, Duration), String> + Send + 'static {
        let store = Arc::clone(self.running.store());
        let project = self.project;
        move || {
            let started = Instant::now();
            seal_days(&store, project, first_day, &stop).map(|n| (n, started.elapsed()))
        }
    }
}

fn seal_days(store: &Engine, project: i64, first: u32, stop: &AtomicBool) -> Result<u64, String> {
    let today = u32::try_from(now_ns() / NS_PER_DAY).unwrap_or(u32::MAX);
    store.flush().map_err(|e| e.to_string())?;
    let mut sealed = 0;
    for day in first..today {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        if store.seal(project, day).map_err(|e| e.to_string())? {
            sealed += 1;
        }
    }
    Ok(sealed)
}

/// Prepares the folder and starts a server of our own on it (fast: no data yet).
///
/// # Errors
///
/// A message for the user: a bad folder or a server that cannot start. Also when `o`
/// targets a running server.
pub async fn start(o: &DemoOpts) -> Result<Demo, String> {
    let Mode::Own {
        data_dir,
        listen,
        port_fallback,
        keep,
    } = &o.mode
    else {
        return Err("--target needs no server of our own".to_owned());
    };
    let state = prepare_dir(data_dir, *keep)?;
    let config = |listen: SocketAddr| Config {
        data_dir: data_dir.clone(),
        http_listen: Some(listen),
        grpc_listen: None,
        ..Config::default()
    };
    let running = match server::start(config(*listen)).await {
        Err(StartError::Bind(_, e)) if *port_fallback && e.kind() == io::ErrorKind::AddrInUse => {
            let mut any = *listen;
            any.set_port(0);
            server::start(config(any)).await
        }
        other => other,
    }
    .map_err(|e| e.to_string())?;
    let project = match Catalog::open(&data_dir.join(CATALOG_FILE))
        .and_then(|c| c.ensure_project(DEFAULT_PROJECT))
    {
        Ok(p) => p.id,
        Err(e) => {
            running.shutdown().await;
            return Err(e.to_string());
        }
    };
    Ok(Demo {
        running,
        data_dir: data_dir.clone(),
        kept: state == DirState::Kept,
        project,
    })
}

fn now_ns() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
}

/// Generates the data and sends it to `addr`.
///
/// Half the spans come from applications (OpenTelemetry `GenAI`: chat, tool loops, agents,
/// streaming, errors) and half from coding agents (Claude Code, Codex CLI, Gemini CLI).
/// With the corpus weights alone, coding sessions (long, many log records) would fill
/// nearly all of it. The last 90 minutes of application data are a busier mix of short
/// sessions, so the newest rows are not all one long chat. Gemini calls use models from the
/// bundled price table, so they show a cost.
///
/// # Errors
///
/// A message for the user: the server refused or could not be reached, or `stop` was set.
pub fn fill(addr: SocketAddr, o: &DemoOpts, stop: &AtomicBool) -> Result<Filled, String> {
    let started = Instant::now();
    // End half an hour ago so the last sessions (minutes long) do not reach into the future.
    let end = now_ns().saturating_sub(30 * NS_PER_MIN);
    let recent_target = o.spans * RECENT_PERCENT / 100;
    let rest = o.spans - recent_target;
    let mut opts = VolumeOpts::new(SEED, rest.div_ceil(2), PathBuf::new());
    opts.days = o.days;
    opts.start_ns = end.saturating_sub(o.days * NS_PER_DAY);
    // The older application part stops where the recent one starts.
    opts.period_ns = Some((o.days * NS_PER_DAY).saturating_sub(RECENT_NS).max(1));
    opts.text_scale = o.text_scale;
    opts.content_percent = 90;
    opts.newer_gemini = true;
    let apps = VolumeOpts {
        sources: Some(vec![Source::OtelGenAi137]),
        ..opts.clone()
    };
    // Coding sessions run up to the end, among the recent short sessions.
    let coding = VolumeOpts {
        seed: SEED + 1,
        target: rest / 2,
        period_ns: None,
        // Few and long: with a tenth of them sent without content, whole screens would show
        // Codex's "[REDACTED]" instead of prompts. Some still do, as in real data.
        content_percent: CODING_CONTENT_PERCENT,
        sources: Some(vec![Source::ClaudeCode, Source::Codex, Source::GeminiCli]),
        ..opts.clone()
    };
    let recent = VolumeOpts {
        seed: SEED + 2,
        target: recent_target,
        start_ns: end.saturating_sub(RECENT_NS),
        period_ns: Some(RECENT_NS),
        sources: Some(vec![Source::OtelGenAi137]),
        workloads: Some(
            Workload::ALL
                .into_iter()
                .filter(|w| !matches!(w, Workload::LongChat | Workload::LargeBody))
                .collect(),
        ),
        ..opts.clone()
    };

    let (tx, rx) = sync_channel::<(&'static str, Vec<u8>)>(SENDERS * 2);
    let rx = Arc::new(Mutex::new(rx));
    let failed: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let senders: Vec<_> = (0..SENDERS)
        .map(|_| {
            let rx = Arc::clone(&rx);
            let failed = Arc::clone(&failed);
            std::thread::spawn(move || send_loop(addr, &rx, &failed))
        })
        .collect();

    let mut batch = Batcher::new(tx, Arc::clone(&failed));
    let mut totals = Filled::default();
    let mut result = Ok(());
    for part in [&apps, &coding, &recent] {
        if part.target == 0 {
            continue;
        }
        let generated = volume::stream_small(
            part,
            &mut |p| {
                if stop.load(Ordering::SeqCst) {
                    return Err(io::Error::other("stopped"));
                }
                batch.add(p)
            },
            &mut |_| {},
        );
        match generated {
            Ok(m) => {
                let num = |k: &str| m["totals"][k].as_u64().unwrap_or(0);
                totals.sessions += num("sessions");
                totals.spans += num("spans");
                totals.log_records += num("log_records");
                totals.metric_points += num("metric_points");
            }
            Err(e) => {
                result = Err(e);
                break;
            }
        }
    }
    let result = result.and_then(|()| batch.finish());
    totals.requests = batch.requests;
    totals.bytes = batch.bytes;
    drop(batch);
    for s in senders {
        let _ = s.join();
    }
    if let Some(e) = failed.lock().unwrap_or_else(PoisonError::into_inner).take() {
        return Err(e);
    }
    result.map_err(|e| format!("making the demo data failed: {e}"))?;
    totals.send_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    totals.first_day = u32::try_from(opts.start_ns / NS_PER_DAY).unwrap_or(u32::MAX);
    Ok(totals)
}

/// Joins the generator's small requests into batches of about [`BATCH_BYTES`] per signal.
struct Batcher {
    tx: SyncSender<(&'static str, Vec<u8>)>,
    failed: Arc<Mutex<Option<String>>>,
    traces: ExportTraceServiceRequest,
    logs: ExportLogsServiceRequest,
    metrics: ExportMetricsServiceRequest,
    sizes: [usize; 3],
    requests: u64,
    bytes: u64,
}

impl Batcher {
    fn new(tx: SyncSender<(&'static str, Vec<u8>)>, failed: Arc<Mutex<Option<String>>>) -> Self {
        Self {
            tx,
            failed,
            traces: ExportTraceServiceRequest::default(),
            logs: ExportLogsServiceRequest::default(),
            metrics: ExportMetricsServiceRequest::default(),
            sizes: [0; 3],
            requests: 0,
            bytes: 0,
        }
    }

    fn add(&mut self, p: &Payload) -> io::Result<()> {
        let i = match p {
            Payload::Traces(r) => {
                self.traces
                    .resource_spans
                    .extend(r.resource_spans.iter().cloned());
                self.sizes[0] += r.encoded_len();
                0
            }
            Payload::Logs(r) => {
                self.logs
                    .resource_logs
                    .extend(r.resource_logs.iter().cloned());
                self.sizes[1] += r.encoded_len();
                1
            }
            Payload::Metrics(r) => {
                self.metrics
                    .resource_metrics
                    .extend(r.resource_metrics.iter().cloned());
                self.sizes[2] += r.encoded_len();
                2
            }
            _ => return Ok(()),
        };
        if self.sizes[i] >= BATCH_BYTES {
            self.send(i)?;
        }
        Ok(())
    }

    fn send(&mut self, i: usize) -> io::Result<()> {
        if self.sizes[i] == 0 {
            return Ok(());
        }
        self.sizes[i] = 0;
        let (path, body) = match i {
            0 => (
                "/v1/traces",
                std::mem::take(&mut self.traces).encode_to_vec(),
            ),
            1 => ("/v1/logs", std::mem::take(&mut self.logs).encode_to_vec()),
            _ => (
                "/v1/metrics",
                std::mem::take(&mut self.metrics).encode_to_vec(),
            ),
        };
        self.requests += 1;
        self.bytes += body.len() as u64;
        self.tx.send((path, body)).map_err(|_| {
            let e = self.failed.lock().unwrap_or_else(PoisonError::into_inner);
            io::Error::other(
                e.clone()
                    .unwrap_or_else(|| "the senders stopped".to_owned()),
            )
        })
    }

    fn finish(&mut self) -> io::Result<()> {
        // Traces first, so the logs of a coding-agent turn find their spans.
        for i in 0..3 {
            self.send(i)?;
        }
        Ok(())
    }
}

fn send_loop(
    addr: SocketAddr,
    rx: &Mutex<Receiver<(&'static str, Vec<u8>)>>,
    failed: &Mutex<Option<String>>,
) {
    let mut conn = Conn { addr, stream: None };
    loop {
        let next = rx.lock().unwrap_or_else(PoisonError::into_inner).recv();
        let Ok((path, body)) = next else { return };
        if let Err(e) = conn.post(path, &body) {
            let mut f = failed.lock().unwrap_or_else(PoisonError::into_inner);
            f.get_or_insert(format!("sending the demo data failed: {e}"));
            return;
        }
    }
}

/// A plain HTTP/1.1 client for loopback: one keep-alive connection, reopened when the
/// server closes it.
struct Conn {
    addr: SocketAddr,
    stream: Option<BufReader<TcpStream>>,
}

impl Conn {
    /// Posts a protobuf body; retries while the server asks to wait (429, 503).
    fn post(&mut self, path: &str, body: &[u8]) -> Result<(), String> {
        let deadline = Instant::now() + Duration::from_secs(120);
        let mut io_errors = 0;
        loop {
            match self.try_post(path, body) {
                Ok(200) => return Ok(()),
                Ok(429 | 503) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(100));
                }
                Ok(code @ (401 | 403)) => {
                    return Err(format!(
                        "POST {path} answered {code}: the server wants an API key; the demo only sends to a server that takes data without one (loopback, auth=auto)"
                    ));
                }
                Ok(code) => return Err(format!("POST {path} answered {code}")),
                Err(e) => {
                    self.stream = None;
                    io_errors += 1;
                    if io_errors > 3 {
                        return Err(format!("POST {path}: {e}"));
                    }
                }
            }
        }
    }

    fn try_post(&mut self, path: &str, body: &[u8]) -> io::Result<u16> {
        if self.stream.is_none() {
            let s = TcpStream::connect_timeout(&self.addr, Duration::from_secs(5))?;
            s.set_nodelay(true)?;
            s.set_read_timeout(Some(Duration::from_secs(60)))?;
            self.stream = Some(BufReader::new(s));
        }
        let Some(r) = self.stream.as_mut() else {
            return Err(io::Error::other("not connected"));
        };
        let head = format!(
            "POST {path} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/x-protobuf\r\nContent-Length: {}\r\nUser-Agent: qulight-demo\r\n\r\n",
            self.addr,
            body.len()
        );
        let w = r.get_mut();
        w.write_all(head.as_bytes())?;
        w.write_all(body)?;
        let mut line = String::new();
        r.read_line(&mut line)?;
        let code = line
            .split(' ')
            .nth(1)
            .and_then(|c| c.parse::<u16>().ok())
            .ok_or_else(|| io::Error::other(format!("bad status line '{}'", line.trim())))?;
        let mut len = 0u64;
        let mut close = false;
        loop {
            line.clear();
            if r.read_line(&mut line)? == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            let l = line.trim_end();
            if l.is_empty() {
                break;
            }
            if let Some((k, v)) = l.split_once(':') {
                let v = v.trim();
                if k.eq_ignore_ascii_case("content-length") {
                    len = v.parse().unwrap_or(0);
                } else if k.eq_ignore_ascii_case("connection") && v.eq_ignore_ascii_case("close") {
                    close = true;
                }
            }
        }
        io::copy(&mut r.by_ref().take(len), &mut io::sink())?;
        if close {
            self.stream = None;
        }
        Ok(code)
    }
}

/// One log line on standard error. Takes the lock for this line only, so lines from the
/// server's threads never wait on it.
fn log(err: &mut impl Write, level: &str, args: std::fmt::Arguments<'_>) {
    let _ = writeln!(err, "qulight-demo {level}: {args}");
}

fn usage(err: &mut impl Write, message: &str) -> ExitCode {
    let _ = writeln!(
        err,
        "error: {message}\n\nRun 'qulight-demo --help' for usage."
    );
    ExitCode::from(EXIT_USAGE)
}

/// Resolves on Ctrl-C (or SIGTERM on Unix), or when standard input closes if
/// `QULIGHT_EXIT_ON_STDIN_EOF` is set (a test harness that dies takes the demo with it).
async fn wait_for_stop() -> &'static str {
    let parent_gone = async {
        if std::env::var_os("QULIGHT_EXIT_ON_STDIN_EOF").is_none() {
            return std::future::pending().await;
        }
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        std::thread::spawn(move || {
            let mut sink = [0u8; 256];
            let mut stdin = io::stdin().lock();
            while matches!(stdin.read(&mut sink), Ok(n) if n > 0) {}
            let _ = tx.send(());
        });
        let _ = rx.await;
    };
    let signal = async {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            if let Ok(mut term) = signal(SignalKind::terminate()) {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
                return;
            }
        }
        let _ = tokio::signal::ctrl_c().await;
    };
    tokio::select! {
        () = parent_gone => "standard input closed",
        () = signal => "stop signal",
    }
}

/// `qulight-demo [OPTIONS]`. Runs until Ctrl-C (exits after sending with `--target`).
///
/// Pass unlocked `io::stdout()` and `io::stderr()` (or buffers): the server logs from
/// other threads, which would wait forever on a standard error lock held here.
pub fn run(args: &[String], out: &mut impl Write, err: &mut impl Write) -> ExitCode {
    if args.iter().any(|a| a == "-h" || a == "--help") {
        let _ = out.write_all(help().as_bytes());
        return ExitCode::SUCCESS;
    }
    let opts = match parse_args(args) {
        Ok(o) => o,
        Err(e) => return usage(err, &e),
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            log(
                err,
                "error",
                format_args!("cannot start the async runtime: {e}"),
            );
            return ExitCode::FAILURE;
        }
    };
    runtime.block_on(async {
        let result = match &opts.mode {
            Mode::Own { .. } => run_own(&opts, out, err).await,
            Mode::Target(addr) => run_target(*addr, &opts, out, err).await,
        };
        match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                log(err, "error", format_args!("{e}"));
                ExitCode::FAILURE
            }
        }
    })
}

fn say_making(out: &mut impl Write, o: &DemoOpts) {
    let _ = writeln!(
        out,
        "Making about {} spans and log records of made-up data over {}...",
        o.spans,
        days(o.days)
    );
    let _ = out.flush();
}

fn days(n: u64) -> String {
    if n == 1 {
        "1 day".to_owned()
    } else {
        format!("{n} days")
    }
}

fn data_line(f: &Filled, n_days: u64) -> String {
    format!(
        "{} sessions, {} spans, {} log records, {} metric points over {} (made up)",
        f.sessions,
        f.spans,
        f.log_records,
        f.metric_points,
        days(n_days)
    )
}

/// Fills a running server at `addr` and exits.
async fn run_target(
    addr: SocketAddr,
    o: &DemoOpts,
    out: &mut impl Write,
    err: &mut impl Write,
) -> Result<(), String> {
    let started = Instant::now();
    say_making(out, o);
    let stop = Arc::new(AtomicBool::new(false));
    let job = {
        let (o, stop) = (o.clone(), Arc::clone(&stop));
        tokio::task::spawn_blocking(move || fill(addr, &o, &stop))
    };
    tokio::pin!(job);
    let filled = tokio::select! {
        r = &mut job => r.map_err(|e| e.to_string())??,
        why = wait_for_stop() => {
            log(err, "info", format_args!("{why}: stopping"));
            stop.store(true, Ordering::SeqCst);
            let _ = job.await;
            let _ = writeln!(out, "Stopped. Part of the data was sent.");
            return Ok(());
        }
    };
    let _ = write!(
        out,
        "\nSent to the server at {addr} ({:.1} s).\n\n  \
         Web UI:  http://{addr}/\n  \
         Data:    {}\n\n",
        started.elapsed().as_secs_f64(),
        data_line(&filled, o.days)
    );
    let _ = out.flush();
    Ok(())
}

/// Starts a server of our own, fills it, seals past days in the background, and runs
/// until stopped. A stop at any point shuts the server down cleanly.
async fn run_own(o: &DemoOpts, out: &mut impl Write, err: &mut impl Write) -> Result<(), String> {
    let started = Instant::now();
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = wait_for_stop();
    tokio::pin!(stopped);

    let demo = start(o).await?;
    let mut filled = None;
    if !demo.kept {
        say_making(out, o);
        let job = tokio::task::spawn_blocking(demo.fill_job(o, Arc::clone(&stop)));
        tokio::pin!(job);
        let result = tokio::select! {
            r = &mut job => r.map_err(|e| e.to_string()).and_then(|r| r),
            why = &mut stopped => {
                log(err, "info", format_args!("{why}: stopping"));
                stop.store(true, Ordering::SeqCst);
                // The generator stops at its next request; then the server shuts down.
                let _ = job.await;
                demo.running.shutdown().await;
                let _ = writeln!(out, "Stopped.");
                return Ok(());
            }
        };
        match result {
            Ok(f) => filled = Some(f),
            Err(e) => {
                demo.running.shutdown().await;
                return Err(e);
            }
        }
    }
    let addr = demo
        .running
        .http_addr()
        .map_or_else(String::new, |a| a.to_string());
    let data = filled.as_ref().map_or_else(
        || "kept from the last demo".to_owned(),
        |f| data_line(f, o.days),
    );
    let _ = write!(
        out,
        "\nQulight Observability demo is ready ({:.1} s).\n\n  \
         Web UI:  http://{addr}/\n  \
         Data:    {data}\n  \
         Folder:  {}\n           \
         (made again on the next run; add --keep to reuse it)\n  \
         Stop:    Ctrl-C\n\n",
        started.elapsed().as_secs_f64(),
        demo.data_dir.display()
    );
    let _ = out.flush();

    let mut sealing = None;
    if let Some(f) = &filled {
        log(
            err,
            "info",
            format_args!(
                "{} requests, {} bytes sent in {} ms, stored in {} ms more",
                f.requests, f.bytes, f.send_ms, f.flush_ms
            ),
        );
        sealing = Some(tokio::task::spawn_blocking(
            demo.seal_job(f.first_day, Arc::clone(&stop)),
        ));
    }
    let mut sealed = sealing.is_none();
    let seal = async move {
        match sealing {
            Some(job) => job.await,
            None => std::future::pending().await,
        }
    };
    tokio::pin!(seal);
    loop {
        tokio::select! {
            why = &mut stopped => {
                log(err, "info", format_args!("{why}: stopping"));
                break;
            }
            done = &mut seal, if !sealed => {
                sealed = true;
                match done.map_err(|e| e.to_string()).and_then(|r| r) {
                    Ok((n, t)) => log(err, "info", format_args!(
                        "sealed {n} past days in {} ms",
                        t.as_millis()
                    )),
                    Err(e) => log(err, "warn", format_args!("sealing a past day failed: {e}")),
                }
            }
        }
    }
    stop.store(true, Ordering::SeqCst);
    // Sealing stops between days; let the day in progress finish before shutting down.
    if !sealed {
        let _ = seal.await;
    }
    demo.running.shutdown().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic, reason = "test code fails loudly")]
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn parses_flags() {
        let o = parse_args(&args(&[])).unwrap();
        assert_eq!(o, DemoOpts::default());
        let Mode::Own { data_dir, .. } = &o.mode else {
            panic!("{o:?}")
        };
        let name = data_dir.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with("qulight-demo-"), "{name}");
        let o = parse_args(&args(&[
            "--keep",
            "--spans=5_000",
            "--days",
            "3",
            "--listen",
            "[::1]:9000",
            "--data-dir",
            "x",
        ]))
        .unwrap();
        assert_eq!((o.spans, o.days), (5_000, 3));
        assert_eq!(
            o.mode,
            Mode::Own {
                data_dir: PathBuf::from("x"),
                listen: "[::1]:9000".parse().unwrap(),
                port_fallback: false,
                keep: true,
            }
        );
        for t in [
            "http://127.0.0.1:4318",
            "127.0.0.1:4318/",
            "http://[::1]:4318",
        ] {
            let o = parse_args(&args(&["--target", t])).unwrap();
            assert!(
                matches!(o.mode, Mode::Target(a) if a.ip().is_loopback()),
                "{t}"
            );
        }
    }

    #[test]
    fn rejects_bad_flags() {
        for bad in [
            &["--listen", "0.0.0.0:4320"][..],
            &["--listen", "192.168.1.2:4320"],
            &["--spans", "0"],
            &["--days", "31"],
            &["--days"],
            &["--keep=yes"],
            &["serve"],
            &["--target", "http://192.168.1.2:4318"],
            &["--target", "https://127.0.0.1:4318"],
            &["--target", "http://127.0.0.1:4318/v1/traces"],
            &["--target", "127.0.0.1:4318", "--keep"],
            &["--target", "127.0.0.1:4318", "--data-dir", "x"],
        ] {
            assert!(parse_args(&args(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn user_name_is_safe_in_a_file_name() {
        let n = user_name();
        assert_ne!(n, "");
        assert!(
            n.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        );
    }

    /// Creates a folder only its owner can write to, whatever the umask (a group-writable
    /// folder is refused on Unix).
    fn private_dir(dir: &Path) {
        qulight_wal::create_private_dir_all(dir).unwrap();
    }

    #[test]
    fn only_demo_folders_are_emptied() {
        let tmp = tempfile::tempdir().unwrap();
        // A folder with other files is refused and left alone.
        let real = tmp.path().join("real");
        private_dir(&real);
        fs::write(real.join("catalog.db"), b"x").unwrap();
        assert!(
            prepare_dir(&real, false)
                .unwrap_err()
                .contains("not a demo folder")
        );
        assert!(real.join("catalog.db").exists());
        // A new folder becomes a demo folder.
        let demo = tmp.path().join("demo");
        assert_eq!(prepare_dir(&demo, false).unwrap(), DirState::Fresh);
        assert!(demo.join(MARKER_FILE).is_file());
        fs::write(demo.join("old"), b"x").unwrap();
        // Kept with --keep, emptied without.
        assert_eq!(prepare_dir(&demo, true).unwrap(), DirState::Kept);
        assert!(demo.join("old").exists());
        assert_eq!(prepare_dir(&demo, false).unwrap(), DirState::Fresh);
        assert!(!demo.join("old").exists());
        assert!(demo.join(MARKER_FILE).is_file());
        // An empty folder is fine.
        let empty = tmp.path().join("empty");
        private_dir(&empty);
        assert_eq!(prepare_dir(&empty, true).unwrap(), DirState::Fresh);
    }

    #[cfg(unix)]
    #[test]
    fn refuses_folders_others_can_write_or_links() {
        use std::os::unix::fs::PermissionsExt as _;
        let tmp = tempfile::tempdir().unwrap();
        let open = tmp.path().join("open");
        fs::create_dir_all(&open).unwrap();
        fs::set_permissions(&open, fs::Permissions::from_mode(0o777)).unwrap();
        fs::write(open.join(MARKER_FILE), b"x").unwrap();
        fs::write(open.join("theirs"), b"x").unwrap();
        let e = prepare_dir(&open, false).unwrap_err();
        assert!(e.contains("written by other users"), "{e}");
        assert!(open.join("theirs").exists());
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&open, &link).unwrap();
        let e = prepare_dir(&link, false).unwrap_err();
        assert!(e.contains("is a link"), "{e}");
        assert!(open.join("theirs").exists());
        // A new folder is made private.
        let new = tmp.path().join("new");
        prepare_dir(&new, false).unwrap();
        let mode = fs::metadata(&new).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0, "{mode:o}");
    }
}
