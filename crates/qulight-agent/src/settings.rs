//! `qulight settings show` and `qulight settings set`: the server's TOML config file. There
//! is no live admin API: a change is written to the file, checked the way `qulight serve`
//! reads it, and applies at the next start.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use crate::{Ctx, Failure, Output, Surface};

/// Settings that hold secrets: never shown.
const SECRET: &[&str] = &["s3_secret_access_key"];

/// Settings an agent may not change: who may send and read data (auth and the listen
/// addresses), where stored data goes, credentials and release checks or installation.
const CLI_ONLY: &[&str] = &[
    "data_dir",
    "retention_days",
    "project_retention_days",
    "retention_max_bytes",
    "project_retention_max_bytes",
    "tier_after_days",
    "auth",
    "updates",
    "http_listen",
    "grpc_listen",
    "s3_bucket",
    "s3_endpoint",
    "s3_access_key_id",
    "s3_secret_access_key",
];

fn config_path(args: &Map<String, Value>, ctx: &Ctx<'_>) -> Result<PathBuf, Failure> {
    if let Some(p) = args.get("config").and_then(Value::as_str) {
        return Ok(ctx.cwd.join(p));
    }
    if let Some(p) = (ctx.env)("QULIGHT_CONFIG").filter(|p| !p.is_empty()) {
        return Ok(PathBuf::from(p));
    }
    qulight_ingest::config::default_config_path(|name| (ctx.env)(name))
        .ok_or_else(|| Failure::failed("no user config folder is known here: pass --config <FILE>"))
}

fn read_file(path: &Path) -> Result<Option<String>, Failure> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(Failure::failed(format!("{}: {e}", path.display()))),
    }
}

/// A TOML value as `qulight serve` reads it: tables as `name=value` lists.
fn plain(v: &toml::Value) -> String {
    match v {
        toml::Value::String(s) => s.clone(),
        toml::Value::Integer(i) => i.to_string(),
        toml::Value::Float(f) => f.to_string(),
        toml::Value::Boolean(b) => b.to_string(),
        toml::Value::Datetime(d) => d.to_string(),
        toml::Value::Array(a) => a.iter().map(plain).collect::<Vec<_>>().join(","),
        toml::Value::Table(t) => t
            .iter()
            .map(|(k, v)| format!("{k}={}", plain(v)))
            .collect::<Vec<_>>()
            .join(","),
    }
}

fn default_of(help: &str) -> &str {
    help.rsplit_once("[default: ")
        .map_or("", |(_, d)| d.trim_end_matches(']'))
}

