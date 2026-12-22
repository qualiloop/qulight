//! `qulight init`, the read commands and `qulight mcp` as processes, against a real
//! `qulight serve`.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::common::{self, ChildGuard, RunGuarded};

struct Setup {
    _tmp: tempfile::TempDir,
    root: std::path::PathBuf,
    endpoint: String,
    _server: ChildGuard,
}

fn start() -> Setup {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    // Let the server own the port from the start. Probing a released port can
    // mistake an unrelated listener in a parallel test for this child.
    let log = root.join("server.log");
    std::fs::write(root.join("none.toml"), "").unwrap();
    let mut server = ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_qulight"))
            .env("QULIGHT_EXIT_ON_STDIN_EOF", "1")
            .env("QULIGHT_CONFIG", root.join("none.toml"))
            .stdin(Stdio::piped())
            .args(["serve", "--data-dir"])
            .arg(root.join("data"))
            .args(["--http-listen", "127.0.0.1:0", "--grpc-listen", "off"])
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&log).unwrap()),
    );
    let deadline = Instant::now() + Duration::from_secs(20);
    let port = loop {
        let output = std::fs::read_to_string(&log).unwrap();
        if let Some(port) = output
            .split_once("OTLP/HTTP on http://127.0.0.1:")
            .and_then(|(_, s)| s.split_once('/'))
            .and_then(|(port, _)| port.parse::<u16>().ok())
        {
            break port;
        }
        assert!(
            Instant::now() < deadline && server.try_wait().unwrap().is_none(),
            "server did not start: {output}"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    Setup {
        _tmp: tmp,
        endpoint: format!("http://127.0.0.1:{port}"),
        root,
        _server: server,
    }
}

fn qulight(s: &Setup, cwd: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_qulight"));
    let home = s.root.join("home");
    cmd.current_dir(cwd)
        .env_remove("QULIGHT_API_KEY")
        .env("QULIGHT_ENDPOINT", &s.endpoint)
        .env("QULIGHT_HOOK_DIR", s.root.join("hook"))
        .env("QULIGHT_HOOK_CONFIG", s.root.join("no-hook.toml"))
        .env("QULIGHT_CONFIG", s.root.join("none.toml"))
        .env("HOME", &home)
        .env("USERPROFILE", &home);
    cmd
}

fn text(out: &std::process::Output) -> (String, String) {
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn verify_model_trace(s: &Setup, app: &Path, id: &str, check: &str) -> serde_json::Value {
    let out = qulight(s, app)
        .args([
            "init",
            "--json",
            "--verify-trace",
            id,
            "--after-check",
            check,
        ])
        .run_guarded();
    let (stdout, stderr) = text(&out);
    assert!(out.status.success(), "{stderr}");
    let state: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert!(!stdout.contains("timeout fixed"));
    state["application"].clone()
}

fn send_model_trace(s: &Setup, service: &str) -> String {
    let bytes = one_span(service);
    assert!(post(s, "traces", &bytes).contains("200"));
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    body["resourceSpans"][0]["scopeSpans"][0]["spans"][0]["traceId"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[test]
fn init_check_then_read_back_from_the_command_line_and_mcp() {
    let s = start();
    let app = s.root.join("support-bot");
    std::fs::create_dir(&app).unwrap();
    std::fs::write(app.join("requirements.txt"), "anthropic\n").unwrap();

    let old_id = send_model_trace(&s, "support-bot");
    let out = qulight(&s, &app)
        .args(["init", "--json", "--write", "--check"])
        .run_guarded();
    let (stdout, stderr) = text(&out);
    assert_eq!(out.status.code(), Some(0), "{stdout}{stderr}");
    let plan: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(plan["server"]["reachable"], true);
    assert_eq!(plan["server"]["key_needed"], false);
    assert_eq!(plan["steps"][0]["recipe"], "python-qulight");
    assert_eq!(plan["check"]["stored"], true, "{}", plan["check"]);
    let env_file = std::fs::read_to_string(app.join(".env")).unwrap();
    assert!(
        env_file.contains(&format!("QULIGHT_TRACE_ENDPOINT={}", s.endpoint)),
        "{env_file}"
    );

    let out = qulight(&s, &app)
        .args(["traces", "list", "--service", "support-bot", "--json"])
        .run_guarded();
    let (stdout, stderr) = text(&out);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    let list: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(list["data"].as_array().unwrap().len(), 1);
    assert_eq!(list["data"][0]["trace_id"], old_id);
    let check = plan["check"]["trace_id"].as_str().unwrap();
    assert_eq!(plan["application"]["status"], "pending");
    let verify = |id: &str| verify_model_trace(&s, &app, id, check);
    assert_eq!(verify(check)["verified"], false);
    assert_eq!(verify(&old_id)["verified"], false);
    assert_eq!(
        verify(&send_model_trace(&s, "different-app"))["verified"],
        false
    );
    let mut req: serde_json::Value = serde_json::from_slice(&one_span("support-bot")).unwrap();
    let span = &mut req["resourceSpans"][0]["scopeSpans"][0]["spans"][0];
    span["attributes"] = serde_json::json!([]);
    span["name"] = serde_json::json!("GET /health");
    let health_id = span["traceId"].as_str().unwrap().to_owned();
    assert!(post(&s, "traces", &serde_json::to_vec(&req).unwrap()).contains("200"));
    assert_eq!(verify(&health_id)["verified"], false);
    let trace = send_model_trace(&s, "support-bot");
    assert_eq!(verify(&trace)["verified"], true);

    let out = qulight(&s, &app)
        .args(["traces", "show", &trace])
        .run_guarded();
    let (stdout, _) = text(&out);
    assert_eq!(out.status.code(), Some(0));
    assert!(stdout.contains("tail-model"), "{stdout}");

    let out = qulight(&s, &app).args(["status"]).run_guarded();
    let (stdout, _) = text(&out);
    assert!(
        stdout.contains("running") && stdout.contains("project 'default'"),
        "{stdout}"
    );

    // The same through the MCP server, opened the legacy way, then the modern way.
    let mut child = ChildGuard::spawn(
        qulight(&s, &app)
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null()),
    );
    let mut stdin = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut ask = |msg: serde_json::Value| -> serde_json::Value {
        writeln!(stdin, "{msg}").unwrap();
        let line = lines.next().unwrap().unwrap();
        serde_json::from_str(&line).unwrap()
    };
    let init = ask(
        serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {"protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": {"name": "t", "version": "1"}}}),
    );
    assert_eq!(init["result"]["protocolVersion"], "2025-11-25");
    let r = ask(
        serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": {"name": "traces_list", "arguments": {"service": "support-bot"}}}),
    );
    let t = r["result"]["content"][0]["text"].as_str().unwrap();
    assert!(t.contains(&trace) && t.contains("<untrusted-data-"), "{t}");
    let r = ask(
        serde_json::json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {
        "name": "sessions_list", "arguments": {},
        "_meta": {"io.modelcontextprotocol/protocolVersion": "2026-07-28",
                  "io.modelcontextprotocol/clientCapabilities": {}}}}),
    );
    assert_eq!(r["result"]["isError"], false, "{r}");
    assert_eq!(
        r["result"]["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
        "qulight"
    );
    drop(stdin);
    let status = child.wait_within(common::CHILD_TIMEOUT);
    assert!(status.success());
}

