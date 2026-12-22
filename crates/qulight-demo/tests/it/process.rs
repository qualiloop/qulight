//! `qulight-demo` as a process: prints where to look, fills the API, seals past days in
//! the background and logs it, and stops cleanly, also while it is still making data.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    reason = "test code fails loudly"
)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::ops::{Deref, DerefMut};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// Owns the child process; kills and waits for it on drop (also when a test fails).
struct ChildGuard(Child);

impl ChildGuard {
    fn spawn(cmd: &mut Command) -> Self {
        Self(cmd.spawn().expect("start qulight-demo"))
    }

    fn wait_within(&mut self, timeout: Duration) -> ExitStatus {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.0.try_wait().expect("poll the child") {
                return status;
            }
            assert!(Instant::now() < deadline, "still running after {timeout:?}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Deref for ChildGuard {
    type Target = Child;
    fn deref(&self) -> &Child {
        &self.0
    }
}

impl DerefMut for ChildGuard {
    fn deref_mut(&mut self) -> &mut Child {
        &mut self.0
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn get(port: u16, path: &str) -> String {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    write!(
        s,
        "GET {path} HTTP/1.1\r\nHost: localhost\r\nAccept-Encoding: identity\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut reply = String::new();
    s.read_to_string(&mut reply).unwrap();
    assert!(reply.starts_with("HTTP/1.1 200"), "{path}: {reply}");
    reply
}

/// Sends each line of `r` to `tx`.
fn lines<R: Read + Send + 'static>(r: R, tx: mpsc::Sender<String>) {
    std::thread::spawn(move || {
        for line in BufReader::new(r).lines() {
            let Ok(line) = line else { return };
            if tx.send(line).is_err() {
                return;
            }
        }
    });
}

fn wait_for(rx: &mpsc::Receiver<String>, needle: &str, seen: &mut Vec<String>) {
    loop {
        match rx.recv_timeout(Duration::from_secs(180)) {
            Ok(line) => {
                let hit = line.contains(needle);
                seen.push(line);
                if hit {
                    return;
                }
            }
            Err(e) => panic!("no '{needle}' ({e}); output so far:\n{}", seen.join("\n")),
        }
    }
}

#[test]
fn demo_runs_seals_and_stops() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("demo");
    let port = free_port();
    let mut child = ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_qulight-demo"))
            .env("QULIGHT_EXIT_ON_STDIN_EOF", "1")
            .args(["--spans", "1500", "--days", "2", "--data-dir"])
            .arg(&dir)
            .args(["--listen", &format!("127.0.0.1:{port}")])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped()),
    );
    let (tx, rx) = mpsc::channel();
    lines(child.stdout.take().unwrap(), tx.clone());
    lines(child.stderr.take().unwrap(), tx);
    let mut seen = Vec::new();
    wait_for(&rx, "is ready", &mut seen);
    wait_for(&rx, "Stop:", &mut seen);
    let text = seen.join("\n");
    assert!(
        text.contains(&format!("http://127.0.0.1:{port}/")),
        "{text}"
    );
    assert!(text.contains(&dir.display().to_string()), "{text}");
    assert!(get(port, "/api/v1/sessions").contains("\"session_id\""));

    // Sealing runs after the ready line and is logged (from the main thread: a log line
    // from another thread would wait forever on the standard error lock).
    wait_for(&rx, "sealed", &mut seen);
    assert!(get(port, "/api/v1/traces").contains("\"trace_id\""));

    // Closing standard input stops it.
    drop(child.stdin.take());
    let status = child.wait_within(Duration::from_secs(60));
    assert!(status.success());
    assert!(dir.join("QULIGHT-DEMO.txt").is_file());
}

#[test]
fn stop_while_making_data_shuts_the_server_down() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("demo");
    let mut child = ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_qulight-demo"))
            .env("QULIGHT_EXIT_ON_STDIN_EOF", "1")
            .args([
                "--spans",
                "2000000",
                "--listen",
                "127.0.0.1:0",
                "--data-dir",
            ])
            .arg(&dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped()),
    );
    let (tx, rx) = mpsc::channel();
    lines(child.stdout.take().unwrap(), tx.clone());
    lines(child.stderr.take().unwrap(), tx);
    let mut seen = Vec::new();
    wait_for(&rx, "Making about", &mut seen);
    std::thread::sleep(Duration::from_millis(500));
    // Closing standard input stops it the same way Ctrl-C does.
    drop(child.stdin.take());
    let status = child.wait_within(Duration::from_secs(60));
    assert!(status.success());
    wait_for(&rx, "Stopped.", &mut seen);
    let text = seen.join(
        "
",
    );
    assert!(!text.contains("is ready"), "{text}");
    // A clean shutdown releases the write-ahead log, so a new server can open the folder.
    assert!(dir.join("QULIGHT-DEMO.txt").is_file());
    assert!(dir.join("wal").is_dir());
}
