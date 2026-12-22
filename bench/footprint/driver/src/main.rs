//! `plbench`: the footprint benchmark driver for Qulight Observability.
//!
//! Every command prints one JSON object on stdout (the measurement) and progress on stderr.
//! Plain HTTP/1.1 over std sockets, so the driver adds no runtime to what it measures.
//! Linux only for the memory readings (`/proc`).
//!
//! Commands:
//!
//! - `send`: send OTLP protobuf requests, from corpus files or generated on the fly, at a
//!   fixed rate or as fast as the server takes them, and sample the server's memory.
//! - `ids`: generate the requests `send` would send and count spans, distinct span ids and
//!   repeated ones, without a server.
//! - `queries`: run a mix of read queries for a while and report latencies.
//! - `export`: time readable session exports (Markdown) and JSON session views.
//! - `lists`: time each list and usage query on its own, several runs each, with the
//!   server's peak memory per query.
//! - `coldstart`: start the binary many times and time until `/health` answers.
//! - `restart`: start the binary on an existing data folder (write-ahead log replay) and
//!   run queries at once, sampling memory.
//! - `idle`: sample a running server's memory for a while.
//! - `wait-sealed`: wait until every past day in `/v1/storage` is sealed.
//! - `disk`: bytes used under a folder, per top-level entry.
//! - `count`: spans stored, from `/api/v1/usage`.
//! - `merge`: wrap JSON lines with a description of the machine into one JSON document.

#![allow(
    clippy::cast_precision_loss,
    reason = "counts and sizes far below 2^52"
)]

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use prost::Message as _;
use qulight_corpus::emit::Payload;
use qulight_corpus::volume::{self, VolumeOpts};
use serde_json::{Value as J, json};

type Res<T> = Result<T, String>;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(cmd) = args.first().cloned() else {
        eprintln!(
            "usage: plbench <send|ids|queries|export|lists|coldstart|restart|idle|wait-sealed|disk|count|merge> [options]"
        );
        std::process::exit(2);
    };
    let mut a = Args(args[1..].to_vec());
    let r = match cmd.as_str() {
        "send" => send(&mut a),
        "ids" => ids(&mut a),
        "queries" => queries_cmd(&mut a),
        "export" => export_cmd(&mut a),
        "lists" => lists_cmd(&mut a),
        "coldstart" => coldstart(&mut a),
        "restart" => restart(&mut a),
        "idle" => idle(&mut a),
        "wait-sealed" => wait_sealed(&mut a),
        "disk" => disk(&mut a),
        "count" => count(&mut a),
        "merge" => merge(&mut a),
        other => Err(format!("unknown command {other}")),
    };
    match r {
        Ok(v) => println!("{v}"),
        Err(e) => {
            eprintln!("plbench {cmd}: {e}");
            std::process::exit(1);
        }
    }
}

// ---- Arguments ------------------------------------------------------------------------

struct Args(Vec<String>);

impl Args {
    fn take(&mut self, flag: &str) -> Option<String> {
        let i = self.0.iter().position(|a| a == flag)?;
        if i + 1 >= self.0.len() {
            return None;
        }
        let v = self.0.remove(i + 1);
        self.0.remove(i);
        Some(v)
    }
    fn num(&mut self, flag: &str, default: f64) -> Res<f64> {
        self.take(flag).map_or(Ok(default), |v| {
            v.replace('_', "")
                .parse()
                .map_err(|_| format!("{flag}: bad number {v}"))
        })
    }
    fn req(&mut self, flag: &str) -> Res<String> {
        self.take(flag).ok_or_else(|| format!("{flag} is required"))
    }
    /// Everything after `--` (a command line to run).
    fn rest(&mut self) -> Vec<String> {
        match self.0.iter().position(|a| a == "--") {
            Some(i) => {
                let r = self.0.split_off(i + 1);
                self.0.pop();
                r
            }
            None => Vec::new(),
        }
    }
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn pct(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let i = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    (sorted[i.min(sorted.len() - 1)] * 100.0).round() / 100.0
}

fn lat_json(mut v: Vec<f64>) -> J {
    v.sort_by(f64::total_cmp);
    json!({
        "n": v.len(),
        "p50_ms": pct(&v, 0.50),
        "p95_ms": pct(&v, 0.95),
        "p99_ms": pct(&v, 0.99),
        "max_ms": v.last().copied().unwrap_or(0.0),
    })
}

// ---- Process memory -------------------------------------------------------------------

/// `VmRSS`, `VmHWM` (KiB) and thread count of a process.
fn proc_status(pid: u32) -> Option<(u64, u64, u64)> {
    let s = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let field = |name: &str| {
        s.lines()
            .find_map(|l| l.strip_prefix(name))
            .and_then(|v| v.split_whitespace().next())
            .and_then(|v| v.parse::<u64>().ok())
    };
    Some((field("VmRSS:")?, field("VmHWM:")?, field("Threads:")?))
}

/// Reset the peak (`VmHWM`) to the current RSS. False when the kernel refused.
fn reset_peak(pid: u32) -> bool {
    fs::write(format!("/proc/{pid}/clear_refs"), b"5").is_ok()
}

/// Samples a process's memory every 100 ms on its own thread.
struct Sampler {
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<Vec<(f64, u64, u64)>>>,
    pid: u32,
    reset: bool,
    start_rss: u64,
    t0: Instant,
}

impl Sampler {
    fn start(pid: u32) -> Self {
        let reset = reset_peak(pid);
        let start_rss = proc_status(pid).map_or(0, |s| s.0);
        let stop = Arc::new(AtomicBool::new(false));
        let st = Arc::clone(&stop);
        let t0 = Instant::now();
        let handle = thread::spawn(move || {
            let mut v = Vec::new();
            while !st.load(Ordering::Relaxed) {
                match proc_status(pid) {
                    Some((rss, _, thr)) => v.push((t0.elapsed().as_secs_f64(), rss, thr)),
                    None => break,
                }
                thread::sleep(Duration::from_millis(100));
            }
            v
        });
        Self {
            stop,
            handle: Some(handle),
            pid,
            reset,
            start_rss,
            t0,
        }
    }

