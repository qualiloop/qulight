//! Retention by size: the store and per-project caps delete whole days, oldest first,
//! never the current day; the running total of local bytes matches the files on disk
//! through flushes, seals, tiering, restarts and deletions; a crash during a deletion
//! leaves every day whole or gone.

use crate::common;
use crate::tier::{FakeRemote, tier_config};

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use common::{Rng, T0, config};
use qulight_store::day::NS_PER_DAY;
use qulight_store::fault::Faults;
use qulight_store::{Engine, SizeCap, SpanRecord, SpanStore, StoreConfig};

const DAY0: u32 = (T0 / NS_PER_DAY) as u32;
/// Spans per stored day.
const PER_DAY: u8 = 12;

fn span(day: u32, i: u8, rng: &mut Rng) -> SpanRecord {
    let at = u64::from(day) * NS_PER_DAY + 3_600_000_000_000 + u64::from(i);
    let noise: String = (0..400)
        .map(|_| char::from_digit((rng.next() % 16) as u32, 16).unwrap_or('0'))
        .collect();
    let mut trace_id = [0u8; 16];
    trace_id[..4].copy_from_slice(&day.to_le_bytes());
    trace_id[4] = i;
    SpanRecord {
        trace_id,
        span_id: [i + 1; 8],
        name: format!("call {i}"),
        start: at,
        end: at + 5,
        attrs: format!("{{\"noise\":\"{noise}\"}}"),
        ..SpanRecord::default()
    }
}

/// Stores `PER_DAY` spans on day `DAY0 + k` of `project` and flushes.
fn fill(e: &Engine, project: i64, k: u32, rng: &mut Rng) {
    let d = DAY0 + k;
    let spans = (0..PER_DAY).map(|i| span(d, i, rng)).collect();
    e.append(project, u64::from(d) * NS_PER_DAY, spans).unwrap();
    e.flush().unwrap();
}

/// How many of the spans of day `DAY0 + k` read back.
fn found(e: &Engine, project: i64, k: u32) -> usize {
    let d = DAY0 + k;
    let mut rng = Rng(0);
    (0..PER_DAY)
        .filter(|i| {
            let want = span(d, *i, &mut rng).trace_id;
            let mut n = 0;
            e.trace(project, &want, &mut |_| {
                n += 1;
                Ok(())
            })
            .unwrap();
            n == 1
        })
        .count()
}

/// Bytes of every file of the store folder, as a directory walk sees them (the lock and
/// the checkpoint are not data and are not counted by the store).
fn walk_bytes(dir: &Path) -> u64 {
    let mut n = 0;
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        let p = e.path();
        if p.is_dir() {
            n += walk_bytes(&p);
        } else if !matches!(
            p.file_name().and_then(|x| x.to_str()),
            Some("LOCK" | "CHECKPOINT")
        ) {
            n += std::fs::metadata(&p).map_or(0, |m| m.len());
        }
    }
    n
}

/// The running total equals a fresh count and the files on disk.
fn assert_counted(e: &Engine, root: &Path) {
    let (count, same) = e.recount_disk_bytes();
    assert!(same, "running totals drifted from the files in memory");
    assert_eq!(e.disk_bytes(), count);
    assert_eq!(
        count,
        walk_bytes(&root.join("store")),
        "running total vs disk"
    );
}

fn clocked(root: &Path, today: u32) -> (StoreConfig, Arc<AtomicU64>, Arc<Mutex<Vec<String>>>) {
    let mut cfg = config(root, Faults::none());
    let clock = Arc::new(AtomicU64::new(u64::from(DAY0 + today) * NS_PER_DAY + 1));
    let c = Arc::clone(&clock);
    cfg.clock = Arc::new(move || c.load(Ordering::SeqCst));
    let told: Arc<Mutex<Vec<String>>> = Arc::default();
    let t = Arc::clone(&told);
    cfg.warn = Some(Arc::new(move |m: &str| {
        t.lock().unwrap().push(m.to_owned());
    }));
    (cfg, clock, told)
}

/// Days of the project still stored, as offsets from `DAY0`.
fn kept(e: &Engine, project: i64) -> Vec<u32> {
    e.days(project).into_iter().map(|d| d - DAY0).collect()
}

