//! Tiering sealed days to remote storage, per-project retention and the storage report,
//! against an in-memory object store that can fail on demand. The same paths run
//! against `MinIO` in the server's tests.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    reason = "test code fails loudly and uses small numbers"
)]

use crate::common;

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use common::{Rng, T0, check_all, config, conversation_json, open_wal, payload, write_log};
use qulight_store::day::NS_PER_DAY;
use qulight_store::fault::Faults;
use qulight_store::{Engine, Error, Remote, SpanRecord, SpanStore, StoreConfig};

#[derive(Default)]
pub(crate) struct FakeRemote {
    objects: Mutex<HashMap<String, Vec<u8>>>,
    pub(crate) down: AtomicBool,
    /// Store a cut copy (the store "loses" the tail).
    cut: AtomicBool,
    reads: AtomicU64,
}

impl FakeRemote {
    fn check(&self) -> qulight_store::Result<()> {
        if self.down.load(Ordering::SeqCst) {
            Err(Error::Remote("connection refused".to_owned()))
        } else {
            Ok(())
        }
    }

    pub(crate) fn keys(&self) -> Vec<String> {
        let mut k: Vec<String> = self.objects.lock().unwrap().keys().cloned().collect();
        k.sort();
        k
    }
}

impl Remote for FakeRemote {
    fn put_file(&self, key: &str, path: &Path) -> qulight_store::Result<u64> {
        self.check()?;
        let mut b = std::fs::read(path).unwrap();
        let n = b.len() as u64;
        if self.cut.load(Ordering::SeqCst) {
            b.truncate(b.len() / 2);
        }
        self.objects.lock().unwrap().insert(key.to_owned(), b);
        Ok(n)
    }

    fn size(&self, key: &str) -> qulight_store::Result<Option<u64>> {
        self.check()?;
        Ok(self
            .objects
            .lock()
            .unwrap()
            .get(key)
            .map(|b| b.len() as u64))
    }

    fn read(&self, key: &str, offset: u64, len: usize) -> qulight_store::Result<Vec<u8>> {
        self.check()?;
        self.reads.fetch_add(1, Ordering::SeqCst);
        let o = self.objects.lock().unwrap();
        let b = o
            .get(key)
            .ok_or_else(|| Error::Remote(format!("{key}: NoSuchKey")))?;
        let start = offset as usize;
        b.get(start..start + len)
            .map(<[u8]>::to_vec)
            .ok_or_else(|| Error::Remote(format!("{key}: InvalidRange")))
    }

    fn delete(&self, key: &str) -> qulight_store::Result<()> {
        self.check()?;
        self.objects.lock().unwrap().remove(key);
        Ok(())
    }

    fn location(&self) -> String {
        "memory://test/".to_owned()
    }
}

pub(crate) fn tier_config(root: &Path, remote: &Arc<FakeRemote>, faults: Faults) -> StoreConfig {
    let mut c = config(root, faults);
    c.remote = Some(Arc::clone(remote) as Arc<dyn Remote>);
    c.tier_after_days = 0;
    c
}

/// Two projects, three days each.
fn sample(rng: &mut Rng, n: usize) -> Vec<Vec<u8>> {
    (0..n)
        .map(|i| {
            let project = 1 + (i % 2) as i64;
            let day = (i % 3) as u64;
            let big = if i % 5 == 0 { 20_000 } else { 0 };
            let body = conversation_json(rng, &format!("s{}", i % 7), day, 1 + i % 4, big);
            payload(project, T0 + day * NS_PER_DAY + NS_PER_DAY / 2, &body)
        })
        .collect()
}

fn files(dir: &Path, ext: &str, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        let p = e.path();
        if p.is_dir() {
            files(&p, ext, out);
        } else if p.extension().is_some_and(|x| x == ext) {
            out.push(p);
        }
    }
}

fn count(root: &Path, ext: &str) -> usize {
    let mut v = Vec::new();
    files(&root.join("store"), ext, &mut v);
    v.len()
}

/// Bytes of the day digests, text and word indexes (they stay local when a day is
/// tiered).
fn digest_bytes(root: &Path) -> u64 {
    let mut v = Vec::new();
    files(&root.join("store"), "pld", &mut v);
    files(&root.join("store"), "pli", &mut v);
    files(&root.join("store"), "plw", &mut v);
    v.iter()
        .map(|p| std::fs::metadata(p).map_or(0, |m| m.len()))
        .sum()
}

fn tier_all(engine: &Engine) -> usize {
    let mut n = 0;
    while engine.tier_once().unwrap() {
        n += 1;
    }
    n
}

fn merge(a: &mut BTreeMap<i64, Vec<SpanRecord>>, b: BTreeMap<i64, Vec<SpanRecord>>) {
    for (p, v) in b {
        a.entry(p).or_default().extend(v);
    }
}

