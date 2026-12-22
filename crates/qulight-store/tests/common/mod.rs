//! Shared helpers for the engine tests: synthetic OTLP requests, a log writer, and
//! comparison of what the engine returns with what was sent.

#![allow(
    dead_code,
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    reason = "test code fails loudly and uses small numbers; each test file uses a different part"
)]

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use bytes::Bytes;
use qulight_normalise::Normaliser;
use qulight_store::day::NS_PER_DAY;
use qulight_store::fault::Faults;
use qulight_store::record::to_hex;
use qulight_store::{Engine, SpanRecord, SpanStore, StoreConfig};
use qulight_wal::record::{Encoding, RecordHeader, Signal};
use qulight_wal::{Wal, WalConfig};

/// Start of the synthetic data: 2026-12-01.
pub(crate) const T0: u64 = 20_788 * NS_PER_DAY;

/// A small deterministic generator.
pub(crate) struct Rng(pub(crate) u64);

impl Rng {
    pub(crate) fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    pub(crate) fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

/// Text of about `len` bytes, from a small vocabulary so it compresses like prose.
pub(crate) fn text(rng: &mut Rng, len: usize) -> String {
    const WORDS: &[&str] = &[
        "the",
        "model",
        "returns",
        "a",
        "tool",
        "call",
        "with",
        "arguments",
        "for",
        "file",
        "search",
        "and",
        "then",
        "reads",
        "output",
        "lines",
        "error",
        "fixed",
        "test",
        "passes",
    ];
    let mut s = String::with_capacity(len + 16);
    while s.len() < len {
        s.push_str(WORDS[rng.below(WORDS.len() as u64) as usize]);
        s.push(' ');
    }
    s
}

/// One conversation: `turns` chat spans in one trace and session, each repeating the
/// history so far (the case dedup is for). `big` adds a large tool output to the last
/// turn (the chunking case).
pub(crate) fn conversation_json(
    rng: &mut Rng,
    session: &str,
    day: u64,
    turns: usize,
    big: usize,
) -> String {
    let trace = format!("{:016x}{:016x}", rng.next(), rng.next());
    let mut spans = Vec::new();
    let mut history: Vec<serde_json::Value> = vec![serde_json::json!({
        "role": "system", "parts": [{"type": "text", "content": "You are a coding agent."}]
    })];
    let start = T0 + day * NS_PER_DAY + rng.below(NS_PER_DAY / 2);
    for t in 0..turns {
        let n = 200 + rng.below(400) as usize;
        let mut user = text(rng, n);
        if t + 1 == turns && big > 0 {
            user.push_str(&text(rng, big));
        }
        history.push(
            serde_json::json!({"role": "user", "parts": [{"type": "text", "content": user}]}),
        );
        let n = 100 + rng.below(300) as usize;
        let answer = text(rng, n);
        let out = serde_json::json!([{"role": "assistant", "parts": [{"type": "text", "content": answer}]}]);
        let s = start + t as u64 * 1_000_000_000;
        spans.push(serde_json::json!({
            "traceId": trace,
            "spanId": format!("{:016x}", rng.next()),
            "name": "chat claude-x",
            "kind": 3,
            "startTimeUnixNano": s.to_string(),
            "endTimeUnixNano": (s + 500_000_000).to_string(),
            "attributes": [
                {"key": "gen_ai.operation.name", "value": {"stringValue": "chat"}},
                {"key": "gen_ai.provider.name", "value": {"stringValue": "anthropic"}},
                {"key": "gen_ai.request.model", "value": {"stringValue": "claude-x"}},
                {"key": "gen_ai.conversation.id", "value": {"stringValue": session}},
                {"key": "gen_ai.input.messages", "value": {"stringValue": serde_json::Value::Array(history.clone()).to_string()}},
                {"key": "gen_ai.output.messages", "value": {"stringValue": out.to_string()}},
                {"key": "gen_ai.usage.input_tokens", "value": {"intValue": (100 * (t + 1)).to_string()}},
                {"key": "gen_ai.usage.output_tokens", "value": {"intValue": "50"}},
            ],
        }));
        history.push(serde_json::json!({"role": "assistant", "parts": [{"type": "text", "content": answer}]}));
    }
    serde_json::json!({"resourceSpans": [{
        "resource": {"attributes": [{"key": "service.name", "value": {"stringValue": "agent"}}]},
        "scopeSpans": [{"scope": {"name": "test"}, "spans": spans}],
    }]})
    .to_string()
}

/// A log payload: header plus OTLP/JSON trace body.
pub(crate) fn payload(project: i64, received: u64, body: &str) -> Vec<u8> {
    payload_of(Signal::Traces, project, received, body)
}

/// A log payload of any signal, OTLP/JSON.
pub(crate) fn payload_of(signal: Signal, project: i64, received: u64, body: &str) -> Vec<u8> {
    let mut p = RecordHeader {
        signal,
        encoding: Encoding::Json,
        project_id: project,
        received_unix_nanos: received,
    }
    .encode()
    .to_vec();
    p.extend_from_slice(body.as_bytes());
    p
}

/// Opens a log in `dir` with small segments, so trimming is exercised.
pub(crate) fn open_wal(dir: &Path) -> Wal {
    let mut c = WalConfig::new(dir);
    c.segment_bytes = 256 * 1024;
    Wal::open(&c).expect("open wal").0
}

/// Appends payloads and returns the records each decodes to, by project.
pub(crate) fn write_log(wal: &Wal, payloads: &[Vec<u8>]) -> BTreeMap<i64, Vec<SpanRecord>> {
    let norm = Normaliser::new();
    let mut want: BTreeMap<i64, Vec<SpanRecord>> = BTreeMap::new();
    for p in payloads {
        wal.append_blocking(vec![Bytes::copy_from_slice(p)])
            .expect("append");
        let d = qulight_store::otlp::decode(&norm, p).expect("decode");
        want.entry(d.project).or_default().extend(d.spans);
    }
    want
}

/// Engine settings for tests: no thread, small buffers and blocks so every path runs.
pub(crate) fn config(root: &Path, faults: Faults) -> StoreConfig {
    let mut c = StoreConfig::new(root.join("store"), root.join("wal"));
    c.background = false;
    c.buffer_bytes = 48 * 1024;
    c.part_block_bytes = 8 * 1024;
    c.sealed_block_bytes = 32 * 1024;
    c.group_rows = 16;
    c.group_bytes = 16 * 1024;
    c.sort_bytes = 24 * 1024;
    c.chunk_threshold = 4 * 1024;
    c.train_bytes = 64 * 1024;
    c.dict_bytes = 4 * 1024;
    c.faults = Arc::new(faults);
    c.clock = Arc::new(|| T0 + 40 * NS_PER_DAY);
    c
}

/// Sort key that makes result lists comparable.
pub(crate) fn key(r: &SpanRecord) -> (String, String, u64) {
    (to_hex(&r.trace_id), to_hex(&r.span_id), r.start)
}

pub(crate) fn sorted(mut v: Vec<SpanRecord>) -> Vec<SpanRecord> {
    v.sort_by_key(key);
    v
}

/// Checks that results come by start time.
fn in_time_order(got: &[SpanRecord], what: &str) {
    assert!(
        got.windows(2).all(|w| w[0].start <= w[1].start),
        "{what}: results not in time order"
    );
}

/// Checks that every trace and session of `want` reads back exactly, by start time, with
/// fragments merged into their spans.
pub(crate) fn check_all(engine: &Engine, want: &BTreeMap<i64, Vec<SpanRecord>>) {
    for (project, recs) in want {
        let recs = &qulight_store::merge::merge_fragments(recs.clone());
        let mut by_trace: BTreeMap<[u8; 16], Vec<SpanRecord>> = BTreeMap::new();
        let mut by_session: BTreeMap<String, Vec<SpanRecord>> = BTreeMap::new();
        for r in recs {
            by_trace.entry(r.trace_id).or_default().push(r.clone());
            if !r.session.is_empty() {
                by_session
                    .entry(r.session.clone())
                    .or_default()
                    .push(r.clone());
            }
        }
        for (t, exp) in by_trace {
            let mut got = Vec::new();
            engine
                .trace(*project, &t, &mut |r| {
                    got.push(r);
                    Ok(())
                })
                .expect("trace lookup");
            in_time_order(&got, "trace");
            assert_eq!(sorted(got), sorted(exp), "trace {}", to_hex(&t));
        }
        for (s, exp) in by_session {
            let mut got = Vec::new();
            engine
                .session(*project, &s, &mut |r| {
                    got.push(r);
                    Ok(())
                })
                .expect("session lookup");
            in_time_order(&got, "session");
            assert_eq!(got.len(), exp.len(), "session {s}");
            assert_eq!(sorted(got), sorted(exp), "session {s}");
        }
    }
}