/// `settings show`.
pub(crate) fn show(args: &Map<String, Value>, ctx: &Ctx<'_>) -> Result<Output, Failure> {
    let path = config_path(args, ctx)?;
    let text = read_file(&path)?;
    let table: BTreeMap<String, toml::Value> = match &text {
        Some(t) => {
            toml::from_str(t).map_err(|e| Failure::failed(format!("{}: {e}", path.display())))?
        }
        None => BTreeMap::new(),
    };
    let mut rows = Vec::new();
    let mut human = format!(
        "Config file: {}{}\n\n",
        path.display(),
        if text.is_none() {
            " (not found: defaults)"
        } else {
            ""
        }
    );
    let _ = writeln!(human, "{:<26} {:<28} SOURCE", "SETTING", "VALUE");
    for s in qulight_ingest::settings() {
        let secret = SECRET.contains(&s.file);
        let (value, source) = if let Some(v) = (ctx.env)(s.env).filter(|v| !v.is_empty()) {
            (v, format!("environment {}", s.env))
        } else if let Some(v) = table.get(s.file) {
            let v = plain(v);
            (v, "config file".to_owned())
        } else {
            (default_of(s.help).to_owned(), "default".to_owned())
        };
        let value = if secret && source != "default" {
            "(set, hidden)".to_owned()
        } else {
            value
        };
        let _ = writeln!(human, "{:<26} {:<28} {source}", s.file, value);
        rows.push(json!({
            "key": s.file,
            "value": value,
            "source": source,
            "env": s.env,
            "flag": s.flag,
            "help": s.help,
        }));
    }
    let unknown: Vec<&String> = table
        .keys()
        .filter(|k| !qulight_ingest::settings().any(|s| s.file == k.as_str()))
        .collect();
    if !unknown.is_empty() {
        let _ = writeln!(
            human,
            "\nUnknown keys in the file (qulight serve stops on them): {}",
            unknown
                .iter()
                .map(|k| k.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    human.push_str("\nFlags of `qulight serve` win over all of these.\n");
    Ok(Output::local(
        human,
        json!({
            "config_file": path.display().to_string(),
            "exists": text.is_some(),
            "settings": rows,
            "unknown_keys": unknown,
        }),
    ))
}

/// A value as TOML: numbers and booleans bare, `project=days` and `project=size` lists as
/// an inline table, everything else as a string.
fn toml_value(key: &str, value: &str) -> String {
    let v = value.trim();
    if key == "project_retention_days" || key == "project_retention_max_bytes" {
        let parts: Vec<String> = v
            .split(',')
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(|p| match p.split_once('=') {
                Some((name, n)) => {
                    let n = n.trim();
                    let n = if n.parse::<i64>().is_ok() {
                        n.to_owned()
                    } else {
                        toml_string(n)
                    };
                    format!("{} = {n}", toml_string(name.trim()))
                }
                None => p.to_owned(),
            })
            .collect();
        return format!("{{ {} }}", parts.join(", "));
    }
    if v.parse::<i64>().is_ok() || v == "true" || v == "false" {
        return v.to_owned();
    }
    toml_string(v)
}

fn toml_string(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                let _ = write!(out, "\\u{:04X}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The file with `key = value` set: the key's top-level line replaced, else a line added
/// before the first table header (or at the end). Every other line is kept as it was.
pub(crate) fn edit(text: &str, key: &str, line: &str) -> Result<String, Failure> {
    let mut lines: Vec<&str> = text.lines().collect();
    let mut first_table = None;
    let mut found = None;
    for (i, l) in lines.iter().enumerate() {
        let t = l.trim_start();
        if t.starts_with('[') {
            if t.trim_matches(|c: char| c == '[' || c == ']' || c.is_whitespace()) == key {
                return Err(Failure::failed(format!(
                    "{key} is a [{key}] table in the file: edit it there by hand"
                )));
            }
            first_table.get_or_insert(i);
            continue;
        }
        if first_table.is_none()
            && let Some((k, _)) = t.split_once('=')
            && k.trim().trim_matches('"') == key
        {
            found = Some(i);
        }
    }
    match (found, first_table) {
        (Some(i), _) => lines[i] = line,
        (None, Some(i)) => lines.insert(i, line),
        (None, None) => lines.push(line),
    }
    let mut out = lines.join("\n");
    out.push('\n');
    Ok(out)
}

/// `settings set <key> <value>`.
pub(crate) fn set(args: &Map<String, Value>, ctx: &Ctx<'_>) -> Result<Output, Failure> {
    let key = args.get("key").and_then(Value::as_str).unwrap_or_default();
    let value = args
        .get("value")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let Some(setting) = qulight_ingest::settings().find(|s| s.file == key) else {
        let known: Vec<&str> = qulight_ingest::settings().map(|s| s.file).collect();
        return Err(Failure::usage(format!(
            "unknown setting '{key}' (known: {})",
            known.join(", ")
        )));
    };
    if ctx.surface == Surface::Mcp && CLI_ONLY.contains(&key) {
        return Err(Failure::usage(format!(
            "{key} can only be set on the command line (`qulight settings set {key} ...`): it controls access, storage, credentials or updates"
        )));
    }
    if value.contains('\n') {
        return Err(Failure::usage("a value is one line"));
    }
    let path = config_path(args, ctx)?;
    let old = read_file(&path)?.unwrap_or_default();
    let line = format!("{key} = {}", toml_value(key, value));
    let new = edit(&old, key, &line)?;
    qulight_ingest::Config::check_file_text(&new).map_err(|e| {
        Failure::usage(format!(
            "not written: qulight serve would refuse the file: {e}"
        ))
    })?;
    if let Some(dir) = path.parent() {
        qulight_hook::private::create_dir_all(dir)
            .map_err(|e| Failure::failed(format!("{}: {e}", dir.display())))?;
    }
    let tmp = path.with_extension("toml.tmp");
    qulight_hook::private::write(&tmp, new.as_bytes())
        .and_then(|()| std::fs::rename(&tmp, &path))
        .map_err(|e| Failure::failed(format!("{}: {e}", path.display())))?;
    let shown = if SECRET.contains(&key) {
        "(hidden)".to_owned()
    } else {
        value.to_owned()
    };
    let mut human = format!(
        "Set {key} = {shown} in {}.\nThe running server does not change: restart `qulight serve` to apply it.\n",
        path.display()
    );
    let env_wins = (ctx.env)(setting.env)
        .as_ref()
        .is_some_and(|v| !v.is_empty());
    if env_wins {
        let _ = writeln!(
            human,
            "Note: {} is set in this environment and wins over the file.",
            setting.env
        );
    }
    Ok(Output::local(
        human,
        json!({
            "config_file": path.display().to_string(),
            "key": key,
            "value": shown,
            "restart_needed": true,
            "overridden_by_env": env_wins,
        }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edits_keep_other_lines() {
        let text =
            "# mine\nretention_days = 3 # old\nui = true\n\n[project_retention_days]\nweb = 3\n";
        let out = edit(text, "retention_days", "retention_days = 30").unwrap();
        assert_eq!(
            out,
            "# mine\nretention_days = 30\nui = true\n\n[project_retention_days]\nweb = 3\n"
        );
        let out = edit(text, "seal_after_minutes", "seal_after_minutes = 5").unwrap();
        assert!(
            out.contains("ui = true\n\nseal_after_minutes = 5\n[project_retention_days]"),
            "{out}"
        );
        assert!(edit(text, "project_retention_days", "x").is_err());
        assert_eq!(edit("", "ui", "ui = false").unwrap(), "ui = false\n");
    }

    #[test]
    fn values_become_toml() {
        assert_eq!(toml_value("retention_days", "30"), "30");
        assert_eq!(toml_value("ui", "false"), "false");
        assert_eq!(toml_value("max_body_bytes", "8MiB"), "\"8MiB\"");
        assert_eq!(toml_value("s3_prefix", "a\"b\\c"), "\"a\\\"b\\\\c\"");
        assert_eq!(
            toml_value("project_retention_days", "web=30, batch=7"),
            "{ \"web\" = 30, \"batch\" = 7 }"
        );
        let file = format!(
            "project_retention_days = {}\n",
            toml_value("project_retention_days", "web=30")
        );
        qulight_ingest::Config::check_file_text(&file).unwrap();
        let sizes = toml_value("project_retention_max_bytes", "web=20GiB, batch=1048576");
        assert_eq!(sizes, "{ \"web\" = \"20GiB\", \"batch\" = 1048576 }");
        let file =
            format!("project_retention_max_bytes = {sizes}\nretention_max_bytes = \"off\"\n");
        qulight_ingest::Config::check_file_text(&file).unwrap();
    }
}
