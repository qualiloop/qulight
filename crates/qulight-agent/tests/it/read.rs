//! The read commands against a fake server: the request they send, what they print, errors.

use serde_json::json;

use crate::common::{Env, Fake, cli, json};

fn list_answer() -> serde_json::Value {
    json!({"data": [{
        "trace_id": "5b8efff798038103d269b633813fc60c",
        "session_id": "chat-1",
        "name": "chat \u{1b}[31mgpt-4o",
        "start_time": "2026-12-13T10:00:00.000Z",
        "status": "ok",
        "models": ["gpt-4o"],
        "usage": {"total_tokens": 160, "input_tokens": 120, "output_tokens": 40},
        "cost_usd": 0.0007
    }], "next_cursor": "abc", "partial": false})
}

#[test]
fn traces_list_sends_filters_and_prints_a_table() {
    let fake = Fake::start(|_| json(200, &list_answer()));
    let tmp = tempfile::tempdir().unwrap();
    let env = Env::new(tmp.path(), &fake.url).set("QULIGHT_API_KEY", "ql_read");
    let (code, out, err) = cli(
        &env,
        &[
            "traces", "list", "--model", "gpt-4o", "--model", "o3", "--q", "a b&c", "--limit", "5",
        ],
    );
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("5b8efff798038103d269b633813fc60c"), "{out}");
    assert!(out.contains("$0.0007") && out.contains("160"), "{out}");
    // Control characters from recorded names never reach the terminal.
    assert!(!out.contains('\u{1b}'), "{out:?}");
    assert!(out.contains("Next page: --cursor abc"), "{out}");
    let seen = fake.seen.lock().unwrap().clone();
    assert_eq!(
        seen[0].target,
        "/api/v1/traces?model=gpt-4o%2Co3&q=a%20b%26c&limit=5"
    );
    assert_eq!(seen[0].authorization.as_deref(), Some("Bearer ql_read"));

    let (code, out, _) = cli(&env, &["traces", "list", "--json"]);
    assert_eq!(code, 0);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["next_cursor"], "abc");
}

