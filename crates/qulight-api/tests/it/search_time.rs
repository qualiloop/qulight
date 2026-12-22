//! A text search that runs out of time returns a partial page and a cursor that goes on
//! from the day it stopped at, so following the cursors finds every match once.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::cast_precision_loss,
    reason = "test code fails loudly and uses small numbers"
)]

use crate::common;

use std::time::Instant;

use common::{SEC, T0, engine, id8, id16, msg};
use qulight_api::params::Query;
use qulight_api::query::{self, Filter};
use qulight_store::SpanRecord;
use qulight_store::day::NS_PER_DAY;

fn span(trace: u64, at: u64, text: &str) -> SpanRecord {
    SpanRecord {
        trace_id: id16(trace, 1),
        span_id: id8(trace),
        name: "chat".into(),
        kind: "llm".into(),
        start: at,
        end: at + SEC,
        attrs: "{}".into(),
        items: vec![msg("in", "user", text)],
        ..SpanRecord::default()
    }
}

#[test]
fn no_digest_walk_for_excluded_days_and_late_matches_still_appear() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path());
    for d in 0..3 {
        let at = T0 + d * NS_PER_DAY + SEC;
        e.append(1, at, vec![span(d + 1, at, "abcde and bcdef")])
            .unwrap();
    }
    e.seal_all().unwrap();
    // All four-byte sequences are present in one block. Only verification
    // of its contents can rule out the full needle.
    let f = Filter::parse(
        &Query::parse("from=2026-12-01&to=2026-12-05&q=abcdef"),
        T0 + 5 * NS_PER_DAY,
    )
    .unwrap();
    let before = query::day_lists_on_this_thread();
    let p = query::list_traces(&e, 1, &f, None, 20).unwrap();
    assert!(p.rows.is_empty());
    assert_eq!(query::day_lists_on_this_thread(), before);
    let at = T0 + NS_PER_DAY + SEC;
    e.append(1, at, vec![span(10, at, "prefixaBCDefsuffix")])
        .unwrap();
    for _ in 0..2 {
        let p = query::list_traces(&e, 1, &f, None, 20).unwrap();
        assert_eq!(p.rows.len(), 1);
        assert_eq!(p.rows[0].trace_id, id16(10, 1));
        e.seal_all().unwrap();
    }
}

#[test]
fn a_search_out_of_time_goes_on_from_the_day_it_stopped_at() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path());
    // Five days, two traces a day, one of them with the word.
    for d in 0..5u64 {
        let at = T0 + d * NS_PER_DAY + 3600 * SEC;
        e.append(
            1,
            at,
            vec![
                span(d * 2 + 1, at, "the deploy failed"),
                span(d * 2 + 2, at + SEC, "all fine"),
            ],
        )
        .unwrap();
    }
    e.seal_all().unwrap();
    let q = Query::parse("from=2026-12-01&to=2026-12-07&q=FAILED");
    let f = Filter::parse(&q, T0 + 6 * NS_PER_DAY).unwrap();
    // No time left: each page reads one day.
    let mut cursor = None;
    let mut found = Vec::new();
    let mut pages = 0;
    loop {
        let p =
            query::list_traces_until(&e, 1, &f, cursor.as_ref(), 50, Some(Instant::now())).unwrap();
        pages += 1;
        found.extend(p.rows.iter().map(|r| r.trace_id));
        if !p.partial {
            assert!(p.next.is_none());
            break;
        }
        assert!(p.next.is_some());
        cursor = p.next;
        assert!(pages < 20);
    }
    let want: Vec<[u8; 16]> = (0..5u64).rev().map(|d| id16(d * 2 + 1, 1)).collect();
    assert_eq!(found, want);
    assert!(pages >= 5, "{pages} pages");
    // With time: one page, not partial.
    let p = query::list_traces(&e, 1, &f, None, 50).unwrap();
    assert!(!p.partial);
    assert_eq!(p.rows.len(), 5);
    // A page that filled up has a cursor either way.
    let p = query::list_traces_until(&e, 1, &f, None, 1, Some(Instant::now())).unwrap();
    assert_eq!(p.rows.len(), 1);
    assert!(p.next.is_some());
}

