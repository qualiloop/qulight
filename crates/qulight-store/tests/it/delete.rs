//! Deleting traces: hidden from every read at once, gone from disk after the purge, and a
//! crash at any step of either loses nothing else and never brings a deleted span back.
//! The write-ahead log and its replay honour deletes.

use crate::common;

use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use common::{Rng, T0, check_all, config, conversation_json, open_wal, payload, write_log};
use qulight_store::day::NS_PER_DAY;
use qulight_store::fault::Faults;
use qulight_store::{Engine, SpanRecord, SpanStore};
use qulight_wal::Wal;

const SECRET: &str = "sk-live-0123456789abcdefSECRET";
const DAY0: u32 = (T0 / NS_PER_DAY) as u32;

type Want = BTreeMap<i64, Vec<SpanRecord>>;

/// One span whose input holds [`SECRET`] and the system prompt every conversation shares.
fn secret_body(trace: &str, day: u64) -> String {
    let s = T0 + day * NS_PER_DAY + 3_600_000_000_000;
    let input = serde_json::json!([
        {"role": "system", "parts": [{"type": "text", "content": "You are a coding agent."}]},
        {"role": "user", "parts": [{"type": "text", "content": format!("my key is {SECRET}")}]},
    ]);
    serde_json::json!({"resourceSpans": [{
        "resource": {"attributes": [{"key": "service.name", "value": {"stringValue": "agent"}}]},
        "scopeSpans": [{"scope": {"name": "test"}, "spans": [{
            "traceId": trace,
            "spanId": "00000000000000aa",
            "name": "chat claude-x",
            "kind": 3,
            "startTimeUnixNano": s.to_string(),
            "endTimeUnixNano": (s + 1_000).to_string(),
            "attributes": [
                {"key": "gen_ai.operation.name", "value": {"stringValue": "chat"}},
                {"key": "gen_ai.conversation.id", "value": {"stringValue": "s0"}},
                {"key": "gen_ai.input.messages", "value": {"stringValue": input.to_string()}},
            ],
        }]}],
    }]})
    .to_string()
}

const SECRET_TRACE: &str = "5ec2e75ec2e75ec2e75ec2e75ec2e700";

fn secret_id() -> [u8; 16] {
    let mut t = [0u8; 16];
    for (i, b) in t.iter_mut().enumerate() {
        *b = u8::from_str_radix(&SECRET_TRACE[2 * i..2 * i + 2], 16).unwrap();
    }
    t
}

/// Two days of conversations (some with large bodies), plus the secret span on day 0.
fn batch(seed: u64, n: usize, secret: bool) -> Vec<Vec<u8>> {
    let mut rng = Rng(seed);
    let mut out: Vec<Vec<u8>> = (0..n)
        .map(|i| {
            let day = (i % 2) as u64;
            let big = if i % 4 == 0 { 12_000 } else { 0 };
            let body = conversation_json(&mut rng, &format!("s{}", i % 3), day, 1 + i % 3, big);
            payload(1 + i64::from(i % 6 == 3), T0 + day * NS_PER_DAY + 1, &body)
        })
        .collect();
    if secret {
        out.push(payload(1, T0 + 1, &secret_body(SECRET_TRACE, 0)));
    }
    out
}

fn merge(a: &mut Want, b: Want) {
    for (p, v) in b {
        a.entry(p).or_default().extend(v);
    }
}

/// The traces of project 1 to delete: the secret one and every third other one.
fn victims(want: &Want) -> Vec<[u8; 16]> {
    let mut ids: Vec<[u8; 16]> = want[&1].iter().map(|r| r.trace_id).collect();
    ids.sort_unstable();
    ids.dedup();
    let mut v: Vec<[u8; 16]> = ids.into_iter().step_by(3).collect();
    if !v.contains(&secret_id()) {
        v.push(secret_id());
    }
    v
}