#[test]
fn session_view_is_markdown_and_ids_are_encoded() {
    let fake = Fake::start(|s| {
        assert!(
            s.target
                .starts_with("/api/v1/sessions/a%2Fb%20c?format=markdown"),
            "{}",
            s.target
        );
        (
            200,
            "text/markdown",
            b"# Session a/b c\n\nuser: hello\n".to_vec(),
        )
    });
    let tmp = tempfile::tempdir().unwrap();
    let env = Env::new(tmp.path(), &fake.url);
    let (code, out, err) = cli(&env, &["sessions", "show", "a/b c"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(out, "# Session a/b c\n\nuser: hello\n");
    // A part of it, and where the next part starts.
    let (code, out, err) = cli(&env, &["sessions", "show", "a/b c", "--max-bytes", "9"]);
    assert_eq!(code, 0);
    assert_eq!(out, "# Session\n");
    assert!(err.contains("--offset 9"), "{err}");
    let (_, out, _) = cli(
        &env,
        &[
            "sessions",
            "show",
            "a/b c",
            "--offset",
            "9",
            "--max-bytes",
            "4",
        ],
    );
    assert_eq!(out, " a/b\n");
}

#[test]
fn usage_table() {
    let fake = Fake::start(|s| {
        assert_eq!(
            s.target,
            "/api/v1/usage?from=2026-12-01&group_by=day%2Cmodel"
        );
        json(
            200,
            &json!({"from": "2026-12-01T00:00:00Z", "to": "2026-12-14T00:00:00Z", "group_by": "day,model",
                "total": {"span_count": 3, "llm_call_count": 2, "error_count": 0,
                    "usage": {"input_tokens": 10, "output_tokens": 5, "total_tokens": 15}, "cost_usd": 0.01},
                "groups": [{"key": "2026-12-13", "key2": "gpt-4o", "trace_count": 1, "llm_call_count": 2,
                    "usage": {"total_tokens": 15}, "cost_usd": 0.01}]}),
        )
    });
    let tmp = tempfile::tempdir().unwrap();
    let env = Env::new(tmp.path(), &fake.url);
    let (code, out, err) = cli(
        &env,
        &["usage", "--from", "2026-12-01", "--group-by", "day,model"],
    );
    assert_eq!(code, 0, "{err}");
    assert!(
        out.contains("15 tokens (10 in, 5 out, 0 cache read), $0.0100"),
        "{out}"
    );
    assert!(
        out.contains("2026-12-13") && out.contains("gpt-4o"),
        "{out}"
    );
}

#[test]
fn stacked_text_conditions_sorting_and_counts() {
    let fake = Fake::start(|s| {
        if s.target.starts_with("/api/v1/usage") {
            return json(
                200,
                &json!({"from": "a", "to": "b", "group_by": "none",
                    "total": {"span_count": 30, "trace_count": 7, "llm_call_count": 2, "error_count": 0,
                        "usage": {"total_tokens": 15}, "cost_usd": 0.01},
                    "groups": []}),
            );
        }
        json(
            200,
            &json!({"data": [
                {"trace_id": "a1", "name": "b", "start_time": "2026-12-13T10:00:00.000Z", "cost_usd": 0.1, "span_count": 3},
                {"trace_id": "a2", "name": "a", "start_time": "2026-12-13T11:00:00.000Z", "cost_usd": 0.3, "span_count": 1},
                {"trace_id": "a3", "name": "c", "start_time": "2026-12-13T09:00:00.000Z", "cost_usd": null, "span_count": 2}
            ], "next_cursor": null, "partial": false}),
        )
    });
    let tmp = tempfile::tempdir().unwrap();
    let env = Env::new(tmp.path(), &fake.url);
    let (code, out, err) = cli(
        &env,
        &[
            "traces",
            "list",
            "--q-all",
            "refund",
            "--q-not",
            "test",
            "--q-regex",
            "order.[0-9]+",
            "--sort",
            "cost",
            "--json",
        ],
    );
    assert_eq!(code, 0, "{err}");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    let order: Vec<&str> = v["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["trace_id"].as_str().unwrap())
        .collect();
    assert_eq!(order, ["a2", "a1", "a3"]);
    let seen = fake.seen.lock().unwrap().clone();
    assert_eq!(
        seen[0].target,
        "/api/v1/traces?q_all=refund&q_not=test&q_regex=order.%5B0-9%5D%2B"
    );
    let (_, out, _) = cli(
        &env,
        &[
            "traces", "list", "--sort", "name", "--order", "asc", "--json",
        ],
    );
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["data"][0]["trace_id"], "a2");
    let (code, out, _) = cli(&env, &["usage", "--from", "2026-12-01"]);
    assert_eq!(code, 0);
    assert!(out.contains("7 traces, 30 spans"), "{out}");
    let (code, _, err) = cli(&env, &["traces", "list", "--sort", "colour"]);
    assert_ne!(code, 0);
    assert!(err.contains("sort"), "{err}");
}

#[test]
fn errors_say_what_to_do() {
    let fake = Fake::start(|_| {
        json(
            401,
            &json!({"error": {"code": "unauthenticated", "message": "API key required"}}),
        )
    });
    let tmp = tempfile::tempdir().unwrap();
    let env = Env::new(tmp.path(), &fake.url);
    let (code, _, err) = cli(&env, &["traces", "list"]);
    assert_eq!(code, 1);
    assert!(
        err.contains("HTTP 401: API key required") && err.contains("--scope read"),
        "{err}"
    );

    // Nothing listening.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let env = Env::new(tmp.path(), &format!("http://127.0.0.1:{port}"));
    let (code, _, err) = cli(&env, &["sessions", "list"]);
    assert_eq!(code, 1);
    assert!(
        err.contains("cannot reach") && err.contains("qulight serve"),
        "{err}"
    );
    let (code, out, _) = cli(&env, &["status"]);
    assert_eq!(code, 0);
    assert!(out.contains("not reachable"), "{out}");

    // A plain http:// server on another machine is refused, as by the hook.
    let env =
        Env::new(tmp.path(), "http://qulight.example.com:4318").set("QULIGHT_API_KEY", "ql_x");
    let (code, _, err) = cli(&env, &["traces", "list"]);
    assert_eq!(code, 1);
    assert!(
        err.contains("allow_insecure") && !err.contains("ql_x"),
        "{err}"
    );
}

#[test]
fn status_reports_project_and_version() {
    let fake = Fake::start(|s| match s.target.as_str() {
        "/health" => (200, "text/plain", b"ok\nwal_state: ok\n".to_vec()),
        "/api/v1/me" => json(
            200,
            &json!({"project": "default", "project_id": 1, "version": "0.1.0"}),
        ),
        _ => (404, "text/plain", Vec::new()),
    });
    let tmp = tempfile::tempdir().unwrap();
    let env = Env::new(tmp.path(), &fake.url);
    let (code, out, _) = cli(&env, &["status", "--json"]);
    assert_eq!(code, 0);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["reachable"], true);
    assert_eq!(v["project"], "default");
    assert_eq!(v["version"], "0.1.0");
    assert_eq!(v["api_key_set"], false);
}

#[test]
fn export_streams_to_a_file() {
    let fake = Fake::start(|s| {
        assert!(
            s.target.starts_with("/api/v1/export?trace_id=abc"),
            "{}",
            s.target
        );
        (
            200,
            "application/x-ndjson",
            b"{\"a\":1}\n{\"a\":2}\n".to_vec(),
        )
    });
    let tmp = tempfile::tempdir().unwrap();
    let env = Env::new(tmp.path(), &fake.url);
    let file = tmp.path().join("out.jsonl");
    let (code, out, err) = cli(
        &env,
        &[
            "export",
            "--trace-id",
            "abc",
            "--out",
            file.to_str().unwrap(),
        ],
    );
    assert_eq!(code, 0, "{err}");
    assert!(out.is_empty(), "not empty");
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "{\"a\":1}\n{\"a\":2}\n"
    );
    let (code, out, _) = cli(&env, &["export", "--trace-id", "abc"]);
    assert_eq!(code, 0);
    assert_eq!(out, "{\"a\":1}\n{\"a\":2}\n");
    let (code, _, err) = cli(&env, &["export", "--format", "parquet"]);
    assert_eq!(code, 2);
    assert!(err.contains("--out"), "{err}");
}