/// POSTs an OTLP/JSON body to `/v1/{signal}` of the test server; returns the status line.
fn post(s: &Setup, signal: &str, body: &[u8]) -> String {
    let addr = s.endpoint.trim_start_matches("http://");
    let mut stream = TcpStream::connect(addr).unwrap();
    write!(
        stream,
        "POST /v1/{signal} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .unwrap();
    stream.write_all(body).unwrap();
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line).unwrap();
    line
}

/// One OTLP/JSON span of a model call that says "ready", started now.
fn one_span(service: &str) -> Vec<u8> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    serde_json::json!({"resourceSpans": [{
        "resource": {"attributes": [{"key": "service.name", "value": {"stringValue": service}}]},
        "scopeSpans": [{"spans": [{
            "traceId": format!("{:032x}", now), "spanId": "00000000000000aa", "name": "chat tail-model",
            "kind": 3, "startTimeUnixNano": now.to_string(), "endTimeUnixNano": (now + 1_000_000).to_string(),
            "attributes": [
                {"key": "gen_ai.request.model", "value": {"stringValue": "tail-model"}},
                {"key": "gen_ai.operation.name", "value": {"stringValue": "chat"}},
                {"key": "gen_ai.output.messages", "value": {"stringValue": "[{\"role\":\"assistant\",\"parts\":[{\"type\":\"text\",\"content\":\"the queue is ready, timeout fixed\"}]}]"}}
            ]
        }]}]
    }]})
    .to_string()
    .into_bytes()
}

/// What the web UI shows, from the command line against a real server: the Turns tab of
/// coding-agent sessions (the same fixtures and the same two turns the UI's own test
/// checks), whole-word search with the path it took, quick ranges, Storage and Live.
#[test]
fn the_command_line_sees_what_the_web_ui_sees() {
    let s = start();
    turns_like_the_turns_tab(&s);
    search_storage_and_live(&s);
}