    /// Stop and summarise. The timeline keeps one point per second (the highest RSS in it).
    fn finish(mut self) -> J {
        let hwm = proc_status(self.pid).map(|s| s.1);
        let end = proc_status(self.pid).map(|s| s.0);
        self.stop.store(true, Ordering::Relaxed);
        let samples = self
            .handle
            .take()
            .and_then(|h| h.join().ok())
            .unwrap_or_default();
        let max_sampled = samples.iter().map(|s| s.1).max().unwrap_or(0);
        let max_threads = samples.iter().map(|s| s.2).max().unwrap_or(0);
        let mut per_sec: BTreeMap<u64, u64> = BTreeMap::new();
        for (t, rss, _) in &samples {
            let e = per_sec.entry(*t as u64).or_insert(0);
            *e = (*e).max(*rss);
        }
        let peak = if self.reset {
            hwm.unwrap_or(0).max(max_sampled)
        } else {
            max_sampled
        };
        json!({
            "peak_kib": peak,
            "hwm_kib": hwm,
            "hwm_was_reset": self.reset,
            "max_sampled_kib": max_sampled,
            "start_kib": self.start_rss,
            "end_kib": end,
            "max_threads": max_threads,
            "secs": (self.t0.elapsed().as_secs_f64() * 10.0).round() / 10.0,
            "timeline_kib": per_sec.values().collect::<Vec<_>>(),
        })
    }
}

fn find_pid(name: &str) -> Option<u32> {
    for e in fs::read_dir("/proc").ok()?.flatten() {
        let Ok(pid) = e.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        if fs::read_to_string(format!("/proc/{pid}/comm")).is_ok_and(|c| c.trim() == name) {
            return Some(pid);
        }
    }
    None
}

fn pid_arg(a: &mut Args) -> Res<Option<u32>> {
    match a.take("--pid") {
        None => Ok(None),
        Some(p) if p == "auto" => find_pid("qulight")
            .map(Some)
            .ok_or_else(|| "no qulight process found".to_owned()),
        Some(p) => p.parse().map(Some).map_err(|_| format!("--pid: {p}")),
    }
}

// ---- HTTP -----------------------------------------------------------------------------

/// One GET on a fresh connection, read to the end. Returns status, body bytes, ms.
fn get(port: u16, path: &str) -> Res<(u16, Vec<u8>, f64)> {
    let t = Instant::now();
    let mut s = TcpStream::connect(("127.0.0.1", port)).map_err(|e| e.to_string())?;
    s.set_nodelay(true).ok();
    s.set_read_timeout(Some(Duration::from_secs(120))).ok();
    write!(
        s,
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\nAccept-Encoding: identity\r\n\r\n"
    )
    .map_err(|e| e.to_string())?;
    let mut buf = Vec::new();
    s.read_to_end(&mut buf).map_err(|e| e.to_string())?;
    let ms = t.elapsed().as_secs_f64() * 1000.0;
    let end = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or("no response head")?;
    let head = String::from_utf8_lossy(&buf[..end]).to_ascii_lowercase();
    let status = head
        .get(9..12)
        .and_then(|c| c.parse().ok())
        .ok_or("bad status line")?;
    let mut body = buf[end + 4..].to_vec();
    if head.contains("transfer-encoding: chunked") {
        body = unchunk(&body);
    }
    Ok((status, body, ms))
}

/// [`get`] that follows a text search's partial pages (`"partial": true`, see the query
/// API) until one is not partial, so a search costs the same work on builds with and
/// without the time limit: total time, the last body.
fn get_whole(port: u16, path: &str) -> Res<(u16, Vec<u8>, f64)> {
    let (mut st, mut body, mut ms) = get(port, path)?;
    while st == 200 && body.windows(14).any(|w| w == b"\"partial\":true") {
        let v: J = serde_json::from_slice(&body).unwrap_or(J::Null);
        let (true, Some(c)) = (v["partial"] == J::Bool(true), v["next_cursor"].as_str()) else {
            break;
        };
        let (s2, b2, m2) = get(port, &format!("{path}&cursor={c}"))?;
        (st, body) = (s2, b2);
        ms += m2;
    }
    Ok((st, body, ms))
}

fn unchunk(mut b: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(i) = b.windows(2).position(|w| w == b"\r\n") {
        let n = usize::from_str_radix(
            String::from_utf8_lossy(&b[..i])
                .split(';')
                .next()
                .unwrap_or("")
                .trim(),
            16,
        )
        .unwrap_or(0);
        if n == 0 || b.len() < i + 2 + n {
            break;
        }
        out.extend_from_slice(&b[i + 2..i + 2 + n]);
        b = &b[(i + 4 + n).min(b.len())..];
    }
    out
}

fn get_json(port: u16, path: &str) -> Res<J> {
    let (st, body, _) = get(port, path)?;
    if st != 200 {
        return Err(format!(
            "GET {path}: {st} {}",
            String::from_utf8_lossy(&body[..body.len().min(200)])
        ));
    }
    serde_json::from_slice(&body).map_err(|e| format!("GET {path}: {e}"))
}

fn wait_health(port: u16, timeout: Duration) -> Option<Duration> {
    let t = Instant::now();
    while t.elapsed() < timeout {
        if let Ok(mut s) = TcpStream::connect(("127.0.0.1", port)) {
            s.set_nodelay(true).ok();
            if s.write_all(b"GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
                .is_ok()
            {
                let mut buf = Vec::new();
                if s.read_to_end(&mut buf).is_ok() && buf.starts_with(b"HTTP/1.1 200") {
                    return Some(t.elapsed());
                }
            }
        }
        thread::sleep(Duration::from_millis(1));
    }
    None
}

/// Reads one HTTP response on a keep-alive connection; returns the status.
fn read_response(s: &mut TcpStream, buf: &mut Vec<u8>) -> io::Result<u16> {
    buf.clear();
    let mut tmp = [0u8; 8192];
    loop {
        let n = s.read(&mut tmp)?;
        if n == 0 {
            return Err(io::Error::other("connection closed"));
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..end]).to_ascii_lowercase();
            let len: usize = head
                .lines()
                .find_map(|l| {
                    l.strip_prefix("content-length:")
                        .and_then(|v| v.trim().parse().ok())
                })
                .unwrap_or(0);
            while buf.len() < end + 4 + len {
                let n = s.read(&mut tmp)?;
                if n == 0 {
                    return Err(io::Error::other("connection closed"));
                }
                buf.extend_from_slice(&tmp[..n]);
            }
            return head
                .get(9..12)
                .and_then(|c| c.parse().ok())
                .ok_or_else(|| io::Error::other("bad status line"));
        }
    }
}

// ---- Load -----------------------------------------------------------------------------

/// One request to send: path, body, span equivalents (spans plus log records) in it.
struct Req {
    path: &'static str,
    body: Vec<u8>,
    spans: u64,
}

fn count_payload(p: &Payload) -> Option<(&'static str, Vec<u8>, u64)> {
    match p {
        Payload::Traces(r) => {
            let n = r
                .resource_spans
                .iter()
                .flat_map(|x| &x.scope_spans)
                .map(|x| x.spans.len() as u64)
                .sum();
            Some(("/v1/traces", r.encode_to_vec(), n))
        }
        Payload::Logs(r) => {
            let n = r
                .resource_logs
                .iter()
                .flat_map(|x| &x.scope_logs)
                .map(|x| x.log_records.len() as u64)
                .sum();
            Some(("/v1/logs", r.encode_to_vec(), n))
        }
        Payload::Metrics(r) => Some(("/v1/metrics", r.encode_to_vec(), 0)),
        _ => None,
    }
}

fn varint(r: &mut impl Read) -> Option<u64> {
    let mut v = 0u64;
    let mut shift = 0;
    loop {
        let mut b = [0u8; 1];
        if r.read(&mut b).ok()? == 0 {
            return None;
        }
        v |= u64::from(b[0] & 0x7f) << shift;
        if b[0] < 0x80 {
            return Some(v);
        }
        shift += 7;
    }
}

fn file_req(path: &'static str, body: Vec<u8>) -> Req {
    use qulight_corpus::otlp::{ExportLogsServiceRequest, ExportTraceServiceRequest};
    let spans = match path {
        "/v1/traces" => ExportTraceServiceRequest::decode(&body[..]).map_or(0, |r| {
            r.resource_spans
                .iter()
                .flat_map(|x| &x.scope_spans)
                .map(|x| x.spans.len() as u64)
                .sum()
        }),
        "/v1/logs" => ExportLogsServiceRequest::decode(&body[..]).map_or(0, |r| {
            r.resource_logs
                .iter()
                .flat_map(|x| &x.scope_logs)
                .map(|x| x.log_records.len() as u64)
                .sum()
        }),
        _ => 0,
    };
    Req { path, body, spans }
}