fn now_ms() -> u64 {
    u64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
}

/// The `from` a request was sent with, in Unix ms.
fn from_of(target: &str) -> u64 {
    let at = target.find("from=").unwrap() + 5;
    target[at..].split('&').next().unwrap().parse().unwrap()
}

#[test]
fn whole_word_search_and_quick_ranges_like_the_web_ui() {
    let fake = Fake::start(|s| {
        if s.target.starts_with("/api/v1/usage") {
            return json(
                200,
                &json!({"from": "a", "to": "b", "group_by": "none",
                    "total": {"span_count": 1, "llm_call_count": 1, "error_count": 0,
                        "usage": {"input_tokens": 1, "output_tokens": 1, "cache_read_tokens": 7, "total_tokens": 2}, "cost_usd": 0.01},
                    "groups": []}),
            );
        }
        let mut a = list_answer();
        a["search_path"] = json!(if s.target.contains("q_match=word") {
            "word_index"
        } else {
            "read"
        });
        json(200, &a)
    });
    let tmp = tempfile::tempdir().unwrap();
    let env = Env::new(tmp.path(), &fake.url);
    let (code, out, err) = cli(
        &env,
        &[
            "traces",
            "list",
            "--q",
            "time out",
            "--q-match",
            "word",
            "--range",
            "24h",
        ],
    );
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("with the word index"), "{out}");
    let target = fake.targets()[0].clone();
    assert!(
        target.starts_with("/api/v1/traces?from=")
            && target.ends_with("&q=time%20out&q_match=word"),
        "{target}"
    );
    let from = from_of(&target);
    let want = now_ms() - 86_400_000;
    assert!(from.abs_diff(want) < 60_000, "{from} vs {want}");

    let (code, out, _) = cli(&env, &["sessions", "list", "--q", "x", "--json"]);
    assert_eq!(code, 0);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["search_path"], "read");
    let (code, out, _) = cli(&env, &["traces", "list", "--q", "x"]);
    assert_eq!(code, 0);
    assert!(out.contains("no word index used"), "{out}");

    // Usage and export take the quick ranges too; usage shows cache reads, as the dashboard.
    let (code, out, _) = cli(&env, &["usage", "--range", "7d"]);
    assert_eq!(code, 0);
    assert!(out.contains("7 cache read"), "{out}");
    let target = fake.targets().last().unwrap().clone();
    assert!(
        from_of(&target).abs_diff(now_ms() - 7 * 86_400_000) < 60_000,
        "{target}"
    );

    let (code, _, err) = cli(
        &env,
        &["traces", "list", "--range", "1h", "--from", "2026-12-01"],
    );
    assert_eq!(code, 2);
    assert!(err.contains("range or from"), "{err}");
    let (code, _, err) = cli(&env, &["traces", "list", "--q-match", "regex"]);
    assert_eq!(code, 2);
    assert!(err.contains("contains, word"), "{err}");
}

