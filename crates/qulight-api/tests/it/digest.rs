//! Lists and usage give the same answers from span rows (days not sealed yet) and from
//! day digests (sealed days), and count a span that arrived as several rows once.

#![allow(
    clippy::too_many_lines,
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    clippy::cast_possible_truncation,
    clippy::float_cmp,
    clippy::cast_precision_loss,
    reason = "test code fails loudly and uses small numbers"
)]

use crate::common;

use std::collections::BTreeMap;

use common::{Conv, SEC, T0, conversation, engine, get_json, id8, id16};
use qulight_api::Api;
use qulight_api::params::format_time;
use qulight_store::record::FLAG_FRAGMENT;
use qulight_store::{Engine, SpanRecord, SpanStore};
use serde_json::Value as Json;

const DAY: u64 = 86_400 * SEC;

/// Five days of traffic: several models, agents and users, errors, sessions that run
/// over two days, a trace over midnight, fragments with and without a session (one
/// carrying usage), and a span sent twice.
fn fill(engine: &Engine) {
    let models = ["gpt-4o-mini", "claude-sonnet", "gemini-pro"];
    let agents = ["planner", "coder"];
    let users = ["u1", "u2", "u3"];
    let mut n = 0u64;
    for day in 0..5u64 {
        for k in 0..12u64 {
            n += 1;
            let session = format!("s{}", (n % 9) + day * 7);
            let c = Conv {
                session: &session,
                trace: n,
                turns: 1 + (n % 3) as usize,
                start: T0 + day * DAY + k * 7_000 * SEC,
                model: models[(n % 3) as usize],
                agent: agents[(n % 2) as usize],
                user: users[(n % 3) as usize],
                error_at: n.is_multiple_of(5).then_some(0),
                pad: 0,
            };
            engine.append(1, c.start, conversation(&c)).unwrap();
        }
    }
    // A session over two days and a trace over midnight.
    let late = T0 + DAY - 30 * SEC;
    let c = Conv {
        session: "night",
        trace: 900,
        turns: 4,
        start: late,
        ..Conv::default()
    };
    let spans = conversation(&c);
    engine.append(1, late, spans).unwrap();
    let c = Conv {
        session: "night",
        trace: 901,
        turns: 2,
        start: T0 + DAY + 3600 * SEC,
        model: "claude-sonnet",
        ..Conv::default()
    };
    engine.append(1, c.start, conversation(&c)).unwrap();
    // Fragments: one with usage for a span that has none, one with usage for a span
    // that has its own (the span's wins), one without a session for a session's span,
    // and one whose span never arrived.
    let base = conversation(&Conv {
        session: "frag",
        trace: 950,
        turns: 2,
        start: T0 + 2 * DAY + 100 * SEC,
        ..Conv::default()
    });
    let tid = base[0].trace_id;
    let frag = |span: u64, session: &str, tokens: [u64; 5], cost: f64| SpanRecord {
        trace_id: tid,
        span_id: id8(span),
        session: session.into(),
        name: "details".into(),
        kind: "llm".into(),
        model: "gpt-4o-mini".into(),
        flags: FLAG_FRAGMENT,
        start: T0 + 2 * DAY + 101 * SEC,
        end: T0 + 2 * DAY + 102 * SEC,
        tokens,
        cost,
        attrs: "{}".into(),
        items: vec![common::msg("out", "assistant", "fragment text")],
        ..SpanRecord::default()
    };
    // The root (span 95000) has no usage: the fragment's counts.
    engine
        .append(
            1,
            T0 + 2 * DAY,
            vec![frag(95_000, "frag", [7, 3, 0, 0, 0], 0.07)],
        )
        .unwrap();
    engine.flush().unwrap();
    engine.append(1, T0 + 2 * DAY, base.clone()).unwrap();
    // A model call (span 95001) has usage: the fragment's does not count.
    engine
        .append(
            1,
            T0 + 2 * DAY,
            vec![frag(95_001, "", [500, 500, 0, 0, 0], 5.0)],
        )
        .unwrap();
    engine
        .append(
            1,
            T0 + 2 * DAY,
            vec![frag(95_077, "", [1, 1, 0, 0, 0], 0.01)],
        )
        .unwrap();
    // The tool span sent again in another request.
    engine.flush().unwrap();
    engine
        .append(1, T0 + 2 * DAY, vec![base[base.len() - 1].clone()])
        .unwrap();
    let _ = id16;
}