#[test]
fn tiered_days_read_back_through_range_reads() {
    let dir = tempfile::tempdir().unwrap();
    let wal = open_wal(&dir.path().join("wal"));
    let want = write_log(&wal, &sample(&mut Rng(1), 30));
    let remote = Arc::new(FakeRemote::default());
    let (engine, _) = Engine::open(tier_config(dir.path(), &remote, Faults::none())).unwrap();
    engine.flush().unwrap();
    // Parts are never tiered, only sealed days.
    assert!(!engine.tier_once().unwrap());
    assert_eq!(engine.seal_all().unwrap(), 6);
    let before = engine.storage_report();
    assert_eq!(before.remote_bytes, 0);
    assert_eq!(tier_all(&engine), 6);
    assert_eq!(remote.keys().len(), 6);
    assert!(
        remote.keys()[0].starts_with("p1/20261201/seal-"),
        "{:?}",
        remote.keys()
    );
    assert_eq!(count(dir.path(), "pls"), 0);
    assert_eq!(count(dir.path(), "plt"), 6);
    let r = engine.storage_report();
    assert_eq!(r.days_tiered, 6);
    assert!(
        r.projects
            .iter()
            .flat_map(|p| &p.days)
            .all(|d| d.tiered && d.sealed)
    );
    // The remote holds what was local; the stubs are a small part of it.
    let sealed_local: u64 = before
        .projects
        .iter()
        .flat_map(|p| &p.days)
        .map(|d| d.local_bytes)
        .sum();
    assert_eq!(r.remote_bytes, sealed_local - digest_bytes(dir.path()));
    assert!(
        r.local_bytes < before.local_bytes,
        "{} vs {}",
        r.local_bytes,
        before.local_bytes
    );
    let reads = remote.reads.load(Ordering::SeqCst);
    check_all(&engine, &want);
    assert!(
        remote.reads.load(Ordering::SeqCst) > reads,
        "lookups used range reads"
    );
    engine.close().unwrap();
    drop(engine);

    // Reopened: the stubs are found and still read through the remote store.
    let (engine, rec) = Engine::open(tier_config(dir.path(), &remote, Faults::none())).unwrap();
    assert_eq!(rec.damaged, Vec::<PathBuf>::new());
    check_all(&engine, &want);
    engine.close().unwrap();
    drop(engine);

    // Without remote settings a tiered day gives a clear error, never wrong data.
    let (engine, rec) = Engine::open(config(dir.path(), Faults::none())).unwrap();
    assert_eq!(rec.damaged, Vec::<PathBuf>::new());
    let (p, spans) = want.iter().next().unwrap();
    let e = engine
        .trace(*p, &spans[0].trace_id, &mut |_| Ok(()))
        .unwrap_err();
    assert!(e.to_string().contains("no remote storage is set up"), "{e}");
    engine.close().unwrap();
    wal.close();
}

#[test]
fn late_data_reseals_a_tiered_day_and_removes_the_old_object() {
    let dir = tempfile::tempdir().unwrap();
    let wal = open_wal(&dir.path().join("wal"));
    let mut rng = Rng(2);
    let mut want = write_log(&wal, &sample(&mut rng, 18));
    let remote = Arc::new(FakeRemote::default());
    let (engine, _) = Engine::open(tier_config(dir.path(), &remote, Faults::none())).unwrap();
    engine.flush().unwrap();
    engine.seal_all().unwrap();
    assert_eq!(tier_all(&engine), 6);
    let first = remote.keys();
    merge(&mut want, write_log(&wal, &sample(&mut rng, 9)));
    check_all(&engine, &want);
    engine.flush().unwrap();
    assert_eq!(engine.seal_all().unwrap(), 6);
    check_all(&engine, &want);
    // The old generations are gone remotely; the new ones are local until tiered.
    assert_eq!(remote.keys(), Vec::<String>::new());
    assert_eq!(count(dir.path(), "plt"), 0);
    assert_eq!(tier_all(&engine), 6);
    let second = remote.keys();
    assert!(second.iter().all(|k| !first.contains(k)) && second.len() == 6);
    check_all(&engine, &want);
    engine.close().unwrap();
    wal.close();
}

