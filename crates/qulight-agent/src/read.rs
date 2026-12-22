//! The read commands over the query API: `status`, `traces`, `sessions`, `usage`, `export`.

use std::fmt::Write as _;

use serde_json::{Map, Value, json};

use crate::client::{Client, api_error, encode};
use crate::commands::{Command, Param};
use crate::untrusted::{clean, part};
use crate::{Ctx, Failure, Output, Surface};

/// Default size of text an MCP tool returns, in bytes.
pub(crate) const MCP_DEFAULT_BYTES: usize = 48_000;

/// Largest text an MCP tool returns, in bytes.
pub(crate) const MCP_MAX_BYTES: usize = 1_000_000;

/// Rows per list page for agents when they do not ask for a number.
const MCP_DEFAULT_LIMIT: i64 = 20;

/// Largest answer read for a view (the server answers at most 24 MiB).
const VIEW_LIMIT: u64 = 25 * 1024 * 1024;

pub(crate) fn trusted_client(ctx: &Ctx<'_>) -> Client {
    Client::new(&qulight_hook::Config::load_from(ctx.env))
}

pub(crate) fn client(ctx: &Ctx<'_>) -> Result<Client, Failure> {
    if ctx.surface != Surface::Cli
        || (ctx.env)("QULIGHT_ENDPOINT").is_some_and(|s| !s.trim().is_empty())
    {
        return Ok(trusted_client(ctx));
    }
    let endpoint = (ctx.env)("QULIGHT_TRACE_ENDPOINT").or_else(|| {
        for dir in ctx.cwd.ancestors().take(8) {
            let path = dir.join(".env");
            if let Ok(meta) = std::fs::symlink_metadata(&path) {
                if meta.is_file()
                    && meta.len() <= 128 * 1024
                    && let Ok(text) = std::fs::read_to_string(path)
                {
                    return crate::init::env_lines(&text)
                        .into_iter()
                        .rev()
                        .find(|(key, _)| key == "QULIGHT_TRACE_ENDPOINT")
                        .map(|(_, v)| v);
                }
                break;
            }
            if dir.join(".git").exists() {
                break;
            }
        }
        None
    });
    let (config, _) = crate::init::setup_server(ctx, endpoint.as_deref())?;
    Ok(Client::new(&config))
}

