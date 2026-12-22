//! `DELETE /api/v1/traces` and `POST /api/v1/purge` over a real store: by id, by filter
//! and the whole project; dry runs change nothing; deleted traces leave every list, view,
//! usage total and export at once; audit lines never hold searched text.

#![allow(clippy::unwrap_used, clippy::panic, reason = "test code fails loudly")]

use std::sync::{Arc, Mutex};

use crate::common;

use common::{Conv, SEC, T0, caller, conversation, engine, get_json};
use qulight_api::{Api, Reply, WriteHooks};
use qulight_store::record::to_hex;
use serde_json::Value as Json;

const DAY: u64 = 86_400 * SEC;

fn tid(n: u64) -> String {
    to_hex(&common::id16(n, 7))
}

fn body(r: Reply) -> (u16, Json) {
    let qulight_api::Body::Full(b) = r.body else {
        panic!("not a full body")
    };
    (r.status, serde_json::from_slice(&b).unwrap_or(Json::Null))
}

struct Setup {
    api: Api,
    store: Arc<qulight_store::Engine>,
    lines: Arc<Mutex<Vec<Json>>>,
    befores: Arc<Mutex<u32>>,
    _dir: tempfile::TempDir,
}

fn setup() -> Setup {
    let dir = tempfile::tempdir().unwrap();
    let store = engine(dir.path());
    let convs = [
        Conv::default(),
        Conv {
            trace: 2,
            user: "u2",
            session: "s2",
            start: T0 + 2 * 3600 * SEC,
            ..Conv::default()
        },
        Conv {
            trace: 3,
            user: "u2",
            session: "s3",
            start: T0 + DAY + 3600 * SEC,
            ..Conv::default()
        },
        Conv {
            trace: 4,
            user: "u3",
            session: "s4",
            start: T0 + 2 * DAY + 3600 * SEC,
            ..Conv::default()
        },
    ];
    for c in &convs {
        store.append(1, c.start, conversation(c)).unwrap();
    }
    // Another project with the same user: never touched.
    store
        .append(
            2,
            T0,
            conversation(&Conv {
                trace: 9,
                user: "u2",
                ..Conv::default()
            }),
        )
        .unwrap();
    let mut api = Api::new(Arc::clone(&store));
    let lines = Arc::new(Mutex::new(Vec::new()));
    let befores = Arc::new(Mutex::new(0));
    let (l, b) = (Arc::clone(&lines), Arc::clone(&befores));
    api.set_write_hooks(WriteHooks {
        audit: Some(Arc::new(move |j| l.lock().unwrap().push(j.clone()))),
        before: Some(Arc::new(move || {
            *b.lock().unwrap() += 1;
            Ok(())
        })),
    });
    Setup {
        api,
        store,
        lines,
        befores,
        _dir: dir,
    }
}

async fn delete(s: &Setup, q: &str) -> (u16, Json) {
    body(
        s.api
            .handle_write(&caller(), "key ql_test", "DELETE", "/api/v1/traces", q)
            .await,
    )
}