#[test]
fn a_large_session_is_read_in_pages() {
    let fake = Fake::start(|s| {
        assert!(
            s.target
                .starts_with("/api/v1/sessions/big?format=json&limit=2"),
            "{}",
            s.target
        );
        json(
            200,
            &json!({"session": {"session_id": "big"}, "traces": [], "spans": [], "content": [],
                "threads": [], "next_cursor": "123-abc"}),
        )
    });
    let tmp = tempfile::tempdir().unwrap();
    let env = Env::new(tmp.path(), &fake.url);
    let (code, out, err) = cli(&env, &["sessions", "show", "big", "--limit", "2"]);
    assert_eq!(code, 0, "{err}");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["next_cursor"], "123-abc");
    assert!(err.contains("next page: --cursor 123-abc"), "{err}");
}

fn storage_answer() -> serde_json::Value {
    json!({
        "local_bytes": 3_145_728, "store_local_bytes": null, "remote_bytes": 0,
        "retention_max_bytes": 10_485_760, "retention_max_bytes_setting": "auto",
        "days_dropped_for_size": 2, "bytes_dropped_for_size": 100,
        "wal": {"state": "ok", "backlog_bytes": 2048},
        "projects": [{"project_id": 1, "project": "default", "local_bytes": 3_145_728, "remote_bytes": 0,
            "retention_max_bytes": null, "retention_days": 30, "days": [{}, {}],
            "oldest_day": "2026-12-01", "newest_day": "2026-12-15"}]
    })
}

#[test]
fn storage_like_the_storage_view() {
    let fake = Fake::start(|s| {
        assert_eq!(s.target, "/v1/storage");
        json(200, &storage_answer())
    });
    let tmp = tempfile::tempdir().unwrap();
    let env = Env::new(tmp.path(), &fake.url).set("QULIGHT_API_KEY", "ql_read");
    let (code, out, err) = cli(&env, &["storage"]);
    assert_eq!(code, 0, "{err}");
    assert!(
        out.contains("Used 3.0 MiB (size cap 10.0 MiB, auto, 30% used)")
            && out.contains("2 days deleted for size")
            && out.contains("2.0 KiB"),
        "{out}"
    );
    assert!(
        out.contains("default") && out.contains("30 days") && out.contains("2026-12-15"),
        "{out}"
    );
    assert_eq!(
        fake.seen.lock().unwrap()[0].authorization.as_deref(),
        Some("Bearer ql_read")
    );
    let (_, out, _) = cli(&env, &["storage", "--json"]);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["projects"][0]["retention_days"], 30);
}

/// Server-Sent Events as the live tail sends them.
pub(crate) fn tail_events() -> Vec<u8> {
    let span = |n: u32| {
        json!({"trace_id": format!("{n:032x}"), "span_id": "0000000000000001", "name": format!("chat {n}"),
            "kind": "llm", "model": "gpt-4o", "status": "ok", "start_time": "2026-12-16T10:00:00.000Z",
            "input_tokens": 3, "output_tokens": 4, "cost_usd": 0.001})
    };
    format!(
        ": hello\n\nevent: spans\ndata: {}\n\nevent: lost\ndata: {{\"spans\":5}}\n\nevent: spans\ndata: {}\n\n",
        json!([span(1), span(2)]),
        json!([span(3)])
    )
    .into_bytes()
}