#[test]
fn the_cap_reached_during_ingest_deletes_the_oldest_days() {
    let dir = tempfile::tempdir().unwrap();
    let mut rng = Rng(1);
    // Learn the size of one day first.
    let one = {
        let probe = tempfile::tempdir().unwrap();
        let (cfg, ..) = clocked(probe.path(), 0);
        let (e, _) = Engine::open(cfg).unwrap();
        fill(&e, 1, 0, &mut Rng(1));
        e.disk_bytes()
    };
    assert!(one > 0);
    let (mut cfg, clock, told) = clocked(dir.path(), 0);
    // Three days fit, at over 90% of the cap.
    let cap = one * 3 + one / 4;
    cfg.retention_max_bytes = SizeCap::Bytes(cap);
    let (e, _) = Engine::open(cfg).unwrap();
    for k in 0..8 {
        clock.store(u64::from(DAY0 + k) * NS_PER_DAY + 1, Ordering::SeqCst);
        fill(&e, 1, k, &mut rng);
        e.apply_retention().unwrap();
        assert!(e.disk_bytes() <= cap, "day {k}: {} > {cap}", e.disk_bytes());
        assert_counted(&e, dir.path());
    }
    // The newest days stay, whole; the oldest went, whole.
    let left = kept(&e, 1);
    assert_eq!(left, vec![5, 6, 7], "{left:?}");
    for k in 0..5 {
        assert_eq!(found(&e, 1, k), 0, "day {k}");
    }
    for k in 5..8 {
        assert_eq!(found(&e, 1, k), usize::from(PER_DAY), "day {k}");
    }
    let r = e.storage_report();
    assert_eq!(r.retention_max_bytes, Some(cap));
    assert_eq!(r.days_dropped_for_size, 5);
    assert_eq!(r.days_dropped, 5);
    assert!(r.bytes_dropped_for_size >= 5 * one / 2);
    assert_eq!(r.local_bytes, e.disk_bytes());
    let lines = told.lock().unwrap().clone();
    assert!(
        lines.iter().any(|l| l.starts_with("deleted 1 day(s)")),
        "{lines:?}"
    );
    assert!(
        lines.iter().any(|l| l.contains("% of its size cap")),
        "{lines:?}"
    );
    // A backfill of two old days within the same minute: deleted at once, told once a
    // minute with the count.
    told.lock().unwrap().clear();
    fill(&e, 1, 1, &mut rng);
    fill(&e, 1, 2, &mut rng);
    e.apply_size_cap().unwrap();
    assert_eq!(kept(&e, 1), vec![5, 6, 7]);
    assert!(
        !told
            .lock()
            .unwrap()
            .iter()
            .any(|l| l.starts_with("deleted")),
        "{:?}",
        told.lock().unwrap()
    );
    clock.fetch_add(60_000_000_000, Ordering::SeqCst);
    e.apply_size_cap().unwrap();
    let lines = told.lock().unwrap().clone();
    assert!(
        lines.iter().any(|l| l.starts_with("deleted 2 day(s)")),
        "{lines:?}"
    );
}

#[test]
fn a_restart_while_over_the_cap_counts_the_files_once_and_deletes() {
    let dir = tempfile::tempdir().unwrap();
    let mut rng = Rng(2);
    let (cfg, ..) = clocked(dir.path(), 9);
    let (e, _) = Engine::open(cfg).unwrap();
    for k in 0..6 {
        fill(&e, 1, k, &mut rng);
    }
    // Sealed days, digests, totals, text indexes and a dictionary count too.
    e.seal_all().unwrap();
    assert_counted(&e, dir.path());
    let full = e.disk_bytes();
    e.close().unwrap();
    drop(e);

    let (mut cfg, ..) = clocked(dir.path(), 9);
    cfg.retention_max_bytes = SizeCap::Bytes(full / 2);
    let (e, _) = Engine::open(cfg).unwrap();
    // Counted once on open, before anything is deleted.
    assert_eq!(e.disk_bytes(), full);
    assert_counted(&e, dir.path());
    e.apply_size_cap().unwrap();
    assert!(e.disk_bytes() <= full / 2);
    assert_counted(&e, dir.path());
    let left = kept(&e, 1);
    assert_eq!(*left.last().unwrap(), 5, "{left:?}");
    assert!(!left.contains(&0), "{left:?}");
    for k in left {
        assert_eq!(found(&e, 1, k), usize::from(PER_DAY), "day {k}");
    }
}

