//! Trace-level passes: merging fragments, sharing session ids, and choosing which spans'
//! usage counts.

use std::collections::{HashMap, HashSet};

use crate::input::RawEvent;
use crate::model::{CostSource, Message, ObservationKind, Part, Role, Span, UsageRole};
use crate::value::{AnyValue, Attributes};

/// Name of the event added to a span when another, different span came with the same
/// trace and span id (a sender bug: ids must be unique). The two are kept as one span;
/// the event holds the other span's name, parent, span kind, times and attributes, so
/// nothing it said is lost. Its time is the other span's start.
pub const SAME_ID_EVENT: &str = "qulight.same_id_span";

/// Whether two spans (not fragments) with the same ids are different spans rather than
/// the same span sent again: another name, parent or start time.
fn same_id_conflict(a: &Span, b: &Span) -> bool {
    !a.fragment
        && !b.fragment
        && (a.name != b.name
            || a.parent_span_id != b.parent_span_id
            || a.start_unix_nano != b.start_unix_nano)
}

/// The [`SAME_ID_EVENT`] that keeps what `f` said and the span it was merged into lacks.
fn same_id_event(f: &Span) -> RawEvent {
    let mut a = Attributes::new();
    a.push("name", AnyValue::Str(f.name.clone()));
    if let Some(p) = &f.parent_span_id {
        a.push("parent_span_id", AnyValue::Str(p.clone()));
    }
    a.push("span_kind", AnyValue::Int(span_kind_number(f.span_kind)));
    a.push("end_unix_nano", AnyValue::Str(f.end_unix_nano.to_string()));
    for kv in &f.attributes {
        a.push(kv.key.clone(), kv.value.clone());
    }
    RawEvent {
        name: SAME_ID_EVENT.to_owned(),
        time_unix_nano: f.start_unix_nano,
        attributes: a,
    }
}

fn span_kind_number(k: crate::input::SpanKind) -> i64 {
    use crate::input::SpanKind as K;
    match k {
        K::Unspecified => 0,
        K::Internal => 1,
        K::Server => 2,
        K::Client => 3,
        K::Producer => 4,
        K::Consumer => 5,
    }
}

/// Merges records that describe the same span (same trace and span id): a span plus its
/// content events (`operation.details`, per-message events) become one span. Fields the
/// span lacks are taken from the fragments in time order; messages from per-message events
/// are appended in order. Records whose span never arrived stay as merged fragments
/// (`fragment = true`), so a later batch can merge again.
///
/// Two spans (not fragments) with the same ids but another name, parent or start time
/// are different spans that should not share ids. They are kept as one: the earlier
/// fields win as for a fragment, and the other span's name, parent, kind, times and
/// attributes go into a [`SAME_ID_EVENT`] on it. The same span sent twice merges into one
/// without an event.
#[must_use]
pub fn merge_fragments(spans: Vec<Span>) -> Vec<Span> {
    let mut order: Vec<(String, String)> = Vec::new();
    let mut groups: HashMap<(String, String), Vec<Span>> = HashMap::new();
    for s in spans {
        let key = (s.trace_id.clone(), s.span_id.clone());
        if !groups.contains_key(&key) {
            order.push(key.clone());
        }
        groups.entry(key).or_default().push(s);
    }
    let mut out = Vec::with_capacity(order.len());
    for key in order {
        let Some(mut group) = groups.remove(&key) else {
            continue;
        };
        if group.len() == 1 {
            out.extend(group);
            continue;
        }
        group.sort_by_key(|s| (s.fragment, s.end_unix_nano));
        let mut it = group.into_iter();
        let Some(mut base) = it.next() else {
            continue;
        };
        let base_is_span = !base.fragment;
        let had_input = !base.input.is_empty();
        let had_output = !base.output.is_empty();
        let had_system = !base.system.is_empty();
        for f in it {
            if same_id_conflict(&base, &f) {
                let ev = same_id_event(&f);
                if !base.events.contains(&ev) {
                    base.events.push(ev);
                }
            }
            merge_into(&mut base, f, had_input, had_output, had_system);
        }
        base.fragment = !base_is_span;
        drop_echoed_tool_messages(&mut base.input);
        out.push(base);
    }
    out
}

fn result_ids(m: &Message) -> Vec<&str> {
    m.parts
        .iter()
        .filter_map(|p| match p {
            Part::ToolResult { id: Some(id), .. } => Some(id.as_str()),
            _ => None,
        })
        .collect()
}

/// Some instrumentations (the OpenTelemetry Bedrock one) send a tool result twice in the
/// per-message events: once as a `gen_ai.tool.message` and once inside the user message
/// that carries it to the model. Keeps the user message and drops the tool messages whose
/// results it holds in full.
fn drop_echoed_tool_messages(msgs: &mut Vec<Message>) {
    let carried: HashSet<String> = msgs
        .iter()
        .filter(|m| !matches!(m.role, Role::Tool))
        .flat_map(|m| result_ids(m).into_iter().map(str::to_owned))
        .collect();
    if carried.is_empty() {
        return;
    }
    msgs.retain(|m| {
        if !matches!(m.role, Role::Tool) {
            return true;
        }
        let ids = result_ids(m);
        ids.is_empty() || !ids.iter().all(|i| carried.contains(*i))
    });
}

