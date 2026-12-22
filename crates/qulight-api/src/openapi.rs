//! The `OpenAPI` 3.1 document, built from [`crate::routes::ROUTES`] and the schemas below.

use serde_json::{Map, Value as Json, json};

use crate::routes::{In, ROUTES, RouteId};

fn obj(props: &[(&str, Json)]) -> Json {
    let mut p = Map::new();
    for (k, v) in props {
        p.insert((*k).to_owned(), v.clone());
    }
    json!({"type": "object", "properties": p})
}

fn s() -> Json {
    json!({"type": "string"})
}
fn s_null() -> Json {
    json!({"type": ["string", "null"]})
}
fn int() -> Json {
    json!({"type": "integer"})
}
fn num() -> Json {
    json!({"type": "number"})
}
fn num_null() -> Json {
    json!({"type": ["number", "null"]})
}
fn time_null() -> Json {
    json!({"type": ["string", "null"], "format": "date-time"})
}
fn time() -> Json {
    json!({"type": "string", "format": "date-time"})
}
fn strs() -> Json {
    json!({"type": "array", "items": {"type": "string"}})
}
fn reference(name: &str) -> Json {
    json!({"$ref": format!("#/components/schemas/{name}")})
}
fn array_of(name: &str) -> Json {
    json!({"type": "array", "items": reference(name)})
}

fn totals(mut props: Vec<(&str, Json)>) -> Json {
    props.extend([
        ("start_time", time()),
        ("end_time", time()),
        ("duration_ms", num()),
        ("status", json!({"type": "string", "enum": ["ok", "error"]})),
        ("span_count", int()),
        ("llm_call_count", int()),
        ("cost_call_count", int()),
        ("unpriced_count", int()),
        ("pricing_incomplete", json!({"type":"boolean"})),
        ("error_count", int()),
        ("usage", reference("Usage_Tokens")),
        ("cost_usd", num_null()),
        ("models", strs()),
        ("services", strs()),
        ("sources", strs()),
        ("agents", strs()),
        ("user_ids", strs()),
    ]);
    obj(&props)
}