fn queries() -> Vec<String> {
    let from = format_time(T0);
    let to = format_time(T0 + 5 * DAY);
    let mid = format_time(T0 + DAY + 5 * 3600 * SEC + 1_234);
    let mid2 = format_time(T0 + 3 * DAY + 2 * 3600 * SEC);
    let mut q = Vec::new();
    for range in [
        format!("from={from}&to={to}"),
        format!("from={mid}&to={mid2}"),
        format!("from={from}&to={mid}"),
    ] {
        for filter in [
            "",
            "&status=error",
            "&status=ok",
            "&model=claude-sonnet",
            "&agent=coder",
            "&user=u2",
            "&kind=tool",
            "&model=gpt-4o-mini&agent=planner",
            "&session_id=night",
            "&session_id=frag",
            "&min_cost=0.002",
            "&max_tokens=150",
            "&name=execute_tool%20search",
        ] {
            q.push(format!("/api/v1/traces?{range}{filter}&limit=500"));
            q.push(format!("/api/v1/sessions?{range}{filter}&limit=500"));
            q.push(format!("/api/v1/sessions?{range}{filter}&limit=2"));
            for by in [
                "none",
                "model",
                "day,model",
                "hour",
                "session",
                "agent,user",
                "kind",
            ] {
                q.push(format!("/api/v1/usage?{range}{filter}&group_by={by}"));
            }
        }
    }
    q
}

/// Every page of a list, following cursors.
async fn answer(api: &Api, path: &str) -> Json {
    if path.contains("/usage") {
        return get_json(api, path).await;
    }
    let mut pages = Vec::new();
    let mut cursor = String::new();
    loop {
        let p = if cursor.is_empty() {
            path.to_owned()
        } else {
            format!("{path}&cursor={cursor}")
        };
        let v = get_json(api, &p).await;
        let next = v["next_cursor"].as_str().unwrap_or_default().to_owned();
        pages.push(v["data"].clone());
        if next.is_empty() || pages.len() > 100 {
            break;
        }
        cursor = next;
    }
    Json::Array(pages)
}

async fn answers(api: &Api) -> BTreeMap<String, Json> {
    let mut out = BTreeMap::new();
    for q in queries() {
        let v = answer(api, &q).await;
        out.insert(q, v);
    }
    out
}

fn compare(a: &BTreeMap<String, Json>, b: &BTreeMap<String, Json>, what: &str) {
    for (q, x) in a {
        assert_eq!(Some(x), b.get(q), "{what}: {q}");
    }
}

fn digest_files(root: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.join("store")];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(d).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|x| x == "pld") {
                out.push(p);
            }
        }
    }
    out
}

fn digests(root: &std::path::Path) -> usize {
    named(root, "digest-").len()
}

/// The `.pld` files whose name starts with `prefix`.
fn named(root: &std::path::Path, prefix: &str) -> Vec<std::path::PathBuf> {
    digest_files(root)
        .into_iter()
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(prefix))
        })
        .collect()
}

