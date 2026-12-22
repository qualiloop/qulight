//! The real span store (`qulight-store`) behind the harness traits, so the chosen format
//! is measured as it ships: write buffer capped by bytes, part files, daily sealing with
//! a trained dictionary, fuse filters and streamed lookups.

use std::collections::BTreeSet;
use std::io;
use std::path::Path;

use qulight_store::day::NS_PER_DAY;
use qulight_store::{Engine, SpanRecord, SpanStore, StoreConfig};

use crate::rec::Rec;
use crate::store::{Query, Sink, Writer};

const PROJECT: i64 = 1;

/// With `QULIGHT_BENCH_PHASES` set (Linux only), prints the peak RSS of each phase to
/// stderr and resets the peak, to show which step needs the memory.
fn phase(name: &str) {
    if std::env::var_os("QULIGHT_BENCH_PHASES").is_none() {
        return;
    }
    eprintln!(
        "phase {name}: peak {:.1} MiB",
        crate::mem::peak_rss() as f64 / 1_048_576.0
    );
    let _ = std::fs::write("/proc/self/clear_refs", "5");
}
/// Bytes of spans handed to the engine per append (about one export request).
const BATCH_BYTES: usize = 1 << 20;

fn err(e: qulight_store::Error) -> io::Error {
    io::Error::other(e.to_string())
}

fn config(dir: &Path, buffer_bytes: usize) -> StoreConfig {
    let mut c = StoreConfig::new(dir.join("store"), dir.join("wal"));
    c.background = false;
    c.buffer_bytes = buffer_bytes;
    c
}

fn to_span(r: &Rec) -> SpanRecord {
    SpanRecord {
        trace_id: r.trace_id,
        span_id: r.span_id,
        parent_id: r.parent_id,
        session: r.session.clone(),
        name: r.name.clone(),
        service: r.service.clone(),
        source: r.source.clone(),
        kind: r.obs_kind.clone(),
        operation: r.operation.clone(),
        provider: r.provider.clone(),
        model: r.model.clone(),
        span_kind: r.span_kind,
        status: r.status,
        start: r.start,
        end: r.end,
        tokens: r.tokens,
        cost: r.cost,
        attrs: r.attrs.clone(),
        items: r.items.clone(),
        ..SpanRecord::default()
    }
}

fn to_rec(s: SpanRecord) -> Rec {
    Rec {
        trace_id: s.trace_id,
        span_id: s.span_id,
        parent_id: s.parent_id,
        session: s.session,
        name: s.name,
        service: s.service,
        source: s.source,
        obs_kind: s.kind,
        operation: s.operation,
        provider: s.provider,
        model: s.model,
        span_kind: s.span_kind,
        status: s.status,
        start: s.start,
        end: s.end,
        tokens: s.tokens,
        cost: s.cost,
        attrs: s.attrs,
        items: s.items,
    }
}

/// Feeds the engine one day at a time, then flushes and seals that day.
pub struct EngineWriter {
    engine: Engine,
    batch: Vec<SpanRecord>,
    batch_bytes: usize,
    days: BTreeSet<u32>,
}

impl EngineWriter {
    pub fn create(dir: &Path, buffer_bytes: usize) -> io::Result<Self> {
        let (engine, _) = Engine::open(config(dir, buffer_bytes)).map_err(err)?;
        Ok(Self {
            engine,
            batch: Vec::new(),
            batch_bytes: 0,
            days: BTreeSet::new(),
        })
    }

    fn send(&mut self) -> io::Result<()> {
        if self.batch.is_empty() {
            return Ok(());
        }
        let received = self.batch.iter().map(|r| r.start).max().unwrap_or(0);
        let batch = std::mem::take(&mut self.batch);
        self.batch_bytes = 0;
        self.engine.append(PROJECT, received, batch).map_err(err)
    }
}

impl Writer for EngineWriter {
    fn begin_day(&mut self, _day: u64) -> io::Result<()> {
        Ok(())
    }

    fn push(&mut self, rec: &Rec) -> io::Result<()> {
        self.days
            .insert(u32::try_from(rec.start / NS_PER_DAY).unwrap_or(0));
        let span = to_span(rec);
        self.batch_bytes += span.approx_bytes();
        self.batch.push(span);
        if self.batch_bytes >= BATCH_BYTES {
            self.send()?;
        }
        Ok(())
    }

    fn end_day(&mut self) -> io::Result<()> {
        self.send()?;
        phase("append");
        self.engine.flush().map_err(err)?;
        phase("flush");
        for day in std::mem::take(&mut self.days) {
            self.engine.seal(PROJECT, day).map_err(err)?;
            phase("seal");
        }
        Ok(())
    }

    fn finish(&mut self) -> io::Result<serde_json::Value> {
        self.send()?;
        self.engine.flush().map_err(err)?;
        let s = self.engine.stats();
        let disk = self.engine.disk_bytes();
        self.engine.close().map_err(err)?;
        Ok(serde_json::json!({
            "spans": s.spans,
            "flushes": s.flushes,
            "seals": s.seals,
            "files": s.files,
            "store_bytes": disk,
        }))
    }
}

/// Lookups through the engine, streamed one span at a time.
pub struct EngineQuery {
    engine: Engine,
}

impl EngineQuery {
    pub fn open(dir: &Path) -> io::Result<Self> {
        let (engine, _) = Engine::open(config(dir, 4 << 20)).map_err(err)?;
        Ok(Self { engine })
    }
}

impl Query for EngineQuery {
    fn trace(&mut self, id: &[u8; 16], sink: &mut Sink<'_>) -> io::Result<()> {
        let mut failed = None;
        self.engine
            .trace(PROJECT, id, &mut |s| {
                if failed.is_none() {
                    failed = sink(to_rec(s)).err();
                }
                Ok(())
            })
            .map_err(err)?;
        failed.map_or(Ok(()), Err)
    }

    fn session(&mut self, id: &str, sink: &mut Sink<'_>) -> io::Result<()> {
        let mut failed = None;
        self.engine
            .session(PROJECT, id, &mut |s| {
                if failed.is_none() {
                    failed = sink(to_rec(s)).err();
                }
                Ok(())
            })
            .map_err(err)?;
        failed.map_or(Ok(()), Err)
    }
}
