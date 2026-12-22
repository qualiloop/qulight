//! Text search of a day with the sealed file's text index: the same traces are found as
//! with every row read, and row groups that cannot hold the text are skipped.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::cast_possible_truncation,
    reason = "test code fails loudly and uses small numbers"
)]

use crate::common;

use std::collections::HashSet;

use common::{T0, config};
use qulight_store::day::NS_PER_DAY;
use qulight_store::engine::Needle;
use qulight_store::fault::Faults;
use qulight_store::words::{has_words, query_words};
use qulight_store::{Engine, SpanRecord};

const DAY: u64 = T0 + 2 * NS_PER_DAY;

fn item(text: &str) -> Vec<u8> {
    format!(r#"{{"parts":[{{"text":"{text}","type":"text"}}],"role":"user","t":"in"}}"#)
        .into_bytes()
}

fn tid(i: u64) -> [u8; 16] {
    let mut t = [0u8; 16];
    t[..8].copy_from_slice(&(i + 1).to_be_bytes());
    t[8..].copy_from_slice(&0xabcd_u64.to_be_bytes());
    t
}

/// Words that differ by trace, so blocks hold different trigrams.
fn words(rng: &mut common::Rng, n: usize) -> String {
    (0..n)
        .map(|_| {
            (0..6)
                .map(|_| char::from(b'a' + rng.below(26) as u8))
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn contains_ci(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len())
        .any(|w| w.eq_ignore_ascii_case(needle))
}

fn search(engine: &Engine, want: &HashSet<[u8; 16]>, text: &str) -> (HashSet<[u8; 16]>, u64, u64) {
    let day = (DAY / NS_PER_DAY) as u32;
    let n = text.as_bytes();
    let r = engine
        .search_day(1, day, want, Needle::Text(n), &|b| contains_ci(b, n))
        .unwrap();
    (r.hits, r.groups_read, r.groups_skipped)
}

fn search_words(
    engine: &Engine,
    want: &HashSet<[u8; 16]>,
    text: &str,
) -> (HashSet<[u8; 16]>, u64, u64) {
    let day = (DAY / NS_PER_DAY) as u32;
    let w = query_words(text.to_lowercase().as_bytes());
    let r = engine
        .search_day(1, day, want, Needle::Words(&w), &|b| has_words(b, &w))
        .unwrap();
    (r.hits, r.groups_read, r.groups_skipped)
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "one store through its seals and reopens"
)]
fn the_index_skips_groups_and_finds_the_same_traces() {
    let dir = tempfile::tempdir().unwrap();
    let (engine, _) = Engine::open(config(dir.path(), Faults::none())).unwrap();
    let mut rng = common::Rng(7);
    let mut recs = Vec::new();
    for i in 0..400u64 {
        let mut text = words(&mut rng, 40);
        if i == 123 {
            text.push_str(" Zebrafish");
        }
        if i % 50 == 0 {
            text.push_str(" quokka");
        }
        recs.push(SpanRecord {
            trace_id: tid(i),
            span_id: [1, 2, 3, 4, 5, 6, 7, 8],
            name: "chat".into(),
            kind: "llm".into(),
            start: DAY + i * 1_000_000,
            end: DAY + i * 1_000_000 + 10,
            attrs: "{}".into(),
            items: vec![item(&text)],
            ..SpanRecord::default()
        });
    }
    engine.append(1, DAY, recs).unwrap();
    let all: HashSet<[u8; 16]> = (0..400).map(tid).collect();
    let quokka: HashSet<[u8; 16]> = (0..400).step_by(50).map(tid).collect();
    // Before the seal: no index, every group read.
    let (hits, _, skipped) = search(&engine, &all, "quokka");
    assert_eq!(hits, quokka);
    assert_eq!(skipped, 0);
    engine.seal_all().unwrap();
    let (hits, read, skipped) = search(&engine, &all, "zebrafish");
    assert_eq!(hits, HashSet::from([tid(123)]));
    assert!(skipped > read, "read {read}, skipped {skipped}");
    let (hits, _, _) = search(&engine, &all, "QUOKKA");
    assert_eq!(hits, quokka);
    // Only candidates are found.
    let some: HashSet<[u8; 16]> = [tid(0), tid(123), tid(150)].into();
    let (hits, _, _) = search(&engine, &some, "quokka");
    assert_eq!(hits, HashSet::from([tid(0), tid(150)]));
    // A text the index cannot help with (under three bytes) reads every group.
    let (hits, _, skipped) = search(&engine, &some, "qu");
    assert_eq!(skipped, 0);
    assert!(hits.contains(&tid(0)));

    // A word search uses the word index: the same traces, and a word in no trace reads
    // no group at all.
    let (hits, read, skipped) = search_words(&engine, &all, "Zebrafish");
    assert_eq!(hits, HashSet::from([tid(123)]));
    assert!(skipped > read, "read {read}, skipped {skipped}");
    let (hits, _, _) = search_words(&engine, &all, "QUOKKA");
    assert_eq!(hits, quokka);
    let (hits, read, skipped) = search_words(&engine, &all, "zqxjvkw");
    assert!(hits.is_empty());
    assert_eq!(read, 0, "skipped {skipped}");
    // Whole words only: a piece of one is not found.
    let (hits, _, _) = search_words(&engine, &all, "quokk");
    assert!(hits.is_empty());

    // A damaged index is read around; it is not trusted.
    let store = dir.path().join("store");
    let idx: Vec<_> = walk(&store)
        .into_iter()
        .filter(|p| p.extension().is_some_and(|e| e == "pli"))
        .collect();
    assert_eq!(idx.len(), 1, "one index per sealed day");
    let mut b = std::fs::read(&idx[0]).unwrap();
    b[12] ^= 0xff;
    std::fs::write(&idx[0], b).unwrap();
    let (hits, _, skipped) = search(&engine, &all, "zebrafish");
    assert_eq!(hits, HashSet::from([tid(123)]));
    assert_eq!(skipped, 0);
    let words: Vec<_> = walk(&store)
        .into_iter()
        .filter(|p| p.extension().is_some_and(|e| e == "plw"))
        .collect();
    assert_eq!(words.len(), 1, "one word index per sealed day");
    let mut b = std::fs::read(&words[0]).unwrap();
    b[12] ^= 0xff;
    std::fs::write(&words[0], b).unwrap();
    // A damaged word index: the text index (also damaged here) is not used either.
    let (hits, _, skipped) = search_words(&engine, &all, "zebrafish");
    assert_eq!(hits, HashSet::from([tid(123)]));
    assert_eq!(skipped, 0);

    // A second seal of the day replaces the index; the old one goes.
    let late = SpanRecord {
        trace_id: tid(999),
        span_id: [9; 8],
        name: "chat".into(),
        kind: "llm".into(),
        start: DAY + 5,
        end: DAY + 9,
        attrs: "{}".into(),
        items: vec![item("late zebrafish")],
        ..SpanRecord::default()
    };
    engine.append(1, DAY, vec![late]).unwrap();
    engine.seal_all().unwrap();
    let idx: Vec<_> = walk(&store)
        .into_iter()
        .filter(|p| p.extension().is_some_and(|e| e == "pli"))
        .collect();
    assert_eq!(idx.len(), 1, "{idx:?}");
    let words: Vec<_> = walk(&store)
        .into_iter()
        .filter(|p| p.extension().is_some_and(|e| e == "plw"))
        .collect();
    assert_eq!(words.len(), 1, "{words:?}");
    let mut all2 = all.clone();
    all2.insert(tid(999));
    let (hits, _, skipped) = search(&engine, &all2, "zebrafish");
    assert_eq!(hits, HashSet::from([tid(123), tid(999)]));
    assert!(skipped > 0);
    let (hits, _, skipped) = search_words(&engine, &all2, "zebrafish");
    assert_eq!(hits, HashSet::from([tid(123), tid(999)]));
    assert!(skipped > 0);
    drop(engine);
    // Reopened: the indexes are still used.
    let (engine, _) = Engine::open(config(dir.path(), Faults::none())).unwrap();
    let (hits, _, skipped) = search(&engine, &all2, "zebrafish");
    assert_eq!(hits, HashSet::from([tid(123), tid(999)]));
    assert!(skipped > 0);
    let (hits, read, _) = search_words(&engine, &all2, "zqxjvkw");
    assert!(hits.is_empty());
    assert_eq!(read, 0);
    // A day sealed before the word index existed: the text index is used with the
    // longest word.
    drop(engine);
    for p in walk(&store) {
        if p.extension().is_some_and(|e| e == "plw") {
            std::fs::remove_file(p).unwrap();
        }
    }
    let (engine, _) = Engine::open(config(dir.path(), Faults::none())).unwrap();
    let (hits, _, skipped) = search_words(&engine, &all2, "late zebrafish");
    assert_eq!(hits, HashSet::from([tid(999)]));
    assert!(skipped > 0);
}

fn walk(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        let p = e.path();
        if p.is_dir() {
            out.extend(walk(&p));
        } else {
            out.push(p);
        }
    }
    out
}

#[test]
fn byte_search_agrees_with_a_full_scan_at_each_position() {
    let mut rng = common::Rng(27);
    let mut input = words(&mut rng, 60).into_bytes();
    input.extend_from_slice(b"\x00\xffAbC\x80qE9");
    for i in 0..input.len() {
        for n in [1, 2, 3, 4, 7, 8, 32, 65] {
            let mut needle = input[i..input.len().min(i + n)].to_ascii_uppercase();
            for _ in 0..2 {
                assert_eq!(
                    qulight_store::engine::contains_ci(&input, &needle),
                    contains_ci(&input, &needle)
                );
                needle[0] ^= 0x80;
            }
        }
    }
    assert!(qulight_store::engine::contains_ci(&[], b""));
    assert!(!qulight_store::engine::contains_ci(&[], b"a"));
}

#[test]
fn bodies_stored_as_chunks_are_searched_whole_and_do_not_stop_skipping() {
    let dir = tempfile::tempdir().unwrap();
    let (engine, _) = Engine::open(config(dir.path(), Faults::none())).unwrap();
    let mut rng = common::Rng(11);
    let mut recs = Vec::new();
    let mut texts = Vec::new();
    for i in 0..400u64 {
        // Every tenth trace has a body over the chunking threshold (4 KiB in tests).
        let mut text = words(&mut rng, if i % 10 == 0 { 1500 } else { 40 });
        if i == 30 {
            // In a chunked body, the word may fall across two chunks.
            text.insert_str(text.len() / 2, " Zebrafish ");
        }
        if i == 77 {
            text.push_str(" zebrafish");
        }
        texts.push(text.clone());
        recs.push(SpanRecord {
            trace_id: tid(i),
            span_id: [1, 2, 3, 4, 5, 6, 7, 8],
            name: "chat".into(),
            kind: "llm".into(),
            start: DAY + i * 1_000_000,
            end: DAY + i * 1_000_000 + 10,
            attrs: "{}".into(),
            items: vec![item(&text)],
            ..SpanRecord::default()
        });
    }
    engine.append(1, DAY, recs).unwrap();
    engine.seal_all().unwrap();
    let all: HashSet<[u8; 16]> = (0..400).map(tid).collect();
    let (hits, read, skipped) = search(&engine, &all, "zebrafish");
    assert_eq!(hits, HashSet::from([tid(30), tid(77)]));
    assert!(skipped > 0, "read {read}, skipped {skipped}");
    // A text cut from a chunked body is found wherever the chunks split it: some of these
    // run across a chunk boundary.
    let t = &texts[20];
    let mut checked = 0;
    for at in (0..t.len() - 13).step_by(97) {
        let needle = &t[at..at + 13];
        let (hits, _, _) = search(&engine, &all, needle);
        assert!(hits.contains(&tid(20)), "{needle:?}");
        if let Some(ids) = engine
            .sparse_hits(
                1,
                (DAY / NS_PER_DAY) as u32,
                Needle::Text(needle.as_bytes()),
                &|| false,
            )
            .unwrap()
        {
            assert_eq!(ids, hits);
            checked += 1;
        }
    }
    assert!(checked > 0);
    for at in (0..t.len() - 3).step_by(521) {
        let needle = &t[at..at + 3];
        let (hits, _, _) = search(&engine, &all, needle);
        let sparse = engine
            .sparse_hits(
                1,
                (DAY / NS_PER_DAY) as u32,
                Needle::Text(needle.as_bytes()),
                &|| false,
            )
            .unwrap();
        assert_eq!(sparse, Some(hits));
    }
    // The same with words: every word of the chunked body is found, wherever a cut fell,
    // and a word in no trace skips the chunked bodies too.
    let (hits, read, skipped) = search_words(&engine, &all, "zebrafish");
    assert_eq!(hits, HashSet::from([tid(30), tid(77)]));
    assert!(skipped > 0, "read {read}, skipped {skipped}");
    let few: HashSet<[u8; 16]> = [tid(20)].into();
    for w in texts[20].split(' ') {
        let (hits, _, _) = search_words(&engine, &few, w);
        assert!(hits.contains(&tid(20)), "{w:?}");
    }
    let (hits, read, _) = search_words(&engine, &all, "zqxjvkw");
    assert!(hits.is_empty());
    assert_eq!(read, 0);
}