/// The query string for the parameters that go to the API, in table order.
fn query_string(params: &[Param], args: &Map<String, Value>) -> String {
    let mut out = String::new();
    for p in params.iter().filter(|p| p.api) {
        let Some(value) = args.get(p.name) else {
            continue;
        };
        let text = match value {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        out.push(if out.is_empty() { '?' } else { '&' });
        out.push_str(p.name);
        out.push('=');
        out.push_str(&encode(&text));
    }
    out
}

/// Milliseconds since the Unix epoch, now.
pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Turns `range` (`24h`, like the web UI's range buttons) into `from`, in Unix
/// milliseconds, which the API reads.
fn apply_range(args: &mut Map<String, Value>) -> Result<(), Failure> {
    let Some(range) = args.remove("range") else {
        return Ok(());
    };
    if args.contains_key("from") {
        return Err(Failure::usage(
            "give either range or from, not both (range sets from)",
        ));
    }
    let name = range.as_str().unwrap_or_default();
    let Some((_, ms)) = crate::commands::RANGES.iter().find(|(n, _)| *n == name) else {
        return Err(Failure::usage(format!(
            "range must be 1h, 24h, 7d or 30d, not '{name}'"
        )));
    };
    let from = now_ms().saturating_sub(*ms);
    args.insert("from".into(), json!(from.to_string()));
    Ok(())
}

/// The route's path with its path parameter filled in.
fn path_of(cmd: &Command, args: &Map<String, Value>) -> String {
    let route = cmd.route.unwrap_or_default();
    let mut path = route.to_owned();
    for p in cmd.all_params().iter().filter(|p| p.positional) {
        if let Some(v) = args.get(p.name).and_then(Value::as_str) {
            path = path.replace(&format!("{{{}}}", p.name), &encode(v));
        }
    }
    path
}

/// Bytes allowed and the offset asked for, per surface.
fn bounds(args: &Map<String, Value>, surface: Surface) -> (usize, Option<usize>) {
    let offset = args
        .get("offset")
        .and_then(Value::as_i64)
        .map_or(0, |o| usize::try_from(o.max(0)).unwrap_or(0));
    let asked = args
        .get("max_bytes")
        .and_then(Value::as_i64)
        .map(|m| usize::try_from(m.max(1)).unwrap_or(1));
    let max = match surface {
        Surface::Mcp => Some(asked.unwrap_or(MCP_DEFAULT_BYTES).min(MCP_MAX_BYTES)),
        Surface::Cli => asked,
    };
    (offset, max)
}

/// Cuts the text to the part asked for and records where the next part starts. Does
/// nothing when no part was asked for (the command line without `--offset` or
/// `--max-bytes`).
fn apply_part(output: &mut Output, args: &Map<String, Value>, surface: Surface) {
    let (offset, max) = bounds(args, surface);
    if offset == 0 && max.is_none() {
        return;
    }
    let (slice, next) = part(&output.machine, offset, max);
    let slice = slice.to_owned();
    output.human.clone_from(&slice);
    output.machine = slice;
    if let Some(n) = next {
        output.meta.insert("next_offset".into(), json!(n));
        output.meta.insert("truncated".into(), json!(true));
    }
}

/// `traces list`, `traces show`, `sessions list`, `sessions show`, `usage`.
pub(crate) fn query(
    cmd: &Command,
    args: &Map<String, Value>,
    ctx: &Ctx<'_>,
) -> Result<Output, Failure> {
    let params = cmd.all_params();
    let mut args = args.clone();
    apply_range(&mut args)?;
    let view = cmd.words.ends_with(" show");
    let list = cmd.words.ends_with(" list");
    if list && ctx.surface == Surface::Mcp && !args.contains_key("limit") {
        args.insert("limit".into(), json!(MCP_DEFAULT_LIMIT));
    }
    // A session read in pages is JSON (the API pages JSON only), as in the web UI.
    let paged = args.contains_key("limit") || args.contains_key("cursor");
    let markdown = view
        && match args.get("format").and_then(Value::as_str) {
            Some(f) => f != "json",
            None => !paged,
        };
    if view {
        args.insert(
            "format".into(),
            json!(if markdown { "markdown" } else { "json" }),
        );
    }
    let mut path = path_of(cmd, &args);
    path.push_str(&query_string(&params, &args));
    let client = client(ctx)?;
    let resp = client.get(&path, VIEW_LIMIT)?;
    if !(200..300).contains(&resp.status) {
        return Err(api_error(&resp));
    }
    let mut output = Output {
        untrusted: true,
        ..Output::default()
    };
    if markdown {
        let text = clean(&resp.text());
        output.human.clone_from(&text);
        output.machine = text;
        apply_part(&mut output, &args, ctx.surface);
        return Ok(output);
    }
    let mut value = resp.json()?;
    if list && let Some(by) = args.get("sort").and_then(Value::as_str) {
        let asc = args.get("order").and_then(Value::as_str) == Some("asc");
        sort_rows(&mut value, by, asc);
    }
    if view {
        if let Some(next) = value.get("next_cursor").filter(|v| !v.is_null()) {
            output.meta.insert("next_cursor".into(), next.clone());
        }
        output.human = serde_json::to_string_pretty(&value).unwrap_or_default();
        output.machine = value.to_string();
        // Parts are cut from the compact text, and `--json` then prints that part.
        let (offset, max) = bounds(&args, ctx.surface);
        if offset == 0 && max.is_none() {
            output.json = Some(value);
        }
        apply_part(&mut output, &args, ctx.surface);
        return Ok(output);
    }
    for key in ["next_cursor", "partial", "search_path"] {
        if let Some(v) = value.get(key).filter(|v| !v.is_null()) {
            output.meta.insert(key.into(), v.clone());
        }
    }
    output.human = if cmd.words == "usage" {
        usage_table(&value)
    } else {
        list_table(&value, cmd.words.starts_with("sessions"))
    };
    output.machine = value.to_string();
    output.json = Some(value);
    // A page is bounded by its limit; a cut keeps an agent's context bounded all the same.
    let (_, max) = bounds(&args, ctx.surface);
    if let Some(max) = max
        && output.machine.len() > max
    {
        let (slice, _) = part(&output.machine, 0, Some(max));
        let end = slice.len();
        output.machine.truncate(end);
        output.meta.insert("truncated".into(), json!(true));
    }
    Ok(output)
}

/// Sorts the rows of a list page by a column; rows with the same value keep their order.
fn sort_rows(value: &mut Value, by: &str, asc: bool) {
    let Some(rows) = value.get_mut("data").and_then(Value::as_array_mut) else {
        return;
    };
    let num = |r: &Value| -> f64 {
        match by {
            "spans" => r["span_count"].as_f64(),
            "duration" => r["duration_ms"].as_f64(),
            "tokens" => r["usage"]["total_tokens"].as_f64(),
            "cost" => r["cost_usd"].as_f64(),
            "errors" => r["error_count"].as_f64(),
            _ => None,
        }
        .unwrap_or(-1.0)
    };
    let text = |r: &Value| -> String {
        let field = if by == "start" {
            "start_time"
        } else if r.get("name").is_some() {
            "name"
        } else {
            "session_id"
        };
        r[field].as_str().unwrap_or("").to_lowercase()
    };
    rows.sort_by(|a, b| {
        let o = if matches!(by, "start" | "name") {
            text(a).cmp(&text(b))
        } else {
            num(a).total_cmp(&num(b))
        };
        if asc { o } else { o.reverse() }
    });
}

fn short(text: &str, width: usize) -> String {
    let text = clean(text).replace(['\n', '\t'], " ");
    if text.chars().count() <= width {
        return text;
    }
    let mut out: String = text.chars().take(width.saturating_sub(1)).collect();
    out.push('~');
    out
}

fn tokens(v: &Value) -> u64 {
    v["usage"]["total_tokens"].as_u64().unwrap_or(0)
}

fn dollars(c: f64) -> String {
    if c > 0.0 && c < 0.0001 {
        "<$0.0001".into()
    } else {
        format!("${c:.4}")
    }
}

pub(crate) fn cost(v: &Value) -> String {
    let missing = v["unpriced_count"].as_u64().unwrap_or_default();
    let calls = v["cost_call_count"].as_u64().unwrap_or_default();
    if v["pricing_incomplete"] == true && missing == 0 {
        return v["cost_usd"].as_f64().filter(|&c| c != 0.0).map_or_else(
            || "coverage unavailable".to_owned(),
            |c| format!("{} (coverage unavailable)", dollars(c)),
        );
    }
    if missing > 0 && missing == calls {
        return "missing usage or price".to_owned();
    }
    let suffix = if missing > 0 { " (partial)" } else { "" };
    v["cost_usd"]
        .as_f64()
        .map_or_else(|| "-".to_owned(), |c| format!("{}{suffix}", dollars(c)))
}

fn list_table(value: &Value, sessions: bool) -> String {
    let rows = value["data"].as_array().cloned().unwrap_or_default();
    let mut out = String::new();
    if rows.is_empty() {
        out.push_str("Nothing found in the range (default: the last 7 days).\n");
    } else {
        let id = if sessions { "SESSION" } else { "TRACE" };
        let _ = writeln!(
            out,
            "{:<20} {:<32} {:<28} {:<22} {:>9} {:>10} STATUS",
            "START (UTC)",
            id,
            if sessions { "TRACES" } else { "NAME" },
            "MODELS",
            "TOKENS",
            "COST"
        );
        for r in &rows {
            let start = r["start_time"].as_str().unwrap_or("").replace('T', " ");
            let start: String = start.chars().take(19).collect();
            let id = if sessions {
                r["session_id"].as_str().unwrap_or("")
            } else {
                r["trace_id"].as_str().unwrap_or("")
            };
            let second = if sessions {
                r["trace_count"].to_string()
            } else {
                let name = r["name"].as_str().unwrap_or("");
                r["agents"]
                    .get(0)
                    .and_then(Value::as_str)
                    .filter(|s| *s != name)
                    .map_or_else(|| name.to_owned(), |agent| format!("{agent} / {name}"))
            };
            let models: Vec<&str> = r["models"]
                .as_array()
                .map_or_default(|m| m.iter().filter_map(Value::as_str).collect());
            let _ = writeln!(
                out,
                "{:<20} {:<32} {:<28} {:<22} {:>9} {:>10} {}",
                start,
                short(id, 32),
                short(&second, 28),
                short(&models.join(","), 22),
                tokens(r),
                cost(r),
                if r["recovered"] == true {
                    "recovered"
                } else {
                    r["status"].as_str().unwrap_or("")
                }
            );
            if let Some(prompt) = r["prompt_preview"].as_str() {
                let _ = writeln!(out, "  {}", clean(prompt));
            }
        }
    }
    if let Some(next) = value["next_cursor"].as_str() {
        let _ = writeln!(out, "\nNext page: --cursor {next}");
    }
    match value["search_path"].as_str() {
        Some("word_index") => out.push_str("Text search: whole words, with the word index.\n"),
        Some("read") => out.push_str("Text search: read the content (no word index used).\n"),
        _ => {}
    }
    if value["partial"].as_bool() == Some(true) {
        out.push_str("The search ran out of time on this page: ask for the next page to go on.\n");
    }
    out
}

fn usage_table(value: &Value) -> String {
    let mut out = String::new();
    let total = &value["total"];
    let traces = total
        .get("trace_count")
        .map_or_else(String::new, |n| format!("{n} traces, "));
    let _ = writeln!(
        out,
        "{} to {}: {traces}{} spans, {} model calls, {} errors, {} tokens ({} in, {} out, {} cache read), {}",
        value["from"].as_str().unwrap_or(""),
        value["to"].as_str().unwrap_or(""),
        total["span_count"],
        total["llm_call_count"],
        total["error_count"],
        tokens(total),
        total["usage"]["input_tokens"],
        total["usage"]["output_tokens"],
        total["usage"]["cache_read_tokens"].as_u64().unwrap_or(0),
        cost(total)
    );
    let groups = value["groups"].as_array().cloned().unwrap_or_default();
    if !groups.is_empty() {
        let two = groups.iter().any(|g| g.get("key2").is_some());
        let _ = writeln!(
            out,
            "\n{:<30} {}{:>8} {:>9} {:>8} {:>12} {:>12}",
            "GROUP",
            if two {
                format!("{:<30} ", "GROUP 2")
            } else {
                String::new()
            },
            "TRACES",
            "SPANS",
            "CALLS",
            "TOKENS",
            "COST"
        );
        for g in &groups {
            let second = if two {
                format!("{:<30} ", short(g["key2"].as_str().unwrap_or(""), 30))
            } else {
                String::new()
            };
            let _ = writeln!(
                out,
                "{:<30} {second}{:>8} {:>9} {:>8} {:>12} {:>12}",
                short(g["key"].as_str().unwrap_or(""), 30),
                g["trace_count"],
                g["span_count"],
                g["llm_call_count"],
                tokens(g),
                cost(g)
            );
        }
    }
    out
}

pub(crate) fn doctor(args: &Map<String, Value>, ctx: &Ctx<'_>) -> Result<Output, Failure> {
    let status = status(ctx)?;
    let mut report = status.json.unwrap_or_default();
    let mut human = status.human;
    let mut tips = Vec::new();
    if report["healthy"] != true {
        tips.push("Check that the server is running and the endpoint and protocol match.");
    } else if report["can_read"] != true {
        tips.push(
            "Use a project read key to inspect traces. Keep the ingest key in the application.",
        );
    } else {
        if report["api_key_set"] == false {
            tips.push("Keyless access is active. On a shared machine set auth=required and issue separate project keys.");
        }
        let c = client(ctx)?;
        let get = |p: &str| {
            c.get_within(p, 512 * 1024, std::time::Duration::from_secs(5))
                .ok()
                .filter(|r| r.status == 200 && !r.truncated)
                .and_then(|r| serde_json::from_slice::<Value>(&r.body).ok())
        };
        let service = args.get("service").and_then(Value::as_str);
        if let Some(svc) = service {
            report["service"] = json!(svc);
            let _ = writeln!(human, "  Service: {}", clean(svc));
        }
        let filter = service.map_or_else(String::new, |v| format!("&service={}", encode(v)));
        if let Some(v) = get(&format!("/api/v1/traces?limit=5{filter}")) {
            let recent = v["data"]
                .as_array()
                .and_then(|rows| rows.iter().find(|r| r["name"] != "qulight init check"))
                .and_then(|r| r["start_time"].as_str());
            report["latest_trace_start"] = json!(recent);
            let _ = writeln!(
                human,
                "  Recent trace start (7 days, latest five): {}",
                clean(recent.unwrap_or("none"))
            );
            if recent.is_none() {
                tips.push("No application trace in the sample. Check the project, service, time range and exporter flush. Run init --check separately to test storage.");
            }
        } else {
            tips.push("Trace lookup unavailable. Retry or inspect the server log.");
        }
        if let Some(v) = get("/v1/storage") {
            let wal = &v["wal"];
            report["backlog_bytes"] = wal["backlog_bytes"].clone();
            report["spans_past_retention"] = v["spans_past_retention"].clone();
            report["days_dropped_for_size"] = v["days_dropped_for_size"].clone();
            if let Some(b) = wal["backlog_bytes"].as_u64() {
                let _ = writeln!(human, "  Write backlog: {b} bytes");
                if b > 0 {
                    tips.push("Accepted data may still be processing. Check storage again if the backlog grows.");
                }
            }
            if v["spans_past_retention"].as_u64().unwrap_or_default() > 0
                || v["days_dropped_for_size"].as_u64().unwrap_or_default() > 0
            {
                tips.push(
                    "Retention has discarded data. Check the sender clock, age limit and size cap.",
                );
            }
            if v["last_error"].is_string() {
                tips.push("Storage reported an error. Inspect server logs.");
            }
        } else {
            tips.push("Storage diagnostics unavailable for this key or server.");
        }
        tips.push("Exporter failures before delivery are invisible here. Check SDK logs for authentication, size or retry errors.");
    }
    for tip in &tips {
        let _ = writeln!(human, "  - {tip}");
    }
    report["next"] = json!(tips);
    Ok(Output::local(human, report))
}

fn build_note(version: Option<&str>, revision: Option<&str>) -> Option<&'static str> {
    if version.is_some_and(|v| v != env!("CARGO_PKG_VERSION"))
        || revision.is_some_and(|r| crate::REVISION != "unknown" && r != crate::REVISION)
    {
        Some(
            "CLI and server builds differ. Confirm the endpoint and restart with the intended binary.",
        )
    } else if revision.is_none() || crate::REVISION == "unknown" {
        Some("Cannot compare builds. The server or CLI has no revision information.")
    } else {
        None
    }
}

/// `status`: is the server reachable, which version, which project, does it need a key.
pub(crate) fn status(ctx: &Ctx<'_>) -> Result<Output, Failure> {
    let client = client(ctx)?;
    let endpoint = client.shown();
    let health = client.get_within("/health", 4096, std::time::Duration::from_secs(5));
    let Ok(health) = health else {
        let message = health.err().map_or_default(|f| f.message);
        let human = format!("Qulight Observability at {endpoint}: not reachable.\n{message}\n");
        return Ok(Output::local(
            human,
            json!({
                "endpoint": endpoint,
                "reachable": false,
                "error": message,
                "start_command": "qulight serve",
            }),
        ));
    };
    let healthy = health.status == 200;
    let me = client.get_within("/api/v1/me", 64 * 1024, std::time::Duration::from_secs(10))?;
    let (project, version, revision, reads) = if me.status == 200 {
        let v = me.json()?;
        (
            v["project"].as_str().map(str::to_owned),
            v["version"].as_str().map(str::to_owned),
            v["revision"]
                .as_str()
                .filter(|s| s.len() == 12 && s.bytes().all(|c| c.is_ascii_hexdigit()))
                .map(str::to_owned),
            "yes".to_owned(),
        )
    } else {
        (None, None, None, api_error(&me).message)
    };
    let mut human = format!(
        "Qulight Observability at {endpoint}: {}\n",
        if healthy {
            "running"
        } else {
            "answering, but not healthy"
        }
    );
    let _ = writeln!(
        human,
        "  health:   {}",
        clean(health.text().lines().next().unwrap_or(""))
    );
    if let Some(v) = &version {
        let _ = writeln!(human, "  version:  {v}");
    }
    let local = crate::REVISION;
    let release = env!("CARGO_PKG_VERSION");
    let build_warning = if me.status == 200 {
        build_note(version.as_deref(), revision.as_deref())
    } else {
        None
    };
    let _ = writeln!(
        human,
        "  revision: {} (CLI {release} {local})",
        revision.as_deref().unwrap_or("unknown")
    );
    if let Some(w) = build_warning {
        let _ = writeln!(human, "  Warning: {w}");
    }
    let _ = writeln!(
        human,
        "  api key:  {}",
        if client.has_key() {
            "set (QULIGHT_API_KEY or hook.toml)"
        } else {
            "not set"
        }
    );
    let access = serde_json::from_slice::<Value>(&me.body).unwrap_or_default()["access"].clone();
    if let Some(a) = access.as_str() {
        let _ = writeln!(human, "  access:   {}", clean(a));
    }
    match &project {
        Some(p) => {
            let _ = writeln!(human, "  reads:    project '{p}'");
        }
        None => {
            let _ = writeln!(human, "  reads:    {reads}");
        }
    }
    Ok(Output::local(
        human,
        json!({
            "endpoint": endpoint,
            "reachable": true,
            "healthy": healthy,
            "health": health.text().lines().next().unwrap_or(""),
            "version": version,
            "revision":revision,"cli_version":release,"cli_revision":local,"build_warning":build_warning,
            "api_key_set": client.has_key(),
            "project": project,
            "can_read": me.status == 200,"access":access,
            "read_error": if me.status == 200 { Value::Null } else { json!(reads) },
        }),
    ))
}

/// `export`: streamed to a file or standard output on the command line, cut to a part for
/// agents.
pub(crate) fn export(
    cmd: &Command,
    args: &Map<String, Value>,
    ctx: &Ctx<'_>,
) -> Result<Output, Failure> {
    let format = args
        .get("format")
        .and_then(Value::as_str)
        .unwrap_or("jsonl");
    if format == "parquet" && ctx.surface == Surface::Mcp {
        return Err(Failure::usage(
            "parquet is binary: export it on the command line with `qulight export --format parquet --out spans.parquet`",
        ));
    }
    let mut args = args.clone();
    apply_range(&mut args)?;
    let args = &args;
    let mut path = path_of(cmd, args);
    path.push_str(&query_string(&cmd.all_params(), args));
    let (offset, max) = bounds(args, ctx.surface);
    let limit = max.map_or(VIEW_LIMIT, |m| (offset + m) as u64 + 1);
    let client = client(ctx)?;
    let resp = client.get(&path, limit)?;
    if !(200..300).contains(&resp.status) {
        return Err(api_error(&resp));
    }
    let text = clean(&String::from_utf8_lossy(&resp.body));
    let (slice, next) = part(&text, offset, max);
    let mut output = Output {
        human: slice.to_owned(),
        machine: slice.to_owned(),
        untrusted: true,
        ..Output::default()
    };
    if next.is_some() || resp.truncated {
        output.meta.insert("truncated".into(), json!(true));
        output.meta.insert(
            "next_offset".into(),
            json!(next.unwrap_or(offset + slice.len())),
        );
    }
    Ok(output)
}

/// `export` on the command line without a size limit: copies the stream as it comes.
pub(crate) fn export_stream(
    cmd: &Command,
    args: &Map<String, Value>,
    ctx: &Ctx<'_>,
    out: &mut dyn std::io::Write,
) -> Result<u64, Failure> {
    let mut args = args.clone();
    apply_range(&mut args)?;
    let mut path = path_of(cmd, &args);
    path.push_str(&query_string(&cmd.all_params(), &args));
    client(ctx)?.get_to(&path, out)
}

/// `storage`: disk use, the size cap and retention, from `GET /v1/storage` (the web UI's
/// Storage view).
#[allow(
    clippy::cast_precision_loss,
    reason = "a share in percent, shown without decimals"
)]
pub(crate) fn storage(ctx: &Ctx<'_>) -> Result<Output, Failure> {
    let resp = client(ctx)?.get("/v1/storage", 4 * 1024 * 1024)?;
    if !(200..300).contains(&resp.status) {
        return Err(api_error(&resp));
    }
    let v = resp.json()?;
    let size = |b: &Value| b.as_u64().map_or_else(|| "-".to_owned(), bytes);
    let mut human = String::new();
    let used = if v["store_local_bytes"].is_null() {
        &v["local_bytes"]
    } else {
        &v["store_local_bytes"]
    };
    let cap = match v["retention_max_bytes"].as_u64() {
        None => "no size cap".to_owned(),
        Some(c) => {
            let auto = if v["retention_max_bytes_setting"] == "auto" {
                ", auto"
            } else {
                ""
            };
            let share = used
                .as_u64()
                .map_or_default(|u| format!(", {:.0}% used", u as f64 * 100.0 / c.max(1) as f64));
            format!("size cap {}{auto}{share}", bytes(c))
        }
    };
    let _ = writeln!(
        human,
        "Used {} ({cap}), remote {}, {} days deleted for size, write-ahead log {}",
        size(used),
        size(&v["remote_bytes"]),
        v["days_dropped_for_size"].as_u64().unwrap_or(0),
        size(&v["wal"]["backlog_bytes"])
    );
    let projects = v["projects"].as_array().cloned().unwrap_or_default();
    if !projects.is_empty() {
        let _ = writeln!(
            human,
            "\n{:<24} {:>10} {:>10} {:>10} {:>5} {:<9} {:<10} NEWEST",
            "PROJECT", "LOCAL", "CAP", "REMOTE", "DAYS", "KEEPS", "OLDEST"
        );
        for p in &projects {
            let name = p["project"]
                .as_str()
                .map_or_else(|| p["project_id"].to_string(), str::to_owned);
            let keeps = p["retention_days"]
                .as_u64()
                .map_or_else(|| "all days".to_owned(), |d| format!("{d} days"));
            let _ = writeln!(
                human,
                "{:<24} {:>10} {:>10} {:>10} {:>5} {:<9} {:<10} {}",
                short(&name, 24),
                size(&p["local_bytes"]),
                p["retention_max_bytes"]
                    .as_u64()
                    .map_or_else(|| "-".to_owned(), bytes),
                size(&p["remote_bytes"]),
                p["days"].as_array().map_or(0, Vec::len),
                keeps,
                p["oldest_day"].as_str().unwrap_or(""),
                p["newest_day"].as_str().unwrap_or("")
            );
        }
    }
    let mut output = Output::local(human, v);
    // Project names are chosen by whoever made the key.
    output.untrusted = true;
    Ok(output)
}