#[test]
fn per_project_caps_only_touch_their_project() {
    let dir = tempfile::tempdir().unwrap();
    let mut rng = Rng(3);
    let (mut cfg, ..) = clocked(dir.path(), 9);
    let one = {
        let probe = tempfile::tempdir().unwrap();
        let (c, ..) = clocked(probe.path(), 9);
        let (e, _) = Engine::open(c).unwrap();
        fill(&e, 1, 0, &mut Rng(3));
        e.disk_bytes()
    };
    cfg.project_retention_max_bytes.insert(1, one * 2 + one / 2);
    let (e, _) = Engine::open(cfg).unwrap();
    for k in 0..5 {
        fill(&e, 1, k, &mut rng);
        fill(&e, 2, k, &mut rng);
    }
    e.apply_retention().unwrap();
    assert_eq!(kept(&e, 1), vec![3, 4]);
    assert_eq!(kept(&e, 2), vec![0, 1, 2, 3, 4]);
    let r = e.storage_report();
    let p1 = r.projects.iter().find(|p| p.project == 1).unwrap();
    let p2 = r.projects.iter().find(|p| p.project == 2).unwrap();
    assert_eq!(p1.retention_max_bytes, Some(one * 2 + one / 2));
    assert!(p1.local_bytes <= one * 2 + one / 2);
    assert_eq!(p2.retention_max_bytes, None);
    assert_eq!(r.retention_max_bytes, None);
    assert_counted(&e, dir.path());
}

#[test]
fn age_retention_goes_first_and_the_size_cap_after_it() {
    let dir = tempfile::tempdir().unwrap();
    let mut rng = Rng(4);
    let (cfg, ..) = clocked(dir.path(), 9);
    let (e, _) = Engine::open(cfg).unwrap();
    for k in 0..9 {
        fill(&e, 1, k, &mut rng);
    }
    let all = e.disk_bytes();
    e.close().unwrap();
    drop(e);
    let (mut cfg, ..) = clocked(dir.path(), 9);
    // Keeps days 2..=9 by age; the cap then takes more of the oldest.
    cfg.retention_days = 7;
    cfg.retention_max_bytes = SizeCap::Bytes(all / 3);
    let (e, _) = Engine::open(cfg).unwrap();
    e.apply_retention().unwrap();
    let left = kept(&e, 1);
    assert!(left.len() <= 3, "{left:?}");
    assert_eq!(*left.last().unwrap(), 8, "{left:?}");
    let r = e.storage_report();
    // Two days by age, the rest by size.
    assert_eq!(r.days_dropped, 9 - left.len() as u64);
    assert_eq!(r.days_dropped_for_size, 9 - 2 - left.len() as u64);
    assert_counted(&e, dir.path());
}

#[test]
fn the_current_day_is_never_deleted_even_alone_over_the_cap() {
    let dir = tempfile::tempdir().unwrap();
    let mut rng = Rng(5);
    let (mut cfg, _clock, told) = clocked(dir.path(), 3);
    cfg.retention_max_bytes = SizeCap::Bytes(1);
    let (e, _) = Engine::open(cfg).unwrap();
    fill(&e, 1, 2, &mut rng);
    fill(&e, 1, 3, &mut rng);
    // A day ahead (a client clock off) is not deleted either.
    fill(&e, 1, 4, &mut rng);
    e.apply_size_cap().unwrap();
    assert_eq!(kept(&e, 1), vec![3, 4]);
    assert_eq!(found(&e, 1, 3), usize::from(PER_DAY));
    e.apply_size_cap().unwrap();
    let lines = told.lock().unwrap().clone();
    let today: Vec<&String> = lines
        .iter()
        .filter(|l| l.contains("only the current day"))
        .collect();
    // Warned, once an hour at most.
    assert_eq!(today.len(), 1, "{lines:?}");
    assert!(
        today[0].contains("over its size cap of 1 bytes"),
        "{}",
        today[0]
    );
    assert_counted(&e, dir.path());
}