fn without(want: &Want, ids: &[[u8; 16]]) -> Want {
    let ids: HashSet<[u8; 16]> = ids.iter().copied().collect();
    want.iter()
        .map(|(p, v)| {
            (
                *p,
                v.iter()
                    .filter(|r| *p != 1 || !ids.contains(&r.trace_id))
                    .cloned()
                    .collect(),
            )
        })
        .collect()
}

fn trace_len(engine: &Engine, id: &[u8; 16]) -> usize {
    let mut n = 0;
    engine
        .trace(1, id, &mut |_| {
            n += 1;
            Ok(())
        })
        .unwrap();
    n
}

/// Every read of project 1 leaves the deleted traces out.
fn check_gone(engine: &Engine, ids: &[[u8; 16]]) {
    for id in ids {
        assert_eq!(trace_len(engine, id), 0, "deleted trace still readable");
    }
    let ids: HashSet<[u8; 16]> = ids.iter().copied().collect();
    for d in engine.days(1) {
        let mut seen = 0;
        engine
            .scan_day(1, d, &|_| true, true, &mut |s| {
                seen += usize::from(ids.contains(&s.rec.trace_id));
                Ok(())
            })
            .unwrap();
        engine
            .read_day_rows(1, d, &|_| true, &mut |s| {
                seen += usize::from(ids.contains(&s.rec.trace_id));
                Ok(())
            })
            .unwrap();
        assert_eq!(seen, 0, "day {d}: deleted rows in a scan");
    }
    let mut n = 0;
    engine
        .session(1, "s0", &mut |r| {
            n += usize::from(ids.contains(&r.trace_id));
            Ok(())
        })
        .unwrap();
    assert_eq!(n, 0, "deleted spans in a session");
}

/// Whether a file of the log holds `needle`.
fn log_has(wal_dir: &Path, needle: &[u8]) -> bool {
    std::fs::read_dir(wal_dir).unwrap().flatten().any(|e| {
        std::fs::read(e.path()).is_ok_and(|b| b.windows(needle.len()).any(|w| w == needle))
    })
}

fn leftover_temp_files(dir: &Path) -> usize {
    let mut n = 0;
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = e.path();
        if p.is_dir() {
            n += leftover_temp_files(&p);
        } else if p.extension().is_some_and(|x| x == "tmp") {
            n += 1;
        }
    }
    n
}

/// A store with sealed days (first batch) and spans only in the log (second batch).
fn setup(root: &Path) -> (Wal, Want) {
    let wal = open_wal(&root.join("wal"));
    let mut want = write_log(&wal, &batch(3, 8, true));
    let (engine, _) = Engine::open(config(root, Faults::none())).unwrap();
    engine.sync().unwrap();
    engine.flush().unwrap();
    engine.seal_all().unwrap();
    engine.close().unwrap();
    drop(engine);
    merge(&mut want, write_log(&wal, &batch(7, 5, false)));
    (wal, want)
}