/// Starts the feeder thread. It paces by span equivalents when `rate` > 0 and stops after
/// `max_secs` (0 = no limit) or `max_spans` (0 = no limit).
fn feeder(
    src: Feed,
    enc: Enc,
    rate: f64,
    max_secs: f64,
    max_spans: u64,
    stop_file: Option<String>,
    traces_only: bool,
) -> (Receiver<Req>, thread::JoinHandle<Res<J>>) {
    let (tx, rx) = sync_channel::<Req>(32);
    let h = thread::spawn(move || {
        let start = Instant::now();
        let mut sent = 0u64;
        let stop = AtomicBool::new(false);
        let mut push = |mut r: Req| -> io::Result<()> {
            r.body = compress(enc, r.body)?;
            if stop.load(Ordering::Relaxed) {
                return Err(io::Error::other("stop"));
            }
            if traces_only && r.path != "/v1/traces" {
                return Ok(());
            }
            if rate > 0.0 {
                let due = Duration::from_secs_f64(sent as f64 / rate);
                let el = start.elapsed();
                if due > el {
                    thread::sleep(due - el);
                }
            }
            sent += r.spans;
            tx.send(r).map_err(|_| io::Error::other("receiver gone"))?;
            if (max_secs > 0.0 && start.elapsed().as_secs_f64() >= max_secs)
                || (max_spans > 0 && sent >= max_spans)
                || stop_file.as_ref().is_some_and(|f| Path::new(f).exists())
            {
                stop.store(true, Ordering::Relaxed);
            }
            Ok(())
        };
        match src {
            Feed::Files(dir, true) => {
                'json: for (n, p) in [
                    ("traces", "/v1/traces"),
                    ("logs", "/v1/logs"),
                    ("metrics", "/v1/metrics"),
                ] {
                    let Ok(f) = fs::File::open(format!("{dir}/{n}.jsonl")) else {
                        continue;
                    };
                    for line in BufReader::with_capacity(1 << 20, f).split(b'\n') {
                        let body = line.map_err(|e| e.to_string())?;
                        if body.is_empty() {
                            continue;
                        }
                        let spans = json_spans(&body);
                        if push(Req {
                            path: p,
                            body,
                            spans,
                        })
                        .is_err()
                        {
                            break 'json;
                        }
                    }
                }
                Ok(json!({"source": "files", "dir": dir, "body": "json"}))
            }
            Feed::Files(dir, false) => {
                let mut files: Vec<(&'static str, BufReader<fs::File>)> = [
                    ("traces", "/v1/traces"),
                    ("logs", "/v1/logs"),
                    ("metrics", "/v1/metrics"),
                ]
                .into_iter()
                .filter_map(|(n, p)| {
                    fs::File::open(format!("{dir}/{n}.pb"))
                        .ok()
                        .map(|f| (p, BufReader::with_capacity(1 << 20, f)))
                })
                .collect();
                'outer: while !files.is_empty() {
                    let mut i = 0;
                    while i < files.len() {
                        let (p, r) = &mut files[i];
                        if let Some(len) = varint(r) {
                            let mut b = vec![0u8; usize::try_from(len).unwrap_or(0)];
                            if r.read_exact(&mut b).is_err() {
                                files.remove(i);
                                continue;
                            }
                            if push(file_req(p, b)).is_err() {
                                break 'outer;
                            }
                            i += 1;
                        } else {
                            files.remove(i);
                        }
                    }
                }
                Ok(json!({"source": "files", "dir": dir}))
            }
            Feed::Gen(o) => {
                let r = volume::stream(
                    &o,
                    &mut |p| match count_payload(p) {
                        Some((path, body, spans)) => push(Req { path, body, spans }),
                        None => Ok(()),
                    },
                    &mut |_| {},
                );
                match r {
                    Ok(mut m) => {
                        for k in ["by_source", "by_workload", "notes", "tokens"] {
                            if let Some(o) = m.as_object_mut() {
                                o.remove(k);
                            }
                        }
                        Ok(json!({"source": "generated", "manifest": m}))
                    }
                    // Stopped early on purpose (time or span limit).
                    Err(_) if stop.load(Ordering::Relaxed) => {
                        Ok(json!({"source": "generated", "stopped_early": true}))
                    }
                    Err(e) => Err(e.to_string()),
                }
            }
        }
    });
    (rx, h)
}