#[test]
fn tiered_days_count_their_local_stub_and_go_remote_too() {
    let dir = tempfile::tempdir().unwrap();
    let mut rng = Rng(6);
    let remote = Arc::new(FakeRemote::default());
    let mut cfg = tier_config(dir.path(), &remote, Faults::none());
    let clock = Arc::new(AtomicU64::new(u64::from(DAY0 + 9) * NS_PER_DAY + 1));
    let c = Arc::clone(&clock);
    cfg.clock = Arc::new(move || c.load(Ordering::SeqCst));
    let (e, _) = Engine::open(cfg).unwrap();
    for k in 0..6 {
        fill(&e, 1, k, &mut rng);
    }
    e.seal_all().unwrap();
    let local = e.disk_bytes();
    while e.tier_once().unwrap() {}
    assert_eq!(remote.keys().len(), 6);
    // Only the stubs (and digests, totals, indexes) stay local.
    let r = e.storage_report();
    assert!(r.local_bytes < local, "{} vs {local}", r.local_bytes);
    assert!(r.remote_bytes > 0);
    assert_counted(&e, dir.path());
    e.close().unwrap();
    drop(e);

    // A cap under the local bytes deletes the oldest days, remote copies first.
    let mut cfg = tier_config(dir.path(), &remote, Faults::none());
    let c = Arc::clone(&clock);
    cfg.clock = Arc::new(move || c.load(Ordering::SeqCst));
    cfg.retention_max_bytes = SizeCap::Bytes(r.local_bytes / 2);
    let (e, _) = Engine::open(cfg).unwrap();
    assert_counted(&e, dir.path());
    e.apply_size_cap().unwrap();
    let left = kept(&e, 1);
    assert!(left.len() < 6 && !left.is_empty(), "{left:?}");
    assert_eq!(remote.keys().len(), left.len(), "{:?}", remote.keys());
    assert!(e.disk_bytes() <= r.local_bytes / 2);
    for k in left {
        assert_eq!(found(&e, 1, k), usize::from(PER_DAY), "day {k}");
    }
    assert_counted(&e, dir.path());

    // The bucket down: the day stays whole (no marker left), and goes once it is back.
    remote.down.store(true, Ordering::SeqCst);
    let before = kept(&e, 1);
    let r2 = e.storage_report();
    drop(e);
    let mut cfg = tier_config(dir.path(), &remote, Faults::none());
    let c = Arc::clone(&clock);
    cfg.clock = Arc::new(move || c.load(Ordering::SeqCst));
    cfg.retention_max_bytes = SizeCap::Bytes(r2.local_bytes / 2);
    let (e, _) = Engine::open(cfg).unwrap();
    e.apply_size_cap().unwrap();
    assert_eq!(kept(&e, 1), before);
    assert!(e.storage_report().last_error.is_some());
    assert_eq!(markers(&dir.path().join("store")), 0);
    remote.down.store(false, Ordering::SeqCst);
    e.apply_size_cap().unwrap();
    assert!(kept(&e, 1).len() < before.len());
    assert_counted(&e, dir.path());
}

