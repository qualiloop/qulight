//! The query and export API over a real store: lists, filters, cursors, views, usage,
//! exports and the Langfuse subset, from the write buffer and again from sealed files.

#![allow(
    clippy::too_many_lines,
    clippy::naive_bytecount,
    clippy::cast_precision_loss,
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    clippy::cast_possible_truncation,
    clippy::float_cmp,
    reason = "test code fails loudly and uses small numbers"
)]

use crate::common;

use common::{Conv, SEC, T0, conversation, engine, get, get_json};
use qulight_api::Api;
use qulight_api::params::format_time;
use qulight_store::record::to_hex;
use serde_json::Value as Json;

const DAY: u64 = 86_400 * SEC;

fn tid(n: u64) -> String {
    to_hex(&common::id16(n, 7))
}

fn fill(engine: &qulight_store::Engine) {
    let convs = [
        Conv::default(),
        Conv {
            trace: 2,
            turns: 2,
            start: T0 + 2 * 3600 * SEC,
            model: "claude-sonnet-4-5",
            agent: "coder",
            error_at: Some(1),
            ..Conv::default()
        },
        Conv {
            session: "s2",
            trace: 3,
            turns: 1,
            start: T0 + DAY + 3600 * SEC,
            user: "u2",
            ..Conv::default()
        },
        // Starts two seconds before midnight: its spans are stored on two days.
        Conv {
            session: "s3",
            trace: 4,
            start: T0 + DAY - 2 * SEC,
            ..Conv::default()
        },
        Conv {
            session: "",
            trace: 5,
            start: T0 + 3 * 3600 * SEC,
            ..Conv::default()
        },
    ];
    for c in &convs {
        engine.append(1, c.start, conversation(c)).unwrap();
    }
    // Another project: never visible to project 1.
    engine
        .append(
            2,
            T0,
            conversation(&Conv {
                trace: 9,
                ..Conv::default()
            }),
        )
        .unwrap();
}

fn ids(v: &Json) -> Vec<String> {
    v["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| {
            t.get("trace_id")
                .or_else(|| t.get("session_id"))
                .and_then(Json::as_str)
                .unwrap()
                .to_owned()
        })
        .collect()
}

const RANGE: &str = "from=2026-12-01&to=2026-12-03";

