//! Importer tests on synthetic files shaped like each documented (or observed) format, in
//! `tests/fixtures/`. What the importers produce is checked through the normaliser, as the
//! server would read it. No real agent folder is read.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::float_cmp,
    clippy::assert_is_empty,
    reason = "test code fails loudly"
)]

use std::path::{Path, PathBuf};

use qulight_hook::Agent;
use qulight_hook::otlp::traces_request_in;
use qulight_normalise::input::StatusCode;
use qulight_normalise::model::CostSource;
use qulight_normalise::{Normaliser, Span as NSpan, otlp_json};

use crate::build::{Batch, Ctx};
use crate::sources::{self, Source, claude, cline, codex};

fn fixture(rel: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(rel)
}

fn ctx(settled: bool) -> Ctx {
    Ctx {
        capture_content: true,
        max_content_bytes: 64 * 1024,
        settled,
    }
}

fn normalise(batch: &Batch) -> Vec<NSpan> {
    let spans: Vec<_> = batch.units.iter().flat_map(|u| u.spans.clone()).collect();
    let body = traces_request_in("qulight.import", &batch.resource, &spans).to_string();
    Normaliser::new().normalise_traces(otlp_json::parse_traces(&body).unwrap())
}

fn by_name<'a>(spans: &'a [NSpan], name: &str) -> Vec<&'a NSpan> {
    spans.iter().filter(|s| s.name == name).collect()
}

fn one<'a>(spans: &'a [NSpan], name: &str) -> &'a NSpan {
    let found = by_name(spans, name);
    assert_eq!(
        found.len(),
        1,
        "{name}: {:?}",
        spans.iter().map(|s| &s.name).collect::<Vec<_>>()
    );
    found[0]
}

fn tokens(s: &NSpan) -> (Option<u64>, Option<u64>, Option<u64>, Option<u64>) {
    let u = s.usage.as_ref().unwrap();
    (
        u.input_tokens,
        u.output_tokens,
        u.cache_read_tokens,
        u.cache_write_tokens,
    )
}

/// Runs a source through `sources::run` with `--all`, as the command does.
fn run_source(
    source: Source,
    inputs: &[PathBuf],
    agent: Option<Agent>,
    content: bool,
) -> Vec<Batch> {
    let mut base = |_: &str, _: u64| 1_764_849_600_000_000_000;
    let mut run = sources::Run {
        ctx: Ctx {
            capture_content: content,
            ..ctx(true)
        },
        all: true,
        agent,
        base: &mut base,
    };
    let mut batches = Vec::new();
    let found = sources::run(source, inputs, &mut run, &mut |b| {
        batches.push(b);
        true
    });
    assert!(found.errors.is_empty(), "{:?}", found.errors);
    batches
}

const CC_SESSION: &str = "7d3e1f0a-0000-4000-8000-000000000001";

fn claude_session() -> claude::SessionFiles {
    let dir = fixture("claude-code/projects/-work-app");
    claude::SessionFiles {
        main: Some(dir.join(format!("{CC_SESSION}.jsonl"))),
        agents: vec![
            dir.join(CC_SESSION)
                .join("subagents")
                .join("agent-a1.jsonl"),
        ],
    }
}

fn read(p: &Path) -> Option<sources::Lines> {
    sources::read_lines(p).ok()
}

#[test]
fn claude_code_bookkeeping_records_are_not_unknown() {
    let rec = |t: &str| Some(serde_json::json!({ "type": t, "sessionId": CC_SESSION }));
    let lines: sources::Lines = vec![
        rec("last-prompt"),
        rec("ai-title"),
        rec("agent-name"),
        rec("mode"),
        rec("permission-mode"),
        rec("file-history-delta"),
        rec("session-owner"),
        rec("bridge-session"),
        rec("some-future-record"),
    ];
    let session = claude::SessionFiles {
        main: Some(Path::new("main.jsonl").to_path_buf()),
        agents: vec![],
    };
    let batch = claude::import(&session, &ctx(false), &|_| Some(lines.clone()));
    assert_eq!(batch.unknown, 1, "only the record type nobody knows");
}

