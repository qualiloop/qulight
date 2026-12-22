//! A fake Qulight server on a free port, for tests of the read commands, `init` and the
//! MCP server. It answers from a closure and records every request.

#![allow(
    dead_code,
    unreachable_pub,
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    reason = "test code fails loudly; each test file uses a different part"
)]

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

/// One request the fake server got.
#[derive(Debug, Clone)]
pub struct Seen {
    pub method: String,
    pub target: String,
    pub authorization: Option<String>,
    pub body: Vec<u8>,
}

/// An answer: status, content type, body.
pub type Answer = (u16, &'static str, Vec<u8>);

type Handler = dyn Fn(&Seen) -> Answer + Send + Sync;

pub struct Fake {
    pub url: String,
    pub seen: Arc<Mutex<Vec<Seen>>>,
}

impl Fake {
    pub fn start(handler: impl Fn(&Seen) -> Answer + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let handler: Arc<Handler> = Arc::new(handler);
        let log = Arc::clone(&seen);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { return };
                let handler = Arc::clone(&handler);
                let log = Arc::clone(&log);
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut line = String::new();
                    if reader.read_line(&mut line).is_err() || line.is_empty() {
                        return;
                    }
                    let mut parts = line.split_whitespace();
                    let method = parts.next().unwrap_or_default().to_owned();
                    let target = parts.next().unwrap_or_default().to_owned();
                    let mut headers = HashMap::new();
                    loop {
                        let mut h = String::new();
                        reader.read_line(&mut h).unwrap();
                        let h = h.trim_end();
                        if h.is_empty() {
                            break;
                        }
                        if let Some((k, v)) = h.split_once(':') {
                            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
                        }
                    }
                    let len: usize = headers
                        .get("content-length")
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(0);
                    let mut body = vec![0; len];
                    reader.read_exact(&mut body).unwrap();
                    let req = Seen {
                        method,
                        target,
                        authorization: headers.get("authorization").cloned(),
                        body,
                    };
                    let (status, ctype, body) = handler(&req);
                    log.lock().unwrap().push(req);
                    let mut s = stream;
                    let _ = write!(
                        s,
                        "HTTP/1.1 {status} X\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = s.write_all(&body);
                });
            }
        });
        Self { url, seen }
    }

    pub fn targets(&self) -> Vec<String> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .map(|s| s.target.clone())
            .collect()
    }
}

/// A JSON answer.
pub fn json(status: u16, value: &serde_json::Value) -> Answer {
    (status, "application/json", value.to_string().into_bytes())
}

/// An environment with only these variables, and the hook's own files in `dir` (so the
/// user's hook.toml is never read).
pub struct Env {
    vars: HashMap<String, String>,
}

impl Env {
    pub fn new(dir: &std::path::Path, endpoint: &str) -> Self {
        let mut vars = HashMap::new();
        vars.insert("QULIGHT_ENDPOINT".to_owned(), endpoint.to_owned());
        vars.insert(
            "QULIGHT_HOOK_DIR".to_owned(),
            dir.join("hook").display().to_string(),
        );
        vars.insert(
            "QULIGHT_HOOK_CONFIG".to_owned(),
            dir.join("no-hook.toml").display().to_string(),
        );
        vars.insert(
            "QULIGHT_CONFIG".to_owned(),
            dir.join("qulight.toml").display().to_string(),
        );
        vars.insert(
            "QULIGHT_DATA_DIR".to_owned(),
            dir.join("data").display().to_string(),
        );
        Self { vars }
    }

    pub fn set(mut self, k: &str, v: &str) -> Self {
        self.vars.insert(k.to_owned(), v.to_owned());
        self
    }

    pub fn get(&self, k: &str) -> Option<String> {
        self.vars.get(k).cloned()
    }
}

/// Runs `qulight <args>` through the library. Returns (code, stdout, stderr).
pub fn cli(env: &Env, args: &[&str]) -> (u8, String, String) {
    let args: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let get = |k: &str| env.get(k);
    let code = qulight_agent::cli::run(&args, &get, &mut std::io::empty(), &mut out, &mut err);
    (
        code,
        String::from_utf8(out).unwrap(),
        String::from_utf8(err).unwrap(),
    )
}