#[test]
fn per_project_retention_deletes_remote_objects_first() {
    let dir = tempfile::tempdir().unwrap();
    let wal = open_wal(&dir.path().join("wal"));
    let want = write_log(&wal, &sample(&mut Rng(3), 18));
    let remote = Arc::new(FakeRemote::default());
    let mut cfg = tier_config(dir.path(), &remote, Faults::none());
    // Stored and tiered while every day was kept (data past retention is not stored).
    let (engine, _) = Engine::open(cfg.clone()).unwrap();
    engine.flush().unwrap();
    engine.seal_all().unwrap();
    tier_all(&engine);
    assert_eq!(remote.keys().len(), 6);
    engine.close().unwrap();
    drop(engine);
    // The clock is day T0 + 40. Project 1 now keeps 39 days (drops its first day),
    // project 2 falls back to the default of 0 (keeps everything).
    cfg.project_retention_days.insert(1, 39);
    let (engine, _) = Engine::open(cfg.clone()).unwrap();

    remote.down.store(true, Ordering::SeqCst);
    engine.apply_retention().unwrap();
    // The remote delete failed: the day stays, the error shows.
    assert_eq!(engine.days(1).len(), 3);
    let r = engine.storage_report();
    assert!(
        r.last_error
            .unwrap_or_default()
            .contains("connection refused")
    );
    assert_eq!(
        r.projects
            .iter()
            .find(|p| p.project == 1)
            .unwrap()
            .retention_days,
        39
    );
    assert_eq!(
        r.projects
            .iter()
            .find(|p| p.project == 2)
            .unwrap()
            .retention_days,
        0
    );

    remote.down.store(false, Ordering::SeqCst);
    engine.apply_retention().unwrap();
    let day0 = (T0 / NS_PER_DAY) as u32;
    assert_eq!(engine.days(1), vec![day0 + 1, day0 + 2]);
    assert_eq!(engine.days(2).len(), 3);
    assert_eq!(remote.keys().len(), 5);
    assert!(!remote.keys().iter().any(|k| k.starts_with("p1/20261201/")));
    assert!(!dir.path().join("store/p1/20261201").exists());
    assert_eq!(engine.storage_report().days_dropped, 1);
    let kept: BTreeMap<i64, Vec<SpanRecord>> = want
        .into_iter()
        .map(|(p, v)| {
            let v = v
                .into_iter()
                .filter(|r| p != 1 || r.start / NS_PER_DAY != u64::from(day0))
                .collect();
            (p, v)
        })
        .collect();
    check_all(&engine, &kept);
    engine.close().unwrap();
    wal.close();
}

#[test]
fn failed_or_bad_uploads_keep_the_local_file() {
    let dir = tempfile::tempdir().unwrap();
    let wal = open_wal(&dir.path().join("wal"));
    let want = write_log(&wal, &sample(&mut Rng(4), 12));
    let remote = Arc::new(FakeRemote::default());
    let (engine, _) = Engine::open(tier_config(dir.path(), &remote, Faults::none())).unwrap();
    engine.flush().unwrap();
    engine.seal_all().unwrap();
    remote.down.store(true, Ordering::SeqCst);
    assert!(engine.tier_once().is_err());
    remote.down.store(false, Ordering::SeqCst);
    remote.cut.store(true, Ordering::SeqCst);
    let e = engine.tier_once().unwrap_err();
    assert!(e.to_string().contains("does not match"), "{e}");
    assert_eq!(count(dir.path(), "plt"), 0);
    assert_eq!(count(dir.path(), "pls"), 6);
    let r = engine.storage_report();
    assert_eq!((r.days_tiered, r.tier_errors), (0, 2));
    check_all(&engine, &want);
    // Both failed days wait before the next try; the other four go now.
    remote.cut.store(false, Ordering::SeqCst);
    assert_eq!(tier_all(&engine), 4);
    check_all(&engine, &want);
    engine.close().unwrap();
    wal.close();
}

/// Open, take in the log, flush, seal, tier everything, close.
fn scenario(root: &Path, remote: &Arc<FakeRemote>, faults: Faults) -> qulight_store::Result<()> {
    let (engine, _) = Engine::open(tier_config(root, remote, faults))?;
    engine.sync()?;
    engine.flush()?;
    engine.seal_all()?;
    while engine.tier_once()? {}
    engine.close()
}

/// How many tests share the crash steps. Each step is checked by exactly one of them, and
/// they run side by side, so the slowest test of the binary is a quarter as long.
const CRASH_SLICES: u64 = 4;