enum Feed {
    /// A corpus folder; `true` for its OTLP/JSON files.
    Files(String, bool),
    Gen(VolumeOpts),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Enc {
    Identity,
    Gzip,
    Zstd,
}

fn compress(enc: Enc, body: Vec<u8>) -> io::Result<Vec<u8>> {
    match enc {
        Enc::Identity => Ok(body),
        Enc::Gzip => {
            let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
            e.write_all(&body)?;
            e.finish()
        }
        Enc::Zstd => zstd::bulk::compress(&body, 3),
    }
}

/// Spans and log records in one OTLP/JSON request.
fn json_spans(b: &[u8]) -> u64 {
    let Ok(v) = serde_json::from_slice::<J>(b) else {
        return 0;
    };
    let count = |outer: &str, mid: &str, inner: &str| -> u64 {
        v[outer].as_array().map_or(0, |a| {
            a.iter()
                .flat_map(|x| x[mid].as_array().into_iter().flatten())
                .map(|x| x[inner].as_array().map_or(0, Vec::len) as u64)
                .sum()
        })
    };
    count("resourceSpans", "scopeSpans", "spans") + count("resourceLogs", "scopeLogs", "logRecords")
}

#[derive(Default)]
struct Tally {
    ok: u64,
    retried: u64,
    bad: u64,
    spans: u64,
    bytes: u64,
    /// Largest request body sent.
    max_body: u64,
    lat: Vec<f64>,
}

/// The generator options of `send` and `ids`.
fn gen_opts(a: &mut Args) -> Res<VolumeOpts> {
    let spans = a.num("--gen", 0.0)? as u64;
    if spans == 0 {
        return Err("give --corpus DIR or --gen SPANS".into());
    }
    let mut o = VolumeOpts::new(a.num("--seed", 1.0)? as u64, spans, "/nonexistent".into());
    o.days = a.num("--days", 30.0)? as u64;
    o.text_scale = a.num("--text-scale", 25.0)? as u64;
    o.start_ns = (a.num("--start-unix", 1_796_083_200.0)? as u64) * 1_000_000_000;
    Ok(o)
}

/// Counts the spans `send --traces-only 1` would send with the same options, their distinct
/// (trace id, span id) pairs, and how repeated ones differ from the first copy.
fn ids(a: &mut Args) -> Res<J> {
    use qulight_corpus::otlp::{ExportTraceServiceRequest, Span};
    let max_spans = a.num("--max-spans", 0.0)? as u64;
    let (rx, fh) = feeder(
        Feed::Gen(gen_opts(a)?),
        Enc::Identity,
        0.0,
        0.0,
        max_spans,
        None,
        true,
    );
    let mut first: BTreeMap<(Vec<u8>, Vec<u8>), (u64, Span)> = BTreeMap::new();
    let mut span_ids = std::collections::BTreeSet::new();
    let (mut requests, mut bytes, mut spans, mut invalid) = (0u64, 0u64, 0u64, 0u64);
    let (mut repeats, mut identical, mut same_request) = (0u64, 0u64, 0u64);
    let mut by_scope: BTreeMap<String, u64> = BTreeMap::new();
    let mut differ: BTreeMap<String, u64> = BTreeMap::new();
    let mut examples = Vec::new();
    for r in rx {
        requests += 1;
        bytes += r.body.len() as u64;
        let m = ExportTraceServiceRequest::decode(&r.body[..]).map_err(|e| e.to_string())?;
        for ss in m.resource_spans.into_iter().flat_map(|x| x.scope_spans) {
            let scope = ss.scope.map(|s| s.name).unwrap_or_default();
            for s in ss.spans {
                spans += 1;
                let zero = |b: &[u8]| b.iter().all(|x| *x == 0);
                if s.trace_id.len() != 16
                    || s.span_id.len() != 8
                    || zero(&s.trace_id)
                    || zero(&s.span_id)
                {
                    invalid += 1;
                }
                span_ids.insert(s.span_id.clone());
                let key = (s.trace_id.clone(), s.span_id.clone());
                let Some((req, f)) = first.get(&key) else {
                    first.insert(key, (requests, s));
                    continue;
                };
                repeats += 1;
                same_request += u64::from(*req == requests);
                *by_scope.entry(format!("{scope} / {}", s.name)).or_default() += 1;
                if *f == s {
                    identical += 1;
                    continue;
                }
                let d: Vec<&str> = [
                    ("parent", f.parent_span_id != s.parent_span_id),
                    ("name", f.name != s.name),
                    ("kind", f.kind != s.kind),
                    ("start", f.start_time_unix_nano != s.start_time_unix_nano),
                    ("end", f.end_time_unix_nano != s.end_time_unix_nano),
                    ("attributes", f.attributes != s.attributes),
                    ("events", f.events != s.events),
                    ("links", f.links != s.links),
                    ("status", f.status != s.status),
                ]
                .into_iter()
                .filter_map(|(n, x)| x.then_some(n))
                .collect();
                *differ.entry(d.join("+")).or_default() += 1;
                if examples.len() < 3 {
                    let side = |s: &Span| {
                        let keys: Vec<&str> = s.attributes.iter().map(|k| k.key.as_str()).collect();
                        json!({"name": s.name, "start": s.start_time_unix_nano,
                            "end": s.end_time_unix_nano, "attribute_keys": keys})
                    };
                    let hex = |b: &[u8]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
                    examples.push(
                        json!({"trace_id": hex(&s.trace_id), "span_id": hex(&s.span_id),
                        "first": side(f), "again": side(&s)}),
                    );
                }
            }
        }
    }
    fh.join().map_err(|_| "generator panicked")??;
    Ok(json!({
        "step": "ids", "requests": requests, "bytes": bytes, "spans": spans,
        "invalid_ids": invalid, "distinct_spans": first.len(), "distinct_span_ids": span_ids.len(),
        "repeats": repeats, "repeats_identical": identical, "repeats_in_same_request": same_request,
        "repeats_by_scope_and_name": by_scope, "repeats_differ_in": differ, "examples": examples,
    }))
}

fn send(a: &mut Args) -> Res<J> {
    // --proto grpc sends the same requests as OTLP/gRPC (HTTP/2, one connection per
    // --conns), to port 4317 unless --port says otherwise.
    let grpc = match a.take("--proto").as_deref() {
        None | Some("http") => false,
        Some("grpc") => true,
        Some(p) => return Err(format!("--proto: {p} (http or grpc)")),
    };
    // --encoding gzip|zstd compresses each body (in the feeder, before the request's
    // clock starts) and sends Content-Encoding; --body json sends the corpus's OTLP/JSON
    // files (traces.jsonl, ...) instead of protobuf. OTLP/HTTP only.
    let encoding = match a.take("--encoding").as_deref() {
        None | Some("identity") => Enc::Identity,
        Some("gzip") => Enc::Gzip,
        Some("zstd") => Enc::Zstd,
        Some(e) => return Err(format!("--encoding: {e} (identity, gzip or zstd)")),
    };
    let json_bodies = match a.take("--body").as_deref() {
        None | Some("pb") => false,
        Some("json") => true,
        Some(b) => return Err(format!("--body: {b} (pb or json)")),
    };
    if grpc && (json_bodies || encoding != Enc::Identity) {
        return Err("--body json and --encoding are for --proto http".into());
    }
    let port = a.num("--port", if grpc { 4317.0 } else { 4318.0 })? as u16;
    let conns = a.num("--conns", 8.0)? as usize;
    let rate = a.num("--rate", 0.0)?;
    let max_secs = a.num("--max-secs", 0.0)?;
    let max_spans = a.num("--max-spans", 0.0)? as u64;
    let label = a.take("--label").unwrap_or_default();
    let stop_file = a.take("--stop-file");
    // Tries per request on 503 (50 ms apart): a full disk can last longer than the default.
    let tries_503 = a.num("--tries-503", 60.0)? as u32;
    let pid = pid_arg(a)?;
    // For other backends (bench/compare): another host, another traces path, an
    // Authorization header, and spans only (no log records or metrics).
    let host = a.take("--host").unwrap_or_else(|| "127.0.0.1".into());
    let traces_path = a
        .take("--traces-path")
        .unwrap_or_else(|| "/v1/traces".into());
    let auth = a.take("--auth");
    let traces_only = a.take("--traces-only").is_some_and(|v| v == "1");
    let feed = if let Some(dir) = a.take("--corpus") {
        Feed::Files(dir, json_bodies)
    } else {
        Feed::Gen(gen_opts(a)?)
    };
    let sampler = pid.map(Sampler::start);
    if json_bodies && !matches!(feed, Feed::Files(..)) {
        return Err("--body json needs --corpus".into());
    }
    let (rx, fh) = feeder(
        feed,
        encoding,
        rate,
        max_secs,
        max_spans,
        stop_file,
        traces_only,
    );
    let content_type = if json_bodies {
        "application/json"
    } else {
        "application/x-protobuf"
    };
    let content_encoding = match encoding {
        Enc::Identity => "",
        Enc::Gzip => "Content-Encoding: gzip\r\n",
        Enc::Zstd => "Content-Encoding: zstd\r\n",
    };
    let rx = Arc::new(Mutex::new(rx));
    let t0 = Instant::now();
    let first_bad = Arc::new(Mutex::new(None::<String>));
    let workers: Vec<_> = (0..conns)
        .map(|_| {
            let rx = Arc::clone(&rx);
            let first_bad = Arc::clone(&first_bad);
            let (host, traces_path, auth) = (host.clone(), traces_path.clone(), auth.clone());
            thread::spawn(move || -> Res<Tally> {
                if grpc {
                    return grpc_worker(&rx, &first_bad, port, tries_503);
                }
                let connect = || -> Res<TcpStream> {
                    let s = TcpStream::connect((host.as_str(), port)).map_err(|e| e.to_string())?;
                    s.set_nodelay(true).ok();
                    Ok(s)
                };
                let mut s = connect()?;
                let mut buf = Vec::new();
                let mut t = Tally::default();
                loop {
                    let next = rx.lock().map_err(|_| "poisoned")?.recv();
                    let Ok(r) = next else { break };
                    let path = if r.path == "/v1/traces" { traces_path.as_str() } else { r.path };
                    let auth_line = auth
                        .as_ref()
                        .map(|v| format!("Authorization: {v}\r\n"))
                        .unwrap_or_default();
                    let head = format!(
                        "POST {path} HTTP/1.1\r\nHost: {host}:{port}\r\n{auth_line}Content-Type: {content_type}\r\n{content_encoding}Content-Length: {}\r\n\r\n",
                        r.body.len()
                    );
                    let start = Instant::now();
                    let mut tries = 0;
                    loop {
                        tries += 1;
                        let mut closed = false;
                        let res = match s
                            .write_all(head.as_bytes())
                            .and_then(|()| s.write_all(&r.body))
                        {
                            Ok(()) => read_response(&mut s, &mut buf),
                            // The server may answer before reading the body (429 when
                            // busy) and close: read that answer if it arrived.
                            Err(e) => {
                                closed = true;
                                s.set_read_timeout(Some(Duration::from_secs(2))).ok();
                                read_response(&mut s, &mut buf).map_err(|_| e)
                            }
                        };
                        if closed || !matches!(res, Ok(200)) {
                            // After an early answer the connection is not reusable.
                            if let Ok(n) = connect() {
                                s = n;
                            }
                        }
                        match res {
                            Ok(200) => {
                                t.ok += 1;
                                t.spans += r.spans;
                                t.bytes += r.body.len() as u64;
                                t.max_body = t.max_body.max(r.body.len() as u64);
                                break;
                            }
                            // Back pressure: wait and send again, as OTLP exporters do.
                            // 503 means the server cannot store now; give it a few seconds.
                            Ok(st @ (429 | 503)) if tries < if st == 429 { 2000 } else { tries_503 } => {
                                t.retried += 1;
                                thread::sleep(Duration::from_millis(50));
                            }
                            Ok(st) => {
                                t.bad += 1;
                                let mut fb = first_bad.lock().map_err(|_| "poisoned")?;
                                if fb.is_none() {
                                    *fb = Some(format!(
                                        "{st}: {}",
                                        String::from_utf8_lossy(&buf[..buf.len().min(300)])
                                    ));
                                }
                                break;
                            }
                            Err(e) if tries < 5 => {
                                eprintln!("connection error, sending again: {e}");
                                thread::sleep(Duration::from_millis(100));
                            }
                            Err(e) => {
                                t.bad += 1;
                                let mut fb = first_bad.lock().map_err(|_| "poisoned")?;
                                fb.get_or_insert_with(|| format!("connection: {e}"));
                                break;
                            }
                        }
                    }
                    t.lat.push(start.elapsed().as_secs_f64() * 1000.0);
                }
                Ok(t)
            })
        })
        .collect();
    // Only the workers hold the queue now, so the feeder stops if they all end.
    drop(rx);
    let feed_info = fh.join().map_err(|_| "feeder panicked")??;
    let mut all = Tally::default();
    for w in workers {
        let t = w.join().map_err(|_| "worker panicked")??;
        all.ok += t.ok;
        all.retried += t.retried;
        all.bad += t.bad;
        all.spans += t.spans;
        all.bytes += t.bytes;
        all.max_body = all.max_body.max(t.max_body);
        all.lat.extend(t.lat);
    }
    let secs = t0.elapsed().as_secs_f64();
    let mem = sampler.map(Sampler::finish);
    Ok(json!({
        "step": "send",
        "label": label,
        "proto": if grpc { "grpc" } else { "http" },
        "conns": conns,
        "rate_target_spans_per_s": rate,
        "requests_ok": all.ok,
        "requests_retried_429_503": all.retried,
        "requests_failed": all.bad,
        "first_failure": *first_bad.lock().map_err(|_| "poisoned")?,
        "span_equivalents": all.spans,
        "bytes": all.bytes,
        "max_body_bytes": all.max_body,
        "secs": (secs * 100.0).round() / 100.0,
        "spans_per_s": (all.spans as f64 / secs).round(),
        "mb_per_s": ((all.bytes as f64 / secs / 1e6) * 100.0).round() / 100.0,
        "latency": lat_json(all.lat),
        "memory": mem,
        "feed": feed_info,
    }))
}

/// The gRPC method of an OTLP/HTTP path.
fn grpc_method(path: &str) -> &'static str {
    match path {
        "/v1/logs" => "/opentelemetry.proto.collector.logs.v1.LogsService/Export",
        "/v1/metrics" => "/opentelemetry.proto.collector.metrics.v1.MetricsService/Export",
        _ => "/opentelemetry.proto.collector.trace.v1.TraceService/Export",
    }
}

