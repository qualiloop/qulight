//! The API reference page, generated as Markdown from `docs/openapi.json` (which the server
//! builds from its own route table, and a test in `qulight-api` keeps current).

use std::fmt::Write as _;

use serde_json::Value;

fn one_line(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace('|', "\\|")
}

fn str_of<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// A short description of a schema's type, with links to named schemas.
fn type_of(schema: &Value) -> String {
    if let Some(r) = schema.get("$ref").and_then(Value::as_str) {
        let name = r.rsplit('/').next().unwrap_or(r);
        return format!("[{name}](#schema-{})", name.to_ascii_lowercase());
    }
    for key in ["oneOf", "anyOf"] {
        if let Some(list) = schema.get(key).and_then(Value::as_array) {
            return list.iter().map(type_of).collect::<Vec<_>>().join(" or ");
        }
    }
    let base = match schema.get("type") {
        Some(Value::String(t)) => t.clone(),
        Some(Value::Array(ts)) => ts
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(" or "),
        _ => String::new(),
    };
    let mut out = if base == "array" {
        schema.get("items").map_or_else(
            || "array".to_owned(),
            |items| format!("array of {}", type_of(items)),
        )
    } else if base.is_empty() && schema.get("properties").is_some() {
        "object".to_owned()
    } else {
        base
    };
    if let Some(f) = schema.get("format").and_then(Value::as_str) {
        let _ = write!(out, " ({f})");
    }
    if let Some(values) = schema.get("enum").and_then(Value::as_array) {
        let values: Vec<String> = values
            .iter()
            .map(|v| match v {
                Value::String(s) => format!("`{s}`"),
                other => format!("`{other}`"),
            })
            .collect();
        let _ = write!(out, ": {}", values.join(", "));
    }
    if out.is_empty() {
        "any".to_owned()
    } else {
        out
    }
}