async fn check_all(api: &Api) {
    assert_eq!(format_time(T0), "2026-12-01T00:00:00.000Z");
    // Lists: newest first, each trace once, the midnight trace whole.
    let all = get_json(api, &format!("/api/v1/traces?{RANGE}")).await;
    assert_eq!(ids(&all), [tid(3), tid(4), tid(5), tid(2), tid(1)]);
    assert!(all["next_cursor"].is_null());
    let t4 = &all["data"][1];
    assert_eq!(t4["span_count"], 5);
    assert_eq!(t4["llm_call_count"], 3);
    assert_eq!(t4["usage"]["input_tokens"], 600);
    assert_eq!(t4["name"], "invoke_agent planner");
    assert_eq!(t4["session_id"], "s3");
    let t2 = &all["data"][3];
    assert_eq!(t2["status"], "error");
    assert_eq!(t2["agents"], serde_json::json!(["coder"]));
    assert_eq!(t2["user_ids"], serde_json::json!(["u1"]));

    // Pages put together give the whole list.
    let mut paged = Vec::new();
    let mut url = format!("/api/v1/traces?{RANGE}&limit=2");
    let mut page_count = 0;
    loop {
        let p = get_json(api, &url).await;
        paged.extend(ids(&p));
        page_count += 1;
        match p["next_cursor"].as_str() {
            Some(c) => url = format!("/api/v1/traces?{RANGE}&limit=2&cursor={c}"),
            None => break,
        }
    }
    assert_eq!(paged, ids(&all));
    assert_eq!(page_count, 3);

    // Filters.
    let q = |f: &'static str| async move {
        ids(&get_json(api, &format!("/api/v1/traces?{RANGE}&{f}")).await)
    };
    assert_eq!(q("model=CLAUDE-SONNET-4-5").await, [tid(2)]);
    assert_eq!(q("model=claude-sonnet-4-5,gpt-4o-mini").await.len(), 5);
    assert_eq!(q("status=error").await, [tid(2)]);
    assert_eq!(q("status=ok").await.len(), 4);
    assert_eq!(q("agent=coder").await, [tid(2)]);
    assert_eq!(q("user=u2").await, [tid(3)]);
    assert_eq!(q("session_id=s1").await, [tid(2), tid(1)]);
    assert_eq!(q("min_cost=0.0055").await, [tid(4), tid(5), tid(1)]);
    assert_eq!(q("max_tokens=300").await, [tid(3)]);
    assert_eq!(q("q=answer+2+of+trace+1").await, [tid(1)]);
    assert_eq!(q("q=QUESTION%200%20OF%20TRACE%203").await, [tid(3)]);
    assert_eq!(q("q=no+such+text").await.len(), 0);
    assert_eq!(q("q=answer+2+of+trace+1&q_match=word").await, [tid(1)]);
    assert_eq!(q("q=answe&q_match=word").await.len(), 0);
    assert!(all["search_path"].is_null());
    let words = get_json(
        api,
        &format!("/api/v1/traces?{RANGE}&q=answer&q_match=word"),
    )
    .await;
    assert_eq!(words["search_path"], "word_index");
    let read = get_json(api, &format!("/api/v1/traces?{RANGE}&q=answer")).await;
    assert_eq!(read["search_path"], "read");
    assert_eq!(q("kind=tool&name=execute_tool+search").await.len(), 5);
    // Stacked text conditions: on the whole trace, one text in one span, the next in another.
    assert_eq!(q("q=trace+1&q_all=answer+2").await, [tid(1)]);
    assert_eq!(q("q_all=answer+2+of+trace+1").await, [tid(1)]);
    assert_eq!(
        q("q_all=question+0+of+trace+2,answer+1+of+trace+2").await,
        [tid(2)]
    );
    assert_eq!(
        q("q_all=question+0+of+trace+2,answer+1+of+trace+3")
            .await
            .len(),
        0
    );
    assert_eq!(q("q_not=CAREFUL").await.len(), 0);
    assert_eq!(
        q("q_not=of+trace+1").await,
        [tid(3), tid(4), tid(5), tid(2)]
    );
    assert_eq!(
        q("q=careful&q_not=of+trace+1,of+trace+2").await,
        [tid(3), tid(4), tid(5)]
    );
    assert_eq!(q("q_regex=answer+[2-9]+of+trace+[12]").await, [tid(1)]);
    assert_eq!(q("q_regex=(?i)QUESTION.0.OF.TRACE.3").await, [tid(3)]);
    assert_eq!(q("q_regex=no+such&q_not=x").await.len(), 0);
    // A page that lost traces to the conditions says so, and the pages still add up.
    let first = get_json(
        api,
        &format!("/api/v1/traces?{RANGE}&limit=2&q_not=of+trace+3"),
    )
    .await;
    assert_eq!(ids(&first), [tid(4)]);
    assert_eq!(first["partial"], true);
    let cursor = first["next_cursor"].as_str().unwrap().to_owned();
    let second = get_json(
        api,
        &format!("/api/v1/traces?{RANGE}&limit=2&q_not=of+trace+3&cursor={cursor}"),
    )
    .await;
    assert_eq!(ids(&second), [tid(5), tid(2)]);
    assert_eq!(
        ids(&get_json(api, "/api/v1/traces?from=2026-12-02&to=2026-12-03").await),
        [tid(3)]
    );

    // Sessions.
    let s = get_json(api, &format!("/api/v1/sessions?{RANGE}")).await;
    assert_eq!(ids(&s), ["s2", "s3", "s1"]);
    assert_eq!(s["data"][2]["trace_count"], 2);
    assert_eq!(s["data"][2]["llm_call_count"], 5);
    let s = get_json(api, &format!("/api/v1/sessions?{RANGE}&limit=1&q=trace+2")).await;
    assert_eq!(ids(&s), ["s1"]);
    assert_eq!(s["search_path"], "read");
    let s = get_json(api, &format!("/api/v1/sessions?{RANGE}&q_not=trace+2")).await;
    assert_eq!(ids(&s), ["s2", "s3"]);
    let s = get_json(
        api,
        &format!("/api/v1/sessions?{RANGE}&q_all=trace+1,answer+1+of+trace+2"),
    )
    .await;
    assert_eq!(ids(&s), ["s1"]);
    let s = get_json(api, &format!("/api/v1/sessions?{RANGE}&q_regex=trace.[34]")).await;
    assert_eq!(ids(&s), ["s2", "s3"]);

    // One trace: content stored once, the conversation rebuilt.
    let t = get_json(api, &format!("/api/v1/traces/{}", tid(1))).await;
    assert_eq!(t["spans"].as_array().unwrap().len(), 5);
    // system, 3 questions, 3 answers as replies and 2 sent back as history, one tool
    // call.
    assert_eq!(t["content"].as_array().unwrap().len(), 10);
    let threads = t["threads"].as_array().unwrap();
    assert_eq!(threads.len(), 1);
    let texts: Vec<String> = threads[0]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| {
            t["content"][i.as_u64().unwrap() as usize]["parts"][0]["text"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect();
    assert_eq!(
        texts,
        [
            "question 0 of trace 1",
            "answer 0 of trace 1",
            "question 1 of trace 1",
            "answer 1 of trace 1",
            "question 2 of trace 1",
            "answer 2 of trace 1"
        ]
    );
    let llm = &t["spans"][1];
    assert_eq!(llm["kind"], "llm");
    assert_eq!(llm["input"].as_array().unwrap().len(), 1);
    assert!(llm["system"].is_u64());
    assert_eq!(t["spans"][4]["kind"], "tool");
    assert!(t["spans"][4]["tool_call"].is_u64());

    // The midnight trace reads whole.
    let t = get_json(api, &format!("/api/v1/traces/{}", tid(4))).await;
    assert_eq!(t["trace"]["span_count"], 5);

    // One session, two conversations.
    let s = get_json(api, "/api/v1/sessions/s1").await;
    assert_eq!(s["session"]["trace_count"], 2);
    assert_eq!(s["traces"].as_array().unwrap().len(), 2);
    assert_eq!(s["threads"].as_array().unwrap().len(), 2);
    assert_eq!(s["threads"][0]["messages"].as_array().unwrap().len(), 6);
    assert_eq!(s["threads"][1]["messages"].as_array().unwrap().len(), 4);
    let (status, ct, md) = get(api, "/api/v1/sessions/s1?format=markdown").await;
    let md = String::from_utf8(md).unwrap();
    assert_eq!((status, ct.as_str()), (200, "text/markdown; charset=utf-8"));
    assert!(md.contains("## Conversation 2"), "{md}");
    assert!(md.contains("answer 1 of trace 2"));
    assert!(md.contains("You are a careful assistant."));
    assert!(md.contains("| execute_tool search"));

    // Usage.
    let u = get_json(api, &format!("/api/v1/usage?{RANGE}&group_by=model")).await;
    assert_eq!(u["total"]["usage"]["input_tokens"], 2200);
    assert_eq!(u["groups"].as_array().unwrap().len(), 3);
    let sonnet = u["groups"]
        .as_array()
        .unwrap()
        .iter()
        .find(|g| g["key"] == "claude-sonnet-4-5")
        .unwrap();
    assert_eq!(sonnet["usage"]["input_tokens"], 300);
    assert_eq!(sonnet["cost_usd"], 0.003);
    assert_eq!(sonnet["error_count"], 1);
    let u = get_json(api, &format!("/api/v1/usage?{RANGE}&group_by=day")).await;
    let days: Vec<&str> = u["groups"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| g["key"].as_str().unwrap())
        .collect();
    assert_eq!(days, ["2026-12-01", "2026-12-02"]);
    // One total counts traces too (each once, the midnight one included); grouped it does not.
    let u = get_json(api, &format!("/api/v1/usage?{RANGE}")).await;
    assert_eq!(u["total"]["trace_count"], 5);
    assert_eq!(u["total"]["span_count"], 22);
    let u = get_json(
        api,
        &format!("/api/v1/usage?{RANGE}&model=claude-sonnet-4-5"),
    )
    .await;
    assert_eq!(u["total"]["trace_count"], 1);
    let u = get_json(api, &format!("/api/v1/usage?{RANGE}&group_by=model")).await;
    assert!(u["total"].get("trace_count").is_none());

    // Exports.
    let (status, ct, body) = get(api, &format!("/api/v1/export?{RANGE}")).await;
    assert_eq!((status, ct.as_str()), (200, "application/x-ndjson"));
    let lines: Vec<Json> = body
        .split(|b| *b == b'\n')
        .filter(|l| !l.is_empty())
        .map(|l| serde_json::from_slice(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 22);
    assert!(lines.iter().any(|l| l["input"].is_array()));
    let (_, _, body) = get(api, "/api/v1/export?session_id=s1").await;
    assert_eq!(body.iter().filter(|b| **b == b'\n').count(), 9);
    let (_, _, body) = get(api, &format!("/api/v1/export?trace_id={}", tid(4))).await;
    assert_eq!(body.iter().filter(|b| **b == b'\n').count(), 5);
    // Several traces or sessions in one export.
    let lines = |b: &[u8]| b.iter().filter(|b| **b == b'\n').count();
    let (_, _, body) = get(
        api,
        &format!("/api/v1/export?trace_id={},{}", tid(1), tid(4)),
    )
    .await;
    let (_, _, one) = get(api, &format!("/api/v1/export?trace_id={}", tid(1))).await;
    assert_eq!(lines(&body), lines(&one) + 5);
    let (_, _, both) = get(api, "/api/v1/export?session_id=s2&session_id=s3").await;
    let (_, _, s2) = get(api, "/api/v1/export?session_id=s2").await;
    let (_, _, s3) = get(api, "/api/v1/export?session_id=s3").await;
    assert_eq!(lines(&both), lines(&s2) + lines(&s3));
    // Text conditions on single spans.
    let (_, _, body) = get(
        api,
        &format!("/api/v1/export?{RANGE}&q_regex=answer.2.of.trace.1"),
    )
    .await;
    let found: Vec<&[u8]> = body
        .split(|b| *b == b'\n')
        .filter(|l| !l.is_empty())
        .collect();
    assert_ne!(found.len(), 0);
    assert!(
        found
            .iter()
            .all(|l| String::from_utf8_lossy(l).contains("answer 2 of trace 1"))
    );
    let (_, _, body) = get(api, &format!("/api/v1/export?{RANGE}&q_not=careful")).await;
    let (_, _, any) = get(api, &format!("/api/v1/export?{RANGE}&q=careful")).await;
    assert_eq!(lines(&body) + lines(&any), 22);
    let (_, _, body) = get(
        api,
        &format!("/api/v1/export?{RANGE}&kind=llm&status=error"),
    )
    .await;
    assert_eq!(body.iter().filter(|b| **b == b'\n').count(), 1);

    let (status, ct, body) = get(api, &format!("/api/v1/export?{RANGE}&format=otlp")).await;
    assert_eq!((status, ct.as_str()), (200, "application/json"));
    let otlp: Json = serde_json::from_slice(&body).unwrap();
    let spans: Vec<&Json> = otlp["resourceSpans"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|r| r["scopeSpans"][0]["spans"].as_array().unwrap())
        .collect();
    assert_eq!(spans.len(), 22);
    let keys: Vec<&str> = spans
        .iter()
        .flat_map(|s| s["attributes"].as_array().unwrap())
        .map(|a| a["key"].as_str().unwrap())
        .collect();
    for k in [
        "gen_ai.input.messages",
        "gen_ai.output.messages",
        "gen_ai.system_instructions",
        "gen_ai.usage.input_tokens",
        "gen_ai.tool.name",
        "session.id",
    ] {
        assert!(keys.contains(&k), "{k}");
    }
    assert_eq!(
        otlp["resourceSpans"][0]["resource"]["attributes"][0]["key"],
        "service.name"
    );

    let (status, ct, body) = get(api, &format!("/api/v1/export?{RANGE}&format=parquet")).await;
    assert_eq!(status, 200);
    assert_eq!(ct, "application/vnd.apache.parquet");
    assert_eq!(&body[..4], b"PAR1");
    assert_eq!(&body[body.len() - 4..], b"PAR1");

    // Langfuse-compatible reads.
    let lf = get_json(api, &format!("/api/public/traces/{}", tid(2))).await;
    assert_eq!(lf["id"], tid(2));
    assert_eq!(lf["sessionId"], "s1");
    let obs = lf["observations"].as_array().unwrap();
    assert_eq!(obs.len(), 4);
    assert_eq!(obs.iter().filter(|o| o["type"] == "GENERATION").count(), 2);
    assert!(obs.iter().any(|o| o["level"] == "ERROR"));
    let gen1 = obs.iter().find(|o| o["type"] == "GENERATION").unwrap();
    assert_eq!(gen1["input"][0]["role"], "system");
    assert_eq!(gen1["output"]["content"], "answer 0 of trace 2");
    let lfs = get_json(api, "/api/public/sessions/s1").await;
    assert_eq!(lfs["traces"].as_array().unwrap().len(), 2);
    assert_eq!(lfs["projectId"], "app");
    let (status, _, body) = get(api, &format!("/api/public/traces/{}", tid(77))).await;
    assert_eq!(status, 404);
    assert_eq!(
        serde_json::from_slice::<Json>(&body).unwrap()["message"],
        "trace not found"
    );
}

#[tokio::test]
async fn reads_from_the_buffer_and_from_sealed_files() {
    let dir = tempfile::tempdir().unwrap();
    let engine = engine(dir.path());
    fill(&engine);
    let api = Api::new(engine.clone());
    check_all(&api).await;
    engine.flush().unwrap();
    check_all(&api).await;
    assert!(engine.seal_all().unwrap() >= 2);
    check_all(&api).await;
}

#[tokio::test]
async fn errors_and_isolation() {
    let dir = tempfile::tempdir().unwrap();
    let engine = engine(dir.path());
    fill(&engine);
    let api = Api::new(engine);
    for (url, want) in [
        ("/api/v1/traces?nope=1", 400),
        ("/api/v1/traces?limit=0", 400),
        ("/api/v1/traces?limit=501", 400),
        ("/api/v1/traces?from=yesterday", 400),
        ("/api/v1/traces?from=2026-12-03&to=2026-12-01", 400),
        ("/api/v1/traces?cursor=zzz", 400),
        ("/api/v1/traces?status=maybe", 400),
        ("/api/v1/traces?q=x&q_match=regex", 400),
        ("/api/v1/traces/abc", 400),
        ("/api/v1/traces/0000000000000000000000000000ffff", 404),
        ("/api/v1/sessions/nope", 404),
        ("/api/v1/usage?group_by=color", 400),
        ("/api/v1/usage?q=x", 400),
        ("/api/v1/usage?q_not=x", 400),
        ("/api/v1/traces?q_regex=(", 400),
        ("/api/v1/traces?q_not=a,b,c,d,e,f,g,h,i", 400),
        ("/api/v1/sessions?q_regex=a%5C,b", 200),
        (
            "/api/v1/export?trace_id=0000000000000000000000000000ffff,12",
            400,
        ),
        ("/api/v1/export?format=csv", 400),
        ("/api/v1/export?trace_id=12", 400),
        ("/api/v1/nothing", 404),
    ] {
        let (status, _, body) = get(&api, url).await;
        assert_eq!(status, want, "{url}: {}", String::from_utf8_lossy(&body));
        let v: Json = serde_json::from_slice(&body).unwrap();
        assert!(want == 200 || v["error"]["message"].is_string(), "{url}");
    }
    // Project 2's trace is not visible to project 1.
    let (status, _, _) = get(&api, &format!("/api/v1/traces/{}", tid(9))).await;
    assert_eq!(status, 404);
    // Routes that need no key answer without a caller.
    let r = api.handle(None, "/api/v1/traces", "").await;
    assert_eq!(r.status, 401);
    let r = api.handle(None, "/api/public/health", "").await;
    assert_eq!(r.status, 200);
}

#[tokio::test]
async fn openapi_lists_every_route() {
    let dir = tempfile::tempdir().unwrap();
    let api = Api::new(engine(dir.path()));
    let r = api.handle(None, "/api/v1/openapi.json", "").await;
    assert_eq!(r.status, 200);
    let qulight_api::Body::Full(b) = r.body else {
        panic!("not a full body")
    };
    let doc: Json = serde_json::from_slice(&b).unwrap();
    assert_eq!(doc["openapi"], "3.1.0");
    let paths = doc["paths"].as_object().unwrap();
    let ops: usize = paths.values().map(|p| p.as_object().unwrap().len()).sum();
    assert_eq!(ops, qulight_api::ROUTES.len());
    for r in qulight_api::ROUTES {
        let op = &paths[r.path][r.method.to_ascii_lowercase()];
        assert!(op["operationId"].is_string(), "{}", r.path);
        // Every referenced schema exists.
        let text = op.to_string();
        for part in text.split("#/components/schemas/").skip(1) {
            let name = part.split('"').next().unwrap();
            assert!(
                doc["components"]["schemas"].get(name).is_some(),
                "{name} missing"
            );
        }
    }
    // The checked-in copy matches what the code builds.
    let file = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/openapi.json");
    let built = serde_json::to_string_pretty(&qulight_api::openapi::document()).unwrap() + "\n";
    if std::env::var_os("QULIGHT_WRITE_OPENAPI").is_some() {
        std::fs::write(&file, &built).unwrap();
    }
    // Compared as JSON: key order depends on the serde_json features of the build.
    let saved: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&file).unwrap_or_default())
            .unwrap_or_default();
    assert!(
        saved == qulight_api::openapi::document(),
        "docs/openapi.json is out of date: run QULIGHT_WRITE_OPENAPI=1 cargo test -p qulight-api --test it api::"
    );
}
