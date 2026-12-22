//! Crash tests: the engine is stopped at every step that changes a file (including torn
//! writes of file tails), then opened again. Every span the log acknowledged must read
//! back exactly once, and the engine must keep working.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    reason = "test code fails loudly and uses small numbers"
)]

use crate::common;

use std::collections::BTreeMap;
use std::path::Path;

use common::{Rng, T0, check_all, config, conversation_json, open_wal, payload, write_log};
use qulight_store::day::NS_PER_DAY;
use qulight_store::fault::Faults;
use qulight_store::{Engine, SpanRecord, SpanStore};
use qulight_wal::Wal;

fn batch(seed: u64, n: usize) -> Vec<Vec<u8>> {
    let mut rng = Rng(seed);
    (0..n)
        .map(|i| {
            let day = (i % 2) as u64;
            let big = if i % 4 == 0 { 12_000 } else { 0 };
            let body = conversation_json(&mut rng, &format!("s{}", i % 3), day, 1 + i % 3, big);
            payload(1 + (i % 2) as i64, T0 + day * NS_PER_DAY + 1, &body)
        })
        .collect()
}

fn merge(a: &mut BTreeMap<i64, Vec<SpanRecord>>, b: BTreeMap<i64, Vec<SpanRecord>>) {
    for (p, v) in b {
        a.entry(p).or_default().extend(v);
    }
}

/// The work a crash can interrupt: take in the log, flush, seal, take in more, flush,
/// seal again, close. Stops at the first error, as a dying process would.
fn scenario(
    root: &Path,
    wal: &Wal,
    faults: Faults,
    want: &mut BTreeMap<i64, Vec<SpanRecord>>,
) -> Result<(), qulight_store::Error> {
    let (engine, _) = Engine::open(config(root, faults))?;
    engine.sync()?;
    engine.flush()?;
    engine.seal_all()?;
    merge(want, write_log(wal, &batch(7, 5)));
    engine.flush()?;
    engine.seal_all()?;
    engine.close()
}

/// How many fault points a clean run of [`scenario`] passes.
fn steps() -> usize {
    let dir = tempfile::tempdir().unwrap();
    let wal = open_wal(&dir.path().join("wal"));
    let mut want = write_log(&wal, &batch(3, 8));
    let counter = std::sync::Arc::new(Faults::count());
    let mut cfg = config(dir.path(), Faults::none());
    cfg.faults = std::sync::Arc::clone(&counter);
    let (engine, _) = Engine::open(cfg).unwrap();
    engine.sync().unwrap();
    engine.flush().unwrap();
    engine.seal_all().unwrap();
    merge(&mut want, write_log(&wal, &batch(7, 5)));
    engine.flush().unwrap();
    engine.seal_all().unwrap();
    engine.close().unwrap();
    wal.close();
    let n = counter.steps().len();
    assert!(n > 20, "only {n} steps: {:?}", counter.steps());
    n
}

/// How many tests share the crash steps. Each step is checked by exactly one of them, and
/// they run side by side, so the slowest test is a quarter as long.
const SLICES: u64 = 4;

/// Crash at every step `k` where `k % SLICES == slice`, then restart and check every span.
fn crash_at_steps(slice: u64) {
    let total = steps();
    for k in (1..=total as u64 + 1).filter(|k| k % SLICES == slice) {
        let dir = tempfile::tempdir().unwrap();
        let wal = open_wal(&dir.path().join("wal"));
        let mut want = write_log(&wal, &batch(3, 8));
        let before = want.values().map(Vec::len).sum::<usize>();
        let res = scenario(dir.path(), &wal, Faults::fail_at(k), &mut want);
        if res.is_err() && want.values().map(Vec::len).sum::<usize>() == before {
            // Crashed before the second batch: it arrives after the restart.
            merge(&mut want, write_log(&wal, &batch(7, 5)));
        }
        // Restart without faults: everything acknowledged is there, once.
        let (engine, rec) = Engine::open(config(dir.path(), Faults::none()))
            .map_err(|e| format!("step {k}: reopen failed: {e}"))
            .unwrap();
        assert!(
            rec.damaged.is_empty(),
            "step {k}: damaged {:?}",
            rec.damaged
        );
        check_all(&engine, &want);
        // And the engine still works: flush, seal and reopen once more.
        engine.flush().unwrap();
        engine.seal_all().unwrap();
        check_all(&engine, &want);
        engine.close().unwrap();
        drop(engine);
        let (engine, _) = Engine::open(config(dir.path(), Faults::none())).unwrap();
        check_all(&engine, &want);
        assert!(
            leftover_temp_files(&dir.path().join("store")) == 0,
            "step {k}: temporary files left"
        );
        engine.close().unwrap();
        wal.close();
    }
}

