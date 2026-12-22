//! `qulight-storage-bench`: the storage bake-off harness.
//!
//! ```text
//! qulight-storage-bench prepare --corpus DIR --out RECS
//! qulight-storage-bench sample  --recs RECS [--n 300]
//! qulight-storage-bench ingest  --recs RECS --store S --layout L --dir STORE [--level 19]
//! qulight-storage-bench query   --recs RECS --store S --layout L --dir STORE
//! qulight-storage-bench all     --recs RECS --work DIR [--stores a,b] [--level 19]
//! ```
//!
//! Stores: `parquet`, `sqlite`, `vortex`, `custom`. Layouts: `raw`, `dedup` (`custom` is
//! always dedup). `all` runs every ingest and query in its own child process, so the peak
//! memory of each phase is measured on its own, and writes `results.json` in the work dir.

mod codec;
mod custom;
mod engine;
mod mem;
mod pq;
mod prepare;
mod rec;
#[cfg(feature = "sqlite")]
mod sqlite;
mod store;
#[cfg(feature = "vortex")]
mod vx;

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::Instant;

use serde_json::{Value as J, json};

use crate::codec::{Reader, put_bytes, put_var};
use crate::rec::Rec;
use crate::store::{Layout, Query, Writer, dir_bytes};

fn arg(args: &[String], flag: &str) -> Option<String> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1).cloned())
}

fn need(args: &[String], flag: &str) -> io::Result<String> {
    arg(args, flag)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, format!("{flag} is required")))
}

fn layout_of(s: &str) -> io::Result<Layout> {
    match s {
        "raw" => Ok(Layout::Raw),
        "dedup" => Ok(Layout::Dedup),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "layout is raw or dedup",
        )),
    }
}

fn writer(
    store: &str,
    layout: Layout,
    dir: &Path,
    level: i32,
    block_bytes: usize,
    cap_bytes: usize,
) -> io::Result<Box<dyn Writer>> {
    Ok(match store {
        "parquet" => Box::new(pq::ParquetWriter::create(dir, layout, level, cap_bytes)?),
        #[cfg(feature = "sqlite")]
        "sqlite" => Box::new(sqlite::SqliteWriter::create(dir, layout, level)?),
        #[cfg(feature = "vortex")]
        "vortex" => Box::new(vx::VortexWriter::create(dir, layout, level)?),
        "custom" => Box::new(custom::CustomWriter::create(
            dir,
            level,
            block_bytes,
            cap_bytes,
        )?),
        "engine" => Box::new(engine::EngineWriter::create(dir, cap_bytes)?),
        _ => return Err(io::Error::new(io::ErrorKind::InvalidInput, "unknown store")),
    })
}

fn query(store: &str, layout: Layout, dir: &Path) -> io::Result<Box<dyn Query>> {
    Ok(match store {
        "parquet" => Box::new(pq::ParquetQuery::open(dir, layout)?),
        #[cfg(feature = "sqlite")]
        "sqlite" => Box::new(sqlite::SqliteQuery::open(dir, layout)?),
        #[cfg(feature = "vortex")]
        "vortex" => Box::new(vx::VortexQuery::open(dir, layout)?),
        "custom" => Box::new(custom::CustomQuery::open(dir)?),
        "engine" => Box::new(engine::EngineQuery::open(dir)?),
        _ => return Err(io::Error::new(io::ErrorKind::InvalidInput, "unknown store")),
    })
}

/// Order-independent digest of a set of records: count and XOR of each record's BLAKE3.
fn digest(recs: &[Rec]) -> (u64, [u8; 16]) {
    let mut d = Digest::default();
    for r in recs {
        d.add(r);
    }
    (d.0, d.1)
}

/// The same digest, built one record at a time while a lookup streams.
#[derive(Default)]
struct Digest(u64, [u8; 16]);

impl Digest {
    fn add(&mut self, r: &Rec) {
        let mut b = Vec::new();
        r.encode(&mut b);
        for (a, h) in self.1.iter_mut().zip(blake3::hash(&b).as_bytes()) {
            *a ^= h;
        }
        self.0 += 1;
    }
}