#[allow(clippy::too_many_lines, reason = "one flat table of schemas")]
fn schemas() -> Json {
    let content_ref = json!({"type": "integer", "description": "Index into `content`."});
    let span = obj(&[
        ("trace_id", s()),
        ("span_id", s()),
        ("parent_span_id", s_null()),
        ("session_id", s_null()),
        ("name", s()),
        ("kind", s()),
        ("model", s_null()),
        ("provider", s_null()),
        ("operation", s_null()),
        ("service", s_null()),
        ("source", s()),
        ("span_kind", s()),
        (
            "status",
            json!({"type": "string", "enum": ["unset", "ok", "error"]}),
        ),
        ("start_time", time()),
        ("end_time", time_null()),
        ("start_unix_nano", s()),
        ("end_unix_nano", s_null()),
        ("duration_ms", num_null()),
        ("usage", reference("Usage_Tokens")),
        ("cost_usd", num_null()),
        ("flags", strs()),
        (
            "metadata",
            json!({"type": "object", "description": "Attributes, resource, events, links, agent, user and everything else without a field of its own."}),
        ),
        ("system", content_ref.clone()),
        (
            "tool_definitions",
            json!({"type": "array", "items": content_ref.clone()}),
        ),
        (
            "input",
            json!({"type": "array", "items": content_ref.clone()}),
        ),
        (
            "output",
            json!({"type": "array", "items": content_ref.clone()}),
        ),
        ("tool_call", content_ref.clone()),
        ("input_value", content_ref.clone()),
        ("output_value", content_ref),
    ]);
    let content = json!({
        "type": "object",
        "description": "A content item, stored once. `type` is message, system, tool_definition, tool_call, input_value or output_value; `id` is its content hash (BLAKE3, 128 bits).",
        "properties": {"id": s(), "type": s(), "role": s(), "name": s(), "parts": {"type": "array", "items": {"type": "object"}}},
        "additionalProperties": true,
    });
    let thread = obj(&[(
        "messages",
        json!({"type": "array", "items": {"type": "integer"}, "description": "Indexes into `content`, in conversation order."}),
    )]);
    let partial = json!({"type": "boolean", "description": "A text search (`q`) ran out of time before the page was full: fewer rows may come back, and `next_cursor` goes on from where it stopped."});
    let search_path = json!({"type": ["string", "null"], "enum": ["word_index", "read", null], "description": "How a text search (`q`) found its rows. `word_index`: a word search (`q_match=word`) of a trace list; days sealed with a word index are read only where the words may be, so a rare word answers fast. `read`: a contains search, a word search with no letters or digits in it, or a session list: content is read, which is slower on a long range. `null` without `q`."});
    json!({
        "Error": obj(&[("error", obj(&[("code", s()), ("message", s())]))]),
        "Usage_Tokens": obj(&[
            ("input_tokens", int()), ("output_tokens", int()), ("cache_read_tokens", int()),
            ("cache_write_tokens", int()), ("reasoning_tokens", int()), ("total_tokens", int()),
        ]),
        "TraceSummary": totals(vec![("trace_id", s()), ("session_id", s_null()), ("name", s()), ("prompt_preview", s_null()), ("recovered", json!({"type":"boolean"}))]),
        "SessionSummary": totals(vec![("session_id", s()), ("trace_count", int())]),
        "TraceList": obj(&[("data", array_of("TraceSummary")), ("next_cursor", s_null()), ("partial", partial.clone()), ("search_path", search_path.clone())]),
        "SessionList": obj(&[("data", array_of("SessionSummary")), ("next_cursor", s_null()), ("partial", partial), ("search_path", search_path)]),
        "Span": span,
        "Content": content,
        "Thread": thread,
        "TraceView": obj(&[
            ("trace", reference("TraceSummary")), ("spans", array_of("Span")),
            ("content", array_of("Content")), ("threads", array_of("Thread")),
        ]),
        "SessionView": obj(&[
            ("session", reference("SessionSummary")), ("traces", array_of("TraceSummary")),
            ("spans", array_of("Span")), ("content", array_of("Content")),
            ("threads", array_of("Thread")), ("next_cursor", s_null()),
        ]),
        "UsageGroup": obj(&[
            ("key", s()), ("key2", s()), ("span_count", int()), ("trace_count", int()), ("llm_call_count", int()), ("cost_call_count", int()), ("unpriced_count", int()), ("pricing_incomplete", json!({"type":"boolean"})),
            ("error_count", int()), ("usage", reference("Usage_Tokens")), ("cost_usd", num_null()),
        ]),
        "Usage": obj(&[
            ("from", time()), ("to", time()), ("group_by", s()),
            ("total", obj(&[("span_count", int()), ("trace_count", int()), ("llm_call_count", int()), ("cost_call_count", int()), ("unpriced_count", int()), ("pricing_incomplete", json!({"type":"boolean"})), ("error_count", int()), ("usage", reference("Usage_Tokens")), ("cost_usd", num_null())])),
            ("groups", array_of("UsageGroup")),
        ]),
        "ExportSpan": {
            "description": "JSON Lines: one Span per line with content inline (`system`, `input`, `output`, ... hold the items instead of indexes). OTLP: an ExportTraceServiceRequest. Parquet: one row per span.",
            "type": "object",
        },
        "OpenApi": {"type": "object"},
        "TailSpan": {
            "description": "The stream is text/event-stream. Event `spans`: `data` is a JSON array of these objects. Event `lost`: `data` is `{\"spans\": n}`, spans dropped because the client read too slowly.",
            "type": "object",
            "properties": {
                "trace_id": s(), "span_id": s(), "parent_span_id": s_null(), "session_id": s_null(),
                "name": s(), "kind": s(), "model": s_null(), "provider": s_null(), "service": s_null(),
                "source": s(), "status": json!({"type": "string", "enum": ["unset", "ok", "error"]}),
                "start_time": time(), "duration_ms": num_null(), "input_tokens": int(), "output_tokens": int(),
                "cost_usd": num_null(),
            },
        },
        "Me": obj(&[("project", s()), ("project_id", int()), ("version", s()), ("revision", s()),
            ("update", json!({"type":["object", "null"], "properties":{
                "mode": s(), "status": s(), "latest": s(), "repo": s_null(),
                "service": {"type":"boolean"}, "container": {"type":"boolean"},
                "automatic": {"type":"boolean"}
            }}))]),
        "DeleteResult": obj(&[
            ("trace_ids", strs()), ("project", s()),
            ("dry_run", json!({"type": "boolean"})),
            ("traces", int()),
            ("days", json!({"type": "array", "items": {"type": "string", "format": "date"}})),
            ("purged", json!({"type": "boolean"})),
            ("removed_from_disk_by", json!({"type": ["string", "null"], "format": "date-time"})),
        ]),
        "PurgeResult": obj(&[
            ("days", json!({"type": "array", "items": {"type": "string", "format": "date"}})),
        ]),
        "LangfuseHealth": obj(&[("status", s()), ("version", s())]),
        "LangfuseObservation": {"type": "object", "additionalProperties": true, "properties": {
            "id": s(), "traceId": s(), "type": json!({"type": "string", "enum": ["GENERATION", "SPAN", "EVENT"]}),
            "name": s(), "startTime": time(), "endTime": time(), "model": s_null(), "input": {}, "output": {},
            "parentObservationId": s_null(), "level": s(), "usage": {"type": "object"}, "totalCost": num(),
        }},
        "LangfuseTrace": {"type": "object", "additionalProperties": true, "properties": {
            "id": s(), "timestamp": time(), "name": s(), "input": {}, "output": {}, "sessionId": s_null(),
            "userId": s_null(), "latency": num(), "totalCost": num(),
            "observations": array_of("LangfuseObservation"),
        }},
        "LangfuseSession": {"type": "object", "additionalProperties": true, "properties": {
            "id": s(), "createdAt": time(), "projectId": s(), "traces": {"type": "array", "items": {"type": "object"}},
        }},
    })
}