/// A fragment stored on day 1 for a model call of trace 5 (day 0), with usage of its
/// own: the span's counts win, the fragment adds an error status.
fn fragment_next_day(engine: &Engine) {
    let tid = id16(5, 7);
    let r = SpanRecord {
        trace_id: tid,
        span_id: id8(5 * 100 + 1),
        session: "s6".into(),
        name: "details".into(),
        kind: "llm".into(),
        model: "gpt-4o-mini".into(),
        flags: FLAG_FRAGMENT,
        status: 2,
        start: T0 + DAY + 500 * SEC,
        end: T0 + DAY + 501 * SEC,
        tokens: [9, 9, 0, 0, 0],
        cost: 0.9,
        attrs: "{}".into(),
        items: vec![common::msg("out", "assistant", "late part")],
        ..SpanRecord::default()
    };
    engine.append(1, r.start, vec![r]).unwrap();
}

/// Day totals (written by the seal, or built later from the digest of a day sealed
/// before totals existed) answer as the rows do: with fragments on two days, damaged or
/// missing totals, and after retention dropped a day.
#[tokio::test]
async fn totals_answer_like_rows() {
    let rows_dir = tempfile::tempdir().unwrap();
    let rows_engine = engine(rows_dir.path());
    fill(&rows_engine);
    fragment_next_day(&rows_engine);
    let rows_api = Api::new(rows_engine.clone());
    let rows = answers(&rows_api).await;

    let dir = tempfile::tempdir().unwrap();
    let eng = engine(dir.path());
    fill(&eng);
    fragment_next_day(&eng);
    assert!(eng.seal_all().unwrap() >= 5);
    assert_eq!(named(dir.path(), "totals-").len(), 5);
    let api = Api::new(eng.clone());
    compare(&rows, &answers(&api).await, "totals");
    // Every sealed day answers from its totals alone.
    for d in eng.days(1) {
        assert!(eng.day_totals(1, d).unwrap().is_some(), "day {d}");
    }

    // Damaged totals are read around (digest of their day).
    for p in named(dir.path(), "totals-") {
        std::fs::write(&p, b"damaged").unwrap();
    }
    compare(&rows, &answers(&api).await, "totals damaged");

    // A store sealed before totals existed: no totals files. Days answer from their
    // digests until the totals are built from them.
    for p in named(dir.path(), "totals-") {
        std::fs::remove_file(p).unwrap();
    }
    drop(api);
    eng.close().unwrap();
    drop(eng);
    let eng = engine(dir.path());
    let api = Api::new(eng.clone());
    assert!(eng.day_totals(1, eng.days(1)[0]).unwrap().is_none());
    compare(&rows, &answers(&api).await, "sealed before totals");
    assert_eq!(eng.build_missing_totals(100).unwrap(), 5);
    assert_eq!(eng.build_missing_totals(100).unwrap(), 0);
    assert_eq!(named(dir.path(), "totals-").len(), 5);
    compare(&rows, &answers(&api).await, "totals built from digests");

    // Late data on a sealed day: that day is read from its digest and rows until it is
    // sealed again, then from new totals.
    let late = Conv {
        session: "s3",
        trace: 991,
        turns: 2,
        start: T0 + 3 * DAY + 5 * 3600 * SEC,
        ..Conv::default()
    };
    for e in [&rows_engine, &eng] {
        e.append(1, late.start, conversation(&late)).unwrap();
    }
    let rows = answers(&rows_api).await;
    let late_day = u32::try_from((T0 + 3 * DAY) / DAY).unwrap();
    assert!(eng.day_totals(1, late_day).unwrap().is_none());
    compare(&rows, &answers(&api).await, "late data");
    assert!(eng.seal_all().unwrap() >= 1);
    assert!(eng.day_totals(1, late_day).unwrap().is_some());
    assert_eq!(named(dir.path(), "totals-").len(), 5);
    compare(&rows, &answers(&api).await, "late data sealed");

    // Retention drops the first day (half of a trace over midnight, a fragment's span).
    let first = eng.days(1)[0];
    for e in [&rows_engine, &eng] {
        assert_eq!(e.drop_days_before(1, first + 1).unwrap(), 1);
    }
    let rows = answers(&rows_api).await;
    compare(&rows, &answers(&api).await, "after retention");
}