#[test]
fn tail_prints_new_spans_like_the_live_view() {
    let fake = Fake::start(|_| (200, "text/event-stream", tail_events()));
    let tmp = tempfile::tempdir().unwrap();
    let env = Env::new(tmp.path(), &fake.url);
    let (code, out, err) = cli(&env, &["tail", "--model", "gpt-4o", "--limit", "3"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(fake.targets()[0], "/api/v1/tail?model=gpt-4o");
    assert!(out.starts_with("START (UTC)"), "{out}");
    for n in 1..=3 {
        assert!(out.contains(&format!("chat {n}")), "{out}");
    }
    assert!(err.contains("5 spans dropped"), "{err}");
    let (code, out, _) = cli(&env, &["tail", "--limit", "2", "--json"]);
    assert_eq!(code, 0);
    let lines: Vec<serde_json::Value> = out
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[1]["name"], "chat 2");
    // Text conditions are not for the tail, as in the web UI's Live view.
    let (code, _, err) = cli(&env, &["tail", "--q", "x"]);
    assert_eq!(code, 2);
    assert!(err.contains("--q"), "{err}");
}

/// Two pages of a session: a Claude Code turn split over a span trace and a log trace (one
/// prompt id), then a second turn of one trace.
pub(crate) fn session_pages(target: &str) -> serde_json::Value {
    let traces = json!([
        {"trace_id": "t1", "name": "claude_code.interaction", "start_time": "2026-12-16T10:00:00Z",
         "cost_usd": 0.5, "usage": {"input_tokens": 10, "output_tokens": 5}, "llm_call_count": 1, "status": "ok", "duration_ms": 1000.0},
        {"trace_id": "t2", "name": "log", "start_time": "2026-12-16T10:00:00.5Z",
         "cost_usd": 0.0, "usage": {"input_tokens": 0, "output_tokens": 0}, "llm_call_count": 0, "status": "ok", "duration_ms": 0.0},
        {"trace_id": "t3", "name": "claude_code.interaction", "start_time": "2026-12-16T10:05:00Z",
         "cost_usd": 0.25, "usage": {"input_tokens": 4, "output_tokens": 2}, "llm_call_count": 1, "status": "error", "duration_ms": 500.0}
    ]);
    let ns = |s: u64| (1_765_879_200_000_000_000_u64 + s * 1_000_000_000).to_string();
    let corr = |p: &str| json!({"correlation": {"prompt_id": p}});
    if target.contains("cursor=") {
        json!({"session": {"session_id": "s1"}, "traces": traces, "next_cursor": null,
            "content": [{"id": "c9", "role": "user", "parts": [{"type": "text", "text": "second prompt"}]}],
            "spans": [{"trace_id": "t3", "name": "llm", "kind": "llm", "status": "error",
                "start_unix_nano": ns(300), "end_unix_nano": ns(301), "metadata": corr("p2"), "input": [0],
                "usage": {"role": "billable", "input_tokens": 4, "output_tokens": 2}, "cost_usd": 0.25}],
            "threads": []})
    } else {
        json!({"session": {"session_id": "s1"}, "traces": traces, "next_cursor": "x-1",
            "content": [
                {"id": "c1", "role": "user", "parts": [{"type": "text", "text": "fix the \u{1b}[31mbug"}]},
                {"id": "c2", "role": "assistant", "parts": [{"type": "text", "text": "fixed it"}]},
                {"id": "c3", "name": "Bash", "parts": []}],
            "spans": [
                {"trace_id": "t1", "name": "llm", "kind": "llm", "status": "ok", "start_unix_nano": ns(0), "end_unix_nano": ns(1),
                 "metadata": corr("p1"), "input": [0], "output": [1],
                 "usage": {"role": "billable", "input_tokens": 10, "output_tokens": 5}, "cost_usd": 0.5},
                {"trace_id": "t2", "name": "tool_result", "kind": "tool", "status": "ok", "flags": ["from_log"],
                 "start_unix_nano": ns(0), "end_unix_nano": ns(0), "metadata": corr("p1"), "tool_call": 2}],
            "threads": []})
    }
}

#[test]
fn session_turns_like_the_turns_tab() {
    let fake = Fake::start(|s| json(200, &session_pages(&s.target)));
    let tmp = tempfile::tempdir().unwrap();
    let env = Env::new(tmp.path(), &fake.url);
    let (code, out, err) = cli(&env, &["sessions", "turns", "s1", "--json"]);
    assert_eq!(code, 0, "{err}");
    let targets = fake.targets();
    assert_eq!(
        targets,
        [
            "/api/v1/sessions/s1?limit=10000",
            "/api/v1/sessions/s1?limit=10000&cursor=x-1"
        ]
    );
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    let turns = v["turns"].as_array().unwrap();
    assert_eq!(turns.len(), 2, "{v}");
    assert_eq!(turns[0]["trace_count"], 2);
    assert_eq!(turns[0]["reply"], "fixed it");
    assert_eq!(turns[0]["tools"], json!([{"name": "Bash", "count": 1}]));
    assert_eq!(turns[0]["usage"]["input_tokens"], 10);
    assert_eq!(turns[1]["prompt"], "second prompt");
    assert_eq!(turns[1]["status"], "error");
    assert_eq!(v["total"]["trace_count"], 3);
    assert_eq!(v["total"]["usage"]["input_tokens"], 14);

    let (code, out, _) = cli(&env, &["sessions", "turns", "s1"]);
    assert_eq!(code, 0);
    assert!(out.contains("2 turns") && out.contains("fix the"), "{out}");
    assert!(
        out.contains("Bash") && out.contains("Total: 3 traces"),
        "{out}"
    );
    // Control characters from recorded prompts never reach the terminal.
    assert!(!out.contains('\u{1b}'), "{out:?}");
}