/// Bytes as a short size: 512 B, 3.4 MiB.
#[allow(clippy::cast_precision_loss, reason = "a size shown with one decimal")]
fn bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut x = n as f64;
    let mut i = 0;
    while x >= 1024.0 && i < UNITS.len() - 1 {
        x /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{n} B")
    } else {
        format!("{x:.1} {}", UNITS[i])
    }
}

/// Most spans an MCP `tail` returns by default, and at most.
const TAIL_DEFAULT_LIMIT: u64 = 200;
const TAIL_MAX_LIMIT: u64 = 2000;
/// Seconds an MCP `tail` waits by default, and at most.
const TAIL_DEFAULT_SECONDS: u64 = 10;
const TAIL_MAX_SECONDS: u64 = 60;

/// Reads the live tail and hands each batch of spans to `each`, until `each` says stop,
/// the time is up, or (without a time limit) the user stops the program. The server ends
/// a stream after 10 minutes; it is opened again, as the web UI does.
pub(crate) fn tail_each(
    cmd: &Command,
    args: &Map<String, Value>,
    ctx: &Ctx<'_>,
    seconds: Option<u64>,
    each: &mut dyn FnMut(&[Value], u64) -> bool,
) -> Result<(), Failure> {
    let path = format!(
        "{}{}",
        cmd.route.unwrap_or_default(),
        query_string(&cmd.all_params(), args)
    );
    let client = client(ctx)?;
    let deadline = seconds.map(|s| std::time::Instant::now() + std::time::Duration::from_secs(s));
    loop {
        let left = deadline.map(|d| d.saturating_duration_since(std::time::Instant::now()));
        if left.is_some_and(|l| l.is_zero()) {
            return Ok(());
        }
        let (status, reader) = client.stream(&path, left)?;
        if !(200..300).contains(&status) {
            let mut body = Vec::new();
            let _ =
                std::io::Read::read_to_end(&mut std::io::Read::take(reader, 64 * 1024), &mut body);
            return Err(api_error(&crate::client::Resp {
                status,
                body,
                truncated: false,
            }));
        }
        let mut event = String::new();
        let mut data = String::new();
        for line in std::io::BufRead::lines(std::io::BufReader::new(reader)) {
            let Ok(line) = line else {
                // A read cut by the time limit is the normal end.
                break;
            };
            if let Some(v) = line.strip_prefix("event:") {
                v.trim().clone_into(&mut event);
            } else if let Some(v) = line.strip_prefix("data:") {
                data.push_str(v.trim());
            } else if line.is_empty() && !data.is_empty() {
                let v: Value = serde_json::from_str(&data).unwrap_or(Value::Null);
                data.clear();
                let go_on = match event.as_str() {
                    "spans" => each(v.as_array().map_or(&[], Vec::as_slice), 0),
                    "lost" => each(&[], v["spans"].as_u64().unwrap_or(0)),
                    _ => true,
                };
                if !go_on {
                    return Ok(());
                }
            }
            if deadline.is_some_and(|d| std::time::Instant::now() >= d) {
                return Ok(());
            }
        }
        if deadline.is_none() {
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
    }
}

/// One span of the tail as a line of the table.
pub(crate) fn tail_row(r: &Value) -> String {
    let start = r["start_time"].as_str().unwrap_or("").replace('T', " ");
    let start: String = start.chars().take(23).collect();
    let tokens = r["input_tokens"].as_u64().unwrap_or(0) + r["output_tokens"].as_u64().unwrap_or(0);
    format!(
        "{:<24} {:<6} {:<28} {:<8} {:<22} {:>9} {:>10} {}",
        start,
        r["status"].as_str().unwrap_or(""),
        short(r["name"].as_str().unwrap_or(""), 28),
        short(r["kind"].as_str().unwrap_or(""), 8),
        short(r["model"].as_str().unwrap_or(""), 22),
        tokens,
        cost(r),
        r["trace_id"].as_str().unwrap_or("")
    )
}

/// The header of the tail table.
pub(crate) fn tail_header() -> String {
    format!(
        "{:<24} {:<6} {:<28} {:<8} {:<22} {:>9} {:>10} TRACE",
        "START (UTC)", "STATUS", "NAME", "KIND", "MODEL", "TOKENS", "COST"
    )
}

/// `tail` as a tool call (or with `--json` / a time limit on the command line): waits a
/// bounded time and returns the spans that came.
pub(crate) fn tail(
    cmd: &Command,
    args: &Map<String, Value>,
    ctx: &Ctx<'_>,
) -> Result<Output, Failure> {
    let num = |k: &str| {
        args.get(k)
            .and_then(Value::as_i64)
            .map(|n| u64::try_from(n.max(1)).unwrap_or(1))
    };
    let seconds = match ctx.surface {
        Surface::Mcp => Some(
            num("seconds")
                .unwrap_or(TAIL_DEFAULT_SECONDS)
                .min(TAIL_MAX_SECONDS),
        ),
        Surface::Cli => num("seconds"),
    };
    let limit = match ctx.surface {
        Surface::Mcp => num("limit")
            .unwrap_or(TAIL_DEFAULT_LIMIT)
            .min(TAIL_MAX_LIMIT),
        Surface::Cli => num("limit").unwrap_or(u64::MAX),
    };
    let mut spans: Vec<Value> = Vec::new();
    let mut lost = 0;
    tail_each(cmd, args, ctx, seconds, &mut |batch, l| {
        lost += l;
        for s in batch {
            if spans.len() as u64 >= limit {
                break;
            }
            spans.push(s.clone());
        }
        (spans.len() as u64) < limit
    })?;
    let mut human = String::new();
    if spans.is_empty() {
        let _ = writeln!(human, "No new spans in {} s.", seconds.unwrap_or_default());
    } else {
        let _ = writeln!(human, "{}", tail_header());
        for s in &spans {
            let _ = writeln!(human, "{}", tail_row(s));
        }
    }
    if lost > 0 {
        let _ = writeln!(human, "{lost} spans dropped: the reader was too slow.");
    }
    let v = json!({ "spans": spans, "lost": lost, "seconds": seconds });
    let mut output = Output::local(human, v);
    output.untrusted = true;
    let (_, max) = bounds(args, ctx.surface);
    if let Some(max) = max
        && output.machine.len() > max
    {
        let (slice, _) = part(&output.machine, 0, Some(max));
        let end = slice.len();
        output.machine.truncate(end);
        output.meta.insert("truncated".into(), json!(true));
    }
    Ok(output)
}