#[test]
fn claude_code_transcript() {
    let batch = claude::import(&claude_session(), &ctx(false), &read);
    assert_eq!(batch.unknown, 2, "the bad line and the unknown record type");
    // The second turn is still running: its request, tool call and turn wait.
    assert_eq!(batch.open, 3);
    let spans = normalise(&batch);
    assert_eq!(
        spans.len(),
        8,
        "{:?}",
        spans.iter().map(|s| &s.name).collect::<Vec<_>>()
    );
    assert!(
        spans
            .iter()
            .all(|s| s.session_id.as_deref() == Some(CC_SESSION))
    );

    // One request split over two lines is one span; input excludes cache in the file.
    let chats = by_name(&spans, "chat claude-sonnet-4-5");
    assert_eq!(chats.len(), 3);
    let first = chats
        .iter()
        .find(|s| s.output.iter().any(|m| m.parts.len() == 2))
        .unwrap();
    assert_eq!(tokens(first), (Some(1210), Some(30), Some(1000), Some(200)));
    assert_eq!(first.input[0].text_content(), "Fix the failing test");
    assert_eq!(first.finish_reasons, vec!["tool_use".to_owned()]);
    assert!(first.cost.is_some(), "priced from the bundled table");

    let turn = one(&spans, "invoke_agent claude-code");
    assert_eq!(turn.parent_span_id, None);
    assert_eq!(
        turn.output[0].text_content(),
        "Fixed the off-by-one in parse()."
    );
    assert_eq!(turn.end_unix_nano - turn.start_unix_nano, 25_000_000_000);
    assert!(turn.usage.is_none(), "turns carry no usage of their own");

    let bash = one(&spans, "execute_tool Bash");
    assert_eq!(bash.status.code, StatusCode::Error);
    assert_eq!(bash.parent_span_id.as_ref(), Some(&turn.span_id));
    assert_eq!(bash.end_unix_nano - bash.start_unix_nano, 2_500_000_000);

    // The sub-agent hangs under the Task call that started it.
    let task = one(&spans, "execute_tool Task");
    let agent = one(&spans, "invoke_agent Explore");
    assert_eq!(agent.parent_span_id.as_ref(), Some(&task.span_id));
    assert_eq!(agent.trace_id, turn.trace_id);
    let sub_chat = one(&spans, "chat claude-haiku-4-5");
    assert_eq!(sub_chat.parent_span_id.as_ref(), Some(&agent.span_id));
    assert_eq!(tokens(sub_chat), (Some(305), Some(12), Some(0), Some(300)));

    // Once the file is settled the rest goes too, marked unfinished.
    let all = claude::import(&claude_session(), &ctx(true), &read);
    assert_eq!(all.open, 0);
    let spans = normalise(&all);
    assert_eq!(spans.len(), 11);
    let late_turn = spans
        .iter()
        .find(|s| s.attributes.get("qulight.turn.incomplete").is_some())
        .unwrap();
    assert_eq!(late_turn.name, "invoke_agent claude-code");

    // Same files, same ids and keys.
    let again = claude::import(&claude_session(), &ctx(true), &read);
    let ids = |b: &Batch| {
        b.units
            .iter()
            .map(|u| (u.key.clone(), u.spans[0].span_id.clone()))
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(&all), ids(&again));
}

#[test]
fn claude_code_groups_files_by_session() {
    let batches = run_source(
        Source::ClaudeCode,
        &[fixture("claude-code/projects")],
        None,
        true,
    );
    assert_eq!(
        batches.len(),
        1,
        "main transcript and sub-agent file are one session"
    );
    assert_eq!(normalise(&batches[0]).len(), 11);
    // A sub-agent file given alone still imports, in its own trace.
    let alone = run_source(
        Source::ClaudeCode,
        &[claude_session().agents[0].clone()],
        None,
        true,
    );
    let spans: Vec<NSpan> = alone.iter().flat_map(normalise).collect();
    assert!(spans.iter().any(|s| s.name.starts_with("invoke_agent")));
}