/// Default cap on what a writer buffers before it writes (a Parquet row group, a custom
/// row group, the custom dictionary training sample), in KiB.
const CAP_KB: usize = 4 * 1024;

fn cmd_ingest(args: &[String]) -> io::Result<J> {
    let recs = PathBuf::from(need(args, "--recs")?);
    let store = need(args, "--store")?;
    let layout = layout_of(&arg(args, "--layout").unwrap_or_else(|| "dedup".into()))?;
    let dir = PathBuf::from(need(args, "--dir")?);
    let level: i32 = arg(args, "--level")
        .and_then(|v| v.parse().ok())
        .unwrap_or(19);
    let block_kb: usize = arg(args, "--block-kb")
        .and_then(|v| v.parse().ok())
        .unwrap_or(custom::BLOCK_BYTES / 1024);
    let cap_kb: usize = arg(args, "--cap-kb")
        .and_then(|v| v.parse().ok())
        .unwrap_or(CAP_KB);
    if dir.exists() {
        fs::remove_dir_all(&dir)?;
    }
    let mut w = writer(&store, layout, &dir, level, block_kb * 1024, cap_kb * 1024)?;
    let mut n = 0u64;
    let mut read_secs = 0.0;
    let t0 = Instant::now();
    for (day, path) in prepare::day_files(&recs)? {
        w.begin_day(day)?;
        let mut last = Instant::now();
        prepare::read_day(&path, |r| {
            read_secs += last.elapsed().as_secs_f64();
            n += 1;
            w.push(&r)?;
            last = Instant::now();
            Ok(())
        })?;
        w.end_day()?;
    }
    let notes = w.finish()?;
    let secs = t0.elapsed().as_secs_f64() - read_secs;
    let bytes = dir_bytes(&dir)?;
    Ok(json!({
        "phase": "ingest", "store": store, "layout": layout.name(), "level": level, "block_kb": block_kb, "cap_kb": cap_kb,
        "records": n, "seconds": secs, "records_per_second": n as f64 / secs,
        "bytes": bytes, "bytes_per_record": bytes as f64 / n.max(1) as f64,
        "peak_rss_bytes": mem::peak_rss(), "notes": notes,
    }))
}

/// Picks `n` traces and `n` sessions spread evenly over the corpus and records the digest
/// every store must return for them.
fn cmd_sample(args: &[String]) -> io::Result<J> {
    let recs = PathBuf::from(need(args, "--recs")?);
    let n: usize = arg(args, "--n").and_then(|v| v.parse().ok()).unwrap_or(300);
    let mut traces: Vec<[u8; 16]> = Vec::new();
    let mut sessions: Vec<String> = Vec::new();
    let mut seen_t = std::collections::HashSet::new();
    let mut seen_s = std::collections::HashSet::new();
    for (_, p) in prepare::day_files(&recs)? {
        prepare::read_day(&p, |r| {
            if seen_t.insert(r.trace_id) {
                traces.push(r.trace_id);
            }
            if !r.session.is_empty() && seen_s.insert(r.session.clone()) {
                sessions.push(r.session.clone());
            }
            Ok(())
        })?;
    }
    let pick_t: Vec<[u8; 16]> = spread(&traces, n);
    let pick_s: Vec<String> = spread(&sessions, n);
    let want_t: std::collections::HashSet<[u8; 16]> = pick_t.iter().copied().collect();
    let want_s: std::collections::HashSet<&str> = pick_s.iter().map(String::as_str).collect();
    let mut by_t: HashMap<[u8; 16], Vec<Rec>> = HashMap::new();
    let mut by_s: HashMap<String, (u64, [u8; 16])> = HashMap::new();
    for (_, p) in prepare::day_files(&recs)? {
        prepare::read_day(&p, |r| {
            if want_t.contains(&r.trace_id) {
                by_t.entry(r.trace_id).or_default().push(r.clone());
            }
            if want_s.contains(r.session.as_str()) {
                let e = by_s.entry(r.session.clone()).or_insert((0, [0; 16]));
                let (_, d) = digest(std::slice::from_ref(&r));
                e.0 += 1;
                for (a, b) in e.1.iter_mut().zip(d) {
                    *a ^= b;
                }
            }
            Ok(())
        })?;
    }
    let mut out = Vec::new();
    put_var(&mut out, pick_t.len() as u64);
    for t in &pick_t {
        let (c, d) = digest(by_t.get(t).map_or(&[][..], Vec::as_slice));
        out.extend_from_slice(t);
        put_var(&mut out, c);
        out.extend_from_slice(&d);
    }
    put_var(&mut out, pick_s.len() as u64);
    for s in &pick_s {
        let (c, d) = by_s.get(s).copied().unwrap_or_default();
        put_bytes(&mut out, s.as_bytes());
        put_var(&mut out, c);
        out.extend_from_slice(&d);
    }
    fs::write(recs.join("sample.bin"), out)?;
    Ok(
        json!({"phase": "sample", "traces_total": traces.len(), "sessions_total": sessions.len(), "picked": [pick_t.len(), pick_s.len()]}),
    )
}

