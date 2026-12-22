//! A large log record is flushed span by span; after a crash the rest of it is replayed.
//! The checkpoint names the spans already stored by trace and span id, so a replay by a
//! newer normaliser that makes the record into spans in another order or number neither
//! loses nor doubles a span.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "test code fails loudly"
)]

use crate::common;

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

use common::{Rng, T0, config, conversation_json, open_wal, payload, write_log};
use qulight_store::fault::Faults;
use qulight_store::{Engine, NormalisedHook, SpanRecord, SpanStore, StoreConfig};

type Id = ([u8; 16], [u8; 8]);

fn id(r: &SpanRecord) -> Id {
    (r.trace_id, r.span_id)
}

/// Every stored row of project 1 (no merging), counted by span.
fn rows(engine: &Engine) -> BTreeMap<Id, usize> {
    let mut out = BTreeMap::new();
    for day in engine.days(1) {
        engine
            .scan_day(1, day, &|_| true, false, &mut |s| {
                *out.entry(id(&s.rec)).or_insert(0) += 1;
                Ok(())
            })
            .unwrap();
    }
    out
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        let target = to.join(e.file_name());
        if e.file_type().unwrap().is_dir() {
            copy_dir(&e.path(), &target);
        } else {
            std::fs::copy(e.path(), target).unwrap();
        }
    }
}

/// The data folder of `crashed`, copied, opened with `hook` standing in for the normaliser
/// of the next version, and caught up.
fn replay(crashed: &Path, hook: Option<NormalisedHook>) -> (tempfile::TempDir, StoreConfig) {
    let dir = tempfile::tempdir().unwrap();
    copy_dir(crashed, dir.path());
    let mut cfg = config(dir.path(), Faults::none());
    cfg.buffer_bytes = 16 * 1024;
    cfg.normalised_hook = hook;
    (dir, cfg)
}

fn hook(f: impl Fn(&mut Vec<qulight_normalise::Span>) + Send + Sync + 'static) -> NormalisedHook {
    Arc::new(f)
}

#[test]
fn a_replay_by_another_normaliser_version_neither_loses_nor_doubles() {
    // One record of 60 spans, flushed in pieces, then a stop without the last flush.
    let crashed = tempfile::tempdir().unwrap();
    let wal = open_wal(&crashed.path().join("wal"));
    let mut rng = Rng(31);
    let body = conversation_json(&mut rng, "upgrade", 0, 60, 0);
    let want = write_log(&wal, &[payload(1, T0 + 1, &body)]);
    wal.close();
    let all: BTreeSet<Id> = want[&1].iter().map(id).collect();
    assert_eq!(all.len(), 60);
    let mut cfg = config(crashed.path(), Faults::none());
    cfg.buffer_bytes = 16 * 1024;
    let (engine, _) = Engine::open(cfg).unwrap();
    engine.sync().unwrap();
    assert!(engine.stats().flushes >= 3);
    drop(engine);

    // What the committed parts hold: a replay by a normaliser that makes nothing.
    let (dir, cfg) = replay(crashed.path(), Some(hook(Vec::clear)));
    let (engine, _) = Engine::open(cfg).unwrap();
    engine.sync().unwrap();
    let committed = rows(&engine);
    drop(engine);
    drop(dir);
    assert!(
        !committed.is_empty() && committed.len() < 60,
        "the stop must come in the middle of the record: {} spans stored",
        committed.len()
    );
    assert!(committed.values().all(|&n| n == 1));
    let committed: BTreeSet<Id> = committed.into_keys().collect();

    // The same version: the rest of the record, each span once.
    // Spans in the opposite order: the count of spans done would skip the wrong ones.
    // Fewer spans (every third one no longer made): the others still come exactly once.
    // More spans (each also makes a second one with a new id): the new ones come too.
    let third = |s: &qulight_normalise::Span| {
        u64::from_str_radix(&s.span_id, 16)
            .unwrap()
            .is_multiple_of(3)
    };
    let scenarios: Vec<(&str, Option<NormalisedHook>)> = vec![
        ("same", None),
        ("reversed", Some(hook(|v| v.reverse()))),
        (
            "fewer",
            Some(hook(move |v| {
                v.retain(|s| !third(s));
                v.reverse();
            })),
        ),
        (
            "more",
            Some(hook(|v| {
                let extra: Vec<_> = v
                    .iter()
                    .map(|s| {
                        let mut e = s.clone();
                        e.span_id = format!("ff{}", &s.span_id[2..]);
                        e
                    })
                    .collect();
                for (i, e) in extra.into_iter().enumerate() {
                    v.insert(2 * i, e);
                }
            })),
        ),
    ];
    for (name, h) in scenarios {
        let made: BTreeSet<Id> = match name {
            "fewer" => want[&1]
                .iter()
                .filter(|r| !u64::from_be_bytes(r.span_id).is_multiple_of(3))
                .map(id)
                .collect(),
            "more" => all
                .iter()
                .flat_map(|&(t, s)| {
                    let mut e = s;
                    e[0] = 0xff;
                    [(t, s), (t, e)]
                })
                .collect(),
            _ => all.clone(),
        };
        let expect: BTreeSet<Id> = committed.union(&made).copied().collect();
        let (dir, cfg) = replay(crashed.path(), h.clone());
        let (engine, _) = Engine::open(cfg.clone()).unwrap();
        engine.sync().unwrap();
        let got = rows(&engine);
        assert!(got.values().all(|&n| n == 1), "{name}: a span stored twice");
        assert_eq!(
            got.keys().copied().collect::<BTreeSet<_>>(),
            expect,
            "{name}: spans lost or made up"
        );
        // A second stop and replay in the middle of the record keeps it so.
        drop(engine);
        let (engine, _) = Engine::open(cfg).unwrap();
        engine.sync().unwrap();
        engine.flush().unwrap();
        let again = rows(&engine);
        assert_eq!(again, got, "{name}: changed by a second replay");
        engine.close().unwrap();
        drop(dir);
    }
}
