//! What the log confirmed is in the next answer: lists, sessions, usage, export and
//! deletes take in the log before they choose the days to read, also for the first span of
//! a project or of a day. The store runs without its background thread here, so nothing
//! but the request itself can take the log in.

use crate::common;

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use common::{SEC, T0, caller, engine, get, get_json};
use qulight_api::{Api, Body, WriteHooks};
use qulight_store::{Engine, SpanStore as _};
use qulight_wal::record::{Encoding, RecordHeader, Signal};
use qulight_wal::{Wal, WalConfig};
use serde_json::{Value as Json, json};

const DAY: u64 = 86_400 * SEC;
const RANGE: &str = "from=2026-11-01&to=2027-01-01";

struct Setup {
    api: Api,
    store: Arc<Engine>,
    wal: Arc<Wal>,
    _dir: tempfile::TempDir,
}

fn setup() -> Setup {
    let dir = tempfile::tempdir().unwrap();
    let wal = Wal::open(&WalConfig::new(dir.path().join("wal"))).unwrap();
    let wal = Arc::new(wal.0);
    let store = engine(dir.path());
    let mut api = Api::new(Arc::clone(&store));
    api.set_write_hooks(WriteHooks {
        audit: None,
        before: None,
    });
    Setup {
        api,
        store,
        wal,
        _dir: dir,
    }
}

fn trace(n: u64) -> String {
    format!("{n:032x}")
}

/// The log record of one model call.
fn record(project: i64, n: u64, day: u64, user: &str) -> Bytes {
    let text = |k: &str, v: &str| json!({"key": k, "value": {"stringValue": v}});
    let start = T0 + day * DAY + 3600 * SEC;
    let body = json!({"resourceSpans": [{
        "resource": {"attributes": [text("service.name", "app")]},
        "scopeSpans": [{"spans": [{
            "traceId": trace(n),
            "spanId": format!("{n:016x}"),
            "name": "chat gpt-4o",
            "kind": 3,
            "startTimeUnixNano": start.to_string(),
            "endTimeUnixNano": (start + SEC).to_string(),
            "attributes": [
                text("gen_ai.operation.name", "chat"),
                text("gen_ai.provider.name", "openai"),
                text("gen_ai.request.model", "gpt-4o"),
                text("gen_ai.conversation.id", &format!("s{n}")),
                text("user.id", user),
            ],
        }]}],
    }]});
    let mut record = RecordHeader {
        signal: Signal::Traces,
        encoding: Encoding::Json,
        project_id: project,
        received_unix_nanos: start,
    }
    .encode()
    .to_vec();
    record.extend_from_slice(body.to_string().as_bytes());
    Bytes::from(record)
}

impl Setup {
    /// Writes one model call to the log, as the server does before it answers 200. The
    /// store is not told.
    async fn send(&self, project: i64, n: u64, day: u64, user: &str) {
        let record = record(project, n, day, user);
        self.wal.append(vec![record]).await.unwrap();
    }

    async fn delete(&self, q: &str) -> Json {
        let r = self
            .api
            .handle_write(&caller(), "me", "DELETE", "/api/v1/traces", q)
            .await;
        let Body::Full(b) = r.body else {
            panic!("not a full body")
        };
        let v = serde_json::from_slice(&b).unwrap_or(Json::Null);
        assert_eq!(r.status, 200, "{q}: {v}");
        v
    }