#[test]
fn a_search_reads_the_newest_traces_of_a_day_first_and_can_stop_inside_it() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path());
    // One day, 300 traces a second apart; every third has the word.
    let at0 = T0 + 3600 * SEC;
    let spans: Vec<SpanRecord> = (0..300u64)
        .map(|i| {
            let text = if i % 3 == 0 {
                "the deploy failed"
            } else {
                "all fine"
            };
            span(i + 1, at0 + i * SEC, text)
        })
        .collect();
    e.append(1, at0, spans).unwrap();
    e.seal_all().unwrap();
    let q = Query::parse("from=2026-12-01&to=2026-12-03&q=failed");
    let f = Filter::parse(&q, T0 + 2 * NS_PER_DAY).unwrap();
    let want: Vec<[u8; 16]> = (0..300u64)
        .rev()
        .filter(|i| i % 3 == 0)
        .map(|i| id16(i + 1, 1))
        .collect();
    // A page the newest traces fill: the same answer as reading the whole day.
    let p = query::list_traces(&e, 1, &f, None, 10).unwrap();
    let got: Vec<[u8; 16]> = p.rows.iter().map(|r| r.trace_id).collect();
    assert_eq!(got, want[..10]);
    assert!(!p.partial);
    // No time left: the first page stops after the newest traces of the day, and the
    // cursors go on inside it; every match comes once, in order.
    let mut cursor = None;
    let mut found = Vec::new();
    let mut pages = 0;
    loop {
        let p = query::list_traces_until(&e, 1, &f, cursor.as_ref(), 500, Some(Instant::now()))
            .unwrap();
        pages += 1;
        found.extend(p.rows.iter().map(|r| r.trace_id));
        if p.next.is_none() {
            break;
        }
        cursor = p.next;
        assert!(pages < 20);
    }
    assert_eq!(found, want);
    assert!(pages >= 2, "{pages} pages");
}

/// An engine whose sealed days have many small row groups.
fn small_groups(dir: &std::path::Path) -> std::sync::Arc<qulight_store::Engine> {
    let mut cfg = qulight_store::StoreConfig::new(dir.join("store"), dir.join("wal"));
    cfg.background = false;
    cfg.faults = std::sync::Arc::new(qulight_store::fault::Faults::none());
    cfg.clock = std::sync::Arc::new(|| T0 + 40 * NS_PER_DAY);
    cfg.group_rows = 16;
    cfg.group_bytes = 16 * 1024;
    std::sync::Arc::new(qulight_store::Engine::open(cfg).unwrap().0)
}

/// Trace `i` of `n`, with ids out of time order (a sealed day's rows are sorted by
/// session and trace, not time).
fn mixed(i: u64, n: u64) -> u64 {
    (i * 7919) % n + 1
}

/// Follows the cursors of a search until the end, with `limit` per page (`limits` for
/// the first pages). Each page runs out of time when the search first asks after the
/// newest traces of a day (after one row group in the rest of a day). Calls `between`
/// before each page.
fn follow(
    e: &qulight_store::Engine,
    f: &Filter,
    limits: &[usize],
    limit: usize,
    between: &mut dyn FnMut(usize),
) -> (Vec<[u8; 16]>, usize) {
    let mut cursor: Option<qulight_api::params::Cursor> = None;
    let mut found = Vec::new();
    let mut pages = 0;
    loop {
        between(pages);
        let l = limits.get(pages).copied().unwrap_or(limit);
        let asked = std::cell::Cell::new(0);
        let out_of_time = || {
            asked.set(asked.get() + 1);
            asked.get() > 1
        };
        let p = query::list_traces_while(e, 1, f, cursor.as_ref(), l, &out_of_time).unwrap();
        assert!(p.rows.len() <= l);
        pages += 1;
        found.extend(p.rows.iter().map(|r| r.trace_id));
        let Some(next) = p.next else { break };
        // Cursors survive their text form.
        cursor = Some(qulight_api::params::Cursor::decode(&next.encode()).unwrap());
        assert!(pages < 2000);
    }
    (found, pages)
}