#[test]
fn deleted_traces_are_hidden_at_once_and_gone_after_the_purge() {
    let dir = tempfile::tempdir().unwrap();
    let (wal, want) = setup(dir.path());
    let ids = victims(&want);
    let rest = without(&want, &ids);
    let (engine, _) = Engine::open(config(dir.path(), Faults::none())).unwrap();
    engine.sync().unwrap();
    assert!(engine.day_content_has(1, DAY0, SECRET.as_bytes()).unwrap());
    // The log moves on to a new segment first, as the server does, so the spans
    // deleted can leave the log at once.
    wal.rotate_blocking().unwrap();
    let res = engine.delete_traces(1, &ids).unwrap();
    assert_eq!(res.traces, ids.len() as u64);
    assert!(!log_has(&dir.path().join("wal"), SECRET.as_bytes()));
    check_gone(&engine, &ids);
    check_all(&engine, &rest);
    // Days with deletes waiting are read from their rows, not their digests and totals.
    for d in engine.days(1) {
        assert!(engine.day_totals(1, d).unwrap().is_none());
        let mut digests = 0;
        engine
            .read_day(
                1,
                d,
                &|_| true,
                &mut |_| {
                    digests += 1;
                    Ok(())
                },
                &mut |_| Ok(()),
            )
            .unwrap();
        assert_eq!(digests, 0);
    }
    assert_ne!(engine.pending_deletes().len(), 0);
    let (_, same) = engine.recount_disk_bytes();
    assert!(same, "running total off after a delete");
    // A restart keeps them hidden.
    drop(engine);
    let (engine, _) = Engine::open(config(dir.path(), Faults::none())).unwrap();
    check_gone(&engine, &ids);
    check_all(&engine, &rest);
    // The purge writes the days again without them; the content only they used is gone,
    // content they shared with others stays.
    assert!(engine.day_content_has(1, DAY0, SECRET.as_bytes()).unwrap());
    let n = engine.purge_all().unwrap();
    assert!(n >= 1);
    assert_eq!(engine.pending_deletes().len(), 0);
    assert!(!engine.day_content_has(1, DAY0, SECRET.as_bytes()).unwrap());
    assert!(
        engine
            .day_content_has(1, DAY0, b"You are a coding agent.")
            .unwrap()
    );
    check_gone(&engine, &ids);
    check_all(&engine, &rest);
    for d in engine.days(1) {
        assert!(
            engine.day_totals(1, d).unwrap().is_some(),
            "day {d} has no totals"
        );
    }
    let (_, same) = engine.recount_disk_bytes();
    assert!(same, "running total off after a purge");
    let records = std::fs::read_dir(dir.path().join("store").join("p1"))
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("delete-"))
        .count();
    assert_eq!(records, 0, "delete record left after the purge");
    engine.close().unwrap();
    drop(engine);
    let (engine, _) = Engine::open(config(dir.path(), Faults::none())).unwrap();
    check_gone(&engine, &ids);
    check_all(&engine, &rest);
    engine.close().unwrap();
    wal.close();
}

#[test]
fn spans_sent_after_a_delete_stay_and_reuse_no_emptied_content() {
    let dir = tempfile::tempdir().unwrap();
    let (wal, want) = setup(dir.path());
    let (engine, _) = Engine::open(config(dir.path(), Faults::none())).unwrap();
    engine.sync().unwrap();
    engine.delete_traces(1, &[secret_id()]).unwrap();
    assert_eq!(trace_len(&engine, &secret_id()), 0);
    // The same trace id again, with the same content, after the delete: new data.
    let again = write_log(&wal, &[payload(1, T0 + 1, &secret_body(SECRET_TRACE, 0))]);
    engine.sync().unwrap();
    assert_eq!(trace_len(&engine, &secret_id()), 1);
    engine.purge_all().unwrap();
    assert_eq!(trace_len(&engine, &secret_id()), 1);
    let mut rest = without(&want, &[secret_id()]);
    merge(&mut rest, again);
    check_all(&engine, &rest);
    // Its content is whole: it was not pointed at the item the purge emptied.
    let mut items = Vec::new();
    engine
        .trace_shared(1, &secret_id(), &mut |s| {
            items.extend(s.items);
            Ok(())
        })
        .unwrap();
    assert!(
        items
            .iter()
            .any(|i| i.windows(SECRET.len()).any(|w| w == SECRET.as_bytes()))
    );
    engine.close().unwrap();
    drop(engine);
    let (engine, _) = Engine::open(config(dir.path(), Faults::none())).unwrap();
    check_all(&engine, &rest);
    engine.close().unwrap();
    wal.close();
}

