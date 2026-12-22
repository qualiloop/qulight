//! Whole sessions per agent, from the documented hook payloads in `tests/fixtures/`
//! (built from the keys in the AI telemetry sources survey, part 04; the Claude Code
//! `PostToolUse` line is the verbatim docs example). Each line is one hook run.

use std::collections::HashSet;

use serde_json::Value;

use crate::content;
use crate::event::{self, Agent};
use crate::otlp::{self, Attrs, Span};
use crate::tracker::{self, State};

const MS: u64 = 1_000_000;

/// Runs every line of a fixture through the hook pipeline (without the network) and
/// returns the spans, the log records' event names, and the OTLP bodies.
fn run(agent: Agent, fixture: &str, events: Option<&[&str]>) -> (Vec<Span>, Vec<String>) {
    let mut state = State::default();
    let mut spans = Vec::new();
    let mut logs = Vec::new();
    let mut now = 1_764_849_600_000 * MS;
    for (i, line) in fixture.lines().filter(|l| !l.trim().is_empty()).enumerate() {
        now += 10 * MS;
        let raw: Value = serde_json::from_str(line).unwrap();
        let event_name = events.map(|e| e[i]);
        let mut ev = event::parse(agent, event_name, raw);
        content::prepare(&mut ev, true, 64 * 1024);
        let out = tracker::apply(&mut state, &ev, now);
        // The OTLP envelopes must serialise and carry the record.
        let resource = Attrs::new();
        let logs_body = otlp::logs_request(&resource, std::slice::from_ref(&out.log));
        let record = &logs_body["resourceLogs"][0]["scopeLogs"][0]["logRecords"][0];
        assert_eq!(record["eventName"], out.log.event_name);
        assert!(
            record["body"].is_object(),
            "{agent} line {i}: body is structured"
        );
        if !out.spans.is_empty() {
            let traces_body = otlp::traces_request(&resource, &out.spans);
            assert_eq!(
                traces_body["resourceSpans"][0]["scopeSpans"][0]["spans"]
                    .as_array()
                    .map(Vec::len),
                Some(out.spans.len())
            );
        }
        logs.push(out.log.event_name.clone());
        spans.extend(out.spans);
    }
    (spans, logs)
}

fn names(spans: &[Span]) -> Vec<&str> {
    spans.iter().map(|s| s.name.as_str()).collect()
}

fn find<'a>(spans: &'a [Span], name: &str) -> &'a Span {
    spans
        .iter()
        .find(|s| s.name == name)
        .unwrap_or_else(|| panic!("no span named {name} in {:?}", names(spans)))
}

fn attr<'a>(span: &'a Span, key: &str) -> Option<&'a Value> {
    span.attrs.get(key)
}

/// One turn: a single root span, every span in its trace, every parent present.
fn assert_one_tree(spans: &[Span]) {
    let roots: Vec<&Span> = spans
        .iter()
        .filter(|s| s.parent_span_id.is_none())
        .collect();
    assert_eq!(roots.len(), 1, "one root in {:?}", names(spans));
    let trace = &roots[0].trace_id;
    let ids: HashSet<&str> = spans.iter().map(|s| s.span_id.as_str()).collect();
    for span in spans {
        assert_eq!(
            &span.trace_id, trace,
            "{} is in the turn's trace",
            span.name
        );
        if let Some(parent) = &span.parent_span_id {
            assert!(
                ids.contains(parent.as_str()),
                "{} has its parent",
                span.name
            );
        }
        assert!(span.end_ns >= span.start_ns);
        assert!(
            attr(span, "gen_ai.conversation.id").is_some(),
            "{} has the session",
            span.name
        );
    }
}

