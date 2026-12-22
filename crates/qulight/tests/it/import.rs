//! End-to-end checks for `qulight import`: the built binary, a fake OTLP/HTTP server on
//! localhost, and copies of the synthetic fixtures in temp folders. Every run points HOME,
//! the agents' folder variables and the Qulight data folder at temp folders, so no real
//! agent folder is read and no real Qulight state is touched.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    clippy::too_many_lines,
    clippy::assert_is_empty,
    reason = "test code fails loudly; scenarios read top to bottom"
)]

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::common;

use common::{ChildGuard, RunGuarded};
use serde_json::Value;

const FIXTURES: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../qulight-import/tests/fixtures"
);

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
                let sink = Arc::clone(&sink);
                std::thread::spawn(move || serve(stream, &sink));
            }
        });
        Self { endpoint, received }
    }

    /// Takes what arrived so far.
    fn take(&self) -> Vec<Received> {
        std::mem::take(&mut *self.received.lock().unwrap())
    }
}

/// Reads one request, records it, then answers 200 (so a request is recorded before the
/// client sees the answer).
fn serve(stream: TcpStream, sink: &Mutex<Vec<Received>>) -> Option<()> {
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
    sink.lock().ok()?.push(Received {
        path,
        auth,
        body: serde_json::from_slice(&body).ok()?,
    });
    let mut stream = stream;
    stream
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
        .ok()
}

/// A server that reads each request in full and answers it with a redirect.
fn start_redirecting_server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || {
                let mut writer = stream.try_clone().ok()?;
                let mut reader = BufReader::new(stream.try_clone().ok()?);
                let mut line = String::new();
                let mut length = 0;
                while reader.read_line(&mut line).ok()? > 2 {
                    if let Some((name, value)) = line.split_once(':')
                        && name.eq_ignore_ascii_case("content-length")
                    {
                        length = value.trim().parse().ok()?;
                    }
                    line.clear();
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).ok()?;
                writer
                    .write_all(
                        b"HTTP/1.1 301 Moved Permanently
Location: http://127.0.0.1:9/v1/traces
Content-Length: 0
Connection: close

",
                    )
                    .ok()
            });
        }
    });
    endpoint
}

fn temp(name: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("qulight-import-e2e-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap().flatten() {
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), &target).unwrap();
            // A copy may keep the old modification time; the agent "just wrote" these.
            fs::File::options()
                .write(true)
                .open(&target)
                .unwrap()
                .set_modified(std::time::SystemTime::now())
                .unwrap();
        }
    }
}

/// `qulight import <args>` with every folder the command could read from or write to
/// pointing inside `dir`.
fn import(dir: &Path, endpoint: &str, args: &[&str]) -> Output {
    let home = dir.join("home");
    fs::create_dir_all(&home).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_qulight"));
    for var in [
        "QULIGHT_API_KEY",
        "QULIGHT_HOOK_CAPTURE_CONTENT",
        "QULIGHT_HOOK_MAX_CONTENT_BYTES",
        "QULIGHT_HOOK_DISABLED",
        "CLAUDE_CONFIG_DIR",
        "CODEX_HOME",
        "AIDER_ANALYTICS_LOG",
        "XDG_CONFIG_HOME",
        "XDG_STATE_HOME",
    ] {
        cmd.env_remove(var);
    }
    cmd.arg("import")
        .args(args)
        .current_dir(dir)
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("APPDATA", home.join("AppData").join("Roaming"))
        .env("LOCALAPPDATA", home.join("AppData").join("Local"))
        .env("QULIGHT_HOOK_DIR", dir.join("state"))
        .env("QULIGHT_HOOK_CONFIG", dir.join("no-config.toml"))
        .env("QULIGHT_ENDPOINT", endpoint)
        .env("QULIGHT_API_KEY", "test-key")
        .run_guarded()
}

fn text(o: &Output) -> (String, String) {
    (
        String::from_utf8_lossy(&o.stdout).into_owned(),
        String::from_utf8_lossy(&o.stderr).into_owned(),
    )
}

fn spans(received: &[Received]) -> Vec<Value> {
    received
        .iter()
        .filter(|r| r.path == "/v1/traces")
        .flat_map(|r| {
            r.body["resourceSpans"]
                .as_array()
                .cloned()
                .unwrap_or_default()
        })
        .flat_map(|rs| rs["scopeSpans"].as_array().cloned().unwrap_or_default())
        .flat_map(|ss| ss["spans"].as_array().cloned().unwrap_or_default())
        .collect()
}

