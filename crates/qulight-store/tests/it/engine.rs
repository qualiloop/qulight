//! The engine end to end: log in, lookups out, through the buffer, parts, sealed days
//! and reopening.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    reason = "test code fails loudly and uses small numbers"
)]

use crate::common;

use std::collections::BTreeMap;

use common::{Rng, T0, check_all, config, conversation_json, open_wal, payload, sorted, write_log};
use qulight_store::day::NS_PER_DAY;
use qulight_store::fault::Faults;
use qulight_store::{Engine, SpanRecord, SpanStore};

fn sample_log(rng: &mut Rng, n: usize) -> Vec<Vec<u8>> {
    (0..n)
        .map(|i| {
            let project = 1 + (i % 2) as i64;
            let day = (i % 3) as u64;
            let session = format!("s{}", i % 7);
            let big = if i % 5 == 0 { 20_000 } else { 0 };
            let body = conversation_json(rng, &session, day, 1 + i % 4, big);
            payload(project, T0 + day * NS_PER_DAY + NS_PER_DAY / 2, &body)
        })
        .collect()
}

#[test]
fn read_after_write_then_flush_seal_and_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let wal = open_wal(&dir.path().join("wal"));
    let mut rng = Rng(1);
    let want = write_log(&wal, &sample_log(&mut rng, 24));
    assert!(want.values().map(Vec::len).sum::<usize>() > 40);

    let (engine, rec) = Engine::open(config(dir.path(), Faults::none())).unwrap();
    assert_eq!(rec.flush_seq, 0);
    // Straight from the log, no flush yet beyond what the small buffer forced.
    check_all(&engine, &want);
    engine.flush().unwrap();
    check_all(&engine, &want);
    let sealed = engine.seal_all().unwrap();
    assert!(sealed >= 4, "sealed {sealed}");
    check_all(&engine, &want);
    // A project nobody wrote to and an unknown trace give nothing.
    let mut n = 0;
    engine
        .trace(99, &[7; 16], &mut |_| {
            n += 1;
            Ok(())
        })
        .unwrap();
    engine
        .trace(1, &[7; 16], &mut |_| {
            n += 1;
            Ok(())
        })
        .unwrap();
    assert_eq!(n, 0);
    let stats = engine.stats();
    assert_eq!(stats.records_skipped, 0);
    assert!(stats.seals >= 4);

    // More data after sealing lands in new parts of the same days.
    let more = write_log(&wal, &sample_log(&mut rng, 9));
    let mut all = want.clone();
    for (p, v) in more {
        all.entry(p).or_default().extend(v);
    }
    check_all(&engine, &all);
    engine.close().unwrap();
    drop(engine);

    let (engine, rec) = Engine::open(config(dir.path(), Faults::none())).unwrap();
    assert_eq!(rec.uncommitted_parts_deleted, 0);
    assert_eq!(rec.damaged, Vec::<std::path::PathBuf>::new());
    check_all(&engine, &all);
    // Sealing again merges the late parts into a new generation.
    assert!(engine.seal_all().unwrap() >= 1);
    check_all(&engine, &all);
    engine.close().unwrap();
    wal.close();
}

#[test]
fn content_is_stored_once_and_compresses() {
    let dir = tempfile::tempdir().unwrap();
    let wal = open_wal(&dir.path().join("wal"));
    let mut rng = Rng(2);
    // One long conversation: every turn repeats the whole history.
    let body = conversation_json(&mut rng, "long", 0, 40, 0);
    let p = payload(1, T0 + NS_PER_DAY / 2, &body);
    let want = write_log(&wal, std::slice::from_ref(&p));
    let raw: usize = want[&1].iter().map(SpanRecord::content_bytes).sum();
    let (engine, _) = Engine::open(config(dir.path(), Faults::none())).unwrap();
    engine.flush().unwrap();
    engine.seal_all().unwrap();
    let disk = engine.disk_bytes();
    // 40 turns of history is about 20x the distinct content; dedup plus zstd must beat
    // that by far.
    assert!(
        (disk as usize) * 20 < raw,
        "disk {disk} bytes for {raw} bytes of content"
    );
    check_all(&engine, &want);
    engine.close().unwrap();
    wal.close();
}

#[test]
fn log_is_trimmed_after_flush() {
    let dir = tempfile::tempdir().unwrap();
    let wal_dir = dir.path().join("wal");
    let wal = open_wal(&wal_dir);
    let mut rng = Rng(3);
    let want = write_log(&wal, &sample_log(&mut rng, 60));
    let count = || {
        std::fs::read_dir(&wal_dir)
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .is_ok_and(|e| e.file_name().to_string_lossy().ends_with(".wal"))
            })
            .count()
    };
    let before = count();
    assert!(before > 2, "{before} segments");
    let (engine, _) = Engine::open(config(dir.path(), Faults::none())).unwrap();
    engine.flush().unwrap();
    assert!(count() < before, "log not trimmed");
    check_all(&engine, &want);
    engine.close().unwrap();
    wal.close();
}

#[test]
fn retention_drops_whole_days() {
    let dir = tempfile::tempdir().unwrap();
    let wal = open_wal(&dir.path().join("wal"));
    let mut rng = Rng(4);
    let want = write_log(&wal, &sample_log(&mut rng, 12));
    let (engine, _) = Engine::open(config(dir.path(), Faults::none())).unwrap();
    engine.flush().unwrap();
    let days = engine.days(1);
    assert_eq!(days.len(), 3);
    assert_eq!(engine.drop_days_before(1, days[2]).unwrap(), 2);
    assert_eq!(engine.days(1), vec![days[2]]);
    let kept: BTreeMap<i64, Vec<SpanRecord>> = want
        .iter()
        .map(|(p, v)| {
            let v = if *p == 1 {
                v.iter()
                    .filter(|r| r.start / NS_PER_DAY == u64::from(days[2]))
                    .cloned()
                    .collect()
            } else {
                v.clone()
            };
            (*p, v)
        })
        .collect();
    check_all(&engine, &kept);
    engine.close().unwrap();
    wal.close();
}

#[test]
fn direct_append_and_background_thread() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = config(dir.path(), Faults::none());
    cfg.background = true;
    let (engine, _) = Engine::open(cfg).unwrap();
    let rec = SpanRecord {
        trace_id: [1; 16],
        span_id: [2; 8],
        session: "a".into(),
        start: T0 + 5,
        end: T0 + 9,
        attrs: "{}".into(),
        items: vec![
            b"{\"x\":1}".to_vec(),
            vec![b'y'; 10_000],
            b"{\"x\":1}".to_vec(),
        ],
        ..SpanRecord::default()
    };
    engine.append(5, T0, vec![rec.clone()]).unwrap();
    engine.notify();
    let mut got = Vec::new();
    engine
        .session(5, "a", &mut |r| {
            got.push(r);
            Ok(())
        })
        .unwrap();
    assert_eq!(sorted(got), vec![rec]);
    engine.close().unwrap();
    assert!(engine.sync().is_err(), "closed engine must refuse work");
}

#[test]
fn a_second_engine_on_the_same_folder_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (a, _) = Engine::open(config(dir.path(), Faults::none())).unwrap();
    assert!(Engine::open(config(dir.path(), Faults::none())).is_err());
    a.close().unwrap();
}