/// One OTLP/gRPC export on an HTTP/2 connection. Returns the grpc-status (from the
/// trailers, or the headers of a trailers-only answer) and its message.
async fn grpc_call(
    client: &h2::client::SendRequest<bytes::Bytes>,
    port: u16,
    path: &str,
    framed: bytes::Bytes,
) -> Res<(u32, String)> {
    let mut c = client.clone().ready().await.map_err(|e| e.to_string())?;
    let req = http::Request::post(format!("http://127.0.0.1:{port}{}", grpc_method(path)))
        .header("content-type", "application/grpc")
        .header("te", "trailers")
        .body(())
        .map_err(|e| e.to_string())?;
    let (resp, mut stream) = c.send_request(req, false).map_err(|e| e.to_string())?;
    stream.send_data(framed, true).map_err(|e| e.to_string())?;
    let resp = resp.await.map_err(|e| e.to_string())?;
    let (parts, mut body) = resp.into_parts();
    while let Some(chunk) = body.data().await {
        let chunk = chunk.map_err(|e| e.to_string())?;
        let _ = body.flow_control().release_capacity(chunk.len());
    }
    let trailers = body.trailers().await.map_err(|e| e.to_string())?;
    let field = |name: &str| {
        trailers
            .as_ref()
            .and_then(|t| t.get(name))
            .or_else(|| parts.headers.get(name))
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
    };
    let status = field("grpc-status")
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| format!("no grpc-status (HTTP {})", parts.status))?;
    Ok((status, field("grpc-message").unwrap_or_default()))
}

/// A load worker that sends its requests as OTLP/gRPC over one HTTP/2 connection.
/// RESOURCE_EXHAUSTED and UNAVAILABLE are retried like 429 and 503 over HTTP.
fn grpc_worker(
    rx: &Arc<Mutex<Receiver<Req>>>,
    first_bad: &Arc<Mutex<Option<String>>>,
    port: u16,
    tries_503: u32,
) -> Res<Tally> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    rt.block_on(async {
        let connect = || async {
            let tcp = tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .map_err(|e| e.to_string())?;
            tcp.set_nodelay(true).ok();
            let (client, conn) = h2::client::Builder::new()
                .initial_window_size(1 << 20)
                .initial_connection_window_size(1 << 20)
                .handshake::<_, bytes::Bytes>(tcp)
                .await
                .map_err(|e| e.to_string())?;
            tokio::spawn(async move {
                let _ = conn.await;
            });
            Res::Ok(client)
        };
        let mut client = connect().await?;
        let mut t = Tally::default();
        loop {
            // Waiting for the next request blocks this thread; nothing is in flight then.
            let next = rx.lock().map_err(|_| "poisoned")?.recv();
            let Ok(r) = next else { break };
            let mut framed = Vec::with_capacity(5 + r.body.len());
            framed.push(0);
            framed.extend_from_slice(
                &u32::try_from(r.body.len())
                    .unwrap_or(u32::MAX)
                    .to_be_bytes(),
            );
            framed.extend_from_slice(&r.body);
            let framed = bytes::Bytes::from(framed);
            let start = Instant::now();
            let mut tries = 0;
            loop {
                tries += 1;
                match grpc_call(&client, port, r.path, framed.clone()).await {
                    Ok((0, _)) => {
                        t.ok += 1;
                        t.spans += r.spans;
                        t.bytes += r.body.len() as u64;
                        t.max_body = t.max_body.max(r.body.len() as u64);
                        break;
                    }
                    // 8 RESOURCE_EXHAUSTED (busy), 14 UNAVAILABLE (cannot store now).
                    Ok((code @ (8 | 14), _))
                        if tries < if code == 8 { 2000 } else { tries_503 } =>
                    {
                        t.retried += 1;
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                    Ok((code, msg)) => {
                        t.bad += 1;
                        let mut fb = first_bad.lock().map_err(|_| "poisoned")?;
                        fb.get_or_insert_with(|| format!("grpc-status {code}: {msg}"));
                        break;
                    }
                    Err(e) if tries < 5 => {
                        eprintln!("connection error, sending again: {e}");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        if let Ok(c) = connect().await {
                            client = c;
                        }
                    }
                    Err(e) => {
                        t.bad += 1;
                        let mut fb = first_bad.lock().map_err(|_| "poisoned")?;
                        fb.get_or_insert_with(|| format!("connection: {e}"));
                        break;
                    }
                }
            }
            t.lat.push(start.elapsed().as_secs_f64() * 1000.0);
        }
        Ok(t)
    })
}

