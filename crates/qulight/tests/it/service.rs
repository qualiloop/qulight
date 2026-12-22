//! `qulight service run` as a process, in temporary folders and on free ports. Nothing here
//! installs, removes or asks for the real login entry.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::common::ChildGuard;

const TRACE: &str = "5b8efff798038103d269b633813fc60c";

/// A user with nothing but temporary folders.
struct User(tempfile::TempDir);

impl User {
    fn qulight(&self, args: &[&str]) -> Command {
        let dir = self.0.path();
        let mut c = Command::new(env!("CARGO_BIN_EXE_qulight"));
        for (name, _) in std::env::vars().filter(|(n, _)| n.starts_with("QULIGHT_")) {
            c.env_remove(name);
        }
        c.args(args)
            .env("HOME", dir)
            .env("USERPROFILE", dir)
            .env("LOCALAPPDATA", dir.join("local"))
            .env("XDG_DATA_HOME", dir.join("local"))
            .env("APPDATA", dir.join("config"))
            .env("XDG_CONFIG_HOME", dir.join("config"))
            .env("QULIGHT_GRPC_LISTEN", "off")
            .env("QULIGHT_EXIT_ON_STDIN_EOF", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        c
    }

    fn service_folder(&self) -> PathBuf {
        if cfg!(target_os = "macos") {
            self.0.path().join("Library/Application Support/qulight")
        } else {
            self.0.path().join("local").join("qulight")
        }
    }

    /// Starts the service on a free port and waits until it has written its address.
    fn start_service(&self) -> (ChildGuard, SocketAddr) {
        let file = self.service_folder().join("service.addr");
        let _ = std::fs::remove_file(&file);
        let child = ChildGuard::spawn(
            self.qulight(&["service", "run"])
                .env("QULIGHT_HTTP_LISTEN", "127.0.0.1:0"),
        );
        let addr = wait_for("the service's address", || {
            let text = std::fs::read_to_string(&file).ok()?;
            text.lines().nth(1)?.parse().ok()
        });
        (child, addr)
    }

    fn service_lock_is_held(&self) -> bool {
        let lock = std::fs::File::open(self.service_folder().join("service.lock")).unwrap();
        lock.try_lock_shared().is_err()
    }
}

fn wait_for<T>(what: &str, mut get: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        if let Some(v) = get() {
            return v;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("no {what} after 30 s");
}

fn request(addr: SocketAddr, method: &str, path: &str, body: &str) -> Option<String> {
    let mut s = TcpStream::connect(addr).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(10))).ok()?;
    write!(
        s,
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .ok()?;
    let mut reply = String::new();
    s.read_to_string(&mut reply).ok()?;
    Some(reply)
}

fn wait_for_the_trace(addr: SocketAddr) {
    wait_for("trace from the other server", || {
        request(addr, "GET", &format!("/api/v1/traces/{TRACE}"), "")
            .filter(|r| r.starts_with("HTTP/1.1 200") && r.contains("eee19b7ec3c1b174"))
    });
}

fn stop(mut child: ChildGuard) {
    child.kill().unwrap();
    child.wait().unwrap();
}

/// Records one trace with `qulight serve` started in `project`, as a new user would.
fn serve_and_record(user: &User, project: &Path) {
    std::fs::create_dir_all(project).unwrap();
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let server = ChildGuard::spawn(
        user.qulight(&["serve"])
            .current_dir(project)
            .env("QULIGHT_HTTP_LISTEN", port.to_string()),
    );
    let body = format!(
        r#"{{"resourceSpans":[{{"scopeSpans":[{{"spans":[{{"traceId":"{TRACE}","spanId":"eee19b7ec3c1b174","name":"chat","startTimeUnixNano":"1796342400000000000","endTimeUnixNano":"1796342401000000000","attributes":[{{"key":"gen_ai.request.model","value":{{"stringValue":"gpt-4o"}}}}]}}]}}]}}]}}"#
    );
    wait_for("answer to the trace", || {
        request(port, "POST", "/v1/traces", &body).filter(|r| r.starts_with("HTTP/1.1 200"))
    });
    stop(server);
}

/// Both ways `qulight service install` names to keep the data of a `qulight serve`.
#[test]
fn the_service_can_take_over_the_data_of_serve() {
    let user = User(tempfile::tempdir().unwrap());
    let project = user.0.path().join("project");
    serve_and_record(&user, &project);
    let data = project.join("data");
    assert!(data.join("catalog.db").exists());

    // data_dir in qulight.toml, with the folder left where it is.
    let toml = user
        .0
        .path()
        .join("config")
        .join("qulight")
        .join("qulight.toml");
    std::fs::create_dir_all(toml.parent().unwrap()).unwrap();
    std::fs::write(&toml, format!("data_dir = '{}'\n", data.display())).unwrap();
    let (service, addr) = user.start_service();
    wait_for_the_trace(addr);
    assert!(!user.service_folder().join("data").exists());
    stop(service);

    // The folder moved to where the service keeps its data by default.
    std::fs::remove_file(&toml).unwrap();
    std::fs::rename(&data, user.service_folder().join("data")).unwrap();
    let (service, addr) = user.start_service();
    wait_for_the_trace(addr);
    stop(service);
}

#[test]
fn the_service_is_known_by_a_lock_that_serve_does_not_take() {
    let user = User(tempfile::tempdir().unwrap());
    let (service, addr) = user.start_service();
    assert!(user.service_lock_is_held());

    // `qulight serve` on the same address fails and leaves the service's files alone.
    let mut serve = ChildGuard::spawn(
        user.qulight(&["serve"])
            .current_dir(user.0.path())
            .env("QULIGHT_HTTP_LISTEN", addr.to_string()),
    );
    assert!(!serve.wait_within(Duration::from_secs(30)).success());
    assert!(user.service_lock_is_held());

    // A hard kill frees the lock.
    stop(service);
    assert!(!user.service_lock_is_held());

    // A service that cannot have its address never says that it runs.
    let file = user.service_folder().join("service.addr");
    std::fs::remove_file(&file).unwrap();
    let other = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut late = ChildGuard::spawn(user.qulight(&["service", "run"]).env(
        "QULIGHT_HTTP_LISTEN",
        other.local_addr().unwrap().to_string(),
    ));
    assert!(!late.wait_within(Duration::from_secs(30)).success());
    assert!(!file.exists());
    assert!(!user.service_lock_is_held());
}