#[test]
fn crash_at_every_step_recovers_every_span_once_slice_0() {
    crash_at_steps(0);
}

#[test]
fn crash_at_every_step_recovers_every_span_once_slice_1() {
    crash_at_steps(1);
}

#[test]
fn crash_at_every_step_recovers_every_span_once_slice_2() {
    crash_at_steps(2);
}

#[test]
fn crash_at_every_step_recovers_every_span_once_slice_3() {
    crash_at_steps(3);
}

fn leftover_temp_files(dir: &Path) -> usize {
    let mut n = 0;
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        let p = e.path();
        if p.is_dir() {
            n += leftover_temp_files(&p);
        } else if p.extension().is_some_and(|x| x == "tmp") {
            n += 1;
        }
    }
    n
}

/// Every segment file under `dir`.
fn segments(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        let p = e.path();
        if p.is_dir() {
            segments(&p, out);
        } else if p.extension().is_some_and(|x| x == "pls") {
            out.push(p);
        }
    }
}

#[test]
fn damaged_files_are_reported_not_read_as_data() {
    let dir = tempfile::tempdir().unwrap();
    let wal = open_wal(&dir.path().join("wal"));
    let want = write_log(&wal, &batch(5, 8));
    let (engine, _) = Engine::open(config(dir.path(), Faults::none())).unwrap();
    engine.flush().unwrap();
    engine.seal_all().unwrap();
    engine.close().unwrap();
    drop(engine);
    let mut files = Vec::new();
    segments(&dir.path().join("store"), &mut files);
    files.sort();
    assert!(files.len() >= 2);

    // A flipped byte in the middle of a file (content or rows): lookups fail with an
    // error instead of returning wrong spans.
    let victim = &files[0];
    let mut b = std::fs::read(victim).unwrap();
    let mid = b.len() / 3;
    b[mid] ^= 0x55;
    std::fs::write(victim, &b).unwrap();
    // A tail cut off another file: it no longer opens and is set aside.
    let cut = &files[1];
    let b = std::fs::read(cut).unwrap();
    std::fs::write(cut, &b[..b.len() - 10]).unwrap();

    let (engine, rec) = Engine::open(config(dir.path(), Faults::none())).unwrap();
    assert_eq!(rec.damaged.len(), 1, "{:?}", rec.damaged);
    let mut errors = 0;
    let mut wrong = 0;
    for (p, recs) in &want {
        for r in recs {
            let mut got = Vec::new();
            match engine.trace(*p, &r.trace_id, &mut |x| {
                got.push(x);
                Ok(())
            }) {
                Err(_) => errors += 1,
                Ok(()) => {
                    wrong += got.iter().filter(|g| !recs.contains(g)).count();
                }
            }
        }
    }
    assert!(errors > 0, "damage went unnoticed");
    assert_eq!(wrong, 0, "damaged data was returned as spans");
    engine.close().unwrap();
    wal.close();
}

#[test]
fn damaged_checkpoint_refuses_to_start() {
    let dir = tempfile::tempdir().unwrap();
    let wal = open_wal(&dir.path().join("wal"));
    write_log(&wal, &batch(6, 3));
    let (engine, _) = Engine::open(config(dir.path(), Faults::none())).unwrap();
    engine.flush().unwrap();
    engine.close().unwrap();
    drop(engine);
    let cp = dir.path().join("store").join("CHECKPOINT");
    let mut b = std::fs::read(&cp).unwrap();
    b[10] ^= 1;
    std::fs::write(&cp, b).unwrap();
    assert!(Engine::open(config(dir.path(), Faults::none())).is_err());
    wal.close();
}