fn fill<T>(a: &mut Option<T>, b: Option<T>) {
    if a.is_none() {
        *a = b;
    }
}

fn merge_into(base: &mut Span, f: Span, had_input: bool, had_output: bool, had_system: bool) {
    if !had_input {
        base.input.extend(f.input);
    }
    if !had_output {
        base.output.extend(f.output);
    }
    if !had_system {
        base.system.extend(f.system);
    }
    if base.tool_definitions.is_empty() {
        base.tool_definitions = f.tool_definitions;
    }
    if base.finish_reasons.is_empty() {
        base.finish_reasons = f.finish_reasons;
    }
    if matches!(base.kind, ObservationKind::Span | ObservationKind::Event) {
        base.kind = f.kind;
    }
    if base.usage.is_none() && f.usage.is_some() {
        base.usage = f.usage;
        base.usage_role = f.usage_role;
    }
    fill(&mut base.cost, f.cost);
    fill(&mut base.provider, f.provider);
    fill(&mut base.request_model, f.request_model);
    fill(&mut base.response_model, f.response_model);
    fill(&mut base.operation_name, f.operation_name);
    if base.session_id.is_none() {
        base.session_id = f.session_id;
        base.session_key = f.session_key;
    }
    fill(&mut base.user_id, f.user_id);
    fill(&mut base.agent, f.agent);
    fill(&mut base.tool, f.tool);
    fill(&mut base.time_to_first_token_ms, f.time_to_first_token_ms);
    fill(&mut base.error_type, f.error_type);
    if base.start_unix_nano == 0 {
        base.start_unix_nano = f.start_unix_nano;
    }
    base.end_unix_nano = base.end_unix_nano.max(f.end_unix_nano);
    if !f.fragment && !f.end_missing && f.end_unix_nano > 0 {
        base.end_missing = false;
    }
    for e in f.events {
        if !base.events.contains(&e) {
            base.events.push(e);
        }
    }
}

/// Resolves the spans of a batch, trace by trace:
///
/// 1. Spans without a session or user id inherit the one of the root-most span of their
///    trace that has it.
/// 2. A billable span that has a billable descendant (an LLM span wrapping the HTTP-level
///    LLM span, or an agent span reported as LLM) becomes `Aggregate`: the innermost record
///    of a call is the one counted.
/// 3. An `Aggregate` span that has usage but no billable descendant becomes `Billable`
///    (agent or chain spans that are the only usage record of their calls). Events stay as
///    they are.
/// 4. Billable spans with the same provider request id (one call seen by two
///    instrumentations, or as a span and a log event) keep one: the one with a reported cost,
///    else the first; the others become `Duplicate`.
///
/// Run it again on the whole trace when late spans arrive: roles depend on descendants.
pub fn resolve_trace(spans: &mut [Span]) {
    let mut by_trace: HashMap<&str, Vec<usize>> = HashMap::new();
    for (i, s) in spans.iter().enumerate() {
        by_trace.entry(s.trace_id.as_str()).or_default().push(i);
    }
    let traces: Vec<Vec<usize>> = by_trace.into_values().collect();
    for idx in traces {
        share_ids(spans, &idx);
        settle_roles(spans, &idx);
        name_graph_nodes(spans, &idx);
    }
    dedupe_requests(spans);
}

/// The `metadata` attribute of a LangChain run (OpenInference sends it as JSON text).
fn run_metadata(s: &Span) -> Option<serde_json::Map<String, serde_json::Value>> {
    match serde_json::from_str(&s.attributes.first_text(&["metadata"])?) {
        Ok(serde_json::Value::Object(m)) => Some(m),
        _ => None,
    }
}

/// An agent named after its LangGraph node (OpenInference names the node's run, so every
/// graph's model node is "agent") takes the name of its graph: the parent run, a LangGraph
/// run of another name. Graphs without a name of their own ("LangGraph") leave it as is.
fn name_graph_nodes(spans: &mut [Span], idx: &[usize]) {
    let pos: HashMap<&str, usize> = idx
        .iter()
        .map(|&i| (spans[i].span_id.as_str(), i))
        .collect();
    let mut renames: Vec<(usize, String)> = Vec::new();
    for &i in idx {
        let s = &spans[i];
        if s.kind != ObservationKind::Agent
            || s.agent.as_ref().and_then(|a| a.name.as_deref()) != Some(s.name.as_str())
        {
            continue;
        }
        let is_node = run_metadata(s).is_some_and(|m| {
            m.get("langgraph_node").and_then(serde_json::Value::as_str) == Some(s.name.as_str())
        });
        let Some(&p) = s.parent_span_id.as_deref().and_then(|p| pos.get(p)) else {
            continue;
        };
        let graph = &spans[p];
        let is_graph = run_metadata(graph).is_some_and(|m| {
            m.get("ls_integration").and_then(serde_json::Value::as_str) == Some("langgraph")
        });
        if is_node && is_graph && graph.name != s.name && graph.name != "LangGraph" {
            renames.push((i, graph.name.clone()));
        }
    }
    for (i, name) in renames {
        if let Some(a) = spans[i].agent.as_mut() {
            a.name = Some(name);
        }
    }
}

