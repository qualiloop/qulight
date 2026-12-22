//! The route table. The router dispatches from it and the `OpenAPI` document is built from
//! it, so the two cannot drift apart.

/// Which handler a route runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteId {
    /// List traces.
    ListTraces,
    /// One trace.
    GetTrace,
    /// List sessions.
    ListSessions,
    /// One session.
    GetSession,
    /// Usage and cost totals.
    Usage,
    /// Streaming export.
    Export,
    /// Live tail of new spans (Server-Sent Events).
    Tail,
    /// Who the caller is: project and server version.
    Me,
    /// The `OpenAPI` document.
    OpenApi,
    /// Langfuse-compatible health check.
    LangfuseHealth,
    /// Langfuse-compatible trace.
    LangfuseTrace,
    /// Langfuse-compatible session.
    LangfuseSession,
    /// Delete traces (DELETE).
    DeleteTraces,
    /// Write a day again now without its deleted traces (POST).
    Purge,
}

/// Where a parameter goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum In {
    /// A path segment.
    Path,
    /// The query string.
    Query,
}

/// One parameter.
#[derive(Debug, Clone, Copy)]
pub struct Param {
    /// Name.
    pub name: &'static str,
    /// Where it goes.
    pub at: In,
    /// JSON schema type (`string`, `integer`, `number`).
    pub ty: &'static str,
    /// JSON schema format, when one applies.
    pub format: Option<&'static str>,
    /// Allowed values, when fixed.
    pub values: &'static [&'static str],
    /// What it does.
    pub doc: &'static str,
}

const fn q(name: &'static str, ty: &'static str, doc: &'static str) -> Param {
    Param {
        name,
        at: In::Query,
        ty,
        format: None,
        values: &[],
        doc,
    }
}

const fn path(name: &'static str, doc: &'static str) -> Param {
    Param {
        name,
        at: In::Path,
        ty: "string",
        format: None,
        values: &[],
        doc,
    }
}

const fn time(name: &'static str, doc: &'static str) -> Param {
    Param {
        name,
        at: In::Query,
        ty: "string",
        format: Some("date-time"),
        values: &[],
        doc,
    }
}

const fn one_of(name: &'static str, values: &'static [&'static str], doc: &'static str) -> Param {
    Param {
        name,
        at: In::Query,
        ty: "string",
        format: None,
        values,
        doc,
    }
}

/// One route.
#[derive(Debug, Clone, Copy)]
pub struct Route {
    /// HTTP method: `GET`, or `DELETE` and `POST` for the routes that delete data.
    pub method: &'static str,
    /// Handler.
    pub id: RouteId,
    /// Path template; `{name}` matches one segment.
    pub path: &'static str,
    /// Short title.
    pub summary: &'static str,
    /// Longer text.
    pub doc: &'static str,
    /// Parameters.
    pub params: &'static [&'static [Param]],
    /// Name of the response schema in `components.schemas`.
    pub response: &'static str,
    /// Media types the route answers with.
    pub media: &'static [&'static str],
    /// Whether a key is needed.
    pub auth: bool,
    /// `OpenAPI` tag.
    pub tag: &'static str,
}

/// Filter parameters shared by lists, usage and export.
pub const FILTERS: &[Param] = &[
    time(
        "from",
        "Start of the range (inclusive), on span start time: RFC 3339, a date (YYYY-MM-DD, UTC midnight) or Unix milliseconds. Default: `to` minus 7 days.",
    ),
    time(
        "to",
        "End of the range (exclusive). Default: one day from now.",
    ),
    q(
        "model",
        "string",
        "Model name; repeat or comma-separate for several. Case-insensitive.",
    ),
    q(
        "provider",
        "string",
        "Provider (`openai`, `anthropic`, ...).",
    ),
    q("service", "string", "`service.name` of the sender."),
    q(
        "source",
        "string",
        "Detected source (`claude-code`, `openinference`, `openllmetry`, ...).",
    ),
    q(
        "kind",
        "string",
        "Span kind (`llm`, `tool`, `agent`, `chain`, `retrieval`, ...).",
    ),
    q("name", "string", "Span name (exact)."),
    q(
        "agent",
        "string",
        "Agent name (`gen_ai.agent.name` and equivalents).",
    ),
    q("user", "string", "User id."),
    q("session_id", "string", "Session id."),
    one_of(
        "status",
        &["error", "ok"],
        "In lists: traces or sessions with (error) or without (ok) an error span. In usage and export: error or non-error spans.",
    ),
    q(
        "min_cost",
        "number",
        "Lowest cost in USD (inclusive). Whole trace or session in lists, single span in usage and export.",
    ),
    q("max_cost", "number", "Highest cost in USD (inclusive)."),
    q(
        "min_tokens",
        "integer",
        "Fewest tokens (input plus output, inclusive).",
    ),
    q(
        "max_tokens",
        "integer",
        "Most tokens (input plus output, inclusive).",
    ),
    q(
        "q",
        "string",
        "Text that must appear in the content (messages, tool calls, inputs, outputs). ASCII letters match in any case. How it matches: `q_match`.",
    ),
    one_of(
        "q_match",
        &["contains", "word"],
        "How `q` matches. `contains` (default): anywhere, also inside a word (`err` finds `TypeError`); reads content, so it is slower: narrow the range. `word`: whole words in this order, punctuation between them ignored (`error` finds `error:` but not `errors`); trace lists use the word index of sealed days, so even a word in no trace answers fast. The answer's `search_path` says which way a list went.",
    ),
    q(
        "q_all",
        "string",
        "More texts that must all appear in the content, besides `q`; repeat or comma-separate (`\\,` for a comma in a text), at most 8. In lists each may be in any span of the trace or session; in export, in the span. Not for usage.",
    ),
    q(
        "q_not",
        "string",
        "Texts that must not appear in the content; repeat or comma-separate, at most 8. In lists: in no span of the trace or session; in export: not in the span. Not for usage.",
    ),
    q(
        "q_regex",
        "string",
        "Regular expressions that must each match a content item, as its stored JSON text (a line break is `\\n`; `(?i)` ignores case); repeat or comma-separate (`\\,` for a comma), at most 8, 1000 bytes each. Reads content like `q`, without the text index. Not for usage.",
    ),
];