#[test]
#[allow(clippy::many_single_char_names, reason = "short test names")]
fn a_search_out_of_time_stops_inside_the_rest_of_a_sealed_day_and_goes_on() {
    let dir = tempfile::tempdir().unwrap();
    let e = small_groups(dir.path());
    // One day, 600 traces a second apart; a few old ones have the word.
    let n = 600u64;
    let at0 = T0 + 3600 * SEC;
    let with = |i: u64| i % 97 == 5 || i == 1;
    let spans: Vec<SpanRecord> = (0..n)
        .map(|i| {
            let text = if with(i) {
                "the deploy failed"
            } else {
                "all fine"
            };
            span(mixed(i, n), at0 + i * SEC, text)
        })
        .collect();
    e.append(1, at0, spans).unwrap();
    e.seal_all().unwrap();
    let q = Query::parse("from=2026-12-01&to=2026-12-03&q=failed");
    let f = Filter::parse(&q, T0 + 2 * NS_PER_DAY).unwrap();
    let want: Vec<[u8; 16]> = (0..n)
        .rev()
        .filter(|&i| with(i))
        .map(|i| id16(mixed(i, n), 1))
        .collect();
    // With time: the same traces in one page.
    let p = query::list_traces(&e, 1, &f, None, 50).unwrap();
    let got: Vec<[u8; 16]> = p.rows.iter().map(|r| r.trace_id).collect();
    assert_eq!(got, want);
    // No time left: a page stops after a row group, so the day takes many pages; every
    // match comes once, in order.
    let (found, pages) = follow(&e, &f, &[], 50, &mut |_| {});
    assert_eq!(found, want);
    assert!(pages >= 5, "{pages} pages");
    // Small pages, then a larger one (the traces carried in the cursor are cut to the
    // page size and read again when a page needs more).
    let (found, _) = follow(&e, &f, &[1, 1, 2, 1, 1, 1, 3], 500, &mut |_| {});
    assert_eq!(found, want);
    let (found, _) = follow(&e, &f, &[], 1, &mut |_| {});
    assert_eq!(found, want);
}

#[test]
fn a_page_that_goes_on_inside_a_day_does_not_list_the_day_again_without_hits() {
    // Listing a big day's traces took about 0.6 s of each 2 s page at 10M spans, so a
    // page that goes on inside a day searches first and lists the day only for its hits.
    // (A text under three bytes: the text index rules no row group out.)
    let dir = tempfile::tempdir().unwrap();
    let e = small_groups(dir.path());
    let n = 600u64;
    let at0 = T0 + 3600 * SEC;
    let spans: Vec<SpanRecord> = (0..n)
        .map(|i| span(mixed(i, n), at0 + i * SEC, "all fine"))
        .collect();
    e.append(1, at0, spans).unwrap();
    e.seal_all().unwrap();
    let q = Query::parse("from=2026-12-01&to=2026-12-03&q=zq");
    let f = Filter::parse(&q, T0 + 2 * NS_PER_DAY).unwrap();
    let before = query::day_lists_on_this_thread();
    let (found, pages) = follow(&e, &f, &[], 50, &mut |_| {});
    let lists = query::day_lists_on_this_thread() - before;
    assert_eq!(found, Vec::<[u8; 16]>::new());
    assert!(pages >= 5, "{pages} pages");
    assert_eq!(
        lists, 1,
        "the day was listed {lists} times in {pages} pages"
    );
}

#[test]
fn a_search_that_goes_on_inside_a_day_survives_new_files_and_a_seal() {
    let dir = tempfile::tempdir().unwrap();
    let e = small_groups(dir.path());
    let n = 400u64;
    let at0 = T0 + 3600 * SEC;
    let with = |i: u64| i % 41 == 3;
    let spans = |from: u64, to: u64| -> Vec<SpanRecord> {
        (from..to)
            .map(|i| {
                let text = if with(i) {
                    "the deploy failed"
                } else {
                    "all fine"
                };
                span(mixed(i, n), at0 + i * SEC, text)
            })
            .collect()
    };
    // Part files first, then more spans of older traces while the search goes on, and
    // a seal that replaces the files it was reading.
    e.append(1, at0, spans(100, 400)).unwrap();
    e.flush().unwrap();
    let q = Query::parse("from=2026-12-01&to=2026-12-03&q=failed");
    let f = Filter::parse(&q, T0 + 2 * NS_PER_DAY).unwrap();
    let (found, pages) = follow(&e, &f, &[], 50, &mut |page| {
        if page == 3 {
            e.append(1, at0, spans(0, 100)).unwrap();
            e.flush().unwrap();
        }
        if page == 6 {
            e.seal_all().unwrap();
        }
    });
    assert!(pages > 6, "{pages} pages");
    let mut seen = found.clone();
    seen.sort_unstable();
    seen.dedup();
    assert_eq!(seen.len(), found.len(), "a trace came twice");
    // Traces added after the search passed their time are not listed; every other match
    // comes once.
    let want: Vec<[u8; 16]> = (100..n)
        .rev()
        .filter(|&i| with(i))
        .map(|i| id16(mixed(i, n), 1))
        .collect();
    for w in &want {
        assert!(found.contains(w), "missing {w:?}");
    }
}

