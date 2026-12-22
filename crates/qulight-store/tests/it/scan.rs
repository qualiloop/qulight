//! The read methods for queries: day scans, shared content items and trace days, from the
//! write buffer, part files and sealed files.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "test code fails loudly"
)]

use std::sync::Arc;

use qulight_store::day::NS_PER_DAY;
use qulight_store::engine::SharedSpan;
use qulight_store::{Engine, SpanRecord, SpanStore, StoreConfig};

const T0: u64 = 1_796_083_200_000_000_000;

fn open(dir: &std::path::Path) -> Engine {
    let mut cfg = StoreConfig::new(dir.join("store"), dir.join("wal"));
    cfg.background = false;
    cfg.clock = Arc::new(|| T0 + 30 * NS_PER_DAY);
    Engine::open(cfg).unwrap().0
}

/// A trace of `n` calls, each sending the whole history so far.
fn trace(id: u8, start: u64, n: usize) -> Vec<SpanRecord> {
    let mut history: Vec<Vec<u8>> = Vec::new();
    (0..n)
        .map(|k| {
            history.push(
                format!("{{\"t\":\"in\",\"n\":{k},\"pad\":\"{}\"}}", "x".repeat(100)).into_bytes(),
            );
            SpanRecord {
                trace_id: [id; 16],
                span_id: [u8::try_from(k).unwrap() + 1; 8],
                session: format!("s{id}"),
                name: "chat".into(),
                start: start + k as u64 * 1_000_000_000,
                items: history.clone(),
                ..SpanRecord::default()
            }
        })
        .collect()
}

fn scan(e: &Engine, day: u32, content: bool) -> Vec<SharedSpan> {
    let mut out = Vec::new();
    e.scan_day(1, day, &|r| r.trace_id == [1; 16], content, &mut |s| {
        out.push(s);
        Ok(())
    })
    .unwrap();
    out
}

fn check(e: &Engine) {
    let day = u32::try_from(T0 / NS_PER_DAY).unwrap();
    let spans = scan(e, day, true);
    assert_eq!(spans.len(), 5);
    // Every span has its whole history, and equal items are one allocation.
    let mut by_len: Vec<&SharedSpan> = spans.iter().collect();
    by_len.sort_by_key(|s| s.items.len());
    for (k, s) in by_len.iter().enumerate() {
        assert_eq!(s.items.len(), k + 1);
        assert!(s.items[0].starts_with(b"{\"t\":\"in\",\"n\":0"));
    }
    assert!(Arc::ptr_eq(&by_len[0].items[0], &by_len[4].items[0]));
    // Without content: same spans, no items.
    let bare = scan(e, day, false);
    assert_eq!(bare.len(), 5);
    assert!(bare.iter().all(|s| s.items.is_empty()));
    // Shared lookups match plain lookups.
    let mut plain = Vec::new();
    e.trace(1, &[2; 16], &mut |r| {
        plain.push(r);
        Ok(())
    })
    .unwrap();
    let mut shared = Vec::new();
    e.trace_shared(1, &[2; 16], &mut |s| {
        shared.push(s);
        Ok(())
    })
    .unwrap();
    let mut rows = Vec::new();
    e.trace_rows(1, &[2; 16], &mut |s| {
        rows.push(s);
        Ok(())
    })
    .unwrap();
    let mut sess = 0;
    e.session_shared(1, "s2", &mut |_| {
        sess += 1;
        Ok(())
    })
    .unwrap();
    assert_eq!((plain.len(), shared.len(), rows.len(), sess), (3, 3, 3, 3));
    let key = |r: &SpanRecord| r.span_id;
    plain.sort_by_key(key);
    shared.sort_by_key(|s| key(&s.rec));
    for (p, s) in plain.iter().zip(&shared) {
        let items: Vec<Vec<u8>> = s.items.iter().map(|i| i.to_vec()).collect();
        assert_eq!(p.items, items);
        assert_eq!(
            SpanRecord {
                items: Vec::new(),
                ..p.clone()
            },
            s.rec
        );
    }
    // Trace 2 crosses midnight: two days; trace 1 one day; unknown none.
    assert_eq!(e.trace_days(1, &[2; 16]).unwrap(), [day, day + 1]);
    assert_eq!(e.trace_days(1, &[1; 16]).unwrap(), [day]);
    assert_eq!(e.trace_days(1, &[9; 16]).unwrap(), Vec::<u32>::new());
    assert_eq!(e.trace_days(7, &[1; 16]).unwrap(), Vec::<u32>::new());
}

#[test]
fn scans_and_shared_reads_from_buffer_parts_and_sealed_days() {
    let dir = tempfile::tempdir().unwrap();
    let e = open(dir.path());
    // Received at the end of the first day, so no start is "more than a day after
    // receipt" (such spans are stored under the day they arrived).
    let received = T0 + NS_PER_DAY;
    e.append(1, received, trace(1, T0 + 3600 * 1_000_000_000, 5))
        .unwrap();
    e.append(1, received, trace(2, T0 + NS_PER_DAY - 1_500_000_000, 3))
        .unwrap();
    check(&e);
    e.flush().unwrap();
    check(&e);
    assert!(e.seal_all().unwrap() >= 2);
    check(&e);
}

/// An item found in the share cache must still be there when its span is built, even if
/// a big item in between made the cache start over.
#[test]
fn shared_items_survive_a_cache_restart() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = StoreConfig::new(dir.path().join("store"), dir.path().join("wal"));
    cfg.background = false;
    cfg.clock = Arc::new(|| T0 + 30 * NS_PER_DAY);
    cfg.chunk_threshold = 16 << 20;
    cfg.group_bytes = 64 << 20;
    cfg.buffer_bytes = 64 << 20;
    let e = Engine::open(cfg).unwrap().0;
    let small = b"{\"t\":\"in\",\"small\":1}".to_vec();
    let span = |id: u8, k: u8, items: Vec<Vec<u8>>| SpanRecord {
        trace_id: [id; 16],
        span_id: [k; 8],
        session: "s".into(),
        name: "chat".into(),
        start: T0 + u64::from(k) * 1_000_000_000,
        items,
        ..SpanRecord::default()
    };
    let received = T0 + NS_PER_DAY;
    e.append(1, received, vec![span(1, 1, vec![small.clone()])])
        .unwrap();
    e.flush().unwrap();
    // 5 MiB of text that does not compress away, then a span that uses the small item.
    let big: Vec<u8> = (0..5u32 << 20)
        .map(|i| b'a' + u8::try_from(i.wrapping_mul(2_654_435_761) >> 27).unwrap() % 26)
        .collect();
    e.append(
        1,
        received,
        vec![
            span(2, 2, vec![big.clone()]),
            span(3, 3, vec![small.clone()]),
        ],
    )
    .unwrap();
    e.flush().unwrap();
    let day = u32::try_from(T0 / NS_PER_DAY).unwrap();
    let mut got = Vec::new();
    e.scan_day(1, day, &|_| true, true, &mut |s| {
        got.push(s);
        Ok(())
    })
    .unwrap();
    got.sort_by_key(|s| s.rec.span_id);
    assert_eq!(got.len(), 3);
    assert_eq!(&*got[0].items[0], small.as_slice());
    assert_eq!(got[1].items[0].len(), big.len());
    assert_eq!(&*got[2].items[0], small.as_slice());
}