fn spread<T: Clone>(v: &[T], n: usize) -> Vec<T> {
    if v.len() <= n {
        return v.to_vec();
    }
    (0..n).map(|i| v[i * v.len() / n].clone()).collect()
}

fn pct(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let i = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[i]
}

fn latency(mut v: Vec<f64>) -> J {
    v.sort_by(f64::total_cmp);
    let mean = v.iter().sum::<f64>() / v.len().max(1) as f64;
    json!({"n": v.len(), "p50_ms": pct(&v, 0.5), "p90_ms": pct(&v, 0.9), "p99_ms": pct(&v, 0.99), "max_ms": pct(&v, 1.0), "mean_ms": mean})
}

fn cmd_query(args: &[String]) -> io::Result<J> {
    let recs = PathBuf::from(need(args, "--recs")?);
    let store = need(args, "--store")?;
    let layout = layout_of(&arg(args, "--layout").unwrap_or_else(|| "dedup".into()))?;
    let dir = PathBuf::from(need(args, "--dir")?);
    let b = fs::read(recs.join("sample.bin"))?;
    let mut r = Reader::new(&b);
    let mut traces = Vec::new();
    for _ in 0..r.var()? {
        let mut t = [0u8; 16];
        t.copy_from_slice(r.take(16)?);
        let c = r.var()?;
        let mut d = [0u8; 16];
        d.copy_from_slice(r.take(16)?);
        traces.push((t, c, d));
    }
    let mut sessions = Vec::new();
    for _ in 0..r.var()? {
        let s = r.string()?;
        let c = r.var()?;
        let mut d = [0u8; 16];
        d.copy_from_slice(r.take(16)?);
        sessions.push((s, c, d));
    }
    let t_open = Instant::now();
    let mut q = query(&store, layout, &dir)?;
    let open_ms = t_open.elapsed().as_secs_f64() * 1e3;
    let rss_open = mem::peak_rss();
    let mut wrong = 0u64;
    let mut tl = Vec::new();
    let mut spans_t = 0u64;
    for (t, c, d) in &traces {
        let t0 = Instant::now();
        let mut got = Digest::default();
        q.trace(t, &mut |r| {
            got.add(&r);
            Ok(())
        })?;
        tl.push(t0.elapsed().as_secs_f64() * 1e3);
        spans_t += got.0;
        if (got.0, got.1) != (*c, *d) {
            wrong += 1;
        }
    }
    let mut sl = Vec::new();
    let mut spans_s = 0u64;
    for (s, c, d) in &sessions {
        let t0 = Instant::now();
        let mut got = Digest::default();
        q.session(s, &mut |r| {
            got.add(&r);
            Ok(())
        })?;
        sl.push(t0.elapsed().as_secs_f64() * 1e3);
        spans_s += got.0;
        if (got.0, got.1) != (*c, *d) {
            wrong += 1;
        }
    }
    Ok(json!({
        "phase": "query", "store": store, "layout": layout.name(),
        "open_ms": open_ms, "peak_rss_after_open_bytes": rss_open,
        "trace": latency(tl), "trace_spans_returned": spans_t,
        "session": latency(sl), "session_spans_returned": spans_s,
        "wrong_results": wrong, "peak_rss_bytes": mem::peak_rss(),
    }))
}