fn names(spans: &[Value]) -> Vec<String> {
    let mut n: Vec<String> = spans
        .iter()
        .map(|s| s["name"].as_str().unwrap_or_default().to_owned())
        .collect();
    n.sort();
    n
}

const ROLLOUT: &str =
    "sessions/2026/12/04/rollout-2026-12-04T12-00-00-5973b6c0-94b8-487b-a530-2aeb6098ae0e.jsonl";

#[test]
fn codex_import_is_idempotent_and_picks_up_new_lines() {
    let server = Server::start();
    let dir = temp("codex");
    let codex_home = dir.join("home").join(".codex");
    copy_tree(&Path::new(FIXTURES).join("codex"), &codex_home);

    // No PATH: the default folder under the (temp) home.
    let out = import(&dir, &server.endpoint, &["codex"]);
    let (stdout, stderr) = text(&out);
    assert_eq!(out.status.code(), Some(0), "{stdout}{stderr}");
    assert!(stdout.contains("Sent 4 spans"), "{stdout}");
    assert!(stdout.contains("3 items look unfinished"), "{stdout}");
    assert!(
        stdout.contains("2 lines or records had an unknown shape"),
        "{stdout}"
    );
    let got = server.take();
    assert!(
        got.iter()
            .all(|r| r.auth.as_deref() == Some("Bearer test-key"))
    );
    let first = spans(&got);
    assert_eq!(
        names(&first),
        vec![
            "chat gpt-5-codex",
            "chat gpt-5-codex",
            "execute_tool shell",
            "invoke_agent codex"
        ]
    );
    let resource = &got[0].body["resourceSpans"][0]["resource"]["attributes"];
    assert!(resource.to_string().contains("\"codex\""));
    assert!(resource.to_string().contains("qulight.import.best_effort"));

    // Again: nothing new, nothing sent.
    let out = import(&dir, &server.endpoint, &["codex"]);
    let (stdout, _) = text(&out);
    assert_eq!(out.status.code(), Some(0));
    assert!(stdout.contains("Sent 0 spans"), "{stdout}");
    assert!(stdout.contains("4 items were already imported"), "{stdout}");
    assert!(server.take().is_empty());

    // The agent finishes the second turn: only its spans go.
    let rollout = codex_home.join(ROLLOUT);
    let mut f = fs::OpenOptions::new().append(true).open(&rollout).unwrap();
    f.write_all(concat!(
        r#"{"timestamp":"2026-12-04T12:01:04.000Z","type":"response_item","payload":{"type":"function_call_output","call_id":"call_2","output":"no problems"}}"#, "\n",
        r#"{"timestamp":"2026-12-04T12:01:04.000Z","type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":900,"cached_input_tokens":0,"output_tokens":10}}}}"#, "\n",
        r#"{"timestamp":"2026-12-04T12:01:05.000Z","type":"event_msg","payload":{"type":"task_complete","last_agent_message":"Lint is clean."}}"#, "\n",
    ).as_bytes()).unwrap();
    drop(f);
    let out = import(
        &dir,
        &server.endpoint,
        &["codex", rollout.to_str().unwrap()],
    );
    let (stdout, stderr) = text(&out);
    assert_eq!(out.status.code(), Some(0), "{stdout}{stderr}");
    let new = spans(&server.take());
    assert_eq!(
        names(&new),
        vec![
            "chat gpt-5-codex",
            "execute_tool shell",
            "invoke_agent codex"
        ],
        "{stdout}"
    );
    let ids = |v: &[Value]| v.iter().map(|s| s["spanId"].clone()).collect::<Vec<_>>();
    assert!(ids(&new).iter().all(|id| !ids(&first).contains(id)));

    // A dry run sends nothing.
    let out = import(&dir, &server.endpoint, &["codex", "--dry-run", "--all"]);
    assert_eq!(out.status.code(), Some(0));
    assert!(
        text(&out).0.contains("Would send 0 spans"),
        "{}",
        text(&out).0
    );
    assert!(server.take().is_empty());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn unreachable_server_loses_nothing() {
    let server = Server::start();
    let dir = temp("down");
    let claude = dir.join("claude");
    copy_tree(&Path::new(FIXTURES).join("claude-code"), &claude);
    let projects = claude.join("projects");
    let projects = projects.to_str().unwrap();

    // Port 9 (discard): nothing listens there on test machines.
    let out = import(
        &dir,
        "http://127.0.0.1:9",
        &["claude-code", projects, "--all"],
    );
    let (stdout, stderr) = text(&out);
    assert_eq!(out.status.code(), Some(1), "{stdout}{stderr}");
    assert!(stderr.contains("cannot be reached"), "{stderr}");

    let out = import(&dir, &server.endpoint, &["claude-code", projects, "--all"]);
    let (stdout, stderr) = text(&out);
    assert_eq!(out.status.code(), Some(0), "{stdout}{stderr}");
    let all = spans(&server.take());
    assert_eq!(all.len(), 11, "{:?}", names(&all));
    assert!(names(&all).contains(&"invoke_agent Explore".to_owned()));

    let out = import(&dir, &server.endpoint, &["claude-code", projects, "--all"]);
    assert_eq!(out.status.code(), Some(0));
    assert!(server.take().is_empty(), "second run sends nothing");
    let _ = fs::remove_dir_all(&dir);
}

/// A redirect must never count as delivered: the ledger stays empty, and a later run
/// against a working server sends everything.
#[test]
fn redirect_never_marks_units_as_sent() {
    let server = Server::start();
    let redirect = start_redirecting_server();
    let dir = temp("redirect");
    let claude = dir.join("claude");
    copy_tree(&Path::new(FIXTURES).join("claude-code"), &claude);
    let projects = claude.join("projects");
    let projects = projects.to_str().unwrap();

    let out = import(&dir, &redirect, &["claude-code", projects, "--all"]);
    let (stdout, stderr) = text(&out);
    assert_eq!(out.status.code(), Some(1), "{stdout}{stderr}");
    assert!(stderr.contains("301 redirect"), "{stderr}");
    let ledger = fs::read_to_string(dir.join("state").join("import").join("claude-code.ledger"))
        .unwrap_or_default();
    assert!(
        ledger.lines().all(|l| l.starts_with("base ")),
        "nothing recorded as sent: {ledger}"
    );

    let out = import(&dir, &server.endpoint, &["claude-code", projects, "--all"]);
    let (stdout, stderr) = text(&out);
    assert_eq!(out.status.code(), Some(0), "{stdout}{stderr}");
    assert_eq!(spans(&server.take()).len(), 11);
    let _ = fs::remove_dir_all(&dir);
}

/// The key can come from stdin; a key on the command line works but gets a warning.
#[test]
fn api_key_from_stdin_and_warning_for_the_flag() {
    use std::process::Stdio;
    let server = Server::start();
    let dir = temp("stdin-key");
    let codex = dir.join("codex");
    copy_tree(&Path::new(FIXTURES).join("codex"), &codex);
    let sessions = codex.join("sessions");
    let sessions = sessions.to_str().unwrap();

    let home = dir.join("home");
    fs::create_dir_all(&home).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_qulight"));
    cmd.args(["import", "codex", sessions, "--all", "--api-key-stdin"])
        .current_dir(&dir)
        .env_remove("QULIGHT_API_KEY")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_STATE_HOME")
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("APPDATA", home.join("AppData").join("Roaming"))
        .env("LOCALAPPDATA", home.join("AppData").join("Local"))
        .env("QULIGHT_HOOK_DIR", dir.join("state"))
        .env("QULIGHT_HOOK_CONFIG", dir.join("no-config.toml"))
        .env("QULIGHT_ENDPOINT", &server.endpoint)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = ChildGuard::spawn(&mut cmd);
    child
        .stdin
        .take()
        .unwrap()
        .write_all(
            b"ql_from_stdin
",
        )
        .unwrap();
    let out = child.output_within(common::CHILD_TIMEOUT);
    let (stdout, stderr) = text(&out);
    assert_eq!(out.status.code(), Some(0), "{stdout}{stderr}");
    assert!(!stderr.contains("warning"), "{stderr}");
    let received = server.take();
    assert!(!received.is_empty());
    assert!(
        received
            .iter()
            .all(|r| r.auth.as_deref() == Some("Bearer ql_from_stdin"))
    );

    // The flag still works (nothing new to send), with a warning.
    let out = import(
        &dir,
        &server.endpoint,
        &["codex", sessions, "--all", "--api-key", "k"],
    );
    let (stdout, stderr) = text(&out);
    assert_eq!(out.status.code(), Some(0), "{stdout}{stderr}");
    assert!(stderr.contains("warning: --api-key"), "{stderr}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn hook_payloads_send_spans_and_logs() {
    let server = Server::start();
    let dir = temp("hook");
    let saved = dir.join("saved");
    fs::create_dir_all(&saved).unwrap();
    let hook_fixtures =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../qulight-hook/tests/fixtures");
    fs::copy(
        hook_fixtures.join("gemini.jsonl"),
        saved.join("gemini.jsonl"),
    )
    .unwrap();
    let out = import(
        &dir,
        &server.endpoint,
        &["hook", saved.to_str().unwrap(), "--no-content"],
    );
    let (stdout, stderr) = text(&out);
    assert_eq!(out.status.code(), Some(0), "{stdout}{stderr}");
    let got = server.take();
    let logs: usize = got
        .iter()
        .filter(|r| r.path == "/v1/logs")
        .map(|r| {
            r.body["resourceLogs"][0]["scopeLogs"][0]["logRecords"]
                .as_array()
                .map_or(0, Vec::len)
        })
        .sum();
    let lines = fs::read_to_string(saved.join("gemini.jsonl"))
        .unwrap()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .count();
    assert_eq!(logs, lines, "one log record per payload");
    assert!(!spans(&got).is_empty());
    assert!(
        !got.iter()
            .any(|r| r.body.to_string().contains("gen_ai.input.messages")),
        "--no-content"
    );

    let out = import(&dir, &server.endpoint, &["hook", saved.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(0));
    assert!(server.take().is_empty());
    let _ = fs::remove_dir_all(&dir);
}

/// The real `qulight serve` accepts everything the importers send.
#[test]
fn real_server_accepts_imports() {
    let dir = temp("serve");
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    // Owned by a guard, and it stops when its standard input closes, so the server
    // never outlives the test.
    let server = ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_qulight"))
            .env("QULIGHT_EXIT_ON_STDIN_EOF", "1")
            .stdin(std::process::Stdio::piped())
            .args(["serve", "--data-dir"])
            .arg(dir.join("data"))
            .args([
                "--http-listen",
                &format!("127.0.0.1:{port}"),
                "--grpc-listen",
                "off",
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null()),
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(std::time::Instant::now() < deadline, "server did not start");
        std::thread::sleep(Duration::from_millis(20));
    }
    let endpoint = format!("http://127.0.0.1:{port}");
    let hook_fixtures =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../qulight-hook/tests/fixtures");
    let runs: Vec<(String, Vec<String>)> = vec![
        (
            "claude-code".into(),
            vec![format!("{FIXTURES}/claude-code/projects")],
        ),
        ("codex".into(), vec![format!("{FIXTURES}/codex")]),
        ("cline".into(), vec![format!("{FIXTURES}/cline")]),
        ("roo".into(), vec![format!("{FIXTURES}/cline")]),
        ("aider".into(), vec![format!("{FIXTURES}/aider")]),
        ("hook".into(), vec![hook_fixtures.display().to_string()]),
    ];
    for (source, paths) in runs {
        let mut args: Vec<&str> = vec![source.as_str()];
        args.extend(paths.iter().map(String::as_str));
        args.push("--all");
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_qulight"));
        let home = dir.join("home");
        let out = cmd
            .arg("import")
            .args(&args)
            .env_remove("QULIGHT_API_KEY")
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("QULIGHT_HOOK_DIR", dir.join("state"))
            .env("QULIGHT_HOOK_CONFIG", dir.join("no-config.toml"))
            .env("QULIGHT_ENDPOINT", &endpoint)
            .run_guarded();
        let (stdout, stderr) = text(&out);
        assert_eq!(out.status.code(), Some(0), "{source}: {stdout}{stderr}");
        assert!(stderr.is_empty(), "{source}: {stderr}");
        assert!(!stdout.contains("Sent 0 spans"), "{source}: {stdout}");
    }
    drop(server);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn command_line_errors() {
    let dir = temp("usage");
    let endpoint = "http://127.0.0.1:9";
    let out = import(&dir, endpoint, &[]);
    assert_eq!(out.status.code(), Some(2));
    assert!(text(&out).0.contains("Usage:"));
    let out = import(&dir, endpoint, &["--help"]);
    assert_eq!(out.status.code(), Some(0));
    let out = import(&dir, endpoint, &["nope"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(text(&out).1.contains("unknown source 'nope'"));
    let out = import(&dir, endpoint, &["hook"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(text(&out).1.contains("needs a PATH"));
    // Nothing at the default place: a plain message, success.
    let out = import(&dir, endpoint, &["cline"]);
    assert_eq!(out.status.code(), Some(0), "{:?}", text(&out));
    assert!(text(&out).0.contains("Nothing to import"));
    let out = import(&dir, endpoint, &["aider", "missing-file.jsonl"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(text(&out).1.contains("not found"));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn top_level_help_lists_import() {
    let out = Command::new(env!("CARGO_BIN_EXE_qulight"))
        .arg("--help")
        .run_guarded();
    assert!(String::from_utf8_lossy(&out.stdout).contains("import"));
    let out = Command::new(env!("CARGO_BIN_EXE_qulight"))
        .args(["import", "--help"])
        .run_guarded();
    assert_eq!(out.status.code(), Some(0));
}