async fn listed(api: &Api) -> Vec<String> {
    let v = get_json(api, "/api/v1/traces?from=2026-11-01&to=2027-01-01").await;
    v["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["trace_id"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn deletes_by_filter_after_a_dry_run_and_audits_it() {
    let s = setup();
    // A dry run counts and changes nothing.
    let (status, v) = delete(&s, "user=u2&dry_run=true").await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(v["traces"], 2);
    assert_eq!(v["dry_run"], true);
    assert_eq!(v["days"], serde_json::json!(["2026-12-01", "2026-12-02"]));
    assert_eq!(listed(&s.api).await.len(), 4);
    assert_eq!(s.lines.lock().unwrap().len(), 0);
    assert_eq!(*s.befores.lock().unwrap(), 0);

    let (status, v) = delete(&s, "user=u2").await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(v["traces"], 2);
    assert_eq!(v["purged"], false);
    assert!(v["removed_from_disk_by"].is_string(), "{v}");
    let left = listed(&s.api).await;
    assert_eq!(left, [tid(4), tid(1)]);
    // Gone from views, usage and export too.
    let (status, _, _) = common::get(&s.api, &format!("/api/v1/traces/{}", tid(2))).await;
    assert_eq!(status, 404);
    let u = get_json(&s.api, "/api/v1/usage?from=2026-11-01&to=2027-01-01").await;
    assert_eq!(u["total"]["trace_count"], 2, "{u}");
    let (_, _, ex) = common::get(&s.api, "/api/v1/export?from=2026-11-01&to=2027-01-01").await;
    let text = String::from_utf8(ex).unwrap();
    assert!(!text.contains(&tid(2)) && !text.contains(&tid(3)));
    assert!(text.contains(&tid(1)));
    // The other project still has its u2 trace.
    assert_ne!(s.store.days(2).len(), 0);

    let lines = s.lines.lock().unwrap().clone();
    assert_eq!(lines.len(), 1);
    let l = &lines[0];
    assert_eq!(l["who"], "key ql_test");
    assert_eq!(l["project"], "app");
    assert_eq!(l["action"], "delete");
    assert_eq!(l["asked"]["user"], "u2");
    assert_eq!(l["traces"], 2);
    assert_eq!(l["result"], "ok");
    assert!(l["time"].is_string());
    assert_eq!(*s.befores.lock().unwrap(), 1);

    // Nothing more to delete: an empty answer, still audited.
    let (_, v) = delete(&s, "user=u2").await;
    assert_eq!(v["traces"], 0);
}

#[tokio::test]
async fn deletes_by_id_and_purges_at_once() {
    let s = setup();
    let missing = "0123456789abcdef0123456789abcdef";
    let (status, v) = delete(&s, &format!("trace_id={},{missing}&purge=true", tid(1))).await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(v["traces"], 1);
    assert_eq!(v["purged"], true);
    assert!(v["removed_from_disk_by"].is_null());
    assert_eq!(listed(&s.api).await, [tid(4), tid(3), tid(2)]);
    // On disk: the day was written again without it.
    let day = u32::try_from(T0 / DAY).unwrap();
    assert!(
        !s.store
            .day_content_has(1, day, b"question 0 of trace 1")
            .unwrap()
    );
    assert!(
        s.store
            .day_content_has(1, day, b"question 0 of trace 2")
            .unwrap()
    );
    assert_eq!(s.store.pending_deletes().len(), 0);
}

#[tokio::test]
async fn deletes_the_whole_project() {
    let s = setup();
    let (status, v) = delete(&s, "all=true&dry_run=true").await;
    assert_eq!((status, &v["traces"]), (200, &Json::from(4)), "{v}");
    assert_eq!(s.store.days(1).len(), 3);
    let (status, v) = delete(&s, "all=true").await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(v["days"].as_array().unwrap().len(), 3);
    assert_eq!(s.store.days(1).len(), 0);
    assert_eq!(listed(&s.api).await.len(), 0);
    assert_ne!(s.store.days(2).len(), 0);
}

#[tokio::test]
async fn refuses_unclear_requests_and_redacts_searched_text() {
    let s = setup();
    for (q, want) in [
        ("", "say what to delete"),
        ("dry_run=true", "say what to delete"),
        ("q_match=word", "say what to delete"),
        ("all=true&user=u2", "not several"),
        (&*format!("trace_id={}&user=u1", tid(1)), "not several"),
        ("user=", "user is empty"),
        ("user=%20&dry_run=true", "user is empty"),
        ("session_id=", "session_id is empty"),
        ("trace_id=", "trace_id is empty"),
        ("trace_id=xyz", "32 hex"),
        ("purge=maybe&user=u1", "true or false"),
        ("limit=5&user=u1", "unknown parameter"),
    ] {
        let (status, v) = delete(&s, q).await;
        assert_eq!(status, 400, "{q}: {v}");
        let m = v["error"]["message"].as_str().unwrap();
        assert!(m.contains(want), "{q}: {m}");
    }
    assert_eq!(listed(&s.api).await.len(), 4);
    let (status, v) = delete(&s, "q=question%201%20of%20trace%203").await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(v["traces"], 1);
    assert_eq!(listed(&s.api).await, [tid(4), tid(2), tid(1)]);
    let line = s.lines.lock().unwrap()[0].to_string();
    assert!(!line.contains("question"), "{line}");
    assert!(line.contains("redacted"), "{line}");
}

#[tokio::test]
async fn purge_writes_days_again_now() {
    let s = setup();
    let (_, v) = delete(&s, &format!("trace_id={}", tid(3))).await;
    assert_eq!(v["traces"], 1);
    assert_eq!(s.store.pending_deletes().len(), 1);
    let r = s
        .api
        .handle_write(&caller(), "me", "POST", "/api/v1/purge", "day=2026-12-02")
        .await;
    let (status, v) = body(r);
    assert_eq!(status, 200, "{v}");
    assert_eq!(v["days"], serde_json::json!(["2026-12-02"]));
    assert_eq!(s.store.pending_deletes().len(), 0);
    let (status, v) = body(
        s.api
            .handle_write(&caller(), "me", "POST", "/api/v1/purge", "day=2026-13-02")
            .await,
    );
    assert_eq!(status, 400, "{v}");
    let lines = s.lines.lock().unwrap().clone();
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[1]["action"], "purge");
}

#[tokio::test]
async fn confirmation_only_deletes_the_previewed_session_members() {
    let s = setup();
    let (_, preview) = delete(&s, "session_id=s2&dry_run=true").await;
    assert_eq!(preview["project"], caller().project_name);
    assert_eq!(preview["trace_ids"], serde_json::json!([tid(2)]));
    let later = Conv {
        trace: 18,
        session: "s2",
        start: T0 + 3 * DAY,
        ..Conv::default()
    };
    s.store
        .append(1, later.start, conversation(&later))
        .unwrap();
    let (_, result) = delete(
        &s,
        &format!("trace_id={}", preview["trace_ids"][0].as_str().unwrap()),
    )
    .await;
    assert_eq!(result["traces"], 1);
    let (_, remaining) = delete(&s, "session_id=s2&dry_run=true").await;
    assert_eq!(remaining["trace_ids"], serde_json::json!([tid(18)]));
}