const CODEX_FILE: &str = "codex/sessions/2026/12/04/rollout-2026-12-04T12-00-00-5973b6c0-94b8-487b-a530-2aeb6098ae0e.jsonl";

#[test]
fn codex_rollout() {
    let path = fixture(CODEX_FILE);
    let lines = sources::read_lines(&path).unwrap();
    let batch = codex::import(&path, lines.clone(), &ctx(false));
    assert_eq!(batch.unknown, 2);
    assert_eq!(batch.open, 3, "second turn: request, tool call and turn");
    let spans = normalise(&batch);
    assert_eq!(spans.len(), 4);
    let session = "5973b6c0-94b8-487b-a530-2aeb6098ae0e";
    assert!(
        spans
            .iter()
            .all(|s| s.session_id.as_deref() == Some(session))
    );

    let turns = by_name(&spans, "invoke_agent codex");
    assert_eq!(turns.len(), 1, "the prompt written twice is one turn");
    let turn = turns[0];
    assert_eq!(turn.input[0].text_content(), "fix the failing test");
    assert_eq!(
        turn.output[0].text_content(),
        "Fixed the off-by-one in parse()."
    );

    let chats = by_name(&spans, "chat gpt-5-codex");
    assert_eq!(chats.len(), 2);
    let mut chats = chats;
    chats.sort_by_key(|s| s.start_unix_nano);
    // OpenAI counts: input includes cached tokens, output includes reasoning.
    assert_eq!(tokens(chats[0]), (Some(1000), Some(50), Some(200), None));
    assert_eq!(chats[0].usage.as_ref().unwrap().reasoning_tokens, Some(20));
    assert_eq!(tokens(chats[1]), (Some(1300), Some(30), Some(800), None));
    assert!(
        chats
            .iter()
            .all(|c| c.parent_span_id.as_ref() == Some(&turn.span_id))
    );

    let tool = one(&spans, "execute_tool shell");
    assert_eq!(tool.status.code, StatusCode::Error);
    assert_eq!(tool.status.message.as_deref(), Some("exit code 1"));

    let settled = normalise(&codex::import(&path, lines.clone(), &ctx(true)));
    assert_eq!(settled.len(), 7);

    // A `token_count` event repeated with the same running total (a rate-limit update) is
    // not another model call: found in real Codex files, where it inflated the counts.
    let mut repeated = lines.clone();
    let at = repeated
        .iter()
        .position(|l| {
            l.as_ref().is_some_and(|v| {
                v.pointer("/payload/type").and_then(|t| t.as_str()) == Some("token_count")
            })
        })
        .expect("a token_count line");
    let copy = repeated[at].clone();
    repeated.insert(at + 1, copy);
    let again = normalise(&codex::import(&path, repeated, &ctx(true)));
    assert_eq!(again.len(), settled.len());
}

#[test]
fn cline_and_roo_task_folders() {
    let dir = fixture("cline/tasks/1764849600123");
    let batch = cline::import(&dir, cline::Flavor::Cline, &ctx(false));
    assert_eq!(
        batch.unknown, 2,
        "an entry that is not a message, one with no time"
    );
    assert_eq!(batch.open, 0, "the task completed");
    let spans = normalise(&batch);
    assert_eq!(spans.len(), 4);
    let mut chats = by_name(&spans, "chat claude-sonnet-4-5");
    chats.sort_by_key(|s| s.start_unix_nano);
    assert_eq!(chats.len(), 2);
    // Cline's tokensIn excludes cache.
    assert_eq!(
        tokens(chats[0]),
        (Some(1512), Some(80), Some(0), Some(1500))
    );
    let cost = chats[0].cost.as_ref().unwrap();
    assert_eq!(cost.total_usd, 0.0123);
    assert!(matches!(cost.source, CostSource::Reported(_)));
    assert_eq!(chats[0].input[0].text_content(), "Add a test for parse()");
    let tool = one(&spans, "execute_tool execute_command");
    assert_eq!(
        tool.parent_span_id.as_ref(),
        Some(&one(&spans, "invoke_agent cline").span_id)
    );
    let turn = one(&spans, "invoke_agent cline");
    assert_eq!(turn.output[0].text_content(), "Added the test.");
    assert_eq!(turn.session_id.as_deref(), Some("1764849600123"));

    // Roo Code: same files, same numbers once normalised.
    let roo = normalise(&cline::import(&dir, cline::Flavor::Roo, &ctx(false)));
    let mut chats = by_name(&roo, "chat claude-sonnet-4-5");
    chats.sort_by_key(|s| s.start_unix_nano);
    assert_eq!(
        tokens(chats[0]),
        (Some(1512), Some(80), Some(0), Some(1500))
    );
    assert_eq!(chats[0].service_name.as_deref(), Some("roo-code"));
}