/// One day of `n` traces in many row groups: those `with` have "the deploy failed", the
/// rest "all fine".
fn two_texts(e: &qulight_store::Engine, n: u64, with: impl Fn(u64) -> bool) {
    let at0 = T0 + 3600 * SEC;
    let spans: Vec<SpanRecord> = (0..n)
        .map(|i| {
            let text = if with(i) {
                "the deploy failed"
            } else {
                "all fine"
            };
            span(mixed(i, n), at0 + i * SEC, text)
        })
        .collect();
    e.append(1, at0, spans).unwrap();
    e.seal_all().unwrap();
}

/// Pages of `f` from `cursor` to the end, each out of time after its first question.
fn pages_from(
    e: &qulight_store::Engine,
    f: &Filter,
    mut cursor: Option<qulight_api::params::Cursor>,
    limit: usize,
) -> Vec<[u8; 16]> {
    let mut found = Vec::new();
    for _ in 0..2000 {
        let asked = std::cell::Cell::new(0);
        let out_of_time = || {
            asked.set(asked.get() + 1);
            asked.get() > 1
        };
        let p = query::list_traces_while(e, 1, f, cursor.as_ref(), limit, &out_of_time).unwrap();
        found.extend(p.rows.iter().map(|r| r.trace_id));
        let Some(next) = p.next else {
            return found;
        };
        cursor = Some(qulight_api::params::Cursor::decode(&next.encode()).unwrap());
    }
    panic!("no end after 2000 pages");
}

#[test]
fn a_cursor_used_with_another_text_does_not_carry_its_hits() {
    let dir = tempfile::tempdir().unwrap();
    let e = small_groups(dir.path());
    let n = 600u64;
    let with = |i: u64| i.is_multiple_of(5);
    two_texts(&e, n, with);
    let day = |text: &str| {
        let q = Query::parse(&format!("from=2026-12-01&to=2026-12-03&q={text}"));
        Filter::parse(&q, T0 + 2 * NS_PER_DAY).unwrap()
    };
    let (failed, fine) = (day("failed"), day("fine"));
    // Page through "failed" until a cursor carries hits found inside the day.
    let mut cursor = None;
    let carried = loop {
        let asked = std::cell::Cell::new(0);
        let out_of_time = || {
            asked.set(asked.get() + 1);
            asked.get() > 1
        };
        let p =
            query::list_traces_while(&e, 1, &failed, cursor.as_ref(), 50, &out_of_time).unwrap();
        let next = p
            .next
            .expect("the search ends before a cursor carries hits");
        if next.scan.as_ref().is_some_and(|s| !s.hits.is_empty()) {
            break next;
        }
        cursor = Some(next);
    };
    // The same cursor with "fine": no trace of "failed" comes back, and the pages are
    // those of "fine" from the cursor's time and id.
    let with_state = pages_from(&e, &fine, Some(carried.clone()), 50);
    let failed_ids: Vec<[u8; 16]> = (0..n)
        .filter(|&i| with(i))
        .map(|i| id16(mixed(i, n), 1))
        .collect();
    for t in &with_state {
        assert!(
            !failed_ids.contains(t),
            "a hit of the other text came back: {t:?}"
        );
    }
    let plain = qulight_api::params::Cursor::at(carried.time, carried.id.clone());
    assert_eq!(with_state, pages_from(&e, &fine, Some(plain), 50));
    assert!(with_state.len() > 10, "{} traces", with_state.len());
    // With the same text it goes on as before.
    let mut all = pages_from(&e, &failed, None, 50);
    let rest = pages_from(&e, &failed, Some(carried), 50);
    assert!(all.ends_with(&rest), "the same text lost its place");
    all.sort_unstable();
    let mut want = failed_ids;
    want.sort_unstable();
    assert_eq!(all, want);
}

