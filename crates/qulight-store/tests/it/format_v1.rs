//! Data written by earlier builds still reads: segment files without the content hash
//! algorithm id (sealed and part), their checkpoint and write-ahead log.
//!
//! `fixtures/format-v1` was written by the engine at commit 624abc8, before segment
//! summaries named their content hash algorithm: project 1, three conversations on
//! 2026-12-01 and 2026-12-02 (one with a 20 KB message, so chunked), flushed and sealed,
//! then one more conversation on 2026-12-02 flushed as a part. `expected.txt` lists every
//! span written: project, trace, span, session, start, input tokens and a BLAKE3 over its
//! content items. Never regenerate it with a newer build: it stands for files on users'
//! disks.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    reason = "test code fails loudly and uses small numbers"
)]

use crate::common;

use std::path::Path;

use common::{Rng, T0, config, conversation_json, open_wal, payload, write_log};
use qulight_store::day::NS_PER_DAY;
use qulight_store::fault::Faults;
use qulight_store::record::{hex_id, to_hex};
use qulight_store::{Engine, SpanRecord, SpanStore};

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        let dest = to.join(e.file_name());
        if e.file_type().unwrap().is_dir() {
            copy_dir(&e.path(), &dest);
        } else {
            std::fs::copy(e.path(), dest).unwrap();
        }
    }
}

fn content_hash(r: &SpanRecord) -> String {
    let mut h = blake3::Hasher::new();
    for i in &r.items {
        h.update(&(i.len() as u64).to_le_bytes());
        h.update(i);
    }
    h.finalize().to_hex().to_string()
}

/// Looks up every expected span by trace and by session and compares it.
fn check_expected(engine: &Engine) -> usize {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/format-v1");
    let expected = std::fs::read_to_string(fixture.join("expected.txt")).unwrap();
    let mut n = 0;
    for line in expected.lines() {
        let f: Vec<&str> = line.split(' ').collect();
        let [project, trace, span, session, start, tokens, content] = f[..] else {
            panic!("bad line {line}");
        };
        let project: i64 = project.parse().unwrap();
        let mut found = Vec::new();
        engine
            .trace(project, &hex_id::<16>(trace), &mut |r| {
                found.push(r);
                Ok(())
            })
            .unwrap();
        let r = found
            .iter()
            .find(|r| to_hex(&r.span_id) == span)
            .unwrap_or_else(|| panic!("span {span} of trace {trace} not found"));
        assert_eq!(r.session, session);
        assert_eq!(r.start.to_string(), start);
        assert_eq!(r.tokens[0].to_string(), tokens);
        assert_eq!(content_hash(r), content, "content of span {span}");
        let mut in_session = 0;
        engine
            .session(project, session, &mut |s| {
                in_session += usize::from(s.span_id == r.span_id);
                Ok(())
            })
            .unwrap();
        assert_eq!(in_session, 1, "span {span} in session {session}");
        n += 1;
    }
    n
}

#[test]
fn old_segments_read_and_mix_with_new_ones() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/format-v1");
    let dir = tempfile::tempdir().unwrap();
    copy_dir(&src.join("store"), &dir.path().join("store"));
    copy_dir(&src.join("wal"), &dir.path().join("wal"));

    let (engine, _) = Engine::open(config(dir.path(), Faults::none())).unwrap();
    assert_eq!(check_expected(&engine), 12);
    assert_eq!(engine.stats().records_skipped, 0);

    // New data on an old day: the new part names its hash algorithm, the old files do
    // not; sealing merges both (the dedup set is rebuilt from the old hash lists).
    let wal = open_wal(&dir.path().join("wal"));
    let mut rng = Rng(7);
    let body = conversation_json(&mut rng, "s1", 0, 2, 0);
    let more = write_log(&wal, &[payload(1, T0 + NS_PER_DAY / 2, &body)]);
    engine.flush().unwrap();
    assert!(engine.seal_all().unwrap() >= 1);
    engine.close().unwrap();
    drop(engine);

    let (engine, _) = Engine::open(config(dir.path(), Faults::none())).unwrap();
    assert_eq!(check_expected(&engine), 12);
    for r in &more[&1] {
        let mut got = Vec::new();
        engine
            .trace(1, &r.trace_id, &mut |x| {
                got.push(x);
                Ok(())
            })
            .unwrap();
        assert!(
            got.iter().any(|x| x == r),
            "new span {}",
            to_hex(&r.span_id)
        );
    }
}