#[test]
fn aider_analytics_and_history() {
    let batches = run_source(Source::Aider, &[fixture("aider")], None, true);
    assert_eq!(batches.len(), 2, "history and analytics");
    let analytics = batches
        .iter()
        .find(|b| {
            b.resource
                .get("qulight.import.format")
                .and_then(|v| v.as_str())
                == Some("aider-analytics")
        })
        .unwrap();
    assert_eq!(analytics.unknown, 1);
    let spans = normalise(analytics);
    assert_eq!(spans.len(), 2);
    let mut spans: Vec<&NSpan> = spans.iter().collect();
    spans.sort_by_key(|s| s.start_unix_nano);
    assert_eq!(spans[0].name, "chat claude-sonnet-4-5");
    assert_eq!(spans[0].provider.as_deref(), Some("anthropic"));
    assert_eq!(tokens(spans[0]).0, Some(14210));
    assert_eq!(spans[0].cost.as_ref().unwrap().total_usd, 0.052);
    assert_eq!(spans[0].start_unix_nano, 1_764_849_630_000_000_000);
    assert_eq!(spans[0].session_id, spans[1].session_id);

    let history = std::fs::read_to_string(fixture("aider/.aider.chat.history.md")).unwrap();
    let open = sources::aider::import_history(&history, &ctx(false));
    assert_eq!(
        (open.units.len(), open.open),
        (1, 1),
        "the last turn may still grow"
    );
    let all = normalise(&sources::aider::import_history(&history, &ctx(true)));
    assert_eq!(all.len(), 2);
    let first = all.iter().min_by_key(|s| s.start_unix_nano).unwrap();
    assert_eq!(
        first.input[0].text_content(),
        "fix the off-by-one in parse()\nit fails on empty input"
    );
    assert!(
        first.output[0]
            .text_content()
            .starts_with("The loop starts at 1")
    );
    assert!(!first.output[0].text_content().contains("Applied edit"));
    assert_eq!(first.request_model.as_deref(), Some("claude-sonnet-4-5"));
}

