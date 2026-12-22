//! OpenAI Agents SDK native trace export (`{"data": [trace, span, ...]}`), as a custom
//! tracing processor or the ingest body would see it. Not OTLP.

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::{Map, Value as Json};

use crate::content::{args_value, messages_from_json};
use crate::input::{SpanKind, StatusCode};
use crate::model::{
    Agent, CacheConvention, Correlation, ObservationKind as K, Origin, Role, Source, Span, Status,
    ToolCall, UsageRole,
};
use crate::pricing::PriceTable;
use crate::usage;
use crate::util::{parse_rfc3339, synth_span_id};
use crate::value::{AnyValue, Attributes, KeyValue};

/// `trace_4f1c...` to `4f1c...`; other ids are kept, or hashed when not hex.
fn strip_id(id: &str, prefix: &str, len: usize) -> String {
    let rest = id.strip_prefix(prefix).unwrap_or(id).to_ascii_lowercase();
    if rest.len() == len && rest.bytes().all(|b| b.is_ascii_hexdigit()) {
        rest
    } else if len == 32 {
        crate::util::synth_trace_id(&[id])
    } else {
        synth_span_id(&[id])
    }
}

fn s(o: &Map<String, Json>, k: &str) -> Option<String> {
    o.get(k).and_then(Json::as_str).map(str::to_owned)
}

/// Name, session and user of a trace object.
type TraceInfo = (Option<String>, Option<String>, Option<String>);

/// Normalises a native export. Items that are not objects are skipped.
#[allow(
    clippy::too_many_lines,
    reason = "one flat pass over the record reads best"
)]
pub(crate) fn build(root: &Json, prices: &PriceTable) -> Vec<Span> {
    let items: &[Json] = match root {
        Json::Object(o) => o
            .get("data")
            .and_then(Json::as_array)
            .map_or(&[], Vec::as_slice),
        Json::Array(a) => a,
        _ => &[],
    };
    let mut traces: HashMap<String, TraceInfo> = HashMap::new();
    for it in items {
        if let Some(o) = it.as_object()
            && o.get("object").and_then(Json::as_str) == Some("trace")
            && let Some(id) = s(o, "id")
        {
            let user = o
                .get("metadata")
                .and_then(|m| m.get("user").or_else(|| m.get("user_id")))
                .and_then(Json::as_str)
                .map(str::to_owned);
            traces.insert(id, (s(o, "group_id"), s(o, "workflow_name"), user));
        }
    }
    let resource = Arc::new(Attributes::new());
    let mut out = Vec::new();
    for it in items {
        let Some(o) = it.as_object() else { continue };
        let object = o.get("object").and_then(Json::as_str).unwrap_or_default();
        if object == "trace" {
            // The trace itself becomes the root workflow span.
            let Some(id) = s(o, "id") else { continue };
            let (group, workflow, user) = traces.get(&id).cloned().unwrap_or_default();
            let mut span = empty_span(&id, &id, None, K::Workflow, &resource);
            span.name = workflow.clone().unwrap_or_else(|| "trace".to_owned());
            span.span_id = strip_id(&id, "trace_", 16);
            span.session_id.clone_from(&group);
            span.session_key = group.is_some().then(|| "group_id".to_owned());
            span.user_id = user;
            span.agent = workflow.map(|w| Agent {
                name: Some(w),
                ..Agent::default()
            });
            span.attributes = attrs_from(it);
            out.push(span);
            continue;
        }
        if object != "trace.span" {
            continue;
        }
        let (Some(id), Some(trace)) = (s(o, "id"), s(o, "trace_id")) else {
            continue;
        };
        let parent = s(o, "parent_id")
            .map(|p| strip_id(&p, "span_", 16))
            // Top spans hang under the trace's root span.
            .or_else(|| Some(strip_id(&trace, "trace_", 16)));
        let data = o
            .get("span_data")
            .and_then(Json::as_object)
            .cloned()
            .unwrap_or_default();
        let typ = s(&data, "type").unwrap_or_default();
        let custom = data.get("data").and_then(Json::as_object);
        let sdk_type = custom.and_then(|c| s(c, "sdk_span_type"));
        let kind = match typ.as_str() {
            "generation" | "response" | "transcription" | "speech" => K::Llm,
            "agent" => K::Agent,
            "function" | "mcp_tools" => K::Tool,
            "handoff" => K::Handoff,
            "guardrail" => K::Guardrail,
            "custom" if sdk_type.as_deref() == Some("task") => K::Workflow,
            "custom" if sdk_type.as_deref() == Some("turn") => K::Chain,
            _ => K::Chain,
        };
        let mut span = empty_span(&trace, &id, parent, kind, &resource);
        span.operation_name = Some(sdk_type.clone().unwrap_or_else(|| typ.clone()));
        span.name = s(&data, "name").unwrap_or_else(|| typ.clone());
        span.start_unix_nano = o
            .get("started_at")
            .and_then(Json::as_str)
            .and_then(parse_rfc3339)
            .unwrap_or(0);
        span.end_unix_nano = o
            .get("ended_at")
            .and_then(Json::as_str)
            .and_then(parse_rfc3339)
            .unwrap_or(span.start_unix_nano)
            .max(span.start_unix_nano);
        if let Some(err) = o.get("error").filter(|e| !e.is_null()) {
            span.status = Status {
                code: StatusCode::Error,
                message: err
                    .get("message")
                    .and_then(Json::as_str)
                    .map(str::to_owned)
                    .or_else(|| Some(err.to_string())),
            };
            span.error_type = Some("error".to_owned());
        }
        if let Some((group, _, user)) = traces.get(&trace) {
            span.session_id.clone_from(group);
            span.session_key = group.is_some().then(|| "group_id".to_owned());
            span.user_id.clone_from(user);
        }
        match typ.as_str() {
            "generation" => {
                span.request_model = s(&data, "model");
                span.provider = Some("openai".to_owned());
                if let Some(i) = data.get("input") {
                    span.input = messages_from_json(i, &Role::User);
                }
                if let Some(out_msgs) = data.get("output") {
                    span.output = messages_from_json(out_msgs, &Role::Assistant);
                }
            }
            "response" => {
                span.correlation = Correlation {
                    request_id: s(&data, "response_id"),
                    ..Correlation::default()
                };
                span.provider = Some("openai".to_owned());
            }
            "agent" => {
                span.agent = Some(Agent {
                    name: s(&data, "name"),
                    ..Agent::default()
                });
            }
            "function" => {
                span.tool = Some(ToolCall {
                    name: s(&data, "name"),
                    id: None,
                    arguments: data.get("input").map(args_value),
                    result: data.get("output").map(args_value),
                    success: None,
                });
            }
            "handoff" => {
                span.input_value = data.get("from_agent").cloned();
                span.output_value = data.get("to_agent").cloned();
            }
            "custom" => {
                if let Some(agent) = custom.and_then(|c| s(c, "agent_name")) {
                    span.agent = Some(Agent {
                        name: Some(agent),
                        ..Agent::default()
                    });
                }
            }
            _ => {}
        }
        let usage_json = data
            .get("usage")
            .or_else(|| custom.and_then(|c| c.get("usage")));
        if let Some(u) = usage_json {
            // The exporter moves everything but input/output tokens into `details`.
            let mut flat = u.clone();
            if let (Some(obj), Some(Json::Object(details))) =
                (flat.as_object_mut(), u.get("details"))
            {
                for (k, v) in details {
                    obj.entry(k.clone()).or_insert_with(|| v.clone());
                }
            }
            span.usage = usage::from_json(&flat).finish(Some(CacheConvention::Included), true);
            span.usage_role = if kind.is_model_call() {
                UsageRole::Billable
            } else {
                UsageRole::Aggregate
            };
        }
        span.attributes = attrs_from(it);
        crate::span::refresh_cost(&mut span, prices);
        out.push(span);
    }
    out
}