#[test]
fn a_word_search_finds_whole_words_and_says_it_used_the_word_index() {
    let dir = tempfile::tempdir().unwrap();
    let e = small_groups(dir.path());
    let n = 600u64;
    let at0 = T0 + 3600 * SEC;
    let text = |i: u64| match i % 4 {
        0 => "the deploy failed, with errors",
        1 => "TypeError: x is undefined",
        2 => "an error\nwith the deploy",
        _ => "all fine",
    };
    let spans: Vec<SpanRecord> = (0..n)
        .map(|i| span(mixed(i, n), at0 + i * SEC, text(i)))
        .collect();
    e.append(1, at0, spans).unwrap();
    e.seal_all().unwrap();
    let ids = |keep: &dyn Fn(u64) -> bool| -> Vec<[u8; 16]> {
        (0..n)
            .rev()
            .filter(|&i| keep(i))
            .map(|i| id16(mixed(i, n), 1))
            .collect()
    };
    let filter = |params: &str| {
        let q = Query::parse(&format!("from=2026-12-01&to=2026-12-03&{params}"));
        Filter::parse(&q, T0 + 2 * NS_PER_DAY).unwrap()
    };
    let list = |f: &Filter| -> Vec<[u8; 16]> { pages_from(&e, f, None, 50) };
    // Whole words only: "error" is not in "errors" or "TypeError".
    let f = filter("q=ERROR&q_match=word");
    assert_eq!(f.search_path(), Some(query::SearchPath::WordIndex));
    assert_eq!(list(&f), ids(&|i| i % 4 == 2));
    // Contains finds all three.
    let f = filter("q=error");
    assert_eq!(f.search_path(), Some(query::SearchPath::Read));
    assert_eq!(list(&f), ids(&|i| i % 4 < 3));
    // Words in order, punctuation and escapes between them ignored.
    assert_eq!(
        list(&filter("q=failed%20with&q_match=word")),
        ids(&|i| i % 4 == 0)
    );
    assert_eq!(
        list(&filter("q=error%20with&q_match=word")),
        ids(&|i| i % 4 == 2)
    );
    assert_eq!(
        list(&filter("q=with%20error&q_match=word")),
        Vec::<[u8; 16]>::new()
    );
    assert_eq!(
        list(&filter("q=zqxjvkw&q_match=word")),
        Vec::<[u8; 16]>::new()
    );
    // No words: searched as contains.
    let f = filter("q=%3A%20&q_match=word");
    assert_eq!(f.search_path(), Some(query::SearchPath::Read));
    assert_eq!(list(&f), ids(&|i| i % 4 == 1));
    assert_eq!(filter("model=x").search_path(), None);
    let bad = Query::parse("q=x&q_match=regex");
    assert!(Filter::parse(&bad, T0).is_err());
}

#[test]
#[allow(clippy::many_single_char_names, reason = "short test names")]
fn a_cursor_carries_at_most_one_more_trace_than_the_page() {
    let dir = tempfile::tempdir().unwrap();
    let e = small_groups(dir.path());
    let n = 600u64;
    let with = |i: u64| i.is_multiple_of(3);
    two_texts(&e, n, with);
    let q = Query::parse("from=2026-12-01&to=2026-12-03&q=failed");
    let f = Filter::parse(&q, T0 + 2 * NS_PER_DAY).unwrap();
    // A cursor of a 100-row page that stopped inside the day with hits.
    let mut cursor = None;
    let big = loop {
        let asked = std::cell::Cell::new(0);
        let out_of_time = || {
            asked.set(asked.get() + 1);
            asked.get() > 1
        };
        let p = query::list_traces_while(&e, 1, &f, cursor.as_ref(), 100, &out_of_time).unwrap();
        let next = p.next.expect("no cursor with hits");
        if next.scan.as_ref().is_some_and(|s| s.hits.len() > 3) {
            break next;
        }
        cursor = Some(next);
    };
    // Used for a page of 2: at most 3 traces carried, and the pages still find every
    // match after the cursor once, in order.
    let small = qulight_api::params::Cursor::decode(&big.encode())
        .unwrap()
        .for_limit(2);
    assert!(small.scan.as_ref().unwrap().hits.len() <= 3);
    let plain = qulight_api::params::Cursor::at(big.time, big.id.clone());
    let after: Vec<[u8; 16]> = query::list_traces(&e, 1, &f, Some(&plain), 500)
        .unwrap()
        .rows
        .iter()
        .map(|r| r.trace_id)
        .collect();
    assert_eq!(pages_from(&e, &f, Some(small), 2), after);
    // A cursor with more traces than any page is refused, not read.
    let mut huge = big.clone();
    let s = huge.scan.as_mut().unwrap();
    s.hits = (0..600u16).map(|i| [i.to_le_bytes()[0]; 16]).collect();
    assert!(qulight_api::params::Cursor::decode(&huge.encode()).is_err());
}