#[test]
fn auto_caps_at_ninety_percent_of_the_room_and_never_below_what_is_held() {
    let dir = tempfile::tempdir().unwrap();
    let mut rng = Rng(7);
    let (cfg, ..) = clocked(dir.path(), 9);
    let (e, _) = Engine::open(cfg).unwrap();
    for k in 0..4 {
        fill(&e, 1, k, &mut rng);
    }
    let held = e.disk_bytes();
    e.close().unwrap();
    drop(e);

    // 100 GiB free: the cap leaves 10% of (held + free) free.
    let gib = 1u64 << 30;
    let (mut cfg, ..) = clocked(dir.path(), 9);
    cfg.retention_max_bytes = SizeCap::Auto;
    cfg.free_space = Some(Arc::new(move |_| Some(100 * gib)));
    let (e, _) = Engine::open(cfg).unwrap();
    let room = held + 100 * gib;
    assert_eq!(e.size_cap(), Some(room - room / 100 * 10));
    drop(e);

    // A small disk: at least 1 GiB stays free.
    let (mut cfg, ..) = clocked(dir.path(), 9);
    cfg.retention_max_bytes = SizeCap::Auto;
    cfg.free_space = Some(Arc::new(move |_| Some(2 * gib)));
    let (e, _) = Engine::open(cfg).unwrap();
    assert_eq!(e.size_cap(), Some(held + 2 * gib - gib));
    drop(e);

    // A full disk: the cap is what the store holds, so opening deletes nothing.
    let (mut cfg, ..) = clocked(dir.path(), 9);
    cfg.retention_max_bytes = SizeCap::Auto;
    cfg.free_space = Some(Arc::new(|_| Some(0)));
    let (e, _) = Engine::open(cfg).unwrap();
    assert_eq!(e.size_cap(), Some(held));
    e.apply_size_cap().unwrap();
    assert_eq!(kept(&e, 1), vec![0, 1, 2, 3]);
    drop(e);

    // Free space unknown: no cap, and the operator is told.
    let (mut cfg, _, told) = clocked(dir.path(), 9);
    cfg.retention_max_bytes = SizeCap::Auto;
    cfg.free_space = Some(Arc::new(|_| None));
    let (e, _) = Engine::open(cfg).unwrap();
    assert_eq!(e.size_cap(), None);
    assert!(
        told.lock().unwrap().iter().any(|l| l.contains("no cap")),
        "{:?}",
        told.lock().unwrap()
    );
}

fn markers(dir: &Path) -> usize {
    let mut n = 0;
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        let p = e.path();
        if p.is_dir() {
            n += markers(&p);
        } else if p.file_name().is_some_and(|x| x == "DROPPING") {
            n += 1;
        }
    }
    n
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap().flatten() {
        let p = e.path();
        let q = to.join(e.file_name());
        if p.is_dir() {
            copy_dir(&p, &q);
        } else if e.file_name() != "LOCK" {
            std::fs::copy(&p, &q).unwrap();
        }
    }
}

/// A crash at every step of a deletion for size (marker, each file, the marker itself)
/// leaves every day whole or gone, and opening again finishes the deletion.
#[test]
fn a_crash_during_a_deletion_leaves_days_whole_or_gone() {
    let seed = tempfile::tempdir().unwrap();
    let mut rng = Rng(8);
    {
        let (cfg, ..) = clocked(seed.path(), 9);
        let (e, _) = Engine::open(cfg).unwrap();
        for k in 0..3 {
            fill(&e, 1, k, &mut rng);
        }
        // Day 0 sealed (one file, digest, totals, index), days 1 and 2 as parts.
        e.seal(1, DAY0).unwrap();
        fill(&e, 1, 1, &mut rng);
        e.close().unwrap();
    }
    let cap = 1;
    let run = |root: &Path, faults: Faults| {
        let mut cfg = config(root, faults);
        let clock = u64::from(DAY0 + 9) * NS_PER_DAY + 1;
        cfg.clock = Arc::new(move || clock);
        cfg.retention_max_bytes = SizeCap::Bytes(cap);
        let (e, _) = Engine::open(cfg).unwrap();
        let res = e.apply_size_cap();
        (e, res)
    };
    // How many steps a clean deletion takes.
    let steps = {
        let tmp = tempfile::tempdir().unwrap();
        copy_dir(&seed.path().join("store"), &tmp.path().join("store"));
        let counter = Arc::new(Faults::count());
        let mut cfg = config(tmp.path(), Faults::none());
        let clock = u64::from(DAY0 + 9) * NS_PER_DAY + 1;
        cfg.clock = Arc::new(move || clock);
        cfg.retention_max_bytes = SizeCap::Bytes(cap);
        cfg.faults = Arc::clone(&counter);
        let (e, _) = Engine::open(cfg).unwrap();
        e.apply_size_cap().unwrap();
        assert_eq!(e.days(1), Vec::<u32>::new());
        let steps = counter.steps();
        assert!(steps.contains(&"drop.file"), "{steps:?}");
        steps.len() as u64
    };
    for n in 1..=steps {
        let tmp = tempfile::tempdir().unwrap();
        copy_dir(&seed.path().join("store"), &tmp.path().join("store"));
        let (e, res) = run(tmp.path(), Faults::fail_at(n));
        assert!(res.is_err(), "step {n} should fail");
        drop(e);
        // Opened again: each day is whole or gone, no marker is left, the count holds.
        let mut cfg = config(tmp.path(), Faults::none());
        let clock = u64::from(DAY0 + 9) * NS_PER_DAY + 1;
        cfg.clock = Arc::new(move || clock);
        let (e, _) = Engine::open(cfg).unwrap();
        for k in 0..3 {
            let got = found(&e, 1, k);
            assert!(
                got == 0 || got == usize::from(PER_DAY),
                "step {n}, day {k}: {got} spans"
            );
            assert_eq!(
                e.days(1).contains(&(DAY0 + k)),
                got > 0,
                "step {n}, day {k}"
            );
        }
        assert_eq!(markers(&tmp.path().join("store")), 0, "step {n}");
        assert_counted(&e, tmp.path());
        // And the deletion goes on from there.
        drop(e);
        let (e, res) = run(tmp.path(), Faults::none());
        res.unwrap();
        assert!(e.days(1).is_empty(), "step {n}");
        assert_counted(&e, tmp.path());
    }
}