const PAGE: &[Param] = &[
    q("limit", "integer", "Rows per page, 1 to 500. Default 50."),
    q(
        "cursor",
        "string",
        "`next_cursor` of the previous page. Cursors name a time and an id, so pages stay stable while new data arrives.",
    ),
];

const VIEW: &[Param] = &[one_of(
    "format",
    &["json", "markdown"],
    "`json` (default) or `markdown`, a readable transcript.",
)];

const SESSION_PAGE: &[Param] = &[
    q(
        "limit",
        "integer",
        "Read the session in pages (JSON only): most traces per page, 1 to 10,000. A page also ends before its content passes 8 MiB. Each page has the totals, traces and threads of the whole session, and the spans and content of its own traces; `next_cursor` names the next page.",
    ),
    q(
        "cursor",
        "string",
        "`next_cursor` of the previous page (pages without `limit` hold up to 10,000 traces).",
    ),
];

const USAGE: &[Param] = &[q(
    "group_by",
    "string",
    "Group totals by one of none, model, provider, service, source, kind, agent, user, session, day, hour; or by two separated by a comma (`day,model`), when each group also has `key2`. Default: one total, which then also has `trace_count`.",
)];

const EXPORT: &[Param] = &[
    one_of(
        "format",
        &["jsonl", "otlp", "parquet"],
        "`jsonl` (default): one span with its content per line. `otlp`: OTLP/JSON ExportTraceServiceRequest with content as OTel GenAI attributes. `parquet`: one row per span.",
    ),
    q(
        "trace_id",
        "string",
        "Export traces by id (32 hex characters); repeat or comma-separate for several, at most 500. Without from and to, all their spans. `session_id` takes several ids here too.",
    ),
];

const DELETE: &[Param] = &[
    q(
        "trace_id",
        "string",
        "Delete these traces (32 hex characters); repeat or comma-separate, at most 500. Not with the filters.",
    ),
    one_of(
        "all",
        &["true"],
        "`true`: delete all of the project's data, every day (also its compression dictionaries). Not with the filters or `trace_id`.",
    ),
    one_of(
        "dry_run",
        &["true", "false"],
        "`true`: only count what would be deleted; nothing changes.",
    ),
    one_of(
        "purge",
        &["true", "false"],
        "`true`: also write the days holding the traces again now, so the data is gone from disk when the answer comes (slower). Default: within `purge_after` (1 hour).",
    ),
];

const PURGE: &[Param] = &[q(
    "day",
    "string",
    "The day to write again now (YYYY-MM-DD, UTC). Default: every day of the project with deleted traces still on disk.",
)];

/// Filters a tail takes: the span fields of [`FILTERS`], without the time range and `q`.
const TAIL: &[Param] = FILTERS.split_at(16).0.split_at(2).1;

const TRACE_ID: &[Param] = &[path("trace_id", "Trace id, 32 hex characters.")];
const SESSION_ID: &[Param] = &[path("session_id", "Session id (URL-encoded).")];
const LF_TRACE_ID: &[Param] = &[path("traceId", "Trace id, 32 hex characters.")];
const LF_SESSION_ID: &[Param] = &[path("sessionId", "Session id (URL-encoded).")];

