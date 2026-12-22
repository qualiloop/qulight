//! `qulight init`: a tracing setup plan for a project. It finds the server, works out
//! whether a key is needed, detects the language and LLM SDKs from the project's dependency
//! files and picks a recipe for each ([`crate::recipes`]). It never installs packages.
//!
//! `--write` adds the environment variables to `.env` (created, or new lines appended;
//! existing lines are never changed) and, on the command line only, makes an ingest key when
//! the server needs one. Keys are written to the file, never printed. `--check` sends one
//! test span and confirms the server stored it.

mod progress;
mod python_update;
mod trajectory;

use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Map, Value, json};

use crate::client::{Client, encode};
use crate::detect::{self, Found, sdk_name};
use crate::recipes::{self, Recipe};
use crate::{Ctx, Failure, Output, Surface};

/// Variables that may carry a key, as `x-api-key=<key>`.
const HEADER_VARS: &[&str] = &[
    "OTEL_EXPORTER_OTLP_HEADERS",
    "OTEL_EXPORTER_OTLP_TRACES_HEADERS",
    "TRACELOOP_HEADERS",
    "QULIGHT_TRACE_HEADERS",
];

/// Shown in place of a key in plans: keys are never printed.
const KEY_IN_FILE: &str = "<key, in the env file only>";
const KEY_NEEDED: &str = "<an ingest key: qulight key create <project>>";

const PYTHON: &[u8] = include_bytes!("../../../sdk/python/qulight.py");

fn python_status(dir: &Path) -> &'static str {
    if dir.join("qulight").exists() {
        return "conflict";
    }
    let path = dir.join("qulight.py");
    match std::fs::symlink_metadata(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => "missing",
        Ok(m)
            if m.is_file()
                && m.len() == PYTHON.len() as u64
                && std::fs::read(&path).is_ok_and(|b| b == PYTHON) =>
        {
            "present"
        }
        Ok(m)
            if m.is_file()
                && m.len() <= 512 * 1024
                && std::fs::read(path).is_ok_and(|b| python_update::known(&b)) =>
        {
            "outdated"
        }
        _ => "conflict",
    }
}

fn install_python(dir: &Path) -> Result<bool, Failure> {
    let path = dir.join("qulight.py");
    match python_status(dir) {
        "present" => return Ok(false),
        "missing" => {}
        "outdated" => {
            return Err(Failure::usage(
                "An older bundled module is installed. Use qulight init --update-python to upgrade with a backup.",
            ));
        }
        _ => {
            return Err(Failure::failed(
                "The project already has a different qulight.py or qulight package. Check the import path. Nothing was replaced.",
            ));
        }
    }
    let fail = |e| Failure::failed(format!("{}: {e}", path.display()));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .map_err(fail)?;
    file.write_all(PYTHON).map_err(fail)?;
    Ok(true)
}

/// One recipe in the plan with the SDKs it covers.
struct Step {
    recipe: &'static Recipe,
    language: &'static str,
    sdks: Vec<&'static str>,
}

/// What the server said.
struct Server {
    endpoint: String,
    reachable: bool,
    version: Option<String>,
    error: Option<String>,
    key_needed: bool,
    loopback: bool,
}