/// `sessions turns` on the coding-agent fixtures the UI's own Turns test uses.
fn turns_like_the_turns_tab(s: &Setup) {
    let corpus = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testdata/corpus");
    for (dir, session) in [
        ("27-codex", "47619535-408f-46b9-b110-fbf27bf2cc59"),
        (
            "25-claude-code-full",
            "4b3db5b2-ed07-459c-aedc-b01136addb16",
        ),
        ("28-gemini-cli", "b36e12dc-999b-489e-9ea4-14a7a0ac3823"),
    ] {
        for signal in ["traces", "logs"] {
            let body = std::fs::read(corpus.join(dir).join(format!("{signal}.json"))).unwrap();
            let status = post(s, signal, &body);
            assert!(status.contains(" 200 "), "{dir} {signal}: {status}");
        }
        let out = qulight(s, &s.root)
            .args(["sessions", "turns", session, "--json"])
            .run_guarded();
        let (stdout, stderr) = text(&out);
        assert_eq!(out.status.code(), Some(0), "{dir}: {stderr}");
        let v: serde_json::Value = serde_json::from_str(&stdout).unwrap();
        let turns = v["turns"].as_array().unwrap();
        assert_eq!(turns.len(), 2, "{dir}: {stdout}");
        for (i, t) in turns.iter().enumerate() {
            assert!(
                !t["prompt"].as_str().unwrap_or("").is_empty(),
                "{dir}: turn {} has no prompt",
                i + 1
            );
        }
        // Joining traces must not count anything twice or lose it.
        let sum = |k: &str| -> f64 {
            turns
                .iter()
                .map(|t| t["usage"][k].as_f64().unwrap_or(0.0))
                .sum()
        };
        assert_eq!(
            sum("input_tokens"),
            v["session"]["usage"]["input_tokens"].as_f64().unwrap(),
            "{dir}"
        );
    }
}

/// Whole-word search with its path, quick ranges, Storage and Live.
fn search_storage_and_live(s: &Setup) {
    assert!(post(s, "traces", &one_span("parity")).contains(" 200 "));
    let out = qulight(s, &s.root)
        .args([
            "traces",
            "list",
            "--q",
            "timeout",
            "--q-match",
            "word",
            "--range",
            "1h",
            "--json",
        ])
        .run_guarded();
    let (stdout, stderr) = text(&out);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    let v: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(v["search_path"], "word_index", "{stdout}");
    assert_eq!(v["data"][0]["name"], "chat tail-model", "{stdout}");
    let out = qulight(s, &s.root)
        .args([
            "traces",
            "list",
            "--q",
            "timeou",
            "--q-match",
            "word",
            "--json",
        ])
        .run_guarded();
    let v: serde_json::Value = serde_json::from_str(&text(&out).0).unwrap();
    assert_eq!(v["data"].as_array().map(Vec::len), Some(0), "{v}");

    let out = qulight(s, &s.root)
        .args(["storage", "--json"])
        .run_guarded();
    let (stdout, stderr) = text(&out);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    let v: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert!(v["projects"][0]["days"].as_array().is_some(), "{stdout}");

    // The live tail: spans sent while it waits arrive.
    let tail = ChildGuard::spawn(
        qulight(s, &s.root)
            .args([
                "tail",
                "--service",
                "live",
                "--limit",
                "1",
                "--seconds",
                "30",
                "--json",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped()),
    );
    let deadline = Instant::now() + Duration::from_secs(25);
    let waiter = std::thread::spawn(move || tail.output_within(common::CHILD_TIMEOUT));
    while !waiter.is_finished() && Instant::now() < deadline {
        assert!(post(s, "traces", &one_span("live")).contains(" 200 "));
        std::thread::sleep(Duration::from_millis(300));
    }
    let out = waiter.join().unwrap();
    let (stdout, stderr) = text(&out);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    let span: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(span["service"], "live", "{stdout}");
}

#[test]
fn help_lists_the_command_table() {
    let out = Command::new(env!("CARGO_BIN_EXE_qulight"))
        .arg("--help")
        .run_guarded();
    let help = String::from_utf8_lossy(&out.stdout);
    for words in [
        "traces list",
        "sessions show",
        "usage",
        "export",
        "init",
        "settings set",
        "mcp",
        "key",
        "hook install",
    ] {
        assert!(help.contains(&format!("  {words} ")), "{words}: {help}");
    }
    let out = Command::new(env!("CARGO_BIN_EXE_qulight"))
        .args(["mcp", "--help"])
        .run_guarded();
    let help = String::from_utf8_lossy(&out.stdout);
    assert!(
        help.contains("2026-07-28") && help.contains("--allow-write"),
        "{help}"
    );
}
