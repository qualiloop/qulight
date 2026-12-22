//! Live tail: new spans as Server-Sent Events, for the web UI and `curl -N`.
//!
//! The store tells [`Hub`] about each span as it is added (an observer on the engine). With
//! nobody listening that costs one atomic load per span. Each listener has a bounded
//! queue; a listener that falls behind loses spans and is told how many. Its stream sends
//! the spans in batches (one event every [`BATCH_EVERY`] at most), a comment every
//! [`KEEPALIVE`] so proxies keep it open and a closed client is noticed, and ends after
//! [`MAX_STREAM`] (`EventSource` reconnects by itself).

use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use bytes::Bytes;
use qulight_store::SpanRecord;
use qulight_store::record::to_hex;
use serde_json::{Value as Json, json};
use tokio::sync::mpsc;

use crate::params::format_time;
use crate::query::{Filter, ms, round_usd};
use crate::view::status_name;

/// Listeners at the same time; more are refused with 503.
pub const MAX_LISTENERS: usize = 32;
/// Spans queued per listener before it starts losing them.
pub const QUEUE: usize = 4096;
/// Most spans in one event.
pub const MAX_BATCH: usize = 500;
/// Shortest time between two events of one listener.
pub const BATCH_EVERY: Duration = Duration::from_millis(250);
/// Time between keep-alive comments.
pub const KEEPALIVE: Duration = Duration::from_secs(15);
/// Longest life of one stream.
pub const MAX_STREAM: Duration = Duration::from_secs(600);

/// The fields of a span a tail sends (no content, no metadata).
#[derive(Debug, Clone)]
pub struct TailSpan {
    trace_id: [u8; 16],
    span_id: [u8; 8],
    parent_id: [u8; 8],
    session: String,
    name: String,
    kind: String,
    model: String,
    provider: String,
    service: String,
    source: String,
    status: u8,
    start: u64,
    end: u64,
    /// No end time sent (`FLAG_NO_END`).
    no_end: bool,
    /// No price known (`FLAG_NO_PRICE`).
    no_price: bool,
    tokens: [u64; 2],
    cost: f64,
}

impl TailSpan {
    fn of(r: &SpanRecord) -> Self {
        Self {
            trace_id: r.trace_id,
            span_id: r.span_id,
            parent_id: r.parent_id,
            session: r.session.clone(),
            name: r.name.clone(),
            kind: r.kind.clone(),
            model: r.model.clone(),
            provider: r.provider.clone(),
            service: r.service.clone(),
            source: r.source.clone(),
            status: r.status,
            start: r.start,
            end: r.end,
            no_end: r.flags & qulight_store::record::FLAG_NO_END != 0,
            no_price: !r.cost_known(),
            tokens: [r.tokens[0], r.tokens[1]],
            cost: r.cost,
        }
    }

    fn to_json(&self) -> Json {
        let opt = |s: &str| {
            if s.is_empty() { Json::Null } else { json!(s) }
        };
        json!({
            "trace_id": to_hex(&self.trace_id),
            "span_id": to_hex(&self.span_id),
            "parent_span_id": if self.parent_id == [0; 8] { Json::Null } else { json!(to_hex(&self.parent_id)) },
            "session_id": opt(&self.session),
            "name": self.name,
            "kind": self.kind,
            "model": opt(&self.model),
            "provider": opt(&self.provider),
            "service": opt(&self.service),
            "source": self.source,
            "status": status_name(self.status),
            "start_time": format_time(self.start),
            "duration_ms": if self.no_end { Json::Null } else { json!(ms(self.end.saturating_sub(self.start))) },
            "input_tokens": self.tokens[0],
            "output_tokens": self.tokens[1],
            "cost_usd": if self.no_price { Json::Null } else { json!(round_usd(self.cost)) },
        })
    }
}

struct Listener {
    id: u64,
    project: i64,
    filter: Filter,
    tx: mpsc::Sender<TailSpan>,
    lost: Arc<AtomicU64>,
}

/// The listeners of all tails.
#[derive(Default)]
pub struct Hub {
    closed: std::sync::atomic::AtomicBool,
    count: AtomicUsize,
    next_id: AtomicU64,
    listeners: Mutex<Vec<Listener>>,
}