fn child(exe: &Path, args: &[&str]) -> io::Result<J> {
    let out = Command::new(exe).args(args).output()?;
    if !out.status.success() {
        return Err(io::Error::other(format!(
            "{args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        )));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let last = text.lines().last().unwrap_or("null");
    serde_json::from_str(last).map_err(io::Error::other)
}

fn cmd_all(args: &[String]) -> io::Result<J> {
    let recs = need(args, "--recs")?;
    let work = PathBuf::from(need(args, "--work")?);
    let level = arg(args, "--level").unwrap_or_else(|| "19".into());
    let stores = arg(args, "--stores").unwrap_or_else(|| "custom,parquet,sqlite,vortex".into());
    let keep = args.iter().any(|a| a == "--keep");
    let block_kb =
        arg(args, "--block-kb").unwrap_or_else(|| (custom::BLOCK_BYTES / 1024).to_string());
    let cap_kb = arg(args, "--cap-kb").unwrap_or_else(|| CAP_KB.to_string());
    fs::create_dir_all(&work)?;
    let exe = std::env::current_exe()?;
    if !Path::new(&recs).join("sample.bin").exists() {
        child(&exe, &["sample", "--recs", &recs])?;
    }
    let results_path = work.join("results.json");
    let mut results: Vec<J> = fs::read(&results_path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    for store in stores.split(',') {
        let layouts: &[&str] = if store == "custom" || store == "engine" {
            &["dedup"]
        } else {
            &["raw", "dedup"]
        };
        for layout in layouts {
            let dir = work.join(format!("{store}-{layout}"));
            let d = dir.to_string_lossy().to_string();
            eprintln!("{store} {layout}: ingest");
            let ing = child(
                &exe,
                &[
                    "ingest",
                    "--recs",
                    &recs,
                    "--store",
                    store,
                    "--layout",
                    layout,
                    "--dir",
                    &d,
                    "--level",
                    &level,
                    "--block-kb",
                    &block_kb,
                    "--cap-kb",
                    &cap_kb,
                ],
            );
            let ing = match ing {
                Ok(v) => v,
                Err(e) => {
                    json!({"phase": "ingest", "store": store, "layout": layout, "error": e.to_string()})
                }
            };
            eprintln!("{ing}");
            let failed = ing.get("error").is_some();
            results.retain(|r| !(r["store"] == *store && r["layout"] == *layout));
            let mut entry = json!({"store": store, "layout": layout, "ingest": ing});
            if !failed {
                eprintln!("{store} {layout}: query");
                let q = child(
                    &exe,
                    &[
                        "query", "--recs", &recs, "--store", store, "--layout", layout, "--dir", &d,
                    ],
                )
                .unwrap_or_else(|e| json!({"phase": "query", "error": e.to_string()}));
                eprintln!("{q}");
                entry["query"] = q;
            }
            results.push(entry);
            fs::write(
                &results_path,
                serde_json::to_vec_pretty(&results).map_err(io::Error::other)?,
            )?;
            if !keep {
                let _ = fs::remove_dir_all(&dir);
            }
        }
    }
    Ok(json!({"phase": "all", "results": results_path.display().to_string()}))
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let res = match args.first().map(String::as_str) {
        Some("prepare") => need(&args, "--corpus").and_then(|c| {
            need(&args, "--out").and_then(|o| prepare::run(Path::new(&c), Path::new(&o)))
        }),
        Some("sample") => cmd_sample(&args),
        Some("ingest") => cmd_ingest(&args),
        Some("query") => cmd_query(&args),
        Some("all") => cmd_all(&args),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "usage: qulight-storage-bench prepare|sample|ingest|query|all (see the crate docs)",
        )),
    };
    match res {
        Ok(v) => {
            println!("{v}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}