/// The `OpenAPI` document.
#[must_use]
#[allow(
    clippy::too_many_lines,
    reason = "one operation per route, built in order"
)]
pub fn document() -> Json {
    let mut paths = Map::new();
    for r in ROUTES {
        let params: Vec<Json> = r
            .params
            .iter()
            .flat_map(|g| g.iter())
            .map(|p| {
                let mut schema = json!({"type": p.ty});
                if let Some(f) = p.format {
                    schema["format"] = json!(f);
                }
                if !p.values.is_empty() {
                    schema["enum"] = json!(p.values);
                }
                json!({
                    "name": p.name,
                    "in": match p.at { In::Path => "path", In::Query => "query" },
                    "required": p.at == In::Path,
                    "description": p.doc,
                    "schema": schema,
                })
            })
            .collect();
        let mut content = Map::new();
        for m in r.media {
            let schema = if *m == "application/json"
                || *m == "application/x-ndjson"
                || *m == "text/event-stream"
            {
                reference(r.response)
            } else {
                json!({"type": "string", "format": "binary"})
            };
            content.insert((*m).to_owned(), json!({"schema": schema}));
        }
        let err = |d: &str| json!({"description": d, "content": {"application/json": {"schema": reference("Error")}}});
        let mut responses = json!({
            "200": {"description": "OK", "content": content},
            "400": err("Bad parameter"),
            "413": err("The answer would be too large: narrow the request or use the export"),
        });
        let deletes = r.method != "GET";
        if r.auth {
            responses["401"] = err("Missing or invalid API key");
            responses["403"] = err(if deletes {
                "The key may not delete (only keys with scope admin may), or a keyless request was refused"
            } else {
                "The key may not read (an ingest-only key)"
            });
        }
        if deletes {
            responses["409"] =
                err("Some days were busy (being moved to object storage): try again");
        }
        if r.path.contains('{') {
            responses["404"] = err("Not found");
        }
        if matches!(
            r.id,
            RouteId::ListTraces | RouteId::ListSessions | RouteId::Usage
        ) {
            responses["503"] = json!({
                "description": "The store is catching up on new data, building a digest or serving another multi-day row read. Retry after the number of seconds in `Retry-After`.",
                "headers": {"Retry-After": {"schema": {"type": "integer"}}},
                "content": {"application/json": {"schema": reference("Error")}},
            });
        }
        let mut op = json!({
            "operationId": format!("{:?}", r.id).chars().enumerate().map(|(i, c)| if i == 0 { c.to_ascii_lowercase() } else { c }).collect::<String>(),
            "summary": r.summary,
            "description": r.doc,
            "tags": [r.tag],
            "parameters": params,
            "responses": responses,
        });
        if !r.auth {
            op["security"] = json!([]);
        }
        let entry = paths.entry(r.path.to_owned()).or_insert_with(|| json!({}));
        entry[r.method.to_ascii_lowercase()] = op;
    }
    json!({
        "openapi": "3.1.0",
        "info": {
            "title": "Qulight Observability query and export API",
            "version": env!("CARGO_PKG_VERSION"),
            "description": "Read traces, sessions, usage and cost from a Qulight Observability server, and export spans as JSON Lines, OTLP/JSON or Parquet. Served on the same port as OTLP ingest. Keys: `qulight key create <project> --scope read` (or `full`); ingest-only keys cannot read. On a server that takes data without a key from this machine, reads without a key from this machine work the same way.",
            "license": {"name": "Apache-2.0", "identifier": "Apache-2.0"},
        },
        "servers": [{"url": "http://localhost:4318"}],
        "security": [{"bearer": []}, {"apiKey": []}, {"basic": []}],
        "tags": [
            {"name": "traces"}, {"name": "sessions"}, {"name": "usage"}, {"name": "export"},
            {"name": "langfuse", "description": "A read subset of the Langfuse public API, so tools built for it can read Qulight Observability."},
            {"name": "meta"},
            {"name": "delete", "description": "Delete stored data. Needs a key with scope `admin` (`qulight key create <project> --scope admin`); see docs/delete.md."},
        ],
        "paths": paths,
        "components": {
            "securitySchemes": {
                "bearer": {"type": "http", "scheme": "bearer", "description": "Authorization: Bearer ql_..."},
                "apiKey": {"type": "apiKey", "in": "header", "name": "x-api-key"},
                "basic": {"type": "http", "scheme": "basic", "description": "The key as user name or password (Langfuse clients)."},
            },
            "schemas": schemas(),
        },
    })
}
