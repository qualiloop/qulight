//! A past day that keeps getting a few late spans is never idle for `seal_idle`; after
//! `seal_max_wait` it gets its digest and is sealed anyway, and spans that come later are
//! kept and sealed into the day again.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::cast_possible_truncation,
    reason = "test code fails loudly and uses small numbers"
)]

use crate::common;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use common::{Rng, T0, check_all, config, conversation_json, payload};
use qulight_normalise::Normaliser;
use qulight_store::day::NS_PER_DAY;
use qulight_store::fault::Faults;
use qulight_store::{Engine, SpanRecord, SpanStore};

const MINUTE: u64 = 60 * 1_000_000_000;
/// Day 0 of the test data, in days since the Unix epoch.
const DAY0: u32 = (T0 / NS_PER_DAY) as u32;

/// Sends one small conversation on day 0 at the clock's time.
fn late_span(engine: &Engine, rng: &mut Rng, now: u64, want: &mut BTreeMap<i64, Vec<SpanRecord>>) {
    let body = conversation_json(rng, "late", 0, 1, 0);
    let d = qulight_store::otlp::decode(&Normaliser::new(), &payload(1, now, &body)).unwrap();
    want.entry(1).or_default().extend(d.spans.iter().cloned());
    engine.append(1, d.received, d.spans).unwrap();
    engine.flush().unwrap();
}

#[test]
fn a_day_that_keeps_getting_late_spans_is_sealed_after_the_max_wait() {
    let dir = tempfile::tempdir().unwrap();
    // Day 0 ended two days ago: due for its digest and seal except that it is not idle.
    let clock = Arc::new(AtomicU64::new(T0 + 2 * NS_PER_DAY));
    let mut cfg = config(dir.path(), Faults::none());
    let c = Arc::clone(&clock);
    cfg.clock = Arc::new(move || c.load(Ordering::SeqCst));
    cfg.seal_idle = Duration::from_secs(600);
    cfg.seal_max_wait = Duration::from_secs(3600);
    let (engine, _) = Engine::open(cfg).unwrap();
    let mut rng = Rng(7);
    let mut want = BTreeMap::new();
    let unsealed = |e: &Engine| e.row_days(1, &[DAY0]).len();

    // A late span every 5 minutes: never 10 minutes idle.
    let mut minute = 0;
    let mut step = |e: &Engine, want: &mut BTreeMap<i64, Vec<SpanRecord>>, rng: &mut Rng| {
        let now = clock.fetch_add(5 * MINUTE, Ordering::SeqCst) + 5 * MINUTE;
        late_span(e, rng, now, want);
        e.tick().unwrap();
        minute += 5;
        minute
    };
    while step(&engine, &mut want, &mut rng) < 55 {
        assert_eq!(engine.stats().seals, 0, "sealed before the max wait");
        assert_eq!(unsealed(&engine), 1, "digested before the max wait");
    }
    // 60 minutes after the first late span: digest first, then the seal.
    for _ in 0..3 {
        step(&engine, &mut want, &mut rng);
        engine.tick().unwrap();
    }
    assert_eq!(engine.stats().seals, 1);
    check_all(&engine, &want);

    // Spans keep coming: kept in part files next to the sealed one, read with it, and
    // sealed into the day again once they waited as long.
    let before = engine.stats().seals;
    for _ in 0..6 {
        step(&engine, &mut want, &mut rng);
    }
    assert_eq!(engine.stats().seals, before, "sealed again too soon");
    assert!(unsealed(&engine) == 0, "the sealed day keeps its digest");
    check_all(&engine, &want);
    for _ in 0..8 {
        step(&engine, &mut want, &mut rng);
    }
    assert_eq!(engine.stats().seals, before + 1);
    check_all(&engine, &want);

    // Idle: sealed once more by the idle rule, everything there once.
    clock.fetch_add(15 * MINUTE, Ordering::SeqCst);
    engine.tick().unwrap();
    engine.tick().unwrap();
    assert_eq!(engine.stats().seals, before + 2);
    check_all(&engine, &want);
    let mut n = 0;
    engine
        .scan_day(1, DAY0, &|_| true, false, &mut |_| {
            n += 1;
            Ok(())
        })
        .unwrap();
    assert_eq!(n, want[&1].len());
    engine.close().unwrap();
}