impl std::fmt::Debug for Hub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Hub")
            .field("listeners", &self.count.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl Hub {
    /// Listeners now.
    #[must_use]
    pub fn listeners(&self) -> usize {
        self.count.load(Ordering::Relaxed)
    }

    /// Tells the listeners of `project` about a new span. Never blocks.
    pub fn span(&self, project: i64, r: &SpanRecord) {
        if self.count.load(Ordering::Relaxed) == 0 {
            return;
        }
        let list = self
            .listeners
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut copy: Option<TailSpan> = None;
        for l in list.iter() {
            if l.project != project || !l.filter.span_selected(r) {
                continue;
            }
            let s = copy.get_or_insert_with(|| TailSpan::of(r)).clone();
            if l.tx.try_send(s).is_err() {
                l.lost.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Ends every tail (their streams finish) and refuses new ones: for server shutdown.
    pub fn close(&self) {
        self.closed.store(true, Ordering::Relaxed);
        let mut list = self
            .listeners
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        list.clear();
        self.count.store(0, Ordering::Relaxed);
    }

    fn add(
        &self,
        project: i64,
        filter: Filter,
    ) -> Option<(u64, mpsc::Receiver<TailSpan>, Arc<AtomicU64>)> {
        let mut list = self
            .listeners
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if list.len() >= MAX_LISTENERS || self.closed.load(Ordering::Relaxed) {
            return None;
        }
        let (tx, rx) = mpsc::channel(QUEUE);
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let dropped = Arc::new(AtomicU64::new(0));
        list.push(Listener {
            id,
            project,
            filter,
            tx,
            lost: Arc::clone(&dropped),
        });
        self.count.store(list.len(), Ordering::Relaxed);
        Some((id, rx, dropped))
    }

    fn remove(&self, id: u64) {
        let mut list = self
            .listeners
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        list.retain(|l| l.id != id);
        self.count.store(list.len(), Ordering::Relaxed);
    }

    /// Starts a listener and returns its event stream, or `None` when there are already
    /// [`MAX_LISTENERS`]. Must be called inside a Tokio runtime.
    pub fn subscribe(
        self: &Arc<Self>,
        project: i64,
        filter: Filter,
        stall: Duration,
    ) -> Option<mpsc::Receiver<Bytes>> {
        let (id, mut spans, lost) = self.add(project, filter)?;
        let (out, rx) = mpsc::channel::<Bytes>(4);
        let hub = Arc::clone(self);
        tokio::spawn(async move {
            let started = tokio::time::Instant::now();
            // Tells the client the stream is open, and how long to wait before reconnecting.
            // A client that stops reading is dropped after `stall`, like one that closed.
            let mut ok =
                send_within(&out, Bytes::from_static(b"retry: 2000\n: open\n\n"), stall).await;
            let mut reported = 0u64;
            while ok && started.elapsed() < MAX_STREAM {
                let first = tokio::time::timeout(KEEPALIVE, spans.recv()).await;
                let mut batch = match first {
                    Ok(Some(s)) => vec![s],
                    Ok(None) => break,
                    Err(_) => {
                        ok =
                            send_within(&out, Bytes::from_static(b": keep-alive\n\n"), stall).await;
                        continue;
                    }
                };
                // Gather what else arrives shortly, so a burst is one event, not hundreds.
                tokio::time::sleep(BATCH_EVERY).await;
                while batch.len() < MAX_BATCH {
                    match spans.try_recv() {
                        Ok(s) => batch.push(s),
                        Err(_) => break,
                    }
                }
                let mut text = String::with_capacity(batch.len() * 400 + 64);
                let now_lost = lost.load(Ordering::Relaxed);
                if now_lost > reported {
                    let _ = write!(
                        text,
                        "event: lost\ndata: {{\"spans\":{}}}\n\n",
                        now_lost - reported
                    );
                    reported = now_lost;
                }
                let data: Vec<Json> = batch.iter().map(TailSpan::to_json).collect();
                text.push_str("event: spans\ndata: ");
                text.push_str(&Json::Array(data).to_string());
                text.push_str("\n\n");
                ok = send_within(&out, Bytes::from(text), stall).await;
            }
            hub.remove(id);
        });
        Some(rx)
    }
}

/// Sends one chunk; false when the client closed the stream or took longer than `stall`
/// to make room (it stopped reading without closing), so its slot is given back.
async fn send_within(out: &mpsc::Sender<Bytes>, chunk: Bytes, stall: Duration) -> bool {
    matches!(
        tokio::time::timeout(stall, out.send(chunk)).await,
        Ok(Ok(()))
    )
}