/// Crash at every tiering step `k` where `k % CRASH_SLICES == slice`, then reopen and check
/// that nothing is lost.
fn crash_at_tiering_steps(slice: u64) {
    let payloads = sample(&mut Rng(5), 12);
    let total = {
        let dir = tempfile::tempdir().unwrap();
        let wal = open_wal(&dir.path().join("wal"));
        write_log(&wal, &payloads);
        let counter = Arc::new(Faults::count());
        let remote = Arc::new(FakeRemote::default());
        let mut cfg = tier_config(dir.path(), &remote, Faults::none());
        cfg.faults = Arc::clone(&counter);
        let (engine, _) = Engine::open(cfg).unwrap();
        engine.sync().unwrap();
        engine.flush().unwrap();
        engine.seal_all().unwrap();
        let before = counter.steps().len();
        while engine.tier_once().unwrap() {}
        let steps = counter.steps();
        assert!(steps[before..].contains(&"tier.stub"), "{steps:?}");
        engine.close().unwrap();
        wal.close();
        steps.len()
    };
    // A guard against a slice that would check nothing if the steps ever get fewer.
    assert!(total as u64 + 1 >= CRASH_SLICES, "only {total} steps");
    for k in (1..=total as u64 + 1).filter(|k| k % CRASH_SLICES == slice) {
        let dir = tempfile::tempdir().unwrap();
        let wal = open_wal(&dir.path().join("wal"));
        let want = write_log(&wal, &payloads);
        let remote = Arc::new(FakeRemote::default());
        let _ = scenario(dir.path(), &remote, Faults::fail_at(k));
        let (engine, rec) = Engine::open(tier_config(dir.path(), &remote, Faults::none()))
            .map_err(|e| format!("step {k}: reopen failed: {e}"))
            .unwrap();
        assert!(
            rec.damaged.is_empty(),
            "step {k}: damaged {:?}",
            rec.damaged
        );
        check_all(&engine, &want);
        engine.flush().unwrap();
        engine.seal_all().unwrap();
        tier_all(&engine);
        check_all(&engine, &want);
        assert_eq!(count(dir.path(), "pls"), 0, "step {k}");
        assert_eq!(remote.keys().len(), 6, "step {k}: {:?}", remote.keys());
        engine.close().unwrap();
        wal.close();
    }
}

#[test]
fn crash_at_every_tiering_step_loses_nothing_slice_0() {
    crash_at_tiering_steps(0);
}

#[test]
fn crash_at_every_tiering_step_loses_nothing_slice_1() {
    crash_at_tiering_steps(1);
}

#[test]
fn crash_at_every_tiering_step_loses_nothing_slice_2() {
    crash_at_tiering_steps(2);
}

#[test]
fn crash_at_every_tiering_step_loses_nothing_slice_3() {
    crash_at_tiering_steps(3);
}

/// One LLM metric point on `day`.
fn metric_payload(project: i64, day: u64, i: u64) -> Vec<u8> {
    let t = T0 + day * NS_PER_DAY + 1_000 + i;
    let body = serde_json::json!({"resourceMetrics": [{
        "resource": {"attributes": [{"key": "service.name", "value": {"stringValue": "app"}}]},
        "scopeMetrics": [{"scope": {"name": "m"}, "metrics": [
            {"name": "gen_ai.client.token.usage", "unit": "tokens", "sum": {"isMonotonic": true,
              "aggregationTemporality": 1, "dataPoints": [{"timeUnixNano": t.to_string(),
              "asInt": (10 + i).to_string()}]}}]}]}]})
    .to_string();
    common::payload_of(
        qulight_wal::record::Signal::Metrics,
        project,
        T0 + day * NS_PER_DAY,
        &body,
    )
}

fn metric_count(engine: &Engine, project: i64) -> usize {
    let mut n = 0;
    engine
        .metrics(project, 0, u64::MAX, &mut |_| {
            n += 1;
            Ok(())
        })
        .unwrap();
    n
}

/// Metric files (LLM and coding-agent series only, by default) stay local when a day's
/// span files move to remote storage; retention deletes them with the day.
#[test]
fn metric_files_stay_local_when_a_day_is_tiered() {
    let dir = tempfile::tempdir().unwrap();
    let wal = open_wal(&dir.path().join("wal"));
    let mut payloads = sample(&mut Rng(9), 12);
    payloads.extend((0..30).map(|i| metric_payload(1, i % 3, i)));
    let want = write_log(&wal, &payloads);
    let remote = Arc::new(FakeRemote::default());
    let (engine, _) = Engine::open(tier_config(dir.path(), &remote, Faults::none())).unwrap();
    engine.flush().unwrap();
    engine.seal_all().unwrap();
    assert!(tier_all(&engine) > 0);
    let keys = remote.keys();
    assert_ne!(keys.len(), 0);
    assert!(
        keys.iter().all(|k| !Path::new(k)
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("plm"))),
        "{:?}",
        remote.keys()
    );
    assert_eq!(
        count(dir.path(), "plm"),
        3,
        "one sealed metric file per day"
    );
    assert_eq!(metric_count(&engine, 1), 30);
    check_all(&engine, &want);
    engine.close().unwrap();
    drop(engine);
    // Reopened, and then retention drops day 0 of project 1 with its metric file.
    let mut cfg = tier_config(dir.path(), &remote, Faults::none());
    cfg.project_retention_days.insert(1, 39);
    let (engine, _) = Engine::open(cfg).unwrap();
    assert_eq!(metric_count(&engine, 1), 30);
    engine.apply_retention().unwrap();
    assert_eq!(metric_count(&engine, 1), 20);
    assert_eq!(count(dir.path(), "plm"), 2);
    engine.close().unwrap();
    wal.close();
}