fn loopback(endpoint: &str) -> bool {
    let rest = endpoint.split_once("://").map_or(endpoint, |(_, r)| r);
    let host_port = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host_port = host_port.rsplit_once('@').map_or(host_port, |(_, h)| h);
    let host = if let Some(v6) = host_port.strip_prefix('[') {
        v6.split(']').next().unwrap_or_default()
    } else {
        host_port.split(':').next().unwrap_or_default()
    };
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

fn trace_base(endpoint: &str) -> &str {
    let base = endpoint.trim_end_matches('/');
    base.strip_suffix("/v1/traces").unwrap_or(base)
}

// Only an explicit CLI target may redirect credentials. Never let a checkout
// change the MCP server's destination or make an implicit remote request.
pub(crate) fn setup_server(
    ctx: &Ctx<'_>,
    project: Option<&str>,
) -> Result<(qulight_hook::Config, bool), Failure> {
    let mut config = qulight_hook::Config::load_from(ctx.env);
    if ctx.surface != Surface::Cli
        || (ctx.env)("QULIGHT_ENDPOINT").is_some_and(|s| !s.trim().is_empty())
    {
        return Ok((config, false));
    }
    let Some(base) = project.map(trace_base) else {
        return Ok((config, false));
    };
    if base == trace_base(&config.endpoint) {
        return Ok((config, false));
    }
    if loopback_authority(base).is_none() {
        return Err(Failure::usage(
            "Check QULIGHT_TRACE_ENDPOINT. For a remote server or custom URL, explicitly set QULIGHT_ENDPOINT to the trusted server base URL.",
        ));
    }
    base.clone_into(&mut config.endpoint);
    config.api_key = None;
    Ok((config, true))
}

fn loopback_authority(base: &str) -> Option<&str> {
    base.strip_prefix("http://")
        .or_else(|| base.strip_prefix("https://"))
        .filter(|&addr| {
            addr.parse::<std::net::SocketAddr>()
                .is_ok_and(|a| a.ip().is_loopback() && a.port() != 0 && a.to_string() == addr)
                || addr
                    .strip_prefix("localhost:")
                    .is_some_and(|s| s.parse::<u16>().is_ok_and(|p| p != 0 && p.to_string() == s))
        })
}

fn start_command(server: &Server, ctx: &Ctx<'_>) -> Option<String> {
    if server.reachable || !server.endpoint.starts_with("http://") {
        return None;
    }
    let address = loopback_authority(&server.endpoint)?;
    let path = (ctx.env)("QULIGHT_DATA_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| qulight_ingest::config::user_data_dir(ctx.env))
        .map(|p| p.display().to_string())
        .filter(|s| {
            s.chars()
                .all(|c| c.is_alphanumeric() || " ./\\:_-".contains(c))
        })
        .unwrap_or_else(|| "<private-data-directory>".to_owned());
    let command = format!("qulight serve --data-dir \"{path}\"");
    if address == "127.0.0.1:4318" {
        return Some(command);
    }
    let address = address.replace("localhost:", "127.0.0.1:");
    Some(format!(
        "{command} --http-listen {address} --grpc-listen off"
    ))
}

fn probe(client: &Client) -> Server {
    let endpoint = client.shown();
    let loopback = loopback(&endpoint);
    if let Err(e) = client.get_within("/health", 4096, Duration::from_secs(3)) {
        Server {
            endpoint,
            reachable: false,
            version: None,
            error: Some(e.message),
            // A default server on this machine takes data without a key.
            key_needed: !loopback,
            loopback,
        }
    } else {
        let keyless =
            client
                .without_key()
                .get_within("/api/v1/me", 64 * 1024, Duration::from_secs(5));
        let (key_needed, version) = match keyless {
            Ok(r) if r.status == 200 => (
                false,
                r.json()
                    .ok()
                    .and_then(|v| v["version"].as_str().map(str::to_owned)),
            ),
            Ok(_) | Err(_) => (true, None),
        };
        Server {
            endpoint,
            reachable: true,
            version,
            error: None,
            key_needed,
            loopback,
        }
    }
}

/// `NAME=value` lines of an env file, as (name, value). `export NAME=value` counts too.
pub(crate) fn env_lines(text: &str) -> Vec<(String, String)> {
    text.trim_start_matches('\u{feff}')
        .lines()
        .filter_map(|l| {
            let l = l.trim();
            let l = l.strip_prefix("export ").unwrap_or(l);
            if l.starts_with('#') {
                return None;
            }
            let (k, v) = l.split_once('=')?;
            let v = v.trim();
            let v = v
                .strip_prefix('"')
                .and_then(|v| v.strip_suffix('"'))
                .or_else(|| v.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
                .unwrap_or(v);
            Some((k.trim().to_owned(), v.to_owned()))
        })
        .collect()
}

/// The key in a header variable of the env file, if any.
fn key_in(lines: &[(String, String)]) -> Option<String> {
    lines
        .iter()
        .filter(|(k, _)| HEADER_VARS.contains(&k.as_str()))
        .find_map(|(_, v)| {
            v.split(',').find_map(|pair| {
                let (name, value) = pair.split_once('=')?;
                let name = name.trim().to_ascii_lowercase();
                let value = value.trim();
                if name == "x-api-key" {
                    Some(value.to_owned())
                } else if name == "authorization" {
                    // URL-encoded space, as OTEL_EXPORTER_OTLP_HEADERS needs it.
                    value
                        .strip_prefix("Bearer%20")
                        .or_else(|| value.strip_prefix("Bearer "))
                        .map(str::to_owned)
                } else {
                    None
                }
            })
        })
        .filter(|k| !k.is_empty() && !k.starts_with('<'))
}

/// A value as written to the env file: bare when it is plain, else double-quoted.
fn env_value(value: &str) -> String {
    if value
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "-_./:=,@%+".contains(c))
    {
        return value.to_owned();
    }
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

/// Adds the variables the file does not have yet. Returns (added, kept) names. Lines already
/// there are never changed or reordered.
fn write_env(
    path: &Path,
    vars: &[(String, String)],
) -> Result<(Vec<String>, Vec<String>), Failure> {
    let fail = |e: std::io::Error| Failure::failed(format!("{}: {e}", path.display()));
    let old = match std::fs::read_to_string(path) {
        Ok(t) => Some(t),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(fail(e)),
    };
    let have: Vec<String> = old
        .as_deref()
        .map_or_default(env_lines)
        .into_iter()
        .map(|(k, _)| k)
        .collect();
    let (mut added, mut kept) = (Vec::new(), Vec::new());
    let newline = if old
        .as_deref()
        .and_then(|s| s.split_once('\n'))
        .is_some_and(|(line, _)| line.ends_with('\r'))
    {
        "\r\n"
    } else {
        "\n"
    };
    let mut text = String::new();
    for (name, value) in vars {
        if have.contains(name) {
            kept.push(name.clone());
        } else {
            added.push(name.clone());
            let _ = write!(text, "{name}={}{newline}", env_value(value));
        }
    }
    if added.is_empty() {
        return Ok((added, kept));
    }
    match old {
        None => {
            let body = format!("# Qulight Observability (qulight init)\n{text}");
            qulight_hook::private::write(path, body.as_bytes()).map_err(fail)?;
        }
        Some(old) => {
            let mut file = std::fs::OpenOptions::new()
                .append(true)
                .open(path)
                .map_err(fail)?;
            let sep = if old.is_empty() || old.ends_with('\n') {
                ""
            } else {
                newline
            };
            write!(
                file,
                "{sep}# Qulight Observability (qulight init){newline}{text}"
            )
            .map_err(fail)?;
        }
    }
    Ok((added, kept))
}

/// True when git would ignore `.env` here, as far as a simple look at `.gitignore` tells.
fn env_ignored(dir: &Path, file: &Path) -> Option<bool> {
    let name = file.file_name()?.to_str()?.to_owned();
    let text = std::fs::read_to_string(dir.join(".gitignore")).ok();
    if text.is_none() && !dir.join(".git").exists() {
        return None;
    }
    let ignored = text.unwrap_or_default().lines().any(|l| {
        let l = l.trim().trim_start_matches('/');
        l == name || l == ".env*" || l == "*.env" || l == ".env.*" && name != ".env"
    });
    Some(ignored)
}

// Only issue a key for an existing store. A local URL can also be a Docker
// port or a service with a different working directory.
struct PendingKey {
    catalog: qulight_catalog::Catalog,
    id: i64,
    saved: bool,
}
impl Drop for PendingKey {
    fn drop(&mut self) {
        if !self.saved {
            let _ = self.catalog.revoke_key(self.id);
        }
    }
}
fn create_key(
    ctx: &Ctx<'_>,
    project: &str,
    client: &Client,
    dir: &Path,
    file: &Path,
) -> Result<(String, PendingKey), Failure> {
    let config = qulight_ingest::Config::load(&[], |n| (ctx.env)(n))
        .map_err(|e| Failure::failed(format!("server settings: {e}")))?;
    let path = config.data_dir.join("catalog.db");
    let hint = "Set QULIGHT_DATA_DIR to the running server's data folder, or create an ingest key on the server and configure the app manually.";
    if !path.is_file() {
        return Err(Failure::failed(format!(
            "No local server catalog at {}. {hint}",
            path.display()
        )));
    }
    let parent = file.parent().unwrap_or(dir);
    if file.is_symlink() || !parent.is_dir() {
        return Err(Failure::failed(
            "Use a regular environment file in an existing folder.",
        ));
    }
    if parent.ancestors().any(|p| p.join(".git").exists()) {
        // check-ignore rejects tracked files, even when an ignore rule matches.
        let ignored = std::process::Command::new("git")
            .current_dir(parent)
            .args(["-c", "core.fsmonitor=false", "check-ignore", "-q", "--"])
            .arg(file.file_name().unwrap_or_default())
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .output()
            .is_ok_and(|o| o.status.success());
        if !ignored {
            return Err(Failure::failed(
                "Git did not confirm the environment file is ignored and untracked. Check .gitignore before storing a key.",
            ));
        }
    }
    let catalog =
        qulight_catalog::Catalog::open(&path).map_err(|e| Failure::failed(e.to_string()))?;
    let key = catalog
        .create_scoped_key(project, "qulight init", qulight_catalog::Scope::Ingest)
        .map_err(|e| Failure::failed(e.to_string()))?;
    let pending = PendingKey {
        catalog,
        id: key.id,
        saved: false,
    };
    if !client
        .with_key(key.secret.clone())
        .post_otlp("traces", br#"{"resourceSpans":[]}"#)
        .is_ok_and(|r| r.status == 200)
    {
        return Err(Failure::failed(format!(
            "Could not verify the ingest key with this server. No app configuration written. {hint}"
        )));
    }
    Ok((key.secret, pending))
}

fn random_hex(n: usize) -> String {
    let mut bytes = vec![0u8; n];
    let _ = getrandom::fill(&mut bytes);
    if bytes.iter().all(|b| *b == 0) {
        let t = qulight_hook::transport::now_ns().to_le_bytes();
        for (i, b) in bytes.iter_mut().enumerate() {
            *b = t[i % 8] ^ u8::try_from(i).unwrap_or(0);
        }
    }
    bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

/// Sends one test span and waits up to 5 s for it to be readable.
fn check(client: &Client, reader: &Client, service: &str) -> Value {
    let trace_id = random_hex(16);
    let span_id = random_hex(8);
    let now = qulight_hook::transport::now_ns();
    let service = probe_service(service);
    let body = json!({"resourceSpans": [{
        "resource": {"attributes": [{"key": "service.name", "value": {"stringValue": service}}]},
        "scopeSpans": [{"scope": {"name": "qulight-init", "version": crate::VERSION}, "spans": [{
            "traceId": trace_id, "spanId": span_id, "name": "qulight init check", "kind": 1,
            "startTimeUnixNano": (now - 1_000_000).to_string(), "endTimeUnixNano": now.to_string(),
            "attributes": [{"key": "qulight.init.check", "value": {"boolValue": true}}]
        }]}]
    }]});
    let sent = client.post_otlp("traces", body.to_string().as_bytes());
    let resp = match sent {
        Ok(r) => r,
        Err(e) => return json!({"sent": false, "trace_id": trace_id, "message": e.message}),
    };
    if resp.status != 200 {
        let f = crate::client::api_error(&resp);
        let hint = if resp.status == 401 {
            " The server wants a key: `qulight init --write` makes one and adds it to .env."
        } else {
            ""
        };
        return json!({"sent": false, "status": resp.status, "trace_id": trace_id,
            "message": format!("the server refused the test span: {}{hint}", f.message)});
    }
    let path = format!("/api/v1/traces/{}", encode(&trace_id));
    for _ in 0..25 {
        match reader.get_within(&path, 64 * 1024, Duration::from_secs(5)) {
            Ok(r) if r.status == 200 => {
                return json!({"sent": true, "status": 200, "stored": true, "trace_id": trace_id,
                    "message": "Server check passed. Qulight stored and read back a synthetic span. This tests server storage only."});
            }
            Ok(r) if r.status == 401 || r.status == 403 => {
                return json!({"sent": true, "status": 200, "stored": Value::Null, "trace_id": trace_id,
                    "message": "the server took the test span (synced to disk), but reading it back needs a read key (QULIGHT_API_KEY with scope read or full)"});
            }
            _ => std::thread::sleep(Duration::from_millis(200)),
        }
    }
    json!({"sent": true, "status": 200, "stored": false, "trace_id": trace_id,
        "message": "the server took the test span, but it could not be read back within 5 seconds"})
}

fn probe_service(service: &str) -> String {
    format!("qulight-init/{service}")
}

fn read_spans(client: &Client, id: &str) -> Option<Value> {
    let reply = client
        .get_within(
            &format!("/api/v1/traces/{id}"),
            4 * 1024 * 1024,
            Duration::from_secs(5),
        )
        .ok()?;
    if reply.status != 200 || reply.truncated {
        return None;
    }
    let mut view: Value = serde_json::from_slice(&reply.body).ok()?;
    if view["trace"]["trace_id"].as_str() != Some(id) {
        return None;
    }
    Some(view.get_mut("spans")?.take())
}

fn span_start(span: &Value) -> Option<u64> {
    let n = span["start_unix_nano"].as_str()?.parse().ok()?;
    (n > 0).then_some(n)
}

// Never include application content in an init plan. The CLI and MCP share this
// function and both use the reader's own credentials, never an ingest-only key.
fn verify(
    client: &Client,
    service: &str,
    probe_id: &str,
    trace_id: &str,
    expected_turn: &trajectory::Expected<'_>,
) -> Value {
    let pending = |message: &str| json!({"verified":false,"status":"pending","message":message});
    let Some(probe) = read_spans(client, probe_id) else {
        return pending("Cannot read the server check. Check the ID, project and read access.");
    };
    let expected = probe_service(service);
    let Some(start) = probe
        .as_array()
        .and_then(|rows| {
            rows.iter()
                .find(|s| s["name"] == "qulight init check" && s["service"] == expected)
        })
        .and_then(span_start)
    else {
        return pending("The supplied check does not belong to this service.");
    };
    if probe_id == trace_id {
        return pending("A server check cannot verify the application.");
    }
    let Some(trace) = read_spans(client, trace_id) else {
        return pending(
            "Cannot read the application trace. Check its ID, size, project and read access.",
        );
    };
    let rows: Vec<_> = trace
        .as_array()
        .into_iter()
        .flatten()
        .filter(|s| {
            s["service"] == service
                && s["name"] != "qulight init check"
                && span_start(s).is_some_and(|t| t > start)
        })
        .collect();
    if rows.iter().any(|s| {
        expected_turn.span.map_or_else(
            || matches!(s["kind"].as_str(), Some("llm" | "agent")),
            |name| s["name"] == name,
        )
    }) {
        let mut result = expected_turn.check(&rows);
        result["trace_id"] = json!(trace_id);
        result["after_check"] = json!(probe_id);
        return result;
    }
    pending(
        "No fresh model or agent operation matched. Check the service, clock and trace ID. For a custom operation specify --expect-span with the exact span name.",
    )
}

fn service_name(dir: &Path) -> String {
    let name: String = std::fs::canonicalize(dir)
        .ok()
        .and_then(|d| d.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_default()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let name = name.trim_matches('-').to_owned();
    if name.is_empty() {
        "my-app".to_owned()
    } else {
        name
    }
}

fn steps(found: &[Found], chosen: Option<&'static Recipe>, legacy: bool) -> Vec<Step> {
    let mut out: Vec<Step> = Vec::new();
    for f in found {
        if chosen.is_some_and(|r| r.language != f.language) {
            continue;
        }
        let native = f.language == "python"
            && f.sdks.iter().any(|sdk| {
                recipes::default_for(f.language, sdk).is_some_and(|r| r.id == "python-qulight")
            });
        for sdk in &f.sdks {
            let selected = chosen.or_else(|| {
                if native {
                    recipes::by_id(if legacy {
                        "python-openllmetry"
                    } else {
                        "python-qulight"
                    })
                } else {
                    recipes::default_for(f.language, sdk)
                }
            });
            let Some(recipe) = selected else {
                continue;
            };
            match out.iter_mut().find(|s| s.recipe.id == recipe.id) {
                Some(s) => {
                    if !s.sdks.contains(sdk) {
                        s.sdks.push(sdk);
                    }
                }
                None => out.push(Step {
                    recipe,
                    language: f.language,
                    sdks: vec![sdk],
                }),
            }
        }
    }
    if out.is_empty()
        && let Some(r) = chosen
    {
        out.push(Step {
            recipe: r,
            language: r.language,
            sdks: Vec::new(),
        });
    }
    out
}

/// `qulight init`.
#[allow(clippy::too_many_lines, reason = "one plan, built in order")]
pub(crate) fn run(args: &Map<String, Value>, ctx: &Ctx<'_>) -> Result<Output, Failure> {
    let text = |name: &str| args.get(name).and_then(Value::as_str);
    let flag = |name: &str| args.get(name).and_then(Value::as_bool) == Some(true);
    // Without `.` parts, so the paths it prints read cleanly.
    let dir: PathBuf = ctx
        .cwd
        .join(text("dir").unwrap_or("."))
        .components()
        .filter(|c| !matches!(c, std::path::Component::CurDir))
        .collect();
    if !dir.is_dir() {
        return Err(Failure::usage(format!("{} is not a folder", dir.display())));
    }
    if flag("update_python") || flag("rollback_python") {
        if ctx.surface != Surface::Cli
            || flag("update_python") == flag("rollback_python")
            || args
                .keys()
                .any(|n| !matches!(n.as_str(), "dir" | "update_python" | "rollback_python"))
        {
            return Err(Failure::usage(
                "Use --update-python or --rollback-python independently with optional --dir.",
            ));
        }
        return python_update::change(&dir, flag("rollback_python"));
    }
    let service = text("service").map_or_else(|| service_name(&dir), str::to_owned);
    let expected_turn = trajectory::Expected::parse(args)?;
    let verification = match (text("after_check"), text("verify_trace")) {
        (None, None) => None,
        (Some(probe), Some(trace))
            if !flag("write")
                && !flag("install_python")
                && !flag("check")
                && [probe, trace]
                    .iter()
                    .all(|id| id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit())) =>
        {
            Some((probe.to_ascii_lowercase(), trace.to_ascii_lowercase()))
        }
        _ => {
            return Err(Failure::usage(
                "Use --verify-trace and --after-check together with 32-digit hex trace IDs, separately from --write, --install-python and --check.",
            ));
        }
    };
    let install = flag("install_python");
    if install
        && (ctx.surface != Surface::Cli || text("recipe").is_some_and(|id| id != "python-qulight"))
    {
        return Err(Failure::usage(
            "--install-python requires the python-qulight recipe on the command line.",
        ));
    }
    let chosen = match text("recipe").or(install.then_some("python-qulight")) {
        Some(id) => Some(recipes::by_id(id).ok_or_else(|| {
            let ids: Vec<&str> = recipes::RECIPES.iter().map(|r| r.id).collect();
            Failure::usage(format!("unknown recipe '{id}' (known: {})", ids.join(", ")))
        })?),
        None => None,
    };
    let env_file = dir.join(text("env_file").unwrap_or(".env"));
    // Check the MCP boundary before reading any settings, then check again
    // at the write in case the path changed during setup.
    if let Some(root) = text(crate::mcp::WITHIN) {
        qulight_hook::private::check_within(Path::new(root), &env_file).map_err(Failure::failed)?;
    }
    if flag("write") && env_file.is_symlink() {
        return Err(Failure::usage("Choose a regular environment file."));
    }
    let mut declared = progress::Declarations::default();
    let found = detect::inspect(&dir, |lang, words| declared.observe(lang, words));
    let candidates = if chosen.is_none() && found.iter().all(|f| f.sdks.is_empty()) {
        detect::candidates(&dir)
    } else {
        Vec::new()
    };
    if (install || flag("write"))
        && (env_file
            .file_name()
            .is_some_and(|v| v.eq_ignore_ascii_case("qulight.py"))
            || !env_file.is_file() && env_file.exists())
    {
        return Err(Failure::usage(
            "Choose a separate, regular environment file.",
        ));
    }

    // The key: one already in the env file, else (command line, --write) a new one.
    let env_now = std::fs::read_to_string(&env_file).map_or_default(|t| env_lines(&t));
    let has_var = |name: &str| env_now.iter().any(|(k, _)| k == name) || (ctx.env)(name).is_some();
    let legacy = !has_var("QULIGHT_TRACE_ENDPOINT")
        && (has_var("TRACELOOP_BASE_URL")
            || found.iter().any(|f| f.tracing.contains(&"traceloop-sdk")));
    let steps = steps(&found, chosen, legacy);
    let native = steps.iter().any(|s| s.recipe.id == "python-qulight");
    let project = (ctx.env)("QULIGHT_TRACE_ENDPOINT").or_else(|| {
        env_now
            .iter()
            .rev()
            .find(|(n, _)| n == "QULIGHT_TRACE_ENDPOINT")
            .map(|(_, v)| v.clone())
    });
    let (config, project_server) = setup_server(
        ctx,
        project.as_deref().filter(|_| native || steps.is_empty()),
    )?;
    let client = Client::new(&config);
    let server = probe(&client);
    // Never send a different exporter's credentials to the selected server.
    let belongs = |name: &str| {
        steps
            .iter()
            .flat_map(|s| s.recipe.env)
            .any(|(n, _)| *n == name)
    };
    let different_target = steps
        .iter()
        .flat_map(|s| s.recipe.env)
        .any(|(name, pattern)| {
            if !pattern.contains("{endpoint}") {
                return false;
            }
            let expected = recipes::fill(pattern, &server.endpoint, &service, "");
            let differs = |v: &str| trace_base(v) != trace_base(&expected);
            env_now.iter().any(|(k, v)| k == name && differs(v))
                || (ctx.env)(name).is_some_and(|v| differs(&v))
        });
    if different_target && (flag("write") && server.key_needed || install) {
        return Err(Failure::usage(
            "The configured trace endpoint differs from this server. Check the destination before installing or adding credentials.",
        ));
    }
    let mut key = if different_target
        || (project_server
            && !env_now.iter().any(|(name, value)| {
                name == "QULIGHT_TRACE_ENDPOINT"
                    && trace_base(value) == trace_base(&server.endpoint)
            })) {
        None
    } else {
        key_in(
            &env_now
                .iter()
                .filter(|(n, _)| {
                    belongs(n)
                        && HEADER_VARS.contains(&n.as_str())
                        && (!project_server || n == "QULIGHT_TRACE_HEADERS")
                })
                .cloned()
                .collect::<Vec<_>>(),
        )
    };
    if install && python_status(&dir) == "outdated" {
        return Err(Failure::usage(
            "Upgrade the older bundled module separately with qulight init --update-python.",
        ));
    }
    if install && python_status(&dir) == "conflict" {
        return Err(Failure::failed(
            "A different qulight.py or qulight package already exists. Nothing was replaced.",
        ));
    }
    let mut pending_key = None;
    let mut key_note = None;
    // A new key is made only when --write will store it: some step has a key variable the
    // env file does not set yet. Keys are never printed, so one not written would be lost.
    let key_var_free = steps
        .iter()
        .flat_map(|s| s.recipe.env)
        .any(|(name, value)| {
            value.contains("{key}") && !env_now.iter().any(|(have, _)| have == name)
        });
    if server.key_needed && key.is_none() {
        if project_server {
            key_note = Some("The project selected a local server. Set QULIGHT_ENDPOINT explicitly before using a reader key or creating a key.".to_owned());
        } else if flag("write") && ctx.surface == Surface::Cli && server.loopback && key_var_free {
            let (secret, guard) = create_key(ctx, &service, &client, &dir, &env_file)?;
            key = Some(secret);
            pending_key = Some(guard);
        } else if flag("write") && ctx.surface == Surface::Cli && server.loopback {
            key_note = Some(format!(
                "The server needs a key, and no key was made: the env file has no new place for it (no SDK recipe, or its header variable is already set without a key). Make one with `qulight key create {service}` and add it as x-api-key=<key> to the header variable."
            ));
        } else if ctx.surface == Surface::Mcp {
            key_note = Some("The server needs a key. Keys are made on the command line only: ask the user to run `qulight init --write` in this folder (it makes an ingest key and writes it to the env file without showing it).".to_owned());
        } else if !server.loopback {
            key_note = Some(format!(
                "The server needs a key. Make an ingest key on the server's host (`qulight key create {service}`) and add it to the env file using the recipe header variable with value x-api-key=<key>."
            ));
        } else {
            key_note = Some("The server needs a key: `qulight init --write` makes an ingest key and writes it to the env file without showing it.".to_owned());
        }
    }

    let module_written = install && install_python(&dir)?;
    // Variables: every step's, first one wins.
    let endpoint = server.endpoint.clone();
    let mut vars: Vec<(String, String)> = Vec::new();
    let mut shown_vars: Vec<(String, String)> = Vec::new();
    for s in &steps {
        for (name, value) in s.recipe.env {
            // "with key||without key": a value for servers that need no key.
            let value = match value.split_once("||") {
                Some((with, without)) => {
                    if server.key_needed {
                        with
                    } else {
                        without
                    }
                }
                None => value,
            };
            if value.contains("{key}") && !server.key_needed {
                continue;
            }
            if vars.iter().any(|(n, _)| n == name) {
                continue;
            }
            let real = recipes::fill(value, &endpoint, &service, key.as_deref().unwrap_or(""));
            let shown = recipes::fill(
                value,
                &endpoint,
                &service,
                if key.is_some() {
                    KEY_IN_FILE
                } else {
                    KEY_NEEDED
                },
            );
            vars.push(((*name).to_owned(), real));
            shown_vars.push(((*name).to_owned(), shown));
        }
    }

    let setting = |name: &str| {
        (ctx.env)(name).or_else(|| {
            env_now
                .iter()
                .rev()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.clone())
        })
    };
    let off = |name: &str| {
        setting(name).is_some_and(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "false" | "no" | "off" | "0"
            )
        })
    };
    let mut written = json!({"path": env_file.display().to_string(), "written": false});
    let mut warnings: Vec<String> = Vec::new();
    if native {
        for (old, name) in [
            ("TRACELOOP_TRACE_CONTENT", "QULIGHT_TRACE_CONTENT"),
            ("TRACELOOP_TRACING_ENABLED", "QULIGHT_TRACE_ENABLED"),
        ] {
            if off(old) && !has_var(name) {
                let item = (name.to_owned(), "false".to_owned());
                vars.push(item.clone());
                shown_vars.push(item);
                warnings.push(format!(
                    "Preserving the existing {old} opt-out with {name}=false."
                ));
            }
        }
        if off("QULIGHT_TRACE_ENABLED")
            || (off("TRACELOOP_TRACING_ENABLED") && !has_var("QULIGHT_TRACE_ENABLED"))
            || setting("QULIGHT_TRACE_SAMPLE_RATE")
                .is_some_and(|v| v.trim().parse::<f64>() == Ok(0.0))
        {
            warnings.push("Qulight tracing is disabled or sampling is zero. Keep this setting unless the user chooses to enable tracing.".to_owned());
        }
        if env_file.metadata().is_ok_and(|m| m.len() > 128 * 1024) {
            warnings.push("Use a small dedicated env file or pass explicit settings. The Python module rejects env files over 128 Ki characters.".to_owned());
        }
    }
    for step in &steps {
        if step.recipe.id == "python-qulight" {
            for sdk in &step.sdks {
                if !step.recipe.sdks.iter().any(|(name, _)| name == sdk) {
                    warnings.push(format!("{} has no automatic framework coverage here. Use manual spans or a matching alternative recipe. Avoid wrapping the same model client twice.", sdk_name(sdk)));
                }
            }
        }
    }
    let existing = found.iter().any(|f| !f.tracing.is_empty())
        || [
            "OTEL_EXPORTER_OTLP_ENDPOINT",
            "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
            "TRACELOOP_BASE_URL",
            "QULIGHT_TRACE_ENDPOINT",
        ]
        .iter()
        .any(|n| {
            (ctx.env)(n)
                .or_else(|| env_now.iter().find(|(k, _)| k == n).map(|(_, v)| v.clone()))
                .is_some_and(|v| {
                    !vars
                        .iter()
                        .any(|(name, expected)| name == n && trace_base(expected) == trace_base(&v))
                })
        });
    if existing {
        warnings.push("Tracing configuration detected. Reuse the existing instrumentation first. To keep another destination, add Qulight to the Collector pipeline. Verify one request before adding another SDK.".to_owned());
    }
    if flag("write") {
        let writable: Vec<(String, String)> = vars
            .iter()
            .filter(|(_, v)| !(v.contains("x-api-key=") && key.is_none()))
            .cloned()
            .collect();
        if let Some(root) = text(crate::mcp::WITHIN) {
            qulight_hook::private::check_within(Path::new(root), &env_file)
                .map_err(Failure::failed)?;
        }
        let (added, kept) = write_env(&env_file, &writable)?;
        let key_made = added
            .iter()
            .any(|name| HEADER_VARS.contains(&name.as_str()))
            && pending_key.is_some();
        if let Some(guard) = &mut pending_key {
            guard.saved = key_made;
        }
        written = json!({"path": env_file.display().to_string(), "written": !added.is_empty(),
            "added": added, "kept": kept, "key_created": key_made});
        if key.is_some() && env_ignored(&dir, &env_file) == Some(false) {
            warnings.push(format!(
                "{} holds a key and .gitignore does not list it: add it, so the key is not committed.",
                env_file.file_name().map_or_default(|n| n.to_string_lossy().into_owned())
            ));
        }
    }

    let check_result = if flag("check") {
        let sender = match &key {
            Some(k) => client.with_key(k.clone()),
            None => Client::new(&config),
        };
        Some(check(&sender, &client, &service))
    } else {
        None
    };

    let application = if let Some((probe, trace)) = &verification {
        verify(&client, &service, probe, trace, &expected_turn)
    } else {
        json!({
            "status":"pending",
            "verified":false,
            "message":"Tracing is pending. Run the application and confirm a new trace."
        })
    };
    if let Some(notes) = application["warnings"].as_array() {
        warnings.extend(notes.iter().filter_map(Value::as_str).map(str::to_owned));
    }
    // The plan as JSON.
    let progress = progress::inspect(&dir, &steps, &declared);
    for (step, state) in steps.iter().zip(&progress) {
        if step.recipe.id == "python-openllmetry"
            && let Some(versions) = state["opentelemetry_api_versions"].as_array()
        {
            for version in versions.iter().filter_map(Value::as_str) {
                let mut parts = version
                    .split('.')
                    .map(|s| s.parse::<u32>().unwrap_or_default());
                if (parts.next(), parts.next()) >= (Some(1), Some(46)) {
                    warnings.push(format!("Found opentelemetry-api {version} in a local environment. This optional recipe may downgrade it. Check the active interpreter and resolver plan first."));
                }
            }
        }
    }
    let step_json: Vec<Value> = steps
        .iter()
        .zip(&progress)
        .map(|(s,state)| {
            let r = s.recipe;
            let checks: Vec<Value> = s
                .sdks
                .iter()
                .map(|sdk| {
                    let c = recipes::checked(r, sdk);
                    let local = state["sdk_versions"][*sdk].as_array().cloned().unwrap_or_default();
                    json!({"sdk": sdk, "name": sdk_name(sdk), "checked": c.label(), "detail": c.detail(), "local_versions":local})
                })
                .collect();
            let alternatives: Vec<&str> = s
                .sdks
                .iter()
                .flat_map(|sdk| recipes::alternatives(s.language, sdk))
                .chain(s.sdks.iter().filter_map(|sdk| recipes::default_for(s.language, sdk)))
                .filter(|a| a.id != r.id)
                .map(|a| a.id)
                .fold(Vec::new(), |mut v, id| {
                    if !v.contains(&id) {
                        v.push(id);
                    }
                    v
                });
            json!({
                "recipe": r.id,
                "progress": state,
                "title": r.title,
                "language": s.language,
                "sdks": checks,
                "install": r.install,
                "snippet": if r.id=="python-qulight" {r.snippet.replacen("\"{service}\"", &json!(service).to_string(),1).replacen("\".env\"", &json!(text("env_file").unwrap_or(".env")).to_string(),1)}else{ recipes::fill(r.snippet, &endpoint, &service, "") },
                "snippet_where": r.snippet_where,
                "notes": r.notes,
                "alternatives": alternatives,
            })
        })
        .collect();
    let env_json: Map<String, Value> = shown_vars
        .iter()
        .map(|(k, v)| (k.clone(), json!(v)))
        .collect();
    let mut next: Vec<String> = Vec::new();
    if project_server {
        next.push(format!("Read commands use {endpoint} in this project. From another folder, pass --project-dir with the app path or set QULIGHT_ENDPOINT={endpoint}."));
    }
    let start = start_command(&server, ctx);
    if let Some(command) = &start {
        next.push(format!("Start the server: {command}"));
    } else if !server.reachable {
        next.push("Check the configured server address and connectivity.".to_owned());
    }
    if existing && application["verified"] != true {
        next.push("Check the active exporter and where it sends data. Reuse it if possible. The recipes below are alternatives.".to_owned());
    }
    if !candidates.is_empty() {
        next.push("Nested apps found. Choose one with qulight init --dir <folder>. No nested app was changed.".to_owned());
    } else if steps.is_empty() {
        next.push("No LLM SDK found in the dependency files. Pick a recipe with --recipe (see docs/send-data.md), or point any OpenTelemetry SDK at the server with OTEL_EXPORTER_OTLP_ENDPOINT.".to_owned());
    } else if application["verified"] != true {
        for (step, state) in steps.iter().zip(&progress) {
            let id = step.recipe.id;
            let status = if id == "python-qulight" {
                Some(python_status(&dir))
            } else {
                state["packages"].as_str()
            };
            match status {
                Some("present" | "installed") => {}
                Some("outdated") if id=="python-qulight" => next.push("Update the known older module with qulight init --update-python. Undo with --rollback-python.".to_owned()),
                Some("conflict") if id=="python-qulight" => next.push("Check the existing qulight.py or qulight package. Never replace it automatically.".to_owned()),
                _ if id=="python-qulight" => next.push("Copy qulight.py into the app with qulight init --install-python in the selected project. No pip install needed.".to_owned()),
                Some("conflict") => next.push(format!(
                    "{id}: installed versions conflict with the recipe. Test the pins in a disposable environment first."
                )),
                Some("declared") => next.push(format!(
                    "{id}: dependencies are listed. Check the installed versions before changing them."
                )),
                _ => next.push(format!(
                    "{id}: check for missing packages in the app environment before installing."
                )),
            }
            if state["startup"] != "detected" {
                next.push(format!(
                    "{id}: check the entry point and add the snippet only if missing."
                ));
            }
        }
    }
    if let Some(n) = &key_note {
        next.push(n.clone());
    }
    let mut missing = Vec::new();
    for (name, expected) in &vars {
        let present = (ctx.env)(name).or_else(|| {
            env_now
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.clone())
        });
        if let Some(have) = present {
            if have.trim().is_empty()
                || (!name.ends_with("HEADERS") && trace_base(&have) != trace_base(expected))
            {
                warnings.push(format!("{name} is empty or differs from the plan. Check the effective value before running the app."));
            }
        } else if !written["added"]
            .as_array()
            .is_some_and(|v| v.iter().any(|k| k == name))
        {
            missing.push(name);
        }
    }
    written["missing"] = json!(missing);
    if !flag("write") && !missing.is_empty() {
        next.push("Add the variables: qulight init --write (adds them to .env, keeps your lines), or export them.".to_owned());
    }
    if !vars.is_empty()
        && application["verified"] != true
        && vars.iter().any(|(k, _)| (ctx.env)(k).is_none())
    {
        if native {
            next.push("Resolve env_file from the project or pass the endpoint from app settings. Check qulight.stats() for configuration errors.".to_owned());
        } else {
            next.push(".env is not read by Python or Node on its own: load it (python-dotenv, node --env-file=.env) or export the variables in the shell that runs the app.".to_owned());
        }
    }
    if application["verified"] != true {
        next.push(format!(
            "Run the app, then find its new trace: qulight traces list --service {service}"
        ));
        if let Some(c) = &check_result
            && c["stored"] == true
            && let Some(id) = c["trace_id"].as_str()
        {
            next.push(format!("Confirm the app trace with the same project and service options: qulight init --after-check {id} --verify-trace <app-trace-id>"));
        }
    }
    let plan = json!({
        "existing_tracing":existing,
        "candidates":candidates,
        "python_module":if native {json!({"path":dir.join("qulight.py").display().to_string(),"status":python_status(&dir),"written":module_written})}else{Value::Null},
        "project_dir": dir.display().to_string(),
        "service": service,
        "server": {
            "from_project": project_server,
            "endpoint": endpoint,
            "ui_url": format!("{}/", endpoint.trim_end_matches('/')),
            "reachable": server.reachable,
            "version": server.version,
            "error": server.error,
            "key_needed": server.key_needed,
            "key_in_env_file": key.is_some(),
            "start_command": start,
        },
        "detected": found.iter().map(|f| json!({
            "language": f.language, "files": f.files, "sdks": f.sdks, "tracing": f.tracing,
        })).collect::<Vec<_>>(),
        "steps": step_json,
        "env": env_json,
        "env_file": written,
        "check": check_result,
        "application": application,
        "warnings": warnings,
        "next": next,
    });
    Ok(Output::local(human(&plan), plan))
}

#[allow(clippy::too_many_lines, reason = "the plan's parts, in order")]
fn human(plan: &Value) -> String {
    let mut out = String::new();
    let s = |v: &Value| v.as_str().unwrap_or("").to_owned();
    let _ = writeln!(
        out,
        "Qulight Observability setup plan for {}\n",
        s(&plan["project_dir"])
    );
    let server = &plan["server"];
    if server["reachable"].as_bool() == Some(true) {
        let _ = writeln!(
            out,
            "Server: {} is running{}. {}",
            s(&server["endpoint"]),
            server["version"]
                .as_str()
                .map_or(String::new(), |v| format!(" (version {v})")),
            if server["key_needed"].as_bool() == Some(true) {
                "It needs a key."
            } else {
                "It takes data without a key from this machine."
            }
        );
    } else {
        let _ = writeln!(out, "Server: {} is not reachable.", s(&server["endpoint"]));
    }
    let _ = writeln!(out, "Dashboard (if enabled): {}", s(&server["ui_url"]));
    if let Some(paths) = plan["candidates"].as_array() {
        for path in paths {
            let _ = writeln!(out, "  Nested project: {path}");
        }
    }
    let detected = plan["detected"].as_array().cloned().unwrap_or_default();
    if detected.is_empty() {
        out.push_str("Found: no dependency files (pyproject.toml, requirements*.txt, package.json, go.mod, pom.xml, build.gradle).\n");
    }
    for f in &detected {
        let sdks: Vec<String> = f["sdks"].as_array().map_or_default(|a| {
            a.iter()
                .map(|v| sdk_name(v.as_str().unwrap_or("")).to_owned())
                .collect()
        });
        let files: Vec<String> = f["files"]
            .as_array()
            .map_or_default(|a| a.iter().map(s).collect());
        let _ = writeln!(
            out,
            "Found: {} ({}): {}",
            s(&f["language"]),
            files.join(", "),
            if sdks.is_empty() {
                "no LLM SDK".to_owned()
            } else {
                sdks.join(", ")
            }
        );
        if let Some(t) = f["tracing"].as_array().filter(|t| !t.is_empty()) {
            let names: Vec<String> = t.iter().map(s).collect();
            let _ = writeln!(
                out,
                "  Tracing already listed: {} (check what it is set up to send)",
                names.join(", ")
            );
        }
    }
    for (i, step) in plan["steps"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .enumerate()
    {
        let _ = writeln!(
            out,
            "\n{}. {} ({})",
            i + 1,
            s(&step["title"]),
            s(&step["recipe"])
        );
        for c in step["sdks"].as_array().cloned().unwrap_or_default() {
            let detail = s(&c["detail"]);
            let _ = writeln!(
                out,
                "   {}: {}{}",
                s(&c["name"]),
                match c["checked"].as_str() {
                    Some("fake-model") => "checked with Qulight against a fake model server",
                    Some("real-model") => "checked with Qulight against a real model",
                    _ => "NOT checked with Qulight",
                },
                if detail.is_empty() {
                    String::new()
                } else {
                    format!(" ({detail})")
                }
            );
            if let Some(versions) = c["local_versions"].as_array().filter(|v| !v.is_empty()) {
                let _ = writeln!(
                    out,
                    "   Found in local environments: {}",
                    versions.iter().map(s).collect::<Vec<_>>().join(", ")
                );
            }
        }
        if step["recipe"] == "python-qulight" {
            let module = &plan["python_module"];
            let _ = writeln!(
                out,
                "   {}: {}",
                s(&module["path"]),
                if module["written"] == true {
                    "created"
                } else {
                    module["status"].as_str().unwrap_or_default()
                }
            );
        } else {
            match step["progress"]["packages"].as_str() {
            Some("conflict") => {
                let _ = writeln!(
                    out,
                    "   Local versions conflict with these pins: {}",
                    s(&step["install"])
                );
            }
            Some("installed") => out.push_str(
                "   Package metadata found locally. Confirm versions in the active environment.\n",
            ),
            Some("declared") => {
                let _ = writeln!(
                    out,
                    "   Dependencies listed. Verify the active environment against: {}",
                    s(&step["install"])
                );
            }
            _ => {
                let _ = writeln!(
                    out,
                    "   Install if missing (qulight does not run this):\n     {}",
                    s(&step["install"])
                );
            }
        }
        }
        if step["progress"]["startup"] == "detected" {
            out.push_str("   Possible startup instrumentation found. Check it runs before creating the client.\n");
        } else {
            let _ = writeln!(out, "   If missing, add {}:", s(&step["snippet_where"]));
            for line in s(&step["snippet"]).lines() {
                let _ = writeln!(out, "     {line}");
            }
        }
        for n in step["notes"].as_array().cloned().unwrap_or_default() {
            let _ = writeln!(out, "   - {}", s(&n));
        }
        if let Some(a) = step["alternatives"].as_array().filter(|a| !a.is_empty()) {
            let ids: Vec<String> = a.iter().map(s).collect();
            let _ = writeln!(out, "   Other recipes: {} (--recipe <id>)", ids.join(", "));
        }
    }
    if let Some(env) = plan["env"].as_object().filter(|e| !e.is_empty()) {
        out.push_str("\nEnvironment:\n");
        for (k, v) in env {
            let _ = writeln!(out, "  {k}={}", s(v));
        }
    }
    let file = &plan["env_file"];
    if file["written"].as_bool() == Some(true) {
        let added: Vec<String> = file["added"]
            .as_array()
            .map_or_default(|a| a.iter().map(s).collect());
        let _ = writeln!(out, "\nWrote to {}: {}", s(&file["path"]), added.join(", "));
    }
    if let Some(kept) = file["kept"].as_array().filter(|k| !k.is_empty()) {
        let names: Vec<String> = kept.iter().map(s).collect();
        let _ = writeln!(
            out,
            "Already in {} (not changed): {}",
            s(&file["path"]),
            names.join(", ")
        );
    }
    if file["key_created"].as_bool() == Some(true) {
        out.push_str("Made an ingest key for this project; it is in the env file only.\n");
    }
    if let Some(c) = plan["check"].as_object() {
        let _ = writeln!(
            out,
            "\nCheck: {}",
            c.get("message").and_then(Value::as_str).unwrap_or("")
        );
    }
    let _ = writeln!(out, "Application: {}", s(&plan["application"]["message"]));
    for w in plan["warnings"].as_array().cloned().unwrap_or_default() {
        let _ = writeln!(out, "\nWarning: {}", s(&w));
    }
    out.push_str("\nNext:\n");
    for n in plan["next"].as_array().cloned().unwrap_or_default() {
        let _ = writeln!(out, "  - {}", s(&n));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_files_are_read_and_appended() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(".env");
        std::fs::write(
            &path,
            "# mine\nexport OPENAI_API_KEY='sk-x'\nTRACELOOP_BASE_URL=http://other:1",
        )
        .unwrap();
        let vars = vec![
            (
                "TRACELOOP_BASE_URL".to_owned(),
                "http://127.0.0.1:4318".to_owned(),
            ),
            (
                "TRACELOOP_HEADERS".to_owned(),
                "x-api-key=ql_secret".to_owned(),
            ),
            ("OTEL_SERVICE_NAME".to_owned(), "my app".to_owned()),
        ];
        let (added, kept) = write_env(&path, &vars).unwrap();
        assert_eq!(added, ["TRACELOOP_HEADERS", "OTEL_SERVICE_NAME"]);
        assert_eq!(kept, ["TRACELOOP_BASE_URL"]);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.starts_with(
                "# mine\nexport OPENAI_API_KEY='sk-x'\nTRACELOOP_BASE_URL=http://other:1\n# Qulight"
            ),
            "{text}"
        );
        assert!(
            text.ends_with("TRACELOOP_HEADERS=x-api-key=ql_secret\nOTEL_SERVICE_NAME=\"my app\"\n"),
            "{text}"
        );
        let lines = env_lines(&text);
        assert_eq!(key_in(&lines).as_deref(), Some("ql_secret"));
        // Nothing new: the file is left alone.
        let (added, _) = write_env(&path, &vars).unwrap();
        assert!(added.is_empty(), "not empty");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    }

    #[test]
    fn keys_in_header_variables() {
        let lines =
            env_lines("OTEL_EXPORTER_OTLP_HEADERS=\"authorization=Bearer%20ql_a,x-other=1\"\n");
        assert_eq!(key_in(&lines).as_deref(), Some("ql_a"));
        assert_eq!(
            key_in(&env_lines("TRACELOOP_HEADERS=x-api-key=<an ingest key>\n")),
            None
        );
        assert_eq!(key_in(&env_lines("OTHER=x-api-key=ql_b\n")), None);
    }

    #[test]
    fn loopback_hosts() {
        assert!(loopback("http://127.0.0.1:4318"));
        assert!(loopback("http://localhost:4318/"));
        assert!(loopback("http://[::1]:4318"));
        assert!(!loopback("https://qulight.example.com"));
        assert!(!loopback("http://127.0.0.1@evil.example"));
    }

    #[test]
    fn gitignore_check() {
        let tmp = tempfile::tempdir().unwrap();
        let env = tmp.path().join(".env");
        assert_eq!(env_ignored(tmp.path(), &env), None);
        std::fs::write(tmp.path().join(".gitignore"), "target\n").unwrap();
        assert_eq!(env_ignored(tmp.path(), &env), Some(false));
        std::fs::write(tmp.path().join(".gitignore"), "target\n/.env\n").unwrap();
        assert_eq!(env_ignored(tmp.path(), &env), Some(true));
    }
}