/// A crash after a tiered day's remote copy was deleted, before its folder was: opening
/// again finishes the deletion instead of keeping a stub whose object is gone.
#[test]
fn a_crash_after_the_remote_delete_is_finished_on_open() {
    let dir = tempfile::tempdir().unwrap();
    let mut rng = Rng(9);
    let remote = Arc::new(FakeRemote::default());
    let today = u64::from(DAY0 + 9) * NS_PER_DAY + 1;
    let open = |faults: Arc<Faults>, cap: SizeCap| {
        let mut cfg = tier_config(dir.path(), &remote, Faults::none());
        cfg.faults = faults;
        cfg.clock = Arc::new(move || today);
        cfg.retention_max_bytes = cap;
        Engine::open(cfg).unwrap().0
    };
    let e = open(Arc::new(Faults::none()), SizeCap::Off);
    for k in 0..2 {
        fill(&e, 1, k, &mut rng);
    }
    e.seal_all().unwrap();
    while e.tier_once().unwrap() {}
    assert_eq!(remote.keys().len(), 2);
    let one_day = e.storage_report().projects[0].days[1].local_bytes;
    e.close().unwrap();
    drop(e);
    // Find the first file deletion of the size pass, and crash there.
    let probe = tempfile::tempdir().unwrap();
    copy_dir(&dir.path().join("store"), &probe.path().join("store"));
    let at = {
        let counter = Arc::new(Faults::count());
        let mut cfg = tier_config(
            probe.path(),
            &Arc::new(FakeRemote::default()),
            Faults::none(),
        );
        cfg.faults = Arc::clone(&counter);
        cfg.clock = Arc::new(move || today);
        cfg.retention_max_bytes = SizeCap::Bytes(one_day);
        let (e, _) = Engine::open(cfg).unwrap();
        e.apply_size_cap().unwrap();
        counter
            .steps()
            .iter()
            .position(|s| *s == "drop.file")
            .unwrap() as u64
            + 1
    };
    let e = open(Arc::new(Faults::fail_at(at)), SizeCap::Bytes(one_day));
    assert!(e.apply_size_cap().is_err());
    drop(e);
    // The remote copy of day 0 is gone, its folder still marked.
    assert_eq!(remote.keys().len(), 1, "{:?}", remote.keys());
    assert_eq!(markers(&dir.path().join("store")), 1);
    let e = open(Arc::new(Faults::none()), SizeCap::Off);
    assert_eq!(e.recovery().drops_finished, 1);
    assert_eq!(kept(&e, 1), vec![1]);
    assert_eq!(found(&e, 1, 1), usize::from(PER_DAY));
    assert_eq!(markers(&dir.path().join("store")), 0);
    assert_counted(&e, dir.path());
}