// ---- Queries --------------------------------------------------------------------------

fn iso_day(unix: u64) -> String {
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = (unix / 86_400) as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

struct Rng(u64);
impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n.max(1) as u64) as usize
    }
}

/// Session ids over the range (newest first), at most `want`.
fn session_ids(port: u16, from: &str, want: usize) -> Res<Vec<String>> {
    let mut ids = Vec::new();
    let mut cursor = String::new();
    while ids.len() < want {
        let mut path = format!("/api/v1/sessions?from={from}&limit=500");
        if !cursor.is_empty() {
            path.push_str("&cursor=");
            path.push_str(&cursor);
        }
        let v = get_json(port, &path)?;
        let data = v["data"].as_array().cloned().unwrap_or_default();
        if data.is_empty() {
            break;
        }
        ids.extend(
            data.iter()
                .filter_map(|s| s["session_id"].as_str().map(str::to_owned)),
        );
        match v["next_cursor"].as_str() {
            Some(c) if !c.is_empty() => cursor = c.to_owned(),
            _ => break,
        }
    }
    ids.truncate(want);
    Ok(ids)
}

fn enc(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// Short reason of a failed answer, for counting: the status and the API's error code.
fn reason(status: u16, body: &[u8]) -> String {
    let code = serde_json::from_slice::<J>(body).ok().and_then(|v| {
        let e = &v["error"];
        e["code"].as_str().or_else(|| e.as_str()).map(str::to_owned)
    });
    format!("{status} {}", code.as_deref().unwrap_or("?"))
}

/// The query mix. Runs rounds until `secs` passed (at most one round per `every`).
fn query_loop(port: u16, days: u64, secs: f64, every: Duration, stop_file: Option<&str>) -> J {
    let now = now_unix();
    let from_all = iso_day(now.saturating_sub(days * 86_400));
    let from_week = iso_day(now.saturating_sub(7 * 86_400));
    let mut lat: BTreeMap<&'static str, Vec<f64>> = BTreeMap::new();
    let mut errors: BTreeMap<&'static str, u64> = BTreeMap::new();
    let mut reasons: BTreeMap<String, u64> = BTreeMap::new();
    let mut first_error: Option<String> = None;
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let mut sessions: Vec<String> = Vec::new();
    let mut traces: Vec<String> = Vec::new();
    let t0 = Instant::now();
    let mut rounds = 0u64;
    while t0.elapsed().as_secs_f64() < secs && !stop_file.is_some_and(|f| Path::new(f).exists()) {
        let round = Instant::now();
        let mut run = |name: &'static str, path: String| -> Option<Vec<u8>> {
            match get_whole(port, &path) {
                Ok((200, body, ms)) => {
                    lat.entry(name).or_default().push(ms);
                    Some(body)
                }
                Ok((st, body, _)) => {
                    *errors.entry(name).or_default() += 1;
                    *reasons
                        .entry(format!("{name}: {}", reason(st, &body)))
                        .or_default() += 1;
                    first_error.get_or_insert_with(|| {
                        format!(
                            "{path}: {st} {}",
                            String::from_utf8_lossy(&body[..body.len().min(200)])
                        )
                    });
                    None
                }
                Err(e) => {
                    *errors.entry(name).or_default() += 1;
                    *reasons.entry(format!("{name}: {e}")).or_default() += 1;
                    first_error.get_or_insert_with(|| format!("{path}: {e}"));
                    None
                }
            }
        };
        if let Some(b) = run(
            "list_traces_7d",
            format!("/api/v1/traces?from={from_week}&limit=50"),
        ) && let Ok(v) = serde_json::from_slice::<J>(&b)
        {
            let t: Vec<String> = v["data"]
                .as_array()
                .map(|d| {
                    d.iter()
                        .filter_map(|x| x["trace_id"].as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            if !t.is_empty() {
                traces = t;
            }
        }
        if rounds.is_multiple_of(5) {
            run(
                "list_traces_errors_all",
                format!("/api/v1/traces?from={from_all}&status=error&limit=50"),
            );
            if let Some(b) = run(
                "list_sessions_all",
                format!("/api/v1/sessions?from={from_all}&limit=200"),
            ) && let Ok(v) = serde_json::from_slice::<J>(&b)
            {
                let s: Vec<String> = v["data"]
                    .as_array()
                    .map(|d| {
                        d.iter()
                            .filter_map(|x| x["session_id"].as_str().map(str::to_owned))
                            .collect()
                    })
                    .unwrap_or_default();
                if !s.is_empty() {
                    sessions = s;
                }
            }
            run(
                "usage_all_day_model",
                format!("/api/v1/usage?from={from_all}&group_by=day,model"),
            );
        }
        if rounds.is_multiple_of(10) {
            run(
                "search_7d",
                format!("/api/v1/traces?from={from_week}&q=error&limit=20"),
            );
        }
        if !traces.is_empty() {
            let id = traces[rng.below(traces.len())].clone();
            run("trace_view", format!("/api/v1/traces/{id}"));
        }
        if !sessions.is_empty() {
            let id = enc(&sessions[rng.below(sessions.len())]);
            run(
                "session_markdown",
                format!("/api/v1/sessions/{id}?format=markdown"),
            );
            run("session_json", format!("/api/v1/sessions/{id}"));
            run(
                "export_session_jsonl",
                format!("/api/v1/export?session_id={id}"),
            );
        }
        rounds += 1;
        let el = round.elapsed();
        if el < every {
            thread::sleep(every - el);
        }
    }
    json!({
        "rounds": rounds,
        "secs": (t0.elapsed().as_secs_f64() * 10.0).round() / 10.0,
        "latency": lat.into_iter().map(|(k, v)| (k.to_owned(), lat_json(v))).collect::<serde_json::Map<_, _>>(),
        "errors": errors,
        "error_reasons": reasons,
        "first_error": first_error,
    })
}

fn queries_cmd(a: &mut Args) -> Res<J> {
    let port = a.num("--port", 4318.0)? as u16;
    let secs = a.num("--secs", 60.0)?;
    let every = Duration::from_millis(a.num("--every-ms", 1000.0)? as u64);
    let days = a.num("--days", 31.0)? as u64;
    let label = a.take("--label").unwrap_or_default();
    let pid = pid_arg(a)?;
    let sampler = pid.map(Sampler::start);
    let stop_file = a.take("--stop-file");
    let q = query_loop(port, days, secs, every, stop_file.as_deref());
    Ok(
        json!({"step": "queries", "label": label, "queries": q, "memory": sampler.map(Sampler::finish)}),
    )
}

fn export_cmd(a: &mut Args) -> Res<J> {
    let port = a.num("--port", 4318.0)? as u16;
    let n = a.num("--sessions", 200.0)? as usize;
    let days = a.num("--days", 31.0)? as u64;
    let label = a.take("--label").unwrap_or_default();
    let pid = pid_arg(a)?;
    let from = iso_day(now_unix().saturating_sub(days * 86_400));
    let all = session_ids(port, &from, 2_000)?;
    if all.is_empty() {
        return Err("no sessions".into());
    }
    // Spread the picks over the whole list (old and new days, sealed and not).
    let step = (all.len() / n.max(1)).max(1);
    let picks: Vec<&String> = all.iter().step_by(step).take(n).collect();
    let sampler = pid.map(Sampler::start);
    let (mut md, mut js) = (Vec::new(), Vec::new());
    let (mut md_bytes, mut errors) = (Vec::new(), 0u64);
    let mut slowest = (0.0, String::new());
    for id in &picks {
        let e = enc(id);
        match get(port, &format!("/api/v1/sessions/{e}?format=markdown")) {
            Ok((200, body, ms)) => {
                if ms > slowest.0 {
                    slowest = (ms, (*id).clone());
                }
                md.push(ms);
                md_bytes.push(body.len() as f64);
            }
            _ => errors += 1,
        }
        match get(port, &format!("/api/v1/sessions/{e}")) {
            Ok((200, _, ms)) => js.push(ms),
            _ => errors += 1,
        }
    }
    md_bytes.sort_by(f64::total_cmp);
    Ok(json!({
        "step": "export",
        "label": label,
        "sessions_in_range": all.len(),
        "sessions_timed": picks.len(),
        "markdown": lat_json(md),
        "json_view": lat_json(js),
        "markdown_bytes_p50": pct(&md_bytes, 0.5),
        "markdown_bytes_max": md_bytes.last(),
        "slowest_markdown_ms": slowest.0,
        "errors": errors,
        "memory": sampler.map(Sampler::finish),
    }))
}

/// Each list and usage query on its own: `--runs` runs in a row, timed, with the peak
/// memory of those runs (the peak is reset before each query). `--only a,b` runs just
/// those queries.
fn lists_cmd(a: &mut Args) -> Res<J> {
    let port = a.num("--port", 4318.0)? as u16;
    let runs = a.num("--runs", 10.0)? as usize;
    let days = a.num("--days", 7.0)? as u64;
    let label = a.take("--label").unwrap_or_default();
    let only = a.take("--only");
    let pid = pid_arg(a)?;
    let from = iso_day(now_unix().saturating_sub(days * 86_400));
    let today = iso_day(now_unix());
    let qs: Vec<(&str, String)> = vec![
        ("traces", format!("/api/v1/traces?from={from}&limit=50")),
        (
            "traces_error",
            format!("/api/v1/traces?from={from}&status=error&limit=50"),
        ),
        (
            "traces_model",
            format!("/api/v1/traces?from={from}&model=gpt-4o-mini&limit=50"),
        ),
        ("sessions", format!("/api/v1/sessions?from={from}&limit=50")),
        (
            "sessions_200",
            format!("/api/v1/sessions?from={from}&limit=200"),
        ),
        (
            "sessions_error",
            format!("/api/v1/sessions?from={from}&status=error&limit=50"),
        ),
        ("usage", format!("/api/v1/usage?from={from}")),
        (
            "usage_model",
            format!("/api/v1/usage?from={from}&group_by=model"),
        ),
        (
            "usage_day_model",
            format!("/api/v1/usage?from={from}&group_by=day,model"),
        ),
        (
            "usage_session",
            format!("/api/v1/usage?from={from}&group_by=session"),
        ),
        (
            "search",
            format!("/api/v1/traces?from={from}&q=error&limit=20"),
        ),
        // The same search without today (sealed days only, when the past days are sealed).
        (
            "search_past_days",
            format!("/api/v1/traces?from={from}&to={today}&q=error&limit=20"),
        ),
    ];
    let mut out = serde_json::Map::new();
    for (name, path) in qs {
        if only
            .as_deref()
            .is_some_and(|o| !o.split(',').any(|x| x == name))
        {
            continue;
        }
        let sampler = pid.map(Sampler::start);
        let mut lat = Vec::new();
        let (mut errors, mut bytes, mut first_error) = (0u64, 0usize, None);
        for _ in 0..runs {
            match get_whole(port, &path) {
                Ok((200, body, ms)) => {
                    lat.push(ms);
                    bytes = body.len();
                }
                Ok((st, body, _)) => {
                    errors += 1;
                    first_error.get_or_insert_with(|| {
                        format!(
                            "{st} {}",
                            String::from_utf8_lossy(&body[..body.len().min(200)])
                        )
                    });
                }
                Err(e) => {
                    errors += 1;
                    first_error.get_or_insert(e);
                }
            }
        }
        let mem = sampler.map(Sampler::finish);
        out.insert(
            name.to_owned(),
            json!({"path": path, "latency": lat_json(lat), "errors": errors, "first_error": first_error, "bytes": bytes, "peak_kib": mem.as_ref().map(|m| m["peak_kib"].clone()), "start_kib": mem.as_ref().map(|m| m["start_kib"].clone())}),
        );
    }
    Ok(json!({"step": "lists", "label": label, "runs": runs, "days": days, "queries": out}))
}

// ---- Processes ------------------------------------------------------------------------

fn spawn(cmd: &[String], log: &str) -> Res<Child> {
    let (bin, args) = cmd.split_first().ok_or("give the command after --")?;
    let out = fs::File::create(log).map_err(|e| e.to_string())?;
    let err = out.try_clone().map_err(|e| e.to_string())?;
    Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(out)
        .stderr(err)
        .spawn()
        .map_err(|e| format!("{bin}: {e}"))
}

fn stop(child: &mut Child) -> Res<J> {
    let t = Instant::now();
    let _ = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status();
    let st = child.wait().map_err(|e| e.to_string())?;
    Ok(json!({"exit": st.code(), "stop_ms": (t.elapsed().as_secs_f64() * 1e4).round() / 10.0}))
}

fn coldstart(a: &mut Args) -> Res<J> {
    let port = a.num("--port", 4318.0)? as u16;
    let runs = a.num("--runs", 20.0)? as usize;
    let idle_secs = a.num("--idle-secs", 5.0)?;
    let label = a.take("--label").unwrap_or_default();
    let log = a
        .take("--log")
        .unwrap_or_else(|| "/tmp/plbench-serve.log".into());
    let cmd = a.rest();
    let mut times = Vec::new();
    let mut store_times = Vec::new();
    let mut idle = Vec::new();
    for i in 0..runs {
        let t0 = Instant::now();
        let mut c = spawn(&cmd, &log)?;
        let t = wait_health(port, Duration::from_secs(30));
        let Some(t) = t else {
            let _ = c.kill();
            let _ = c.wait();
            return Err(format!("run {i}: no /health within 30 s (see {log})"));
        };
        times.push(t.as_secs_f64() * 1000.0);
        // The store report waits until the store has its days open: from then on queries
        // are answered.
        if matches!(get(port, "/v1/storage"), Ok((200, _, _))) {
            store_times.push(t0.elapsed().as_secs_f64() * 1000.0);
        }
        // Idle memory once, on the first run, after the server settled.
        if i == 0 && idle_secs > 0.0 {
            thread::sleep(Duration::from_secs_f64(idle_secs));
            if let Some((rss, hwm, thr)) = proc_status(c.id()) {
                idle.push(json!({"rss_kib": rss, "hwm_kib": hwm, "threads": thr, "after_secs": idle_secs}));
            }
        }
        stop(&mut c)?;
    }
    let first = times.first().copied();
    let first_store = store_times.first().copied();
    Ok(json!({
        "step": "coldstart",
        "label": label,
        "runs": runs,
        "first_run_ms": first,
        "to_health": lat_json(times),
        "first_run_store_open_ms": first_store,
        "to_store_open": lat_json(store_times),
        "idle": idle,
    }))
}

/// Bytes the file takes on disk (its length where the platform does not say).
#[cfg(unix)]
fn allocated(m: &fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt as _;
    m.blocks() * 512
}

#[cfg(not(unix))]
fn allocated(m: &fs::Metadata) -> u64 {
    m.len()
}

fn dir_bytes(p: &Path) -> (u64, u64) {
    let Ok(m) = fs::symlink_metadata(p) else {
        return (0, 0);
    };
    if m.is_dir() {
        let mut t = (0, 0);
        if let Ok(rd) = fs::read_dir(p) {
            for e in rd.flatten() {
                let (a, b) = dir_bytes(&e.path());
                t.0 += a;
                t.1 += b;
            }
        }
        t
    } else {
        (m.len(), allocated(&m))
    }
}

fn restart(a: &mut Args) -> Res<J> {
    let port = a.num("--port", 4318.0)? as u16;
    let secs = a.num("--secs", 60.0)?;
    let days = a.num("--days", 31.0)? as u64;
    let label = a.take("--label").unwrap_or_default();
    let wal = a.req("--wal-dir")?;
    let log = a
        .take("--log")
        .unwrap_or_else(|| "/tmp/plbench-serve.log".into());
    let cmd = a.rest();
    let wal_before = dir_bytes(Path::new(&wal)).0;
    let mut c = spawn(&cmd, &log)?;
    let sampler = Sampler::start(c.id());
    let to_health = wait_health(port, Duration::from_secs(300)).ok_or("no /health within 300 s")?;
    // Log size over time while queries run.
    let stop_flag = Arc::new(AtomicBool::new(false));
    let wal_series = {
        let st = Arc::clone(&stop_flag);
        let wal = wal.clone();
        thread::spawn(move || {
            let t0 = Instant::now();
            let mut v = Vec::new();
            while !st.load(Ordering::Relaxed) {
                v.push((
                    (t0.elapsed().as_secs_f64() * 10.0).round() / 10.0,
                    dir_bytes(Path::new(&wal)).0,
                ));
                thread::sleep(Duration::from_millis(500));
            }
            v
        })
    };
    let q = query_loop(port, days, secs, Duration::from_millis(250), None);
    stop_flag.store(true, Ordering::Relaxed);
    let series = wal_series.join().unwrap_or_default();
    let mem = sampler.finish();
    let stopped = stop(&mut c)?;
    Ok(json!({
        "step": "restart",
        "label": label,
        "wal_bytes_before": wal_before,
        "to_health_ms": (to_health.as_secs_f64() * 1e4).round() / 10.0,
        "wal_bytes_series": series.iter().step_by(4).map(|(t, b)| json!([t, b])).collect::<Vec<_>>(),
        "queries": q,
        "memory": mem,
        "stop": stopped,
    }))
}

fn idle(a: &mut Args) -> Res<J> {
    let secs = a.num("--secs", 10.0)?;
    let label = a.take("--label").unwrap_or_default();
    let pid = pid_arg(a)?.ok_or("--pid is required")?;
    let s = Sampler::start(pid);
    thread::sleep(Duration::from_secs_f64(secs));
    Ok(json!({"step": "idle", "label": label, "memory": s.finish()}))
}

fn wait_sealed(a: &mut Args) -> Res<J> {
    let port = a.num("--port", 4318.0)? as u16;
    let timeout = a.num("--timeout", 3600.0)?;
    let label = a.take("--label").unwrap_or_default();
    let pid = pid_arg(a)?;
    let sampler = pid.map(Sampler::start);
    let t0 = Instant::now();
    let today = iso_day(now_unix());
    let mut last = J::Null;
    let mut done = false;
    while t0.elapsed().as_secs_f64() < timeout {
        if let Ok(v) = get_json(port, "/v1/storage") {
            let days: Vec<J> = v["projects"]
                .as_array()
                .map(|p| {
                    p.iter()
                        .flat_map(|p| p["days"].as_array().cloned().unwrap_or_default())
                        .collect()
                })
                .unwrap_or_default();
            let past: Vec<&J> = days
                .iter()
                .filter(|d| {
                    d["date"]
                        .as_str()
                        .is_some_and(|s| s.replace('-', "") < today.replace('-', ""))
                })
                .collect();
            let unsealed = past.iter().filter(|d| d["sealed"] != J::Bool(true)).count();
            last = json!({"days": days.len(), "past_days": past.len(), "unsealed_past_days": unsealed, "local_bytes": v["local_bytes"]});
            if !past.is_empty() && unsealed == 0 {
                done = true;
                break;
            }
        }
        thread::sleep(Duration::from_secs(2));
    }
    Ok(json!({
        "step": "wait-sealed",
        "label": label,
        "all_sealed": done,
        "secs": t0.elapsed().as_secs(),
        "state": last,
        "memory": sampler.map(Sampler::finish),
    }))
}

fn disk(a: &mut Args) -> Res<J> {
    let dir = a.req("--dir")?;
    let label = a.take("--label").unwrap_or_default();
    let spans = a.num("--spans", 0.0)?;
    let mut parts = serde_json::Map::new();
    let (mut tot, mut alloc) = (0, 0);
    for e in fs::read_dir(&dir)
        .map_err(|e| format!("{dir}: {e}"))?
        .flatten()
    {
        let (b, k) = dir_bytes(&e.path());
        tot += b;
        alloc += k;
        parts.insert(
            e.file_name().to_string_lossy().into_owned(),
            json!({"bytes": b, "allocated": k}),
        );
    }
    let store = parts
        .get("store")
        .and_then(|s| s["bytes"].as_u64())
        .unwrap_or(0);
    Ok(json!({
        "step": "disk",
        "label": label,
        "bytes": tot,
        "allocated_bytes": alloc,
        "parts": parts,
        "spans": spans,
        "store_bytes_per_span": if spans > 0.0 { Some(((store as f64 / spans) * 10.0).round() / 10.0) } else { None },
        "all_bytes_per_span": if spans > 0.0 { Some(((tot as f64 / spans) * 10.0).round() / 10.0) } else { None },
    }))
}

/// Spans the server stored over the last `--days` days (from `/api/v1/usage`).
fn count(a: &mut Args) -> Res<J> {
    let port = a.num("--port", 4318.0)? as u16;
    let days = a.num("--days", 40.0)? as u64;
    let label = a.take("--label").unwrap_or_default();
    let now = now_unix();
    let from = iso_day(now.saturating_sub(days * 86_400));
    let to = iso_day(now + 2 * 86_400);
    let v = get_json(
        port,
        &format!("/api/v1/usage?from={from}&to={to}&group_by=day"),
    )?;
    Ok(json!({
        "step": "count",
        "label": label,
        "span_count": v["total"]["span_count"],
        "trace_count": v["total"]["trace_count"],
        "days": v["groups"].as_array().map_or(0, Vec::len),
    }))
}

// ---- Report ---------------------------------------------------------------------------

fn machine() -> J {
    let read = |p: &str| fs::read_to_string(p).unwrap_or_default();
    let cpu = read("/proc/cpuinfo").lines().find_map(|l| {
        l.strip_prefix("model name")
            .map(|v| v.trim_start_matches([' ', '\t', ':']).to_owned())
    });
    let mem = read("/proc/meminfo")
        .lines()
        .find_map(|l| l.strip_prefix("MemTotal:").map(|v| v.trim().to_owned()));
    json!({
        "cpu": cpu,
        "cpus_online": thread::available_parallelism().map(|n| n.get()).ok(),
        "mem_total": mem,
        "kernel": read("/proc/sys/kernel/osrelease").trim(),
        "cgroup_memory_max": read("/sys/fs/cgroup/memory.max").trim(),
        "cgroup_cpu_max": read("/sys/fs/cgroup/cpu.max").trim(),
    })
}

fn merge(a: &mut Args) -> Res<J> {
    let input = a.req("--in")?;
    let note = a.take("--note").unwrap_or_default();
    let text = fs::read_to_string(&input).map_err(|e| format!("{input}: {e}"))?;
    let steps: Vec<J> = text
        .lines()
        .filter(|l| l.trim_start().starts_with('{'))
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    Ok(json!({
        "suite": "qulight footprint benchmarks",
        "finished_unix": now_unix(),
        "note": note,
        "machine": machine(),
        "steps": steps,
    }))
}