/// Renders the page.
///
/// # Errors
///
/// A message when the document is not JSON or misses its paths.
#[allow(clippy::too_many_lines, reason = "writes the page top to bottom")]
pub fn render(json: &str) -> Result<String, String> {
    let doc: Value = serde_json::from_str(json).map_err(|e| format!("openapi.json: {e}"))?;
    let paths = doc
        .get("paths")
        .and_then(Value::as_object)
        .ok_or("openapi.json has no paths")?;
    let info = doc.get("info").cloned().unwrap_or(Value::Null);
    let mut md = String::new();
    let _ = writeln!(md, "# API reference\n");
    let _ = writeln!(
        md,
        "Generated from [openapi.json](openapi.json) (OpenAPI {}, API version {}). A running \
         server serves the same document at `/api/v1/openapi.json`. For an overview with \
         examples, see the [query and export guide](query-api.md).\n",
        str_of(&doc, "openapi"),
        str_of(&info, "version")
    );
    let _ = writeln!(md, "{}\n", str_of(&info, "description"));

    md.push_str("## Authentication {#authentication}\n\nSend a key in one of these ways:\n\n");
    if let Some(schemes) = doc
        .pointer("/components/securitySchemes")
        .and_then(Value::as_object)
    {
        md.push_str("| Scheme | How | Note |\n|---|---|---|\n");
        for (name, s) in schemes {
            let how = match str_of(s, "type") {
                "apiKey" => format!("`{}` {}", str_of(s, "name"), str_of(s, "in")),
                "http" => format!("HTTP {}", str_of(s, "scheme")),
                other => other.to_owned(),
            };
            let _ = writeln!(
                md,
                "| `{name}` | {how} | {} |",
                one_line(str_of(s, "description"))
            );
        }
        md.push('\n');
    }

    md.push_str("## Endpoints {#endpoints}\n\n| Method and path | What it does |\n|---|---|\n");
    let mut ops = Vec::new();
    for (path, item) in paths {
        let Some(item) = item.as_object() else {
            continue;
        };
        for (method, op) in item {
            let id = str_of(op, "operationId").to_owned();
            let _ = writeln!(
                md,
                "| [`{} {path}`](#{}) | {} |",
                method.to_ascii_uppercase(),
                id.to_ascii_lowercase(),
                one_line(str_of(op, "summary"))
            );
            ops.push((path.clone(), method.clone(), op.clone(), id));
        }
    }
    md.push('\n');

    for (path, method, op, id) in &ops {
        let _ = writeln!(
            md,
            "## {} {path} {{#{}}}\n",
            method.to_ascii_uppercase(),
            id.to_ascii_lowercase()
        );
        let summary = str_of(op, "summary");
        if !summary.is_empty() {
            let _ = writeln!(
                md,
                "**{summary}.** {}\n",
                one_line(str_of(op, "description"))
            );
        }
        if !str_of(op, "description").contains("No key needed")
            && op
                .get("security")
                .and_then(Value::as_array)
                .is_some_and(Vec::is_empty)
        {
            md.push_str("No key needed.\n\n");
        }
        if let Some(params) = op.get("parameters").and_then(Value::as_array)
            && !params.is_empty()
        {
            md.push_str(
                "| Parameter | In | Type | Required | Description |\n|---|---|---|---|---|\n",
            );
            for p in params {
                let schema = p.get("schema").cloned().unwrap_or(Value::Null);
                let _ = writeln!(
                    md,
                    "| `{}` | {} | {} | {} | {} |",
                    str_of(p, "name"),
                    str_of(p, "in"),
                    type_of(&schema).replace('|', "\\|"),
                    if p.get("required").and_then(Value::as_bool) == Some(true) {
                        "yes"
                    } else {
                        "no"
                    },
                    one_line(str_of(p, "description"))
                );
            }
            md.push('\n');
        }
        if let Some(responses) = op.get("responses").and_then(Value::as_object) {
            md.push_str("| Status | Meaning | Body |\n|---|---|---|\n");
            for (status, r) in responses {
                let bodies: Vec<String> =
                    r.get("content")
                        .and_then(Value::as_object)
                        .map_or_else(Vec::new, |c| {
                            c.iter()
                                .map(|(media, m)| {
                                    let schema = m.get("schema").cloned().unwrap_or(Value::Null);
                                    format!("`{media}`: {}", type_of(&schema))
                                })
                                .collect()
                        });
                let _ = writeln!(
                    md,
                    "| {status} | {} | {} |",
                    one_line(str_of(r, "description")),
                    bodies.join("<br>")
                );
            }
            md.push('\n');
        }
    }

    if let Some(schemas) = doc
        .pointer("/components/schemas")
        .and_then(Value::as_object)
    {
        md.push_str("## Schemas {#schemas}\n\n");
        for (name, s) in schemas {
            let _ = writeln!(md, "### {name} {{#schema-{}}}\n", name.to_ascii_lowercase());
            let desc = str_of(s, "description");
            if !desc.is_empty() {
                let _ = writeln!(md, "{}\n", one_line(desc));
            }
            let required: Vec<&str> = s
                .get("required")
                .and_then(Value::as_array)
                .map_or_else(Vec::new, |r| r.iter().filter_map(Value::as_str).collect());
            match s.get("properties").and_then(Value::as_object) {
                Some(props) if !props.is_empty() => {
                    md.push_str("| Field | Type | Description |\n|---|---|---|\n");
                    for (field, p) in props {
                        let mark = if required.contains(&field.as_str()) {
                            " (required)"
                        } else {
                            ""
                        };
                        let _ = writeln!(
                            md,
                            "| `{field}`{mark} | {} | {} |",
                            type_of(p).replace('|', "\\|"),
                            one_line(str_of(p, "description"))
                        );
                    }
                    md.push('\n');
                }
                _ => {
                    let _ = writeln!(md, "Type: {}\n", type_of(s));
                }
            }
        }
    }
    Ok(md)
}