#[test]
fn log_replay_honours_deletes() {
    let dir = tempfile::tempdir().unwrap();
    let wal = open_wal(&dir.path().join("wal"));
    let want = write_log(&wal, &batch(5, 6, true));
    let ids = victims(&want);
    let (engine, _) = Engine::open(config(dir.path(), Faults::none())).unwrap();
    // Taken in but not flushed: the spans are in the buffer and the log only.
    engine.sync().unwrap();
    engine.delete_traces(1, &ids).unwrap();
    // Sent after the delete, never flushed.
    let later = write_log(&wal, &batch(9, 4, false));
    engine.sync().unwrap();
    // A crash: no close, the buffer is lost, the log is replayed.
    drop(engine);
    let (engine, _) = Engine::open(config(dir.path(), Faults::none())).unwrap();
    let mut rest = without(&want, &ids);
    merge(&mut rest, later);
    check_gone(&engine, &ids);
    check_all(&engine, &rest);
    engine.purge_all().unwrap();
    drop(engine);
    let (engine, _) = Engine::open(config(dir.path(), Faults::none())).unwrap();
    check_gone(&engine, &ids);
    check_all(&engine, &rest);
    engine.close().unwrap();
    wal.close();
}

/// Steps a clean run of `f` passes.
fn steps(f: &dyn Fn(&Path, Faults) -> Result<(), qulight_store::Error>) -> u64 {
    let dir = tempfile::tempdir().unwrap();
    let (wal, _) = setup(dir.path());
    let counter = std::sync::Arc::new(Faults::count());
    let c = std::sync::Arc::clone(&counter);
    // The plan is moved in; count through a hook that shares the counter.
    f(
        dir.path(),
        Faults::hook(std::sync::Arc::new(move |s| {
            let _ = c.check(s);
        })),
    )
    .unwrap();
    wal.close();
    counter.steps().len() as u64
}

/// What [`setup`] writes, decoded.
fn setup_want() -> Want {
    let norm = qulight_normalise::Normaliser::new();
    let mut want = Want::new();
    for p in batch(3, 8, true).into_iter().chain(batch(7, 5, false)) {
        let d = qulight_store::otlp::decode(&norm, &p).unwrap();
        want.entry(d.project).or_default().extend(d.spans);
    }
    want
}

fn delete_run(root: &Path, faults: Faults) -> Result<(), qulight_store::Error> {
    let (engine, _) = Engine::open(config(root, faults))?;
    engine.sync()?;
    engine.delete_traces(1, &victims(&setup_want()))?;
    Ok(())
}

#[test]
fn a_crash_during_a_delete_loses_nothing_else() {
    let total = steps(&delete_run);
    assert!(total > 3, "only {total} steps");
    for k in 1..=total + 1 {
        let dir = tempfile::tempdir().unwrap();
        let (wal, want) = setup(dir.path());
        let ids = victims(&want);
        let done = delete_run(dir.path(), Faults::fail_at(k)).is_ok();
        let (engine, rec) = Engine::open(config(dir.path(), Faults::none()))
            .unwrap_or_else(|e| panic!("step {k}: reopen failed: {e}"));
        assert!(
            rec.damaged.is_empty(),
            "step {k}: damaged {:?}",
            rec.damaged
        );
        // All or nothing, and once acknowledged, for good.
        let present: Vec<bool> = ids.iter().map(|t| trace_len(&engine, t) > 0).collect();
        let deleted = present.iter().all(|p| !p);
        assert!(
            deleted || present.iter().all(|p| *p),
            "step {k}: half a delete"
        );
        assert!(
            !done || deleted,
            "step {k}: an acknowledged delete came back"
        );
        let rest = if deleted {
            without(&want, &ids)
        } else {
            want.clone()
        };
        check_all(&engine, &rest);
        engine.purge_all().unwrap();
        check_all(&engine, &rest);
        drop(engine);
        let (engine, _) = Engine::open(config(dir.path(), Faults::none())).unwrap();
        check_all(&engine, &rest);
        if deleted {
            check_gone(&engine, &ids);
        }
        assert_eq!(
            leftover_temp_files(&dir.path().join("store")),
            0,
            "step {k}"
        );
        engine.close().unwrap();
        wal.close();
    }
}

fn purge_run(root: &Path, faults: Faults) -> Result<(), qulight_store::Error> {
    let (engine, _) = Engine::open(config(root, faults))?;
    engine.purge_all()?;
    engine.close()
}