/// A sealed day's sessions read in pieces of hours answer as the rows do, for any piece
/// size (one session upward), whole pages and pages cut short.
#[tokio::test]
async fn session_pieces_answer_like_rows() {
    let rows_dir = tempfile::tempdir().unwrap();
    let rows_engine = engine(rows_dir.path());
    fill(&rows_engine);
    fragment_next_day(&rows_engine);
    let rows = answers(&Api::new(rows_engine.clone())).await;

    let dir = tempfile::tempdir().unwrap();
    let eng = engine(dir.path());
    fill(&eng);
    fragment_next_day(&eng);
    assert!(eng.seal_all().unwrap() >= 5);
    let api = Api::new(eng.clone());
    for n in [1, 2, 3, 5] {
        qulight_api::query::set_piece_sessions(n);
        compare(&rows, &answers(&api).await, &format!("pieces of {n}"));
    }
    qulight_api::query::set_piece_sessions(4096);
}

#[tokio::test]
async fn digests_answer_like_rows() {
    let dir = tempfile::tempdir().unwrap();
    let engine = engine(dir.path());
    fill(&engine);
    let api = Api::new(engine.clone());
    let rows = answers(&api).await;
    // Spot checks on the rows' answers.
    let u = &rows[&format!(
        "/api/v1/usage?from={}&to={}&session_id=frag&group_by=none",
        format_time(T0),
        format_time(T0 + 5 * DAY)
    )];
    // Two model calls (100+20 and 200+20 tokens) and the root's fragment (7+3): the
    // other fragments' usage does not count, and the span sent twice counts once.
    assert_eq!(u["total"]["usage"]["input_tokens"], 307, "{u}");
    assert_eq!(u["total"]["usage"]["output_tokens"], 43, "{u}");
    assert_eq!(u["total"]["span_count"], 4, "{u}");
    let t = &rows[&format!(
        "/api/v1/traces?from={}&to={}&session_id=frag&limit=500",
        format_time(T0),
        format_time(T0 + 5 * DAY)
    )];
    assert_eq!(t[0][0]["span_count"], 4, "{t}");
    engine.flush().unwrap();
    compare(&rows, &answers(&api).await, "flushed");
    assert!(engine.seal_all().unwrap() >= 5);
    assert_eq!(digests(dir.path()), 5);
    let sealed = answers(&api).await;
    compare(&rows, &sealed, "sealed");
    // The digests are what answers: a damaged one is read around (rows of its day).
    let all = format!(
        "/api/v1/traces?from={}&to={}&limit=500",
        format_time(T0),
        format_time(T0 + 5 * DAY)
    );
    assert!(sealed[&all][0].as_array().unwrap().len() >= 60);
    for p in digest_files(dir.path()) {
        std::fs::write(&p, b"damaged").unwrap();
    }
    compare(&rows, &answers(&api).await, "digests damaged");
    for p in digest_files(dir.path()) {
        std::fs::remove_file(p).unwrap();
    }
    // Late data for a sealed day: digest plus rows.
    let c = Conv {
        session: "late",
        trace: 990,
        turns: 2,
        start: T0 + DAY + 9 * 3600 * SEC,
        ..Conv::default()
    };
    engine.append(1, c.start, conversation(&c)).unwrap();
    let with_late = answers(&api).await;
    engine.flush().unwrap();
    compare(&with_late, &answers(&api).await, "late data flushed");
    assert!(engine.seal_all().unwrap() >= 1);
    compare(&with_late, &answers(&api).await, "late data sealed");
    assert_eq!(digests(dir.path()), 1);
    // Reopened: digests are found again.
    let store = dir.path().join("store");
    drop(api);
    engine.close().unwrap();
    drop(engine);
    assert!(std::fs::read_dir(store.join("p1")).unwrap().count() >= 5);
    let engine = common::engine(dir.path());
    let api = Api::new(engine.clone());
    compare(&with_late, &answers(&api).await, "reopened");
}

