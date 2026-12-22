//! `qulight delete` and `qulight purge`: deleting stored data through the API.
//!
//! A delete first counts what matches (a dry run on the server), then asks: on the
//! command line it prompts unless `--yes` is given; through MCP it stops at the count
//! unless `yes` is true, so the agent has to ask the user first.

use serde_json::{Map, Value, json};

use crate::client::{Client, Resp, encode};
use crate::commands::Param;
use crate::{Ctx, Failure, Output, Surface, read};

const ADMIN_HINT: &str = "Deletes need a key with scope admin in QULIGHT_API_KEY (the user creates one with `qulight key create <project> --scope admin`), or no key on the server's own machine.";

fn failure(resp: &Resp) -> Failure {
    let message = serde_json::from_slice::<Value>(&resp.body)
        .ok()
        .and_then(|v| v["error"]["message"].as_str().map(str::to_owned))
        .unwrap_or_else(|| resp.text().chars().take(300).collect());
    let hint = if matches!(resp.status, 401 | 403) {
        format!(" {ADMIN_HINT}")
    } else {
        String::new()
    };
    Failure::failed(format!("HTTP {}: {message}.{hint}", resp.status))
}

/// The query string of the parameters that go to the API.
fn query(params: &[Param], args: &Map<String, Value>, dry: bool) -> String {
    let mut out = String::new();
    for p in params.iter().filter(|p| p.api) {
        let Some(v) = args.get(p.name) else { continue };
        let text = match v {
            Value::String(s) => s.clone(),
            Value::Bool(false) => continue,
            other => other.to_string(),
        };
        if p.name == "dry_run" {
            continue;
        }
        out.push(if out.is_empty() { '?' } else { '&' });
        out.push_str(p.name);
        out.push('=');
        out.push_str(&encode(&text));
    }
    if dry {
        out.push(if out.is_empty() { '?' } else { '&' });
        out.push_str("dry_run=true");
    }
    out
}

fn send(client: &Client, method: &str, path: &str) -> Result<Value, Failure> {
    let resp = client.write(method, path)?;
    if !(200..300).contains(&resp.status) {
        return Err(failure(&resp));
    }
    resp.json()
}

fn days_text(v: &Value) -> String {
    let days: Vec<&str> = v["days"]
        .as_array()
        .map_or_else(Vec::new, |d| d.iter().filter_map(Value::as_str).collect());
    match days.len() {
        0 => "no days".to_owned(),
        1..=6 => format!(
            "{} day{} ({})",
            days.len(),
            if days.len() == 1 { "" } else { "s" },
            days.join(", ")
        ),
        n => format!("{n} days ({} to {})", days[0], days[n - 1]),
    }
}

fn traces_text(n: u64) -> String {
    format!("{n} trace{}", if n == 1 { "" } else { "s" })
}

/// The project the server deletes from, for the question (empty when it cannot say).
fn project(client: &Client) -> String {
    client
        .get("/api/v1/me", 64 * 1024)
        .ok()
        .filter(|r| r.status == 200)
        .and_then(|r| r.json().ok())
        .and_then(|v| v["project"].as_str().map(str::to_owned))
        .unwrap_or_default()
}

/// `delete`. `confirm` asks the person at the terminal (it gets the question); it is not
/// called for MCP, which never deletes without `yes`.
pub(crate) fn delete(
    params: &[Param],
    args: &Map<String, Value>,
    ctx: &Ctx<'_>,
    confirm: &mut dyn FnMut(&str) -> bool,
) -> Result<Output, Failure> {
    let client = read::trusted_client(ctx);
    let path = |dry: bool| format!("/api/v1/traces{}", query(params, args, dry));
    let flag = |n: &str| args.get(n).and_then(Value::as_bool) == Some(true);
    let (dry, yes) = (flag("dry_run"), flag("yes"));
    let done = |v: Value| {
        let n = v["traces"].as_u64().unwrap_or(0);
        let head = format!("Deleted {} on {}.", traces_text(n), days_text(&v));
        let human = match v["removed_from_disk_by"].as_str() {
            _ if n == 0 => head,
            Some(t) if !flag("purge") => format!(
                "{head} They are hidden from every view now and removed from disk by {t} (`qulight purge` does it now)."
            ),
            _ => format!("{head} They are removed from disk."),
        };
        Output::local(human, v)
    };
    if yes && !dry {
        return send(&client, "DELETE", &path(false)).map(done);
    }
    let count = send(&client, "DELETE", &path(true))?;
    let n = count["traces"].as_u64().unwrap_or(0);
    let what = format!("{} on {}", traces_text(n), days_text(&count));
    if dry || n == 0 {
        let human = if n == 0 {
            "Nothing matches: nothing to delete.".to_owned()
        } else {
            format!("Would delete {what}. Nothing was deleted (dry run).")
        };
        return Ok(Output::local(human, count));
    }
    if ctx.surface == Surface::Mcp {
        let note = format!(
            "Would delete {what}. Nothing was deleted yet: tell the user the count, and call again with yes=true only once they agree. It cannot be undone."
        );
        return Ok(Output::local(
            note.clone(),
            json!({"dry_run": true, "traces": n, "days": count["days"], "note": note}),
        ));
    }
    let from = match project(&client) {
        p if p.is_empty() => String::new(),
        p => format!(" from project '{p}'"),
    };
    if !confirm(&format!(
        "This deletes {what}{from}. It cannot be undone.\nType 'yes' to delete: "
    )) {
        return Err(Failure::failed("not deleted: the answer was not 'yes'"));
    }
    send(&client, "DELETE", &path(false)).map(done)
}

/// `purge`.
pub(crate) fn purge(
    params: &[Param],
    args: &Map<String, Value>,
    ctx: &Ctx<'_>,
) -> Result<Output, Failure> {
    let client = read::trusted_client(ctx);
    let v = send(
        &client,
        "POST",
        &format!("/api/v1/purge{}", query(params, args, false)),
    )?;
    let human = match v["days"].as_array().map(Vec::len) {
        Some(0) | None => "Nothing to purge: no deleted data waits on disk.".to_owned(),
        Some(_) => format!(
            "Wrote {} again without their deleted traces: they are gone from disk.",
            days_text(&v)
        ),
    };
    Ok(Output::local(human, v))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::{self, COMMANDS};

    #[test]
    fn query_strings_skip_local_flags() {
        let cmd = COMMANDS.iter().find(|c| c.words == "delete").unwrap();
        let mut args = Map::new();
        args.insert("user".into(), json!("u 1"));
        args.insert("yes".into(), json!(true));
        args.insert("purge".into(), json!(false));
        let checked = commands::check_args(cmd, &args, Surface::Cli, true).unwrap();
        let params = cmd.all_params();
        assert_eq!(query(&params, &checked, false), "?user=u%201");
        assert_eq!(query(&params, &checked, true), "?user=u%201&dry_run=true");
    }
}