fn share_ids(spans: &mut [Span], idx: &[usize]) {
    let ids: HashSet<&str> = idx.iter().map(|&i| spans[i].span_id.as_str()).collect();
    let mut roots: Vec<usize> = idx
        .iter()
        .copied()
        .filter(|&i| {
            spans[i]
                .parent_span_id
                .as_deref()
                .is_none_or(|p| !ids.contains(p))
        })
        .collect();
    roots.sort_by_key(|&i| spans[i].start_unix_nano);
    let mut ordered: Vec<usize> = roots.clone();
    let is_root: HashSet<usize> = roots.iter().copied().collect();
    let mut rest: Vec<usize> = idx
        .iter()
        .copied()
        .filter(|i| !is_root.contains(i))
        .collect();
    rest.sort_by_key(|&i| spans[i].start_unix_nano);
    ordered.extend(rest);
    let session = ordered.iter().find_map(|&i| {
        spans[i]
            .session_id
            .clone()
            .map(|s| (s, spans[i].session_key.clone()))
    });
    let user = ordered.iter().find_map(|&i| spans[i].user_id.clone());
    for &i in idx {
        let s = &mut spans[i];
        if s.session_id.is_none()
            && let Some((id, key)) = &session
        {
            s.session_id = Some(id.clone());
            s.session_key.clone_from(key);
        }
        if s.user_id.is_none() {
            s.user_id.clone_from(&user);
        }
    }
}

fn counts(s: &Span) -> bool {
    s.usage.as_ref().is_some_and(|u| !u.is_empty())
}

fn settle_roles(spans: &mut [Span], idx: &[usize]) {
    let pos: HashMap<&str, usize> = idx
        .iter()
        .map(|&i| (spans[i].span_id.as_str(), i))
        .collect();
    let mut children: HashMap<usize, Vec<usize>> = HashMap::new();
    for &i in idx {
        if let Some(p) = spans[i].parent_span_id.as_deref().and_then(|p| pos.get(p))
            && *p != i
        {
            children.entry(*p).or_default().push(i);
        }
    }
    // Post-order without recursion, so children are settled before their parent.
    // `billed[i]`: span i or a descendant is billable with usage, after settling.
    let mut billed: HashMap<usize, bool> = HashMap::new();
    for &start in idx {
        let mut stack = vec![(start, false)];
        let mut on_path = HashSet::new();
        while let Some((i, expanded)) = stack.pop() {
            if billed.contains_key(&i) {
                continue;
            }
            if expanded {
                on_path.remove(&i);
                let has_below = children
                    .get(&i)
                    .is_some_and(|c| c.iter().any(|k| billed.get(k).copied().unwrap_or(false)));
                let s = &mut spans[i];
                match s.usage_role {
                    UsageRole::Billable if counts(s) && has_below => {
                        s.usage_role = UsageRole::Aggregate;
                    }
                    UsageRole::Aggregate
                        if counts(s) && !has_below && s.kind != ObservationKind::Event =>
                    {
                        s.usage_role = UsageRole::Billable;
                    }
                    _ => {}
                }
                let me = s.usage_role == UsageRole::Billable && counts(s);
                billed.insert(i, has_below || me);
            } else {
                if !on_path.insert(i) {
                    // Cycle in parent links: stop here.
                    billed.insert(i, false);
                    continue;
                }
                stack.push((i, true));
                for &k in children.get(&i).map_or(&[][..], Vec::as_slice) {
                    if !billed.contains_key(&k) && !on_path.contains(&k) {
                        stack.push((k, false));
                    }
                }
            }
        }
    }
}

fn dedupe_requests(spans: &mut [Span]) {
    let mut groups: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, s) in spans.iter().enumerate() {
        if s.usage_role == UsageRole::Billable
            && counts(s)
            && let Some(r) = &s.correlation.request_id
            && !r.is_empty()
        {
            groups.entry(r.clone()).or_default().push(i);
        }
    }
    for (_, idx) in groups {
        if idx.len() < 2 {
            continue;
        }
        let keep = idx
            .iter()
            .copied()
            .find(|&i| {
                matches!(
                    spans[i].cost.as_ref().map(|c| &c.source),
                    Some(CostSource::Reported(_))
                )
            })
            .unwrap_or(idx[0]);
        let scope = crate::model::CallScope::of(&spans[keep]);
        for i in idx {
            if i != keep && scope.matches(crate::model::CallScope::of(&spans[i])) {
                spans[i].usage_role = UsageRole::Duplicate;
            }
        }
    }
}