#[test]
fn claude_code_session() {
    let (spans, logs) = run(
        Agent::ClaudeCode,
        include_str!("../tests/fixtures/claude-code.jsonl"),
        None,
    );
    assert_eq!(
        names(&spans),
        [
            "execute_tool Write",
            "execute_tool Bash",
            "invoke_agent Explore",
            "invoke_agent claude-code"
        ]
    );
    assert_one_tree(&spans);
    let turn = find(&spans, "invoke_agent claude-code");
    let sub = find(&spans, "invoke_agent Explore");
    let bash = find(&spans, "execute_tool Bash");
    assert_eq!(bash.parent_span_id.as_ref(), Some(&sub.span_id));
    assert_eq!(sub.parent_span_id.as_ref(), Some(&turn.span_id));
    assert_eq!(bash.error.as_deref(), Some("fatal: not a git repository"));
    assert_eq!(attr(bash, "error.type"), Some(&Value::from("tool_error")));
    assert_eq!(
        attr(
            find(&spans, "execute_tool Write"),
            "gen_ai.tool.call.result"
        ),
        Some(&serde_json::json!({"filePath": "/path/to/file.txt", "type": "create"}))
    );
    assert_eq!(
        attr(turn, "gen_ai.conversation.id"),
        Some(&Value::from("abc123"))
    );
    assert_eq!(
        attr(turn, "gen_ai.request.model"),
        Some(&Value::from("claude-sonnet-4-5"))
    );
    assert_eq!(
        attr(turn, "qulight.turn.id"),
        Some(&Value::from("550e8400-e29b-41d4-a716-446655440000"))
    );
    assert_eq!(logs.len(), 10);
    assert_eq!(logs[0], "qulight.hook.session_start");
    assert_eq!(logs[9], "qulight.hook.session_end");
}

#[test]
fn codex_session() {
    let (spans, _) = run(
        Agent::Codex,
        include_str!("../tests/fixtures/codex.jsonl"),
        None,
    );
    assert_eq!(
        names(&spans),
        [
            "chat gpt-5-codex",
            "execute_tool shell",
            "invoke_agent codex"
        ]
    );
    assert_one_tree(&spans);
    let chat = find(&spans, "chat gpt-5-codex");
    assert_eq!(
        attr(chat, "gen_ai.usage.input_tokens"),
        Some(&Value::from(5400))
    );
    assert_eq!(
        attr(chat, "gen_ai.usage.cache_read.input_tokens"),
        Some(&Value::from(4096))
    );
    assert_eq!(
        attr(chat, "gen_ai.usage.reasoning.output_tokens"),
        Some(&Value::from(128))
    );
    let turn = find(&spans, "invoke_agent codex");
    assert_eq!(attr(turn, "qulight.turn.id"), Some(&Value::from("12")));
}

#[test]
fn codex_notify_argument() {
    let payload = r#"{"type":"agent-turn-complete","thread-id":"5973b6c0-94b8-487b-a530-2aeb6098ae0e","turn-id":"12","cwd":"/work/app","input-messages":["fix the failing test"],"last-assistant-message":"Fixed the off-by-one in parse()."}"#;
    let (spans, logs) = run(Agent::Codex, payload, None);
    assert_eq!(names(&spans), ["invoke_agent codex"]);
    let turn = &spans[0];
    assert_eq!(
        attr(turn, "gen_ai.input.messages").unwrap()[0]["parts"][0]["content"],
        "fix the failing test"
    );
    assert_eq!(logs, ["qulight.hook.turn_end"]);
}

#[test]
fn gemini_session() {
    let (spans, _) = run(
        Agent::Gemini,
        include_str!("../tests/fixtures/gemini.jsonl"),
        None,
    );
    assert_eq!(
        names(&spans),
        [
            "chat gemini-2.5-pro",
            "execute_tool run_shell_command",
            "invoke_agent gemini-cli"
        ]
    );
    assert_one_tree(&spans);
    let chat = find(&spans, "chat gemini-2.5-pro");
    assert_eq!(
        attr(chat, "qulight.usage.total_tokens"),
        Some(&Value::from(1840))
    );
    assert_eq!(
        attr(chat, "gen_ai.output.messages").unwrap()[0]["parts"][0]["content"],
        "I will run npm test."
    );
    let turn = find(&spans, "invoke_agent gemini-cli");
    assert_eq!(
        attr(turn, "gen_ai.output.messages").unwrap()[0]["parts"][0]["content"],
        "All tests passed."
    );
}