    async fn listed(&self) -> Vec<String> {
        let v = get_json(&self.api, &format!("/api/v1/traces?{RANGE}")).await;
        v["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["trace_id"].as_str().unwrap().to_owned())
            .collect()
    }

    /// How many traces (each its own session, with one span) a read answers with.
    async fn count(&self, path: &str) -> u64 {
        let (status, _, body) = get(&self.api, &format!("{path}?{RANGE}")).await;
        let text = String::from_utf8(body).unwrap();
        assert_eq!(status, 200, "{path}: {text}");
        if path == "/api/v1/export" {
            return text.lines().count() as u64;
        }
        let v: Json = serde_json::from_str(&text).unwrap();
        v["data"].as_array().map_or_else(
            || v["total"]["trace_count"].as_u64().unwrap(),
            |d| d.len() as u64,
        )
    }
}

const READS: [&str; 4] = [
    "/api/v1/traces",
    "/api/v1/sessions",
    "/api/v1/usage",
    "/api/v1/export",
];

#[tokio::test]
async fn the_first_span_of_a_project_is_in_the_next_answer() {
    let mut got = Vec::new();
    for path in READS {
        // A store of its own: a read takes the log in for the reads after it.
        let s = setup();
        s.send(1, 1, 0, "u1").await;
        got.push((path, s.count(path).await));
    }
    assert_eq!(got, READS.map(|path| (path, 1)));
}

#[tokio::test]
async fn the_first_span_of_a_day_is_in_the_next_answer() {
    for path in READS {
        let s = setup();
        s.send(1, 1, 0, "u1").await;
        s.store.flush().unwrap();
        // A newer day, then one older than all others.
        for (n, day) in [(2, 1), (3, 5), (4, 3)] {
            s.send(1, n, day, "u1").await;
            assert_eq!(s.count(path).await, n, "{path}, day {day}");
        }
    }
}

#[tokio::test]
async fn a_store_that_cannot_take_the_log_in_is_an_error_not_an_empty_list() {
    for path in READS {
        let s = setup();
        s.store.close().unwrap();
        s.send(1, 1, 0, "u1").await;
        if path == "/api/v1/export" {
            // The answer began before the store was read: it ends with an error.
            let r = s.api.handle(Some(&caller()), path, RANGE).await;
            let Body::Stream(mut rx) = r.body else {
                panic!("export is a stream")
            };
            let mut failed = false;
            while let Some(b) = rx.next().await {
                failed |= b.is_err();
            }
            assert!(failed, "the export looks complete");
            continue;
        }
        let (status, _, body) = get(&s.api, &format!("{path}?{RANGE}")).await;
        assert_eq!(status, 500, "{path}: {}", String::from_utf8_lossy(&body));
    }
}

#[tokio::test]
async fn a_filtered_delete_takes_just_sent_days_and_only_what_it_selects() {
    let s = setup();
    s.send(1, 1, 0, "u1").await;
    s.store.flush().unwrap();
    s.send(1, 2, 1, "u2").await;
    s.send(1, 3, 1, "u1").await;
    s.send(2, 4, 1, "u2").await;
    let v = s.delete("user=u2&dry_run=true").await;
    assert_eq!(
        (&v["traces"], &v["days"]),
        (&json!(1), &json!(["2026-12-02"]))
    );

    // Days sent after the dry run. A time range leaves the other days alone.
    s.send(1, 5, 2, "u2").await;
    s.send(1, 6, 3, "u2").await;
    let v = s.delete("user=u2&from=2026-12-03&to=2026-12-04").await;
    assert_eq!(
        (&v["traces"], &v["days"]),
        (&json!(1), &json!(["2026-12-03"]))
    );
    assert_eq!(s.listed().await, [trace(6), trace(2), trace(3), trace(1)]);

    s.send(1, 7, 4, "u2").await;
    let v = s.delete("user=u2").await;
    assert_eq!(v["traces"], 3);
    assert_eq!(v["days"], json!(["2026-12-02", "2026-12-04", "2026-12-05"]));
    assert_eq!(s.listed().await, [trace(3), trace(1)]);
    // The other project keeps its trace of the same user and day.
    assert_eq!(s.store.days(2).len(), 1);
}

#[tokio::test]
async fn deleting_a_whole_project_reports_just_sent_days() {
    let s = setup();
    s.send(1, 1, 0, "u1").await;
    s.send(2, 2, 0, "u1").await;
    let v = s.delete("all=true&dry_run=true").await;
    assert_eq!(
        (&v["traces"], &v["days"]),
        (&json!(1), &json!(["2026-12-01"]))
    );
    s.send(1, 3, 1, "u1").await;
    let v = s.delete("all=true").await;
    assert_eq!(
        (&v["traces"], &v["days"]),
        (&json!(2), &json!(["2026-12-01", "2026-12-02"]))
    );
    assert_eq!(s.listed().await, [""; 0]);
    assert_eq!(s.store.days(2).len(), 1);
}

#[tokio::test]
async fn a_whole_project_delete_reports_a_day_that_came_after_the_count() {
    let mut s = setup();
    let wal = Arc::clone(&s.wal);
    // `before` runs between the count and the delete.
    s.api.set_write_hooks(WriteHooks {
        audit: None,
        before: Some(Arc::new(move || {
            wal.append_blocking(vec![record(1, 2, 1, "u1")]).unwrap();
            Ok(())
        })),
    });
    s.send(1, 1, 0, "u1").await;
    let v = s.delete("all=true").await;
    assert_eq!(v["days"], json!(["2026-12-01", "2026-12-02"]));
    assert_eq!(s.listed().await, [""; 0]);
}

/// The lists that wait for the row-read slot when they read several days not sealed yet.
const GATED: [&str; 3] = ["/api/v1/traces", "/api/v1/sessions", "/api/v1/usage"];

#[tokio::test]
async fn days_only_in_the_log_count_for_the_row_read_slot() {
    for path in GATED {
        let mut s = setup();
        let slot = s.api.take_row_read_slot(Duration::ZERO).await.unwrap();
        s.send(1, 1, 0, "u1").await;
        // One day: not held up.
        assert_eq!(s.count(path).await, 1, "{path}");
        s.send(1, 2, 1, "u1").await;
        let (status, _, _) = get(&s.api, &format!("{path}?{RANGE}")).await;
        assert_eq!(status, 503, "{path}");
        drop(slot);
        assert_eq!(s.count(path).await, 2, "{path}");
    }
}

#[tokio::test]
async fn a_list_refused_for_days_the_store_knows_reads_no_log() {
    for path in GATED {
        let mut s = setup();
        s.send(1, 1, 0, "u1").await;
        s.send(1, 2, 1, "u1").await;
        s.store.flush().unwrap();
        let slot = s.api.take_row_read_slot(Duration::ZERO).await.unwrap();
        s.send(1, 3, 2, "u1").await;
        let (status, _, _) = get(&s.api, &format!("{path}?{RANGE}")).await;
        assert_eq!(status, 503, "{path}");
        assert_eq!(s.store.days(1).len(), 2, "{path}: the log was read");
        drop(slot);
        assert_eq!(s.count(path).await, 3, "{path}");
    }
}

// Hold a single real WAL record under the engine lock. Dropping release (even
// on test failure) always lets replay proceed.
fn pause_replay(store: &Engine) -> (std::sync::mpsc::Sender<()>, tokio::sync::mpsc::Receiver<()>) {
    let (release, wait) = std::sync::mpsc::channel();
    let wait = std::sync::Mutex::new(Some(wait));
    let (entered, started) = tokio::sync::mpsc::channel(1);
    store.set_observer(Some(Arc::new(move |_, _| {
        if let Some(wait) = wait.lock().unwrap().take() {
            let _ = entered.try_send(());
            let _ = wait.recv_timeout(Duration::from_secs(5));
        }
    })));
    (release, started)
}

#[tokio::test]
async fn dropped_client_stops_replay_before_the_next_record() {
    let s = setup();
    s.send(1, 1, 1, "u1").await;
    s.send(1, 2, 2, "u1").await;
    let (release, mut started) = pause_replay(&s.store);
    let caller = caller();
    let mut list = Box::pin(s.api.handle(Some(&caller), GATED[0], RANGE));
    tokio::select! {
        r = &mut list => panic!("list finished before replay: {}", r.status),
        msg = started.recv() => assert_eq!(msg, Some(())),
    }
    drop(list);
    // A detached blocking worker must keep the permit until its record is done.
    let mut probe = s.api.clone();
    probe.set_sync_wait(Duration::from_millis(20));
    assert_eq!(
        probe.handle(Some(&caller), GATED[2], RANGE).await.status,
        503
    );
    release.send(()).unwrap();
    let slot = s.api.take_list_sync_slot().await.unwrap();
    assert_eq!(s.store.days(1).len(), 1);
    drop(slot);
    assert_eq!(s.count(GATED[0]).await, 2);
}

#[tokio::test]
async fn blocked_replay_times_out_and_releases_the_slot_at_a_record_boundary() {
    for (known, path) in [(0, GATED[0]), (1, GATED[1]), (2, GATED[2])] {
        let mut s = setup();
        for n in 1..=known {
            s.send(1, n, n, "u1").await;
        }
        s.store.flush().unwrap();
        s.api.set_sync_wait(Duration::from_millis(400));
        let (release, mut started) = pause_replay(&s.store);
        s.send(1, 3, 3, "u1").await;
        s.send(1, 4, 4, "u1").await;
        let caller = caller();
        let mut list = Box::pin(s.api.handle(Some(&caller), path, RANGE));
        tokio::select! {
            r = &mut list => panic!("list finished before replay: {}", r.status),
            msg = started.recv() => assert_eq!(msg, Some(())),
        }
        let result = tokio::time::timeout(Duration::from_secs(2), list).await;
        release.send(()).unwrap();
        let reply = result.expect("the list waited for replay past its budget");
        assert_eq!(reply.status, 503);
        assert!(
            reply
                .headers
                .iter()
                .any(|(k, v)| *k == "retry-after" && v == "5")
        );
        let Body::Full(body) = reply.body else {
            panic!("expected error")
        };
        assert_eq!(
            serde_json::from_slice::<Json>(&body).unwrap()["error"]["code"],
            "busy"
        );
        assert_eq!(s.api.query_counts(), (0, 1));
        let slot = s.api.take_list_sync_slot().await.unwrap();
        assert_eq!(s.store.days(1).len(), known as usize + 1);
        drop(slot);
        assert_eq!(s.count(path).await, known + 2);
    }
}

#[tokio::test]
async fn a_prepared_list_never_chases_a_later_backlog() {
    let s = setup();
    let other = setup();
    s.send(1, 1, 1, "u1").await;
    let ready = s.store.prepare_read().unwrap();
    s.send(1, 2, 2, "u1").await;
    other.send(1, 3, 3, "u2").await;
    let q = qulight_api::params::Query::parse(RANGE);
    let filter = qulight_api::query::Filter::parse(&q, T0).unwrap();
    ready.run(true, |engine| {
        // The read marker is specific to this store, even on the same thread.
        other.store.sync().unwrap();
        assert_eq!(other.store.days(1).len(), 1);
        let list = qulight_api::query::list_traces(engine, 1, &filter, None, 10).unwrap();
        assert_eq!(list.rows.len(), 1);
        assert_eq!(engine.days(1).len(), 1);
    });
    // A thread reused by the pool must still take in newly confirmed writes.
    s.store.sync().unwrap();
    assert_eq!(s.store.days(1).len(), 2);
}

#[tokio::test]
async fn a_new_day_during_admission_requires_the_multi_day_gate() {
    use qulight_api::query::{self, GroupBy, QueryError};

    let s = setup();
    s.send(1, 1, 1, "u1").await;
    let ready = s.store.prepare_read().unwrap();
    let q = qulight_api::params::Query::parse(RANGE);
    let mut filter = query::Filter::parse(&q, T0).unwrap();
    // One unsealed day so far. A background writer applies a second day
    // between the admission decision and the read.
    filter.single_row_day = true;
    s.send(1, 2, 2, "u1").await;
    s.store.sync().unwrap();
    ready.run(true, |engine| {
        assert!(matches!(
            query::list_traces(engine, 1, &filter, None, 10),
            Err(QueryError::Busy)
        ));
        assert!(matches!(
            query::list_sessions(engine, 1, &filter, None, 10),
            Err(QueryError::Busy)
        ));
        assert!(matches!(
            query::usage_body(engine, 1, &filter, GroupBy::Model, None),
            Err(QueryError::Busy)
        ));
    });
    for path in GATED {
        assert_eq!(s.count(path).await, 2);
    }
}

#[tokio::test]
async fn a_delete_after_admission_cannot_force_two_unguarded_row_scans() {
    use qulight_api::query::QueryError;
    let s = setup();
    for n in 1..=4 {
        s.send(1, n, n % 2, "u1").await;
    }
    assert_eq!(s.store.seal_all().unwrap(), 2);
    let ready = s.store.prepare_read().unwrap();
    let days = s.store.days(1);
    assert_eq!(s.store.row_days(1, &days), [] as [u32; 0]);
    let scan = |engine: &Engine, day| {
        let mut count = 0;
        engine.read_day(1, day, &|_| true, &mut |_| Ok(()), &mut |_| {
            count += 1;
            Ok(())
        })?;
        Ok::<_, QueryError>(count)
    };
    ready.run(true, |engine| {
        // A delete on another thread invalidates both sealed digests between
        // choosing the days and reading them.
        let other = Arc::clone(&s.store);
        std::thread::spawn(move || {
            other.delete_traces(1, &[1u128.to_be_bytes(), 2u128.to_be_bytes()])
        })
        .join()
        .unwrap()
        .unwrap();
        assert_eq!(engine.row_days(1, &days).len(), 2);
        assert_eq!(scan(engine, days[0]).unwrap(), 1);
        // A second pass on the same day is still within the limit.
        assert_eq!(scan(engine, days[0]).unwrap(), 1);
        assert!(matches!(scan(engine, days[1]), Err(QueryError::Busy)));
    });
    // A retry sees both unsealed days and can read them under the gate.
    for path in GATED {
        assert_eq!(s.count(path).await, 2);
    }
}
