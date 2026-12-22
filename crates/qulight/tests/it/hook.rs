//! End-to-end checks for `qulight hook`: the built binary, a fake OTLP/HTTP server on
//! localhost, and temp folders for everything it writes. No real agent config is read or
//! changed: every install test passes `--home` and `--project-dir`.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    clippy::assert_is_empty,
    clippy::too_many_lines,
    reason = "test code fails loudly; scenarios read top to bottom"
)]

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use crate::common;

use common::{CHILD_TIMEOUT, ChildGuard, RunGuarded};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;

const FIXTURES: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../qulight-hook/tests/fixtures"
);

/// One request the fake server received.
#[derive(Debug, Clone)]
struct Received {
    path: String,
    auth: Option<String>,
    body: Value,
}

struct Server {
    endpoint: String,
    received: Arc<Mutex<Vec<Received>>>,
}

impl Server {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let received = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&received);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                if let Some(r) = serve(stream) {
                    sink.lock().unwrap().push(r);
                }
            }
        });
        Self { endpoint, received }
    }

    fn received(&self) -> Vec<Received> {
        self.received.lock().unwrap().clone()
    }
}

/// Reads one HTTP/1.1 request and answers 200 with `Connection: close`.
fn serve(stream: TcpStream) -> Option<Received> {
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    let mut reader = BufReader::new(stream.try_clone().ok()?);
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    let path = line.split_whitespace().nth(1)?.to_owned();
    let mut length = 0;
    let mut auth = None;
    loop {
        let mut header = String::new();
        reader.read_line(&mut header).ok()?;
        let header = header.trim_end();
        if header.is_empty() {
            break;
        }
        let (name, value) = header.split_once(':')?;
        match name.to_ascii_lowercase().as_str() {
            "content-length" => length = value.trim().parse().ok()?,
            "authorization" => auth = Some(value.trim().to_owned()),
            _ => {}
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).ok()?;
    let mut stream = stream;
    stream
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
        .ok()?;
    Some(Received {
        path,
        auth,
        body: serde_json::from_slice(&body).ok()?,
    })
}

/// A fresh temp folder for one test.
fn temp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("qulight-e2e-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn qulight() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_qulight"));
    for var in [
        "QULIGHT_ENDPOINT",
        "QULIGHT_API_KEY",
        "QULIGHT_HOOK_TIMEOUT_MS",
        "QULIGHT_HOOK_CAPTURE_CONTENT",
        "QULIGHT_HOOK_MAX_CONTENT_BYTES",
        "QULIGHT_HOOK_SPOOL_MAX_BYTES",
        "QULIGHT_HOOK_DISABLED",
        "CODEX_HOME",
        "COPILOT_HOME",
        "XDG_CONFIG_HOME",
    ] {
        cmd.env_remove(var);
    }
    cmd
}

/// Runs `qulight hook <args>` with `stdin` and the hook settings pointing at `dir`.
fn hook(dir: &Path, endpoint: &str, args: &[&str], stdin: &str) -> Output {
    let mut child = ChildGuard::spawn(
        qulight()
            .arg("hook")
            .args(args)
            .env("QULIGHT_HOOK_DIR", dir)
            .env("QULIGHT_HOOK_CONFIG", dir.join("no-config.toml"))
            .env("QULIGHT_ENDPOINT", endpoint)
            .env("QULIGHT_API_KEY", "test-key")
            .env("QULIGHT_HOOK_TIMEOUT_MS", "1500")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped()),
    );
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.as_bytes())
        .unwrap();
    child.output_within(CHILD_TIMEOUT)
}

fn fixture(name: &str) -> Vec<String> {
    fs::read_to_string(Path::new(FIXTURES).join(name))
        .unwrap()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(str::to_owned)
        .collect()
}

fn spool_files(dir: &Path) -> usize {
    fs::read_dir(dir.join("spool")).map_or(0, |d| {
        d.flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
            .count()
    })
}

fn span_names(received: &[Received]) -> Vec<String> {
    received
        .iter()
        .filter(|r| r.path == "/v1/traces")
        .flat_map(|r| {
            r.body["resourceSpans"][0]["scopeSpans"][0]["spans"]
                .as_array()
                .cloned()
                .unwrap_or_default()
        })
        .map(|s| s["name"].as_str().unwrap_or_default().to_owned())
        .collect()
}