/// Every route.
pub const ROUTES: &[Route] = &[
    Route {
        method: "GET",
        id: RouteId::ListTraces,
        path: "/api/v1/traces",
        summary: "List traces",
        doc: "Traces whose earliest span is in the range and that have a span matching the filter, newest first. Totals cover the whole trace.",
        params: &[
            FILTERS,
            PAGE,
            &[one_of(
                "preview",
                &["prompt"],
                "Include a short captured user prompt for up to 50 traces. Omit to avoid reading content.",
            )],
        ],
        response: "TraceList",
        media: &["application/json"],
        auth: true,
        tag: "traces",
    },
    Route {
        method: "GET",
        id: RouteId::GetTrace,
        path: "/api/v1/traces/{trace_id}",
        summary: "Get a trace",
        doc: "Every span of the trace, its content stored once (`content`, spans refer to it by index), and the conversation rebuilt in order (`threads`).",
        params: &[TRACE_ID, VIEW],
        response: "TraceView",
        media: &["application/json", "text/markdown"],
        auth: true,
        tag: "traces",
    },
    Route {
        method: "GET",
        id: RouteId::ListSessions,
        path: "/api/v1/sessions",
        summary: "List sessions",
        doc: "Sessions with spans in the range that match the filter, ordered by their first span in the range, newest first. Totals cover the range.",
        params: &[FILTERS, PAGE],
        response: "SessionList",
        media: &["application/json"],
        auth: true,
        tag: "sessions",
    },
    Route {
        method: "GET",
        id: RouteId::GetSession,
        path: "/api/v1/sessions/{session_id}",
        summary: "Get a session",
        doc: "Every span of the session with its traces, content stored once, and the full message history rebuilt from the stored message hashes (`threads`). With `limit` or `cursor`, one page of it, so a session too large for one answer can still be read.",
        params: &[SESSION_ID, VIEW, SESSION_PAGE],
        response: "SessionView",
        media: &["application/json", "text/markdown"],
        auth: true,
        tag: "sessions",
    },
    Route {
        method: "GET",
        id: RouteId::Usage,
        path: "/api/v1/usage",
        summary: "Usage and cost",
        doc: "Token and cost totals of the spans the filter selects, optionally grouped. Tokens and cost count billable spans only, so usage reported twice (by a span and its parent) is not double counted.",
        params: &[FILTERS, USAGE],
        response: "Usage",
        media: &["application/json"],
        auth: true,
        tag: "usage",
    },
    Route {
        method: "GET",
        id: RouteId::Export,
        path: "/api/v1/export",
        summary: "Export spans",
        doc: "Streams every span the filter selects with its content, oldest day first (spans within a day are not sorted). Memory stays bounded for any range. With `trace_id` or `session_id` and no time range, the whole traces or sessions (several ids: one after the other, in the order given).",
        params: &[FILTERS, EXPORT],
        response: "ExportSpan",
        media: &[
            "application/x-ndjson",
            "application/json",
            "application/vnd.apache.parquet",
        ],
        auth: true,
        tag: "export",
    },
    Route {
        method: "GET",
        id: RouteId::Tail,
        path: "/api/v1/tail",
        summary: "Live tail of new spans",
        doc: "Server-Sent Events: new spans of the project as they are stored, filtered like a list (span fields only). Each `spans` event holds a JSON array of up to 500 spans (no content); events come at most every 250 ms. A `lost` event says how many spans were dropped because the client read too slowly. A comment is sent every 15 s; the stream ends after 10 minutes, and clients reconnect. At most 32 tails at a time (503 when full).",
        params: &[TAIL],
        response: "TailSpan",
        media: &["text/event-stream"],
        auth: true,
        tag: "traces",
    },
    Route {
        method: "GET",
        id: RouteId::Me,
        path: "/api/v1/me",
        summary: "The caller's project",
        doc: "The project the key (or a keyless request from this machine) reads, and the server version. The web UI shows it.",
        params: &[],
        response: "Me",
        media: &["application/json"],
        auth: true,
        tag: "meta",
    },
    Route {
        method: "GET",
        id: RouteId::OpenApi,
        path: "/api/v1/openapi.json",
        summary: "This API as OpenAPI 3.1",
        doc: "The OpenAPI document, generated from the route table the server dispatches from. No key needed.",
        params: &[],
        response: "OpenApi",
        media: &["application/json"],
        auth: false,
        tag: "meta",
    },
    Route {
        method: "GET",
        id: RouteId::LangfuseHealth,
        path: "/api/public/health",
        summary: "Langfuse-compatible health",
        doc: "Answers like the Langfuse health endpoint. No key needed.",
        params: &[],
        response: "LangfuseHealth",
        media: &["application/json"],
        auth: false,
        tag: "langfuse",
    },
    Route {
        method: "GET",
        id: RouteId::LangfuseTrace,
        path: "/api/public/traces/{traceId}",
        summary: "Langfuse-compatible trace",
        doc: "A trace with its observations in the Langfuse public API shape. Keys work as Bearer, x-api-key, or HTTP Basic (the key as user name or password).",
        params: &[LF_TRACE_ID],
        response: "LangfuseTrace",
        media: &["application/json"],
        auth: true,
        tag: "langfuse",
    },
    Route {
        method: "GET",
        id: RouteId::LangfuseSession,
        path: "/api/public/sessions/{sessionId}",
        summary: "Langfuse-compatible session",
        doc: "A session with its traces in the Langfuse public API shape.",
        params: &[LF_SESSION_ID],
        response: "LangfuseSession",
        media: &["application/json"],
        auth: true,
        tag: "langfuse",
    },
    Route {
        method: "DELETE",
        id: RouteId::DeleteTraces,
        path: "/api/v1/traces",
        summary: "Delete traces",
        doc: "Deletes whole traces of the project: by `trace_id`, by the list filters (every trace `GET /api/v1/traces` would list for them, over all time unless `from` or `to` is given), or all of the project's data with `all=true`. At least one of these is needed. Deleted traces disappear from every list, view, search, usage total and export when the answer comes; their spans are removed from disk when their day is next written again, within `purge_after` (default 1 hour), or at once with `purge=true`. Spans of a deleted trace sent later are kept. Needs a key with scope `admin`; without a key, only from this machine where the server takes keyless requests (`auth = \"auto\"`). Each delete writes one line to the server's audit log (`audit.log` in the data folder): who, what, when and how many, never the content.",
        params: &[FILTERS, DELETE],
        response: "DeleteResult",
        media: &["application/json"],
        auth: true,
        tag: "delete",
    },
    Route {
        method: "POST",
        id: RouteId::Purge,
        path: "/api/v1/purge",
        summary: "Remove deleted data from disk now",
        doc: "Writes a day of the project again now without its deleted traces (for a leaked secret), instead of waiting for `purge_after`. Needs the same key as a delete; audited the same way.",
        params: &[PURGE],
        response: "PurgeResult",
        media: &["application/json"],
        auth: true,
        tag: "delete",
    },
];