#[test]
fn cursor_session() {
    let (spans, _) = run(
        Agent::Cursor,
        include_str!("../tests/fixtures/cursor.jsonl"),
        None,
    );
    assert_eq!(
        names(&spans),
        [
            "execute_tool Shell",
            "invoke_agent explore",
            "invoke_agent cursor"
        ]
    );
    let shell = find(&spans, "execute_tool Shell");
    assert_eq!(
        shell.end_ns - shell.start_ns,
        5432 * MS,
        "start from `duration`"
    );
    assert_eq!(
        attr(shell, "gen_ai.tool.call.result"),
        Some(&serde_json::json!({"exitCode": 0, "stdout": "All tests passed"})),
        "JSON string output is parsed"
    );
    let sub = find(&spans, "invoke_agent explore");
    let turn = find(&spans, "invoke_agent cursor");
    assert_eq!(sub.trace_id, turn.trace_id);
    assert_eq!(
        sub.parent_span_id,
        Some(otlp::span_id(&[&turn.trace_id, "tool", "tc-9"])),
        "sub-agent hangs under the tool call that started it"
    );
    assert_eq!(
        attr(turn, "gen_ai.output.messages").unwrap()[0]["parts"][0]["content"],
        "All tests pass."
    );
    assert_eq!(
        attr(turn, "gen_ai.input.messages").unwrap()[0]["parts"][0]["content"],
        "run the tests"
    );
}

#[test]
fn copilot_session() {
    let events = [
        "sessionStart",
        "userPromptSubmitted",
        "preToolUse",
        "postToolUse",
        "agentStop",
        "sessionEnd",
    ];
    let fixture = include_str!("../tests/fixtures/copilot.jsonl");
    let (spans, _) = run(Agent::Copilot, fixture, Some(&events));
    assert_eq!(
        names(&spans),
        ["execute_tool bash", "invoke_agent github-copilot"]
    );
    assert_one_tree(&spans);
    assert_eq!(
        attr(&spans[0], "gen_ai.tool.call.arguments"),
        Some(&serde_json::json!({"command": "npm test"})),
        "toolArgs JSON string is parsed"
    );
    // Without --event the names are guessed from the keys, with the same result.
    let (guessed, _) = run(Agent::Copilot, fixture, None);
    assert_eq!(names(&guessed), names(&spans));
}

#[test]
fn cline_session() {
    let (spans, _) = run(
        Agent::Cline,
        include_str!("../tests/fixtures/cline.jsonl"),
        None,
    );
    assert_eq!(
        names(&spans),
        ["execute_tool execute_command", "invoke_agent cline"]
    );
    assert_one_tree(&spans);
    assert_eq!(
        attr(&spans[0], "gen_ai.tool.call.result"),
        Some(&Value::from("All tests passed"))
    );
    assert_eq!(
        attr(&spans[0], "gen_ai.agent.id"),
        None,
        "the main agent's id does not make it a sub-agent"
    );
}

#[test]
fn opencode_session() {
    let (spans, _) = run(
        Agent::OpenCode,
        include_str!("../tests/fixtures/opencode.jsonl"),
        None,
    );
    assert_eq!(
        names(&spans),
        ["execute_tool bash", "invoke_agent opencode"]
    );
    assert_one_tree(&spans);
}

#[test]
fn malformed_and_unknown_payloads_do_not_panic() {
    for agent in Agent::ALL {
        for raw in [
            serde_json::json!({}),
            serde_json::json!([1, 2]),
            serde_json::json!("text"),
            serde_json::json!({"hook_event_name": 5, "session_id": {"x": 1}, "tool_input": null}),
            serde_json::json!({"hook_event_name": "PostToolUse", "duration_ms": "abc"}),
        ] {
            let mut ev = event::parse(agent, None, raw);
            content::prepare(&mut ev, false, 10);
            let out = tracker::apply(&mut State::default(), &ev, 1);
            let _ = otlp::logs_request(&Attrs::new(), &[out.log]);
        }
    }
}
