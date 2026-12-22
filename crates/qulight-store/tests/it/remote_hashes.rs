//! A late span for a tiered day needs the day's content hashes, read from remote
//! storage: the read runs without the engine locked, so queries and other days go on.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "test code fails loudly"
)]

use crate::common;

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::{Rng, T0, config, conversation_json, open_wal, payload, write_log};
use qulight_store::day::NS_PER_DAY;
use qulight_store::fault::Faults;
use qulight_store::{Engine, Error, Remote, SpanRecord, SpanStore};

/// An in-memory object store whose reads wait while `hold` is set (at most 3 s).
#[derive(Default)]
struct SlowRemote {
    objects: Mutex<HashMap<String, Vec<u8>>>,
    hold: AtomicBool,
    waiting: AtomicU64,
    waited_out: AtomicBool,
}

impl Remote for SlowRemote {
    fn put_file(&self, key: &str, path: &Path) -> qulight_store::Result<u64> {
        let b = std::fs::read(path).unwrap();
        let n = b.len() as u64;
        self.objects.lock().unwrap().insert(key.to_owned(), b);
        Ok(n)
    }

    fn size(&self, key: &str) -> qulight_store::Result<Option<u64>> {
        Ok(self
            .objects
            .lock()
            .unwrap()
            .get(key)
            .map(|b| b.len() as u64))
    }

    fn read(&self, key: &str, offset: u64, len: usize) -> qulight_store::Result<Vec<u8>> {
        if self.hold.load(Ordering::SeqCst) {
            self.waiting.fetch_add(1, Ordering::SeqCst);
            let t = Instant::now();
            while self.hold.load(Ordering::SeqCst) {
                if t.elapsed() > Duration::from_secs(3) {
                    self.waited_out.store(true, Ordering::SeqCst);
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        let o = self.objects.lock().unwrap();
        let b = o
            .get(key)
            .ok_or_else(|| Error::Remote(format!("{key}: NoSuchKey")))?;
        let start = usize::try_from(offset).unwrap();
        Ok(b[start..start + len].to_vec())
    }

    fn delete(&self, key: &str) -> qulight_store::Result<()> {
        self.objects.lock().unwrap().remove(key);
        Ok(())
    }

    fn location(&self) -> String {
        "memory://slow/".to_owned()
    }
}

fn span(trace: u8, at: u64, text: &str) -> SpanRecord {
    SpanRecord {
        trace_id: [trace; 16],
        span_id: [trace; 8],
        name: "chat".into(),
        kind: "llm".into(),
        start: at,
        end: at + 10,
        attrs: "{}".into(),
        items: vec![
            format!(r#"{{"role":"user","t":"in","parts":[{{"type":"text","text":"{text}"}}]}}"#)
                .into_bytes(),
        ],
        ..SpanRecord::default()
    }
}

#[test]
fn a_remote_hash_list_read_does_not_hold_the_engine() {
    let dir = tempfile::tempdir().unwrap();
    let remote = Arc::new(SlowRemote::default());
    let cfg = || {
        let mut c = config(dir.path(), Faults::none());
        c.remote = Some(Arc::clone(&remote) as Arc<dyn Remote>);
        c.tier_after_days = 0;
        c
    };
    let old = T0 + NS_PER_DAY / 2;
    let new = T0 + 3 * NS_PER_DAY;
    {
        let (e, _) = Engine::open(cfg()).unwrap();
        e.append(1, old, vec![span(1, old, "shared words")])
            .unwrap();
        e.append(1, new, vec![span(2, new, "other day")]).unwrap();
        e.seal_all().unwrap();
        while e.tier_once().unwrap() {}
        assert_eq!(e.storage_report().days_tiered, 2);
        e.close().unwrap();
    }
    // Opened again: no day has its hashes in memory.
    let wal = open_wal(&dir.path().join("wal"));
    let (e, _) = Engine::open(cfg()).unwrap();
    let e = Arc::new(e);
    remote.hold.store(true, Ordering::SeqCst);
    let late = {
        let e = Arc::clone(&e);
        std::thread::spawn(move || {
            e.append(1, old + 5, vec![span(3, old + 5, "shared words")])
                .unwrap();
        })
    };
    let t = Instant::now();
    while remote.waiting.load(Ordering::SeqCst) == 0 {
        assert!(t.elapsed() < Duration::from_secs(10), "no remote read");
        std::thread::sleep(Duration::from_millis(2));
    }
    // While the hashes are read, the engine answers.
    let t = Instant::now();
    assert_eq!(e.days(1).len(), 2);
    let took = t.elapsed();
    remote.hold.store(false, Ordering::SeqCst);
    late.join().unwrap();
    assert!(
        !remote.waited_out.load(Ordering::SeqCst),
        "the engine waited for the remote read ({took:?})"
    );
    // The same from the log: a late span for the other tiered day.
    remote.hold.store(true, Ordering::SeqCst);
    remote.waiting.store(0, Ordering::SeqCst);
    let body = conversation_json(&mut Rng(3), "s", 3, 1, 0);
    write_log(&wal, &[payload(1, new + 1, &body)]);
    let log = {
        let e = Arc::clone(&e);
        std::thread::spawn(move || e.sync().unwrap())
    };
    let t = Instant::now();
    while remote.waiting.load(Ordering::SeqCst) == 0 {
        assert!(t.elapsed() < Duration::from_secs(10), "no remote read");
        std::thread::sleep(Duration::from_millis(2));
    }
    let t = Instant::now();
    assert_eq!(e.days(1).len(), 2);
    let took = t.elapsed();
    remote.hold.store(false, Ordering::SeqCst);
    log.join().unwrap();
    assert!(
        !remote.waited_out.load(Ordering::SeqCst),
        "the engine waited for the remote read from the log ({took:?})"
    );
    assert_eq!(e.stats().log_records, 1);
    // The late span is stored once, with its content shared with the tiered file.
    e.sync().unwrap();
    let mut got = Vec::new();
    e.trace(1, &[3; 16], &mut |s| {
        got.push(s);
        Ok(())
    })
    .unwrap();
    assert_eq!(got.len(), 1);
    assert_eq!(e.recovery().damaged.len(), 0);
}