/// Finds the GET route of a path; returns it with the decoded path parameter, if any.
#[must_use]
pub fn find(path: &str) -> Option<(&'static Route, Option<String>)> {
    find_method("GET", path)
}

/// Whether some route has this path, whatever its method (for `405` answers).
#[must_use]
pub fn path_known(path: &str) -> Option<Vec<&'static str>> {
    let methods: Vec<&'static str> = ["GET", "DELETE", "POST"]
        .into_iter()
        .filter(|m| find_method(m, path).is_some())
        .collect();
    (!methods.is_empty()).then_some(methods)
}

/// Finds the route of a method and path; returns it with the decoded path parameter.
#[must_use]
pub fn find_method(method: &str, path: &str) -> Option<(&'static Route, Option<String>)> {
    let segs: Vec<&str> = path.trim_end_matches('/').split('/').collect();
    'routes: for r in ROUTES.iter().filter(|r| r.method == method) {
        let t: Vec<&str> = r.path.split('/').collect();
        if t.len() != segs.len() {
            continue;
        }
        let mut arg = None;
        for (a, b) in t.iter().zip(&segs) {
            if a.starts_with('{') {
                if b.is_empty() {
                    continue 'routes;
                }
                arg = Some(crate::params::decode_path(b));
            } else if a != b {
                continue 'routes;
            }
        }
        return Some((r, arg));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_match_their_routes() {
        assert_eq!(
            find("/api/v1/traces").map(|r| r.0.id),
            Some(RouteId::ListTraces)
        );
        assert_eq!(
            find("/api/v1/traces/").map(|r| r.0.id),
            Some(RouteId::ListTraces)
        );
        let (r, arg) = find("/api/v1/sessions/a%2Fb+c").unwrap_or((&ROUTES[0], None));
        assert_eq!(r.id, RouteId::GetSession);
        assert_eq!(arg.as_deref(), Some("a/b+c"));
        assert!(find("/api/v1/nope").is_none());
        assert!(find("/api/v1/traces/a/b").is_none());
        assert!(find("/api/v1/purge").is_none());
        assert_eq!(
            find_method("DELETE", "/api/v1/traces").map(|r| r.0.id),
            Some(RouteId::DeleteTraces)
        );
        assert_eq!(
            find_method("POST", "/api/v1/purge").map(|r| r.0.id),
            Some(RouteId::Purge)
        );
        assert_eq!(path_known("/api/v1/traces"), Some(vec!["GET", "DELETE"]));
        assert_eq!(path_known("/api/v1/purge"), Some(vec!["POST"]));
        assert!(path_known("/api/v1/nope").is_none());
    }
}