#[test]
fn saved_hook_payloads_replay() {
    let hook_fixtures =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../qulight-hook/tests/fixtures");
    // Claude Code payloads have no times: they are placed from the base time, in order.
    let batches = run_source(
        Source::Hook,
        &[hook_fixtures.join("claude-code.jsonl")],
        None,
        true,
    );
    assert_eq!(batches.len(), 1);
    let b = &batches[0];
    assert_eq!(
        b.resource.get("service.name").and_then(|v| v.as_str()),
        Some("claude-code")
    );
    let lines = sources::read_lines(&hook_fixtures.join("claude-code.jsonl"))
        .unwrap()
        .len();
    assert_eq!(b.units.len(), lines, "one unit per payload");
    assert!(b.units.iter().all(|u| u.logs.len() == 1));
    let spans = normalise(b);
    let write = one(&spans, "execute_tool Write");
    assert!(write.start_unix_nano >= 1_764_849_600_000_000_000);

    // Gemini and Cline payloads are told apart by their keys and keep their own times.
    for (file, service) in [("gemini.jsonl", "gemini-cli"), ("cline.jsonl", "cline")] {
        let batches = run_source(Source::Hook, &[hook_fixtures.join(file)], None, true);
        assert_eq!(batches.len(), 1, "{file}");
        assert_eq!(
            batches[0]
                .resource
                .get("service.name")
                .and_then(|v| v.as_str()),
            Some(service)
        );
        assert!(!normalise(&batches[0]).is_empty(), "{file}");
    }

    // Envelopes name the agent and event of payloads that carry neither.
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("saved.jsonl");
    std::fs::write(
        &file,
        concat!(
            r#"{"agent":"copilot","event":"userPromptSubmitted","time":1764849600000,"payload":{"sessionId":"s1","prompt":"run the tests"}}"#,
            "\n",
            r#"{"agent":"copilot","event":"preToolUse","time":1764849601000,"payload":{"sessionId":"s1","toolName":"bash","toolArgs":"{\"command\":\"npm test\"}"}}"#,
            "\n",
            r#"{"agent":"copilot","event":"postToolUse","time":1764849603000,"payload":{"sessionId":"s1","toolName":"bash","toolResult":{"resultType":"success","textResultForLlm":"ok"}}}"#,
            "\n",
            "garbage\n",
        ),
    )
    .unwrap();
    let batches = run_source(Source::Hook, &[file], None, true);
    assert_eq!(batches[0].unknown, 1);
    let spans = normalise(&batches[0]);
    let tool = one(&spans, "execute_tool bash");
    assert_eq!(tool.end_unix_nano - tool.start_unix_nano, 2_000_000_000);

    // --agent wins over guessing.
    let forced = run_source(
        Source::Hook,
        &[hook_fixtures.join("codex.jsonl")],
        Some(Agent::Codex),
        true,
    );
    assert_eq!(
        forced[0]
            .resource
            .get("service.name")
            .and_then(|v| v.as_str()),
        Some("codex")
    );
}

#[test]
fn content_off_keeps_no_text() {
    let mut batches = run_source(
        Source::ClaudeCode,
        &[fixture("claude-code/projects")],
        None,
        false,
    );
    batches.extend(run_source(Source::Codex, &[fixture("codex")], None, false));
    batches.extend(run_source(Source::Cline, &[fixture("cline")], None, false));
    batches.extend(run_source(Source::Aider, &[fixture("aider")], None, false));
    for b in &batches {
        for span in b.units.iter().flat_map(|u| &u.spans) {
            for key in [
                "gen_ai.input.messages",
                "gen_ai.output.messages",
                "gen_ai.tool.call.arguments",
                "gen_ai.tool.call.result",
            ] {
                assert!(span.attrs.get(key).is_none(), "{} has {key}", span.name);
            }
        }
        if !b.units.is_empty() {
            let spans = normalise(b);
            assert!(
                spans
                    .iter()
                    .all(|s| s.input.is_empty() && s.output.is_empty())
            );
        }
    }
}

#[test]
fn default_locations_follow_the_environment() {
    let home = PathBuf::from(if cfg!(windows) { r"C:\h" } else { "/h" });
    let home_s = home.to_string_lossy().into_owned();
    let get = |name: &str| match name {
        "HOME" | "USERPROFILE" => Some(home_s.clone()),
        "CODEX_HOME" => Some("/custom/codex".to_owned()),
        _ => None,
    };
    let env = sources::Env {
        get: &get,
        cwd: PathBuf::from("/work"),
    };
    assert_eq!(
        sources::default_paths(Source::ClaudeCode, &env),
        vec![home.join(".claude").join("projects")]
    );
    assert_eq!(
        sources::default_paths(Source::Codex, &env),
        vec![PathBuf::from("/custom/codex").join("sessions")]
    );
    assert_eq!(
        sources::default_paths(Source::Aider, &env),
        vec![PathBuf::from("/work").join(".aider.chat.history.md")]
    );
    assert!(sources::default_paths(Source::Hook, &env).is_empty());
    let cline = sources::default_paths(Source::Cline, &env);
    assert!(
        cline
            .iter()
            .all(|p| p.ends_with(Path::new("saoudrizwan.claude-dev").join("tasks")))
    );
}
