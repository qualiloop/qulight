//! Spans older than their project keeps are not stored; the operator is told, the first
//! time and then at most once a minute, with the count so far.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "test code fails loudly"
)]

use crate::common;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use common::{T0, config};
use qulight_store::day::NS_PER_DAY;
use qulight_store::fault::Faults;
use qulight_store::{Engine, SpanRecord, SpanStore};

fn span(i: u8, at: u64) -> SpanRecord {
    SpanRecord {
        trace_id: [i; 16],
        span_id: [i; 8],
        name: "old".into(),
        start: at,
        end: at + 5,
        attrs: "{}".into(),
        ..SpanRecord::default()
    }
}

#[test]
fn spans_past_retention_are_told_once_a_minute() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(AtomicU64::new(T0 + 10 * NS_PER_DAY));
    let told: Arc<Mutex<Vec<String>>> = Arc::default();
    let mut cfg = config(dir.path(), Faults::none());
    let c = Arc::clone(&clock);
    cfg.clock = Arc::new(move || c.load(Ordering::SeqCst));
    let t = Arc::clone(&told);
    cfg.warn = Some(Arc::new(move |m: &str| {
        t.lock().unwrap().push(m.to_owned());
    }));
    cfg.retention_days = 2;
    let (e, _) = Engine::open(cfg).unwrap();
    let old = T0 + 5 * NS_PER_DAY;
    e.append(1, old, (0..5).map(|i| span(i, old)).collect())
        .unwrap();
    assert_eq!(e.stats().spans_past_retention, 5);
    let lines = told.lock().unwrap().clone();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].starts_with("1 span(s) since start were older than"),
        "{}",
        lines[0]
    );
    assert!(
        lines[0].contains("project 1 keeps days from 20261209"),
        "{}",
        lines[0]
    );
    assert!(!lines[0].contains("  "), "{}", lines[0]);
    // Within the minute: counted, not told.
    clock.fetch_add(59_000_000_000, Ordering::SeqCst);
    e.append(1, old, vec![span(9, old)]).unwrap();
    assert_eq!(told.lock().unwrap().len(), 1);
    // A minute on: told again, with the count so far.
    clock.fetch_add(1_000_000_000, Ordering::SeqCst);
    e.append(1, old, vec![span(10, old)]).unwrap();
    let lines = told.lock().unwrap().clone();
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(lines[1].starts_with("7 span(s)"), "{}", lines[1]);
    assert_eq!(e.stats().spans_past_retention, 7);
}