/// An engine that builds the digest of a day as soon as the day is over (no idle wait).
fn engine_no_idle(dir: &std::path::Path) -> std::sync::Arc<Engine> {
    let mut cfg = qulight_store::StoreConfig::new(dir.join("store"), dir.join("wal"));
    cfg.background = false;
    cfg.faults = std::sync::Arc::new(qulight_store::fault::Faults::none());
    cfg.clock = std::sync::Arc::new(|| T0 + 40 * DAY);
    cfg.digest_pass_rows = 16;
    cfg.seal_idle = std::time::Duration::ZERO;
    std::sync::Arc::new(Engine::open(cfg).unwrap().0)
}

/// Days that are over get a digest and totals of their part files before they are
/// sealed: lists and usage answer from them as from the rows, with late data, after a
/// restart, and the seal takes them over.
#[tokio::test]
async fn digests_before_the_seal_answer_like_rows() {
    let rows_dir = tempfile::tempdir().unwrap();
    let rows_engine = engine(rows_dir.path());
    fill(&rows_engine);
    fragment_next_day(&rows_engine);
    let rows_api = Api::new(rows_engine.clone());
    let rows = answers(&rows_api).await;

    let dir = tempfile::tempdir().unwrap();
    let eng = engine_no_idle(dir.path());
    fill(&eng);
    fragment_next_day(&eng);
    eng.flush().unwrap();
    assert_eq!(eng.build_pre_digests(100).unwrap(), 5);
    assert_eq!(eng.build_pre_digests(100).unwrap(), 0);
    assert_eq!(named(dir.path(), "pdigest-").len(), 5);
    assert_eq!(named(dir.path(), "ptotals-").len(), 5);
    let days = eng.days(1);
    assert_eq!(eng.row_days(1, &days).len(), 0);
    for &d in &days {
        assert!(eng.day_totals(1, d).unwrap().is_some(), "day {d}");
    }
    let api = Api::new(eng.clone());
    compare(&rows, &answers(&api).await, "digests before the seal");

    // Reopened: the digests are found again.
    drop(api);
    eng.close().unwrap();
    drop(eng);
    let eng = engine_no_idle(dir.path());
    let api = Api::new(eng.clone());
    assert!(eng.day_totals(1, days[0]).unwrap().is_some());
    compare(&rows, &answers(&api).await, "reopened");

    // Late data for a day: buffered, then flushed to a new part the digest does not
    // describe, then a new digest.
    let late = Conv {
        session: "s3",
        trace: 991,
        turns: 2,
        start: T0 + 3 * DAY + 5 * 3600 * SEC,
        ..Conv::default()
    };
    for e in [&rows_engine, &eng] {
        e.append(1, late.start, conversation(&late)).unwrap();
    }
    let rows = answers(&rows_api).await;
    let late_day = u32::try_from((T0 + 3 * DAY) / DAY).unwrap();
    assert!(eng.day_totals(1, late_day).unwrap().is_none());
    compare(&rows, &answers(&api).await, "late data buffered");
    eng.flush().unwrap();
    assert!(eng.day_totals(1, late_day).unwrap().is_none());
    assert_eq!(eng.row_days(1, &days), Vec::<u32>::new());
    compare(&rows, &answers(&api).await, "late data in a new part");
    assert_eq!(eng.build_pre_digests(100).unwrap(), 1);
    assert_eq!(named(dir.path(), "pdigest-").len(), 5);
    assert!(eng.day_totals(1, late_day).unwrap().is_some());
    compare(&rows, &answers(&api).await, "new digest before the seal");

    // The seal takes the digests over.
    assert!(eng.seal_all().unwrap() >= 5);
    assert_eq!(named(dir.path(), "pdigest-").len(), 0);
    assert_eq!(named(dir.path(), "ptotals-").len(), 0);
    assert_eq!(digests(dir.path()), 5);
    assert_eq!(named(dir.path(), "totals-").len(), 5);
    compare(&rows, &answers(&api).await, "sealed");
}