#[test]
fn claude_code_session_reaches_the_server() {
    let server = Server::start();
    let dir = temp("claude");
    let lines = fixture("claude-code.jsonl");
    for line in &lines {
        let out = hook(&dir, &server.endpoint, &["claude-code"], line);
        assert_eq!(out.status.code(), Some(0));
        assert!(out.stdout.is_empty(), "a hook prints nothing");
    }
    let received = server.received();
    let logs = received.iter().filter(|r| r.path == "/v1/logs").count();
    assert_eq!(logs, lines.len(), "one log record per hook run");
    assert_eq!(
        span_names(&received),
        [
            "execute_tool Write",
            "execute_tool Bash",
            "invoke_agent Explore",
            "invoke_agent claude-code"
        ]
    );
    assert!(
        received
            .iter()
            .all(|r| r.auth.as_deref() == Some("Bearer test-key"))
    );
    let resource = &received[0].body["resourceLogs"][0]["resource"]["attributes"];
    assert!(resource.to_string().contains("\"claude-code\""));
    assert_eq!(spool_files(&dir), 0);
    let sessions: Vec<_> = fs::read_dir(dir.join("sessions"))
        .unwrap()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .collect();
    assert!(
        sessions.is_empty(),
        "session state is removed at SessionEnd"
    );
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn server_down_spools_and_flush_sends_later() {
    let dir = temp("spool");
    // A port that was free a moment ago: nothing listens there.
    let dead = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}", l.local_addr().unwrap())
    };
    let lines = fixture("gemini.jsonl");
    let started = Instant::now();
    for line in &lines[..3] {
        let out = hook(&dir, &dead, &["gemini"], line);
        assert_eq!(out.status.code(), Some(0), "never fails the agent");
        assert!(out.stdout.is_empty());
    }
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "three runs with the server down took {:?}",
        started.elapsed()
    );
    let spooled = spool_files(&dir);
    assert_eq!(spooled, 3, "one logs request per run, no spans yet");
    assert!(dir.join("backoff").exists());

    let server = Server::start();
    let mut flush = qulight();
    let out = flush
        .args(["hook", "flush"])
        .env("QULIGHT_HOOK_DIR", &dir)
        .env("QULIGHT_HOOK_CONFIG", dir.join("no-config.toml"))
        .env("QULIGHT_ENDPOINT", &server.endpoint)
        .run_guarded();
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("Sent 3 spooled requests"));
    assert_eq!(server.received().len(), 3);
    assert_eq!(spool_files(&dir), 0);
    assert!(!dir.join("backoff").exists());

    // The session goes on with the server back: state kept while it was down still works.
    for line in &lines[3..] {
        assert_eq!(
            hook(&dir, &server.endpoint, &["gemini"], line)
                .status
                .code(),
            Some(0)
        );
    }
    assert_eq!(
        span_names(&server.received()),
        [
            "chat gemini-2.5-pro",
            "execute_tool run_shell_command",
            "invoke_agent gemini-cli"
        ]
    );
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn spool_is_sent_by_the_next_successful_run() {
    let dir = temp("drain");
    let dead = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}", l.local_addr().unwrap())
    };
    let lines = fixture("codex.jsonl");
    hook(&dir, &dead, &["codex"], &lines[0]);
    assert_eq!(spool_files(&dir), 1);
    // Back-off is on; clear it as if 30 s had passed.
    fs::remove_file(dir.join("backoff")).unwrap();
    let server = Server::start();
    hook(&dir, &server.endpoint, &["codex"], &lines[1]);
    assert_eq!(spool_files(&dir), 0);
    assert_eq!(server.received().len(), 2);
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn cursor_prompt_hook_answers_continue() {
    let server = Server::start();
    let dir = temp("cursor");
    let lines = fixture("cursor.jsonl");
    let out = hook(&dir, &server.endpoint, &["cursor"], &lines[1]);
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "{\"continue\":true}\n"
    );
    let out = hook(&dir, &server.endpoint, &["cursor"], &lines[2]);
    assert!(out.stdout.is_empty());
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn bad_input_is_logged_not_failed() {
    let server = Server::start();
    let dir = temp("bad");
    let out = hook(&dir, &server.endpoint, &["claude-code"], "this is not json");
    assert_eq!(out.status.code(), Some(0));
    assert!(out.stdout.is_empty());
    let log = fs::read_to_string(dir.join("hook.log")).unwrap();
    assert!(log.contains("payload is not JSON"));
    assert!(server.received().is_empty());

    let status = qulight()
        .args(["hook", "status"])
        .env("QULIGHT_HOOK_DIR", &dir)
        .env("QULIGHT_HOOK_CONFIG", dir.join("no-config.toml"))
        .run_guarded();
    let text = String::from_utf8_lossy(&status.stdout);
    assert!(text.contains("payload is not JSON"), "{text}");
    assert!(text.contains("spool:            0 requests"));
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn content_capture_off_sends_no_content() {
    let server = Server::start();
    let dir = temp("redact");
    let line = &fixture("claude-code.jsonl")[3];
    let mut child = ChildGuard::spawn(
        qulight()
            .args(["hook", "claude-code"])
            .env("QULIGHT_HOOK_DIR", &dir)
            .env("QULIGHT_HOOK_CONFIG", dir.join("no-config.toml"))
            .env("QULIGHT_ENDPOINT", &server.endpoint)
            .env("QULIGHT_HOOK_CAPTURE_CONTENT", "false")
            .stdin(Stdio::piped()),
    );
    child
        .stdin
        .take()
        .unwrap()
        .write_all(line.as_bytes())
        .unwrap();
    assert!(child.wait_within(CHILD_TIMEOUT).success());
    let all: String = server
        .received()
        .iter()
        .map(|r| r.body.to_string())
        .collect();
    assert!(all.contains("execute_tool Write"));
    assert!(!all.contains("file content"), "tool input is not sent");
    assert!(
        !all.contains("/path/to/file.txt"),
        "tool output is not sent"
    );
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn hook_help_and_errors() {
    let out = qulight().args(["hook", "--help"]).run_guarded();
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("qulight hook install <agent>"));
    assert!(text.contains("claude-code, codex, gemini, cursor, copilot, cline, opencode"));

    let out = qulight().args(["--help"]).run_guarded();
    assert!(String::from_utf8_lossy(&out.stdout).contains("hook"));

    let out = qulight().args(["hook", "vim"]).run_guarded();
    assert_eq!(out.status.code(), Some(2));

    let out = qulight().args(["hook", "install"]).run_guarded();
    assert_eq!(out.status.code(), Some(2));
}

// ---------------------------------------------------------------------------------------
// install / uninstall, always under temp folders.

fn install(home: &Path, project: &Path, args: &[&str]) -> Output {
    qulight()
        .arg("hook")
        .args(args)
        .arg("--home")
        .arg(home)
        .arg("--project-dir")
        .arg(project)
        .args(["--bin", "/opt/qulight/bin/qulight"])
        .run_guarded()
}

fn read_json(path: &Path) -> Value {
    serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
}

#[test]
fn install_claude_code_merges_and_uninstall_restores() {
    let home = temp("install-claude");
    let project = home.join("project");
    let settings = home.join(".claude").join("settings.json");
    fs::create_dir_all(settings.parent().unwrap()).unwrap();
    let original = serde_json::json!({
        "model": "opus",
        "hooks": {
            "PostToolUse": [
                {"matcher": "Write", "hooks": [{"type": "command", "command": "prettier --write"}]}
            ]
        }
    });
    fs::write(&settings, serde_json::to_string_pretty(&original).unwrap()).unwrap();

    let out = install(&home, &project, &["install", "claude-code", "--dry-run"]);
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("dry run, nothing written"));
    assert!(text.contains("would update"));
    assert!(text.contains("/opt/qulight/bin/qulight hook claude-code"));
    assert_eq!(read_json(&settings), original, "dry run changes nothing");

    let out = install(&home, &project, &["install", "claude-code"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let merged = read_json(&settings);
    assert_eq!(merged["model"], "opus");
    let post = merged["hooks"]["PostToolUse"].as_array().unwrap();
    assert_eq!(post.len(), 2, "the user's hook is kept");
    assert_eq!(post[0]["hooks"][0]["command"], "prettier --write");
    assert_eq!(
        post[1]["hooks"][0],
        serde_json::json!({"type": "command", "command": "/opt/qulight/bin/qulight hook claude-code", "timeout": 10})
    );
    for event in [
        "SessionStart",
        "UserPromptSubmit",
        "PreToolUse",
        "SubagentStop",
        "Stop",
        "SessionEnd",
    ] {
        assert!(merged["hooks"][event].is_array(), "{event}");
    }
    let mut backup = settings.clone().into_os_string();
    backup.push(".qulight.bak");
    assert_eq!(read_json(Path::new(&backup)), original);

    let again = install(&home, &project, &["install", "claude-code"]);
    assert!(String::from_utf8_lossy(&again.stdout).contains("Nothing to change"));
    assert_eq!(read_json(&settings), merged, "install is idempotent");

    let out = install(&home, &project, &["uninstall", "claude-code"]);
    assert!(out.status.success());
    assert_eq!(
        read_json(&settings),
        original,
        "uninstall leaves the user's own hooks"
    );
    fs::remove_dir_all(&home).unwrap();
}

#[test]
fn install_refuses_a_broken_config() {
    let home = temp("install-broken");
    let settings = home.join(".gemini").join("settings.json");
    fs::create_dir_all(settings.parent().unwrap()).unwrap();
    fs::write(&settings, "{ not json").unwrap();
    let out = install(&home, &home, &["install", "gemini"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("not valid JSON"));
    assert_eq!(fs::read_to_string(&settings).unwrap(), "{ not json");
    fs::remove_dir_all(&home).unwrap();
}

#[test]
fn install_every_agent_in_both_scopes() {
    let home = temp("install-all");
    let project = home.join("project");
    fs::create_dir_all(&project).unwrap();
    let cline_hook = if cfg!(windows) {
        "PostToolUse.ps1"
    } else {
        "PostToolUse"
    };
    let cases: [(&str, PathBuf, PathBuf); 7] = [
        (
            "claude-code",
            home.join(".claude/settings.json"),
            project.join(".claude/settings.json"),
        ),
        (
            "codex",
            home.join(".codex/hooks.json"),
            project.join(".codex/hooks.json"),
        ),
        (
            "gemini",
            home.join(".gemini/settings.json"),
            project.join(".gemini/settings.json"),
        ),
        (
            "cursor",
            home.join(".cursor/hooks.json"),
            project.join(".cursor/hooks.json"),
        ),
        (
            "copilot",
            home.join(".copilot/hooks/qulight.json"),
            project.join(".github/hooks/qulight.json"),
        ),
        (
            "cline",
            home.join("Documents/Cline/Hooks").join(cline_hook),
            project.join(".clinerules/hooks").join(cline_hook),
        ),
        (
            "opencode",
            home.join(".config/opencode/plugins/qulight.ts"),
            project.join(".opencode/plugins/qulight.ts"),
        ),
    ];
    for (agent, user_path, project_path) in &cases {
        for (scope, path) in [("user", user_path), ("project", project_path)] {
            let out = install(&home, &project, &["install", agent, "--scope", scope]);
            assert!(
                out.status.success(),
                "{agent} {scope}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let text = fs::read_to_string(path)
                .unwrap_or_else(|e| panic!("{agent} {scope}: {} missing: {e}", path.display()));
            assert!(
                text.contains("/opt/qulight/bin/qulight")
                    && text.contains(&format!("hook {agent}")),
                "{agent} {scope}: command in {}",
                path.display()
            );
            let out = install(&home, &project, &["uninstall", agent, "--scope", scope]);
            assert!(out.status.success(), "{agent} {scope} uninstall");
            if let Ok(left) = fs::read_to_string(path) {
                assert!(
                    !left.contains("hook "),
                    "{agent} {scope}: removed from {}",
                    path.display()
                );
            }
        }
    }

    // Format details per agent.
    install(&home, &project, &["install", "codex"]);
    let codex = read_json(&home.join(".codex/hooks.json"));
    assert_eq!(codex["hooks"]["SessionEnd"][0]["hooks"][0]["timeout"], 3);
    assert_eq!(
        codex["hooks"]["PostModelRequest"][0]["hooks"][0]["timeout"],
        10
    );

    install(&home, &project, &["install", "gemini"]);
    let gemini = read_json(&home.join(".gemini/settings.json"));
    assert_eq!(
        gemini["hooks"]["AfterTool"][0]["hooks"][0]["timeout"],
        10_000
    );
    assert_eq!(
        gemini["hooks"]["AfterTool"][0]["hooks"][0]["name"],
        "qulight"
    );

    install(&home, &project, &["install", "cursor"]);
    let cursor = read_json(&home.join(".cursor/hooks.json"));
    assert_eq!(cursor["version"], 1);
    assert!(
        cursor["hooks"]["preToolUse"].is_null(),
        "no permission hooks"
    );
    assert_eq!(
        cursor["hooks"]["postToolUse"][0],
        serde_json::json!({"command": "/opt/qulight/bin/qulight hook cursor", "timeout": 10})
    );

    install(&home, &project, &["install", "copilot"]);
    let copilot = read_json(&home.join(".copilot/hooks/qulight.json"));
    let entry = &copilot["hooks"]["postToolUse"][0];
    assert_eq!(
        entry["bash"],
        "/opt/qulight/bin/qulight hook copilot --event postToolUse"
    );
    assert_eq!(
        entry["powershell"],
        "& '/opt/qulight/bin/qulight' hook copilot --event postToolUse"
    );
    assert_eq!(entry["timeoutSec"], 10);

    install(&home, &project, &["install", "opencode"]);
    let plugin = fs::read_to_string(home.join(".config/opencode/plugins/qulight.ts")).unwrap();
    assert!(plugin.contains("const QULIGHT = \"/opt/qulight/bin/qulight\""));
    assert!(!plugin.contains("__QULIGHT_BIN__"));
    fs::remove_dir_all(&home).unwrap();
}
