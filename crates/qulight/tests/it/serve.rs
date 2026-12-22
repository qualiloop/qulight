//! `qulight serve` as a process: hard kill during ingest, torn tail, restart.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    reason = "test code fails loudly"
)]

use std::collections::HashSet;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::common;

use common::{ChildGuard, RunGuarded};
use qulight_wal::record::{Encoding, RecordHeader, Signal};
use qulight_wal::{Position, WalReader};

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// Starts the server owned by a guard. Standard input is a pipe the test holds, and the
/// server stops when it closes, so even a killed test run does not leave the server behind.
fn spawn_server(data: &Path, port: u16) -> ChildGuard {
    ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_qulight"))
            .env("QULIGHT_EXIT_ON_STDIN_EOF", "1")
            .stdin(Stdio::piped())
            .args(["serve", "--data-dir"])
            .arg(data)
            .args([
                "--http-listen",
                &format!("127.0.0.1:{port}"),
                "--grpc-listen",
                "off",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::piped()),
    )
}

/// Sends one HTTP/1.1 request and returns the status code, or `None` if the connection
/// failed (for example because the server was killed).
fn request(port: u16, method: &str, path: &str, body: &[u8]) -> Option<u16> {
    let mut s = TcpStream::connect(("127.0.0.1", port)).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(10))).ok()?;
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    s.write_all(head.as_bytes()).ok()?;
    s.write_all(body).ok()?;
    let mut reply = String::new();
    s.read_to_string(&mut reply).ok()?;
    reply.get(9..12)?.parse().ok()
}

fn wait_ready(port: u16) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if request(port, "GET", "/health", b"") == Some(200) {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("server on port {port} did not become ready");
}

fn trace_json(name: &str) -> Vec<u8> {
    format!(
        r#"{{"resourceSpans":[{{"scopeSpans":[{{"spans":[{{"traceId":"5b8efff798038103d269b633813fc60c","spanId":"eee19b7ec3c1b174","name":"{name}","attributes":[{{"key":"gen_ai.input.messages","value":{{"stringValue":"{pad}"}}}}]}}]}}]}}]}}"#,
        pad = "m".repeat(2000)
    )
    .into_bytes()
}

#[test]
fn acknowledged_requests_survive_a_hard_kill_and_a_torn_tail() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    let port = free_port();
    let mut server = spawn_server(&data, port);
    wait_ready(port);

    // Eight writers post until the server dies; every 200 is recorded.
    let acked = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let writers: Vec<_> = (0..8)
        .map(|w| {
            let acked = Arc::clone(&acked);
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                let mut i = 0u32;
                while !stop.load(Ordering::Relaxed) {
                    let body = trace_json(&format!("writer {w} request {i}"));
                    if request(port, "POST", "/v1/traces", &body) == Some(200) {
                        acked.lock().unwrap().push(body);
                    }
                    i += 1;
                }
            })
        })
        .collect();
    // Let the writers run until enough requests are acknowledged (or a generous limit
    // passes, which the assert below reports), then kill the server mid-traffic.
    let deadline = Instant::now() + Duration::from_secs(60);
    while acked.lock().unwrap().len() <= 50 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    server.kill().expect("kill server");
    server.wait().unwrap();
    stop.store(true, Ordering::Relaxed);
    for w in writers {
        w.join().unwrap();
    }
    let acked = Arc::try_unwrap(acked).unwrap().into_inner().unwrap();
    assert!(
        acked.len() > 10,
        "only {} requests acknowledged",
        acked.len()
    );

    // Make the tail torn, as if the kill had hit in the middle of a write.
    let wal = data.join("wal");
    let mut segments: Vec<_> = std::fs::read_dir(&wal)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "wal"))
        .collect();
    segments.sort();
    let last = segments.last().unwrap();
    let mut f = std::fs::OpenOptions::new().append(true).open(last).unwrap();
    f.write_all(&[0xff, 0x01, 0x00, 0x00, 0x12, 0x34]).unwrap();
    drop(f);

    // Restart: recovery cuts the tail, the server takes new data.
    let port = free_port();
    let mut server = spawn_server(&data, port);
    wait_ready(port);
    let after = trace_json("after restart");
    assert_eq!(request(port, "POST", "/v1/traces", &after), Some(200));
    let stderr = server.kill_and_stderr();
    // The kill can itself leave a half-written frame, so the cut is the 6 bytes added
    // above plus whatever the kill tore: at least 6.
    let cut: usize = stderr
        .split("cut ")
        .nth(1)
        .and_then(|rest| rest.split(" damaged bytes").next())
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| panic!("recovery not reported: {stderr}"));
    assert!(cut >= 6, "recovery cut only {cut} bytes: {stderr}");

    // Every acknowledged request is in the log, intact.
    let mut stored = HashSet::new();
    for entry in WalReader::new(&wal, u32::MAX)
        .iter_from(Position::START)
        .unwrap()
    {
        let entry = entry.expect("log reads cleanly after recovery");
        let (header, body) = RecordHeader::decode(&entry.payload).unwrap();
        assert_eq!(header.signal, Signal::Traces);
        assert_eq!(header.encoding, Encoding::Json);
        stored.insert(body.to_vec());
    }
    for body in &acked {
        assert!(stored.contains(body), "an acknowledged request is missing");
    }
    assert!(stored.contains(&after));
}

#[test]
fn server_exits_when_standard_input_closes() {
    let tmp = tempfile::tempdir().unwrap();
    let port = free_port();
    let mut server = spawn_server(&tmp.path().join("data"), port);
    wait_ready(port);
    // What happens when the parent test process dies: the pipe is closed.
    drop(server.stdin.take());
    let status = server.wait_within(Duration::from_secs(20));
    assert!(status.success(), "server stopped with {status}");
}

#[test]
fn guard_kills_the_server_on_panic_and_on_timeout() {
    let tmp = tempfile::tempdir().unwrap();
    let port = free_port();
    let server = spawn_server(&tmp.path().join("data"), port);
    wait_ready(port);
    let pid = server.id();
    // A panic while the guard is alive (what a failed assert does).
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        let mut server = server;
        // A wait that times out also panics.
        server.wait_within(Duration::from_millis(200));
    }));
    assert!(result.is_err(), "the wait should have timed out");
    // The guard has dropped: the process is gone and the port is closed.
    assert!(
        TcpStream::connect(("127.0.0.1", port)).is_err(),
        "server {pid} still accepts connections"
    );
}

#[test]
fn health_command_follows_the_server() {
    let tmp = tempfile::tempdir().unwrap();
    let port = free_port();
    let url = format!("http://127.0.0.1:{port}");
    let health = || {
        Command::new(env!("CARGO_BIN_EXE_qulight"))
            .args(["health", "--url", &url])
            .run_guarded()
    };
    assert_eq!(health().status.code(), Some(1), "nothing is listening yet");

    let mut server = spawn_server(&tmp.path().join("data"), port);
    wait_ready(port);
    // A healthy server is reported at once, not after the command's own 2 second limit. A
    // busy machine can slow one run down, so one quick run out of ten is enough.
    let quick = (0..10).any(|_| {
        let started = Instant::now();
        assert_eq!(health().status.code(), Some(0));
        started.elapsed() < Duration::from_secs(1)
    });
    assert!(quick, "ten health checks in a row took a second or more");

    server.kill().unwrap();
    server.wait().unwrap();
    assert_eq!(health().status.code(), Some(1), "server is gone");
}