fn attrs_from(item: &Json) -> Attributes {
    match AnyValue::from_json(item) {
        AnyValue::Map(kvs) => Attributes(kvs),
        other => Attributes(vec![KeyValue::new("value", other)]),
    }
}

fn empty_span(
    trace: &str,
    id: &str,
    parent: Option<String>,
    kind: K,
    resource: &Arc<Attributes>,
) -> Span {
    Span {
        trace_id: strip_id(trace, "trace_", 32),
        span_id: strip_id(id, "span_", 16),
        parent_span_id: parent,
        name: String::new(),
        span_kind: SpanKind::Internal,
        start_unix_nano: 0,
        end_unix_nano: 0,
        end_missing: false,
        status: Status::default(),
        error_type: None,
        origin: Origin::Native,
        ids_synthesized: false,
        fragment: false,
        source: Source::OpenAiAgents,
        kind,
        operation_name: None,
        service_name: None,
        provider: None,
        server_address: None,
        request_model: None,
        response_model: None,
        session_id: None,
        session_key: None,
        user_id: None,
        agent: None,
        correlation: Correlation::default(),
        system: Vec::new(),
        input: Vec::new(),
        output: Vec::new(),
        tool_definitions: Vec::new(),
        tool: None,
        input_value: None,
        output_value: None,
        finish_reasons: Vec::new(),
        time_to_first_token_ms: None,
        usage: None,
        usage_role: UsageRole::Billable,
        cost: None,
        attributes: Attributes::new(),
        events: Vec::new(),
        links: Vec::new(),
        resource: Arc::clone(resource),
        scope_name: "openai-agents".to_owned(),
    }
}