#[test]
fn text_across_midnight_survives_seals_filters_and_cursors() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path());
    let start = T0 + NS_PER_DAY - 10 * SEC;
    for n in 1..=3 {
        e.append(1, start, vec![span(n, start + n * SEC, "EarlyAlpha")])
            .unwrap();
    }
    e.seal_all().unwrap();
    for n in 1..=3 {
        let at = T0 + NS_PER_DAY + n * SEC;
        let mut later = span(n, at, "LaterBravo");
        later.span_id = id8(n + 10);
        later.name = "later".to_owned();
        e.append(1, at, vec![later]).unwrap();
    }
    for _ in 0..2 {
        for q in [
            "q=LaterBravo",
            "q=LaterBravo&q_match=word",
            "q_all=LaterBravo",
            "q=EarlyAlpha&q_all=LaterBravo",
            "q_regex=Later.*vo",
            "q=LaterBravo&name=later",
            "q=EarlyAlpha&q_not=LaterBravo",
        ] {
            for end in ["02", "03"] {
                let f = Filter::parse(
                    &Query::parse(&format!("from=2026-12-01&to=2026-12-{end}&{q}")),
                    T0 + 4 * NS_PER_DAY,
                )
                .unwrap();
                let mut ids = Vec::new();
                let mut cursor = None;
                for _ in 0..10 {
                    let page =
                        query::list_traces_while(&e, 1, &f, cursor.as_ref(), 1, &|| true).unwrap();
                    ids.extend(page.rows.iter().map(|r| r.trace_id));
                    cursor = page.next;
                    if cursor.is_none() {
                        break;
                    }
                }
                assert!(cursor.is_none());
                let expected = if q.contains("q_not") {
                    vec![]
                } else {
                    vec![id16(3, 1), id16(2, 1), id16(1, 1)]
                };
                assert_eq!(ids, expected, "{q} through {end}");
            }
        }
        e.seal_all().unwrap();
    }
}

#[test]
fn pricing_coverage_distinguishes_free_unknown_and_paid_after_seal() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path());
    for (n, price) in [(1, None), (2, Some(0.0)), (3, Some(0.25))] {
        let mut r = span(n, T0 + n * SEC, "message");
        r.tokens[0] = 100;
        r.cost = price.unwrap_or(0.0);
        if price.is_none() {
            r.flags |= qulight_store::record::FLAG_NO_PRICE;
        }
        e.append(1, r.start, vec![r]).unwrap();
    }
    let f = Filter::parse(
        &Query::parse("from=2026-12-01&to=2026-12-03"),
        T0 + 4 * NS_PER_DAY,
    )
    .unwrap();
    for _ in 0..2 {
        let usage = query::usage(&e, 1, &f, query::GroupBy::None, None).unwrap();
        assert_eq!(usage["total"]["cost_call_count"], 3);
        assert_eq!(usage["total"]["unpriced_count"], 1);
        assert_eq!(usage["total"]["pricing_incomplete"], true);
        assert_eq!(usage["total"]["cost_usd"], 0.25);
        let page = query::list_traces(&e, 1, &f, None, 10).unwrap();
        assert_eq!(
            page.rows
                .iter()
                .map(|r| r.totals.unpriced)
                .collect::<Vec<_>>(),
            [0, 0, 1]
        );
        e.seal_all().unwrap();
    }
}
