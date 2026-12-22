//! Runs the code blocks marked `test` in the docs against a built `qulight` binary.
//!
//! Each page with tested blocks gets a fresh folder (its own home, config and state
//! folders), its `file=` blocks written there, and its other blocks joined in order into
//! one bash script, run with `set -euo pipefail`. Model calls go to [`crate::fake_model`].

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::site::Built;

/// Shell functions every script can use.
const PRELUDE: &str = r#"set -euo pipefail
exec 2>&1
PL_PIDS=()
# Waits until a server answers /health on the default port.
wait_health() {
  for _ in $(seq 1 200); do
    if curl -fsS http://127.0.0.1:4318/health >/dev/null 2>&1; then return 0; fi
    sleep 0.1
  done
  echo "server did not answer /health" >&2
  return 1
}
# Waits up to 20 s until GET $1 answers with a body that contains $2 (exporters send in
# the background, and on Windows some launchers return before their program ends).
wait_for() {
  for _ in $(seq 1 100); do
    if curl -fsS "$1" 2>/dev/null | grep -q -- "$2"; then return 0; fi
    sleep 0.2
  done
  echo "no '$2' in $1 after 20 s:" >&2
  curl -sS "$1" >&2 || true
  return 1
}
# Stops the servers this script started.
stop_servers() {
  if [ ${#PL_PIDS[@]} -gt 0 ]; then
    kill "${PL_PIDS[@]}" 2>/dev/null || true
    wait "${PL_PIDS[@]}" 2>/dev/null || true
    PL_PIDS=()
  fi
}
trap stop_servers EXIT
"#;

/// Variables cleared so the machine's own settings cannot change a test.
const CLEARED: &[&str] = &[
    "QULIGHT_CONFIG",
    "QULIGHT_DATA_DIR",
    "QULIGHT_HTTP_LISTEN",
    "QULIGHT_GRPC_LISTEN",
    "QULIGHT_AUTH",
    "QULIGHT_ENDPOINT",
    "QULIGHT_API_KEY",
    "QULIGHT_HOOK_DIR",
    "QULIGHT_HOOK_CONFIG",
    "QULIGHT_HOOK_DISABLED",
    "QULIGHT_HOOK_CAPTURE_CONTENT",
    "QULIGHT_ALLOW_INSECURE",
    "OTEL_EXPORTER_OTLP_ENDPOINT",
    "OTEL_EXPORTER_OTLP_HEADERS",
    "OTEL_SERVICE_NAME",
    "OPENAI_API_KEY",
    "OPENAI_BASE_URL",
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_BASE_URL",
    "ANTHROPIC_AUTH_TOKEN",
    "QULIGHT_TRACE_ENDPOINT",
    "QULIGHT_TRACE_HEADERS",
    "TRACELOOP_BASE_URL",
    "TRACELOOP_HEADERS",
    "CLAUDE_CONFIG_DIR",
    "CODEX_HOME",
    "XDG_CONFIG_HOME",
    "XDG_STATE_HOME",
    "XDG_DATA_HOME",
];

/// The script and files of one page.
#[derive(Debug, Clone)]
pub struct Plan {
    /// Page path.
    pub page: String,
    /// The bash script.
    pub script: String,
    /// Files to write first: name and content.
    pub files: Vec<(String, String)>,
    /// Programs it needs on the PATH.
    pub needs: BTreeSet<String>,
}

/// The test plan of every page that has tested blocks.
#[must_use]
pub fn plans(built: &[Built]) -> Vec<Plan> {
    let mut out = Vec::new();
    for b in built {
        let tested: Vec<_> = b.page.blocks.iter().filter(|x| x.test).collect();
        if tested.is_empty() {
            continue;
        }
        let mut plan = Plan {
            page: b.entry.path.to_owned(),
            script: PRELUDE.to_owned(),
            files: Vec::new(),
            needs: BTreeSet::new(),
        };
        for block in tested {
            plan.needs.extend(block.needs.iter().cloned());
            if let Some(name) = &block.file {
                plan.files.push((name.clone(), block.code.clone()));
            } else if block.background {
                plan.script.push_str(block.code.trim());
                plan.script.push_str(" &\nPL_PIDS+=($!)\nwait_health\n");
            } else {
                plan.script.push_str(&block.code);
                plan.script.push('\n');
            }
        }
        out.push(plan);
    }
    out
}

/// Result of one page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Every block ran and the checks held.
    Passed,
    /// Not run: a needed program is missing.
    Skipped(String),
    /// Failed, with the end of its output.
    Failed(String),
}

fn has_program(name: &str) -> bool {
    Command::new(name)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok()
}

/// Runs one plan in `work` (created, and removed unless `keep`).
///
/// # Errors
///
/// When the folder or files cannot be made or bash cannot start.
pub fn run(
    plan: &Plan,
    bin_dir: &Path,
    work: &Path,
    model_url: &str,
    keep: bool,
    limit: Duration,
) -> Result<(Outcome, Duration), String> {
    let missing: Vec<&String> = plan.needs.iter().filter(|n| !has_program(n)).collect();
    if !missing.is_empty() {
        let names: Vec<&str> = missing.iter().map(|s| s.as_str()).collect();
        return Ok((
            Outcome::Skipped(format!("needs {}", names.join(", "))),
            Duration::ZERO,
        ));
    }
    let _ = std::fs::remove_dir_all(work);
    let home = work.join("home");
    for dir in [&home, &home.join(".config"), &home.join(".local/state")] {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    for (name, content) in &plan.files {
        let path = work.join(name);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        }
        std::fs::write(&path, content).map_err(|e| format!("{}: {e}", path.display()))?;
    }
    std::fs::write(work.join("docs-test.sh"), &plan.script).map_err(|e| format!("script: {e}"))?;

    // Pages that use Python get their own virtual environment, so `pip install` in a
    // snippet never reaches the machine's Python.
    let venv = plan.needs.contains("python").then(|| work.join("venv"));
    if let Some(venv) = &venv {
        let status = Command::new("python")
            .arg("-m")
            .arg("venv")
            .arg(venv)
            .stdin(Stdio::null())
            .status()
            .map_err(|e| format!("python -m venv: {e}"))?;
        if !status.success() {
            return Err(format!("python -m venv failed: {status}"));
        }
    }
    let path_var = std::env::var_os("PATH").unwrap_or_default();
    let mut paths = vec![bin_dir.to_path_buf()];
    if let Some(venv) = &venv {
        paths.push(venv.join(if cfg!(windows) { "Scripts" } else { "bin" }));
    }
    paths.extend(std::env::split_paths(&path_var));
    let joined = std::env::join_paths(paths).map_err(|e| e.to_string())?;
    let mut cmd = Command::new("bash");
    cmd.arg("docs-test.sh")
        .current_dir(work)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for var in CLEARED {
        cmd.env_remove(var);
    }
    cmd.env("PATH", joined)
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("APPDATA", home.join(".config"))
        .env("LOCALAPPDATA", home.join(".local/state"))
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_STATE_HOME", home.join(".local/state"))
        .env("OPENAI_BASE_URL", format!("{model_url}/v1"))
        .env("OPENAI_API_KEY", "sk-docs-test-not-a-real-key")
        .env("ANTHROPIC_BASE_URL", model_url)
        .env("ANTHROPIC_API_KEY", "sk-ant-docs-test-not-a-real-key")
        .env("PYTHONUNBUFFERED", "1")
        .env("PIP_REQUIRE_VIRTUALENV", "1")
        .env_remove("PYTHONHOME");
    if let Some(venv) = &venv {
        cmd.env("VIRTUAL_ENV", venv);
    }
    // Unix: its own process group, so a timeout can stop the servers it started too.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    let start = Instant::now();
    let child = cmd.spawn().map_err(|e| format!("cannot start bash: {e}"))?;
    let output = wait_with_timeout(child, limit)?;
    let took = start.elapsed();
    let left_running = port_open();
    let outcome = if output.0 && !left_running {
        Outcome::Passed
    } else {
        let mut text = output.1;
        if left_running {
            text.push_str(
                "
a server is still listening on 127.0.0.1:4318 after the script ended",
            );
        }
        let tail: Vec<&str> = text.lines().rev().take(40).collect();
        Outcome::Failed(tail.into_iter().rev().collect::<Vec<_>>().join("\n"))
    };
    if !keep && outcome == Outcome::Passed {
        let _ = std::fs::remove_dir_all(work);
    }
    Ok((outcome, took))
}

/// Waits for the child, killing it after `limit`. Returns success and its output.
fn wait_with_timeout(
    mut child: std::process::Child,
    limit: Duration,
) -> Result<(bool, String), String> {
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let out = std::thread::spawn(move || {
        let mut s = String::new();
        if let Some(o) = stdout.as_mut() {
            let _ = std::io::Read::read_to_string(o, &mut s);
        }
        s
    });
    let err = std::thread::spawn(move || {
        let mut s = String::new();
        if let Some(e) = stderr.as_mut() {
            let _ = std::io::Read::read_to_string(e, &mut s);
        }
        s
    });
    let start = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
            break Some(status);
        }
        if start.elapsed() > limit {
            #[cfg(unix)]
            {
                let _ = Command::new("kill")
                    .arg("-TERM")
                    .arg(format!("-{}", child.id()))
                    .status();
            }
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    // A program the script left running can hold the pipes open: read what is there and
    // stop waiting after a few seconds.
    let deadline = Instant::now() + Duration::from_secs(5);
    while !(out.is_finished() && err.is_finished()) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    let take = |h: std::thread::JoinHandle<String>| {
        if h.is_finished() {
            h.join().unwrap_or_default()
        } else {
            "(output still open: a program the script started is still running)
"
            .to_owned()
        }
    };
    let text = format!("{}{}", take(out), take(err));
    Ok(match status {
        Some(s) => (s.success(), text),
        None => (
            false,
            format!("{text}\ntimed out after {}s", limit.as_secs()),
        ),
    })
}

/// True while something accepts connections on the default OTLP/HTTP port, after a
/// short grace period for servers that are shutting down.
#[must_use]
pub fn port_open() -> bool {
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], 4318));
    for _ in 0..20 {
        if std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(200)).is_err() {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    true
}

/// The folder for one page's test under `root`.
#[must_use]
pub fn work_dir(root: &Path, page: &str) -> PathBuf {
    root.join(page.replace('/', "-"))
}