/// [`setup`] plus a delete done cleanly, waiting to be purged.
fn deleted(root: &Path) -> (Wal, Want, Vec<[u8; 16]>) {
    let (wal, want) = setup(root);
    let ids = victims(&want);
    let (engine, _) = Engine::open(config(root, Faults::none())).unwrap();
    engine.sync().unwrap();
    engine.delete_traces(1, &ids).unwrap();
    engine.close().unwrap();
    (wal, want, ids)
}

#[test]
fn a_crash_during_a_purge_never_brings_deleted_spans_back() {
    let total = {
        let dir = tempfile::tempdir().unwrap();
        let (wal, _, _) = deleted(dir.path());
        let counter = std::sync::Arc::new(Faults::count());
        let c = std::sync::Arc::clone(&counter);
        purge_run(
            dir.path(),
            Faults::hook(std::sync::Arc::new(move |s| {
                let _ = c.check(s);
            })),
        )
        .unwrap();
        wal.close();
        counter.steps().len() as u64
    };
    assert!(total > 5, "only {total} steps");
    for k in 1..=total + 1 {
        let dir = tempfile::tempdir().unwrap();
        let (wal, want, ids) = deleted(dir.path());
        let rest = without(&want, &ids);
        let _ = purge_run(dir.path(), Faults::fail_at(k));
        let (engine, rec) = Engine::open(config(dir.path(), Faults::none()))
            .unwrap_or_else(|e| panic!("step {k}: reopen failed: {e}"));
        assert!(
            rec.damaged.is_empty(),
            "step {k}: damaged {:?}",
            rec.damaged
        );
        check_gone(&engine, &ids);
        check_all(&engine, &rest);
        engine.purge_all().unwrap();
        assert!(engine.pending_deletes().is_empty(), "step {k}");
        assert!(
            !engine.day_content_has(1, DAY0, SECRET.as_bytes()).unwrap(),
            "step {k}: secret still stored"
        );
        check_gone(&engine, &ids);
        check_all(&engine, &rest);
        let (_, same) = engine.recount_disk_bytes();
        assert!(same, "step {k}: running total off");
        drop(engine);
        let (engine, _) = Engine::open(config(dir.path(), Faults::none())).unwrap();
        check_gone(&engine, &ids);
        check_all(&engine, &rest);
        assert_eq!(
            leftover_temp_files(&dir.path().join("store")),
            0,
            "step {k}"
        );
        engine.close().unwrap();
        wal.close();
    }
}

#[test]
fn deleting_a_project_deletes_its_days_and_dictionaries() {
    let dir = tempfile::tempdir().unwrap();
    let (wal, want) = setup(dir.path());
    let (engine, _) = Engine::open(config(dir.path(), Faults::none())).unwrap();
    engine.sync().unwrap();
    assert_ne!(engine.days(1).len(), 0);
    let days = engine.days(1);
    assert!(days.len() >= 2);
    let gone = engine.delete_days(1, 0, u32::MAX).unwrap();
    assert_eq!(gone.into_iter().collect::<Vec<_>>(), days);
    assert_eq!(engine.days(1), [0u32; 0]);
    for r in &want[&1] {
        assert_eq!(trace_len(&engine, &r.trace_id), 0);
    }
    let left: Vec<String> = std::fs::read_dir(dir.path().join("store").join("p1")).map_or_else(
        |_| Vec::new(),
        |d| {
            d.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        },
    );
    assert!(left.is_empty(), "left in the project folder: {left:?}");
    // The other project is untouched.
    let other: Want = want
        .iter()
        .filter(|(p, _)| **p != 1)
        .map(|(p, v)| (*p, v.clone()))
        .collect();
    check_all(&engine, &other);
    let (_, same) = engine.recount_disk_bytes();
    assert!(same);
    drop(engine);
    let (engine, _) = Engine::open(config(dir.path(), Faults::none())).unwrap();
    assert_eq!(engine.days(1), [0u32; 0]);
    check_all(&engine, &other);
    engine.close().unwrap();
    wal.close();
}
