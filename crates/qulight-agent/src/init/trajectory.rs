//! Optional checks on one stored turn. Only counts and booleans leave this module.
use super::{Failure, Map, Value, json};
use std::collections::HashMap;

pub(super) struct Expected<'a> {
    pub span: Option<&'a str>,
    models: Option<u64>,
    tool: Option<&'a str>,
    session: bool,
}

impl<'a> Expected<'a> {
    pub(super) fn parse(args: &'a Map<String, Value>) -> Result<Self, Failure> {
        let span = args.get("expect_span").and_then(Value::as_str);
        let tool = args.get("expect_tool").and_then(Value::as_str);
        let models = args
            .get("expect_models")
            .map(|v| {
                v.as_u64()
                    .filter(|n| *n > 0)
                    .ok_or_else(|| Failure::usage("--expect-models needs a positive count."))
            })
            .transpose()?;
        let session = args.get("expect_session").and_then(Value::as_bool) == Some(true);
        let expected = Self {
            span,
            models,
            tool,
            session,
        };
        if [span, tool]
            .into_iter()
            .flatten()
            .any(|v| v.trim().is_empty())
        {
            return Err(Failure::usage("Give a nonempty operation or tool name."));
        }
        if (span.is_some() || expected.strict()) && !args.contains_key("verify_trace") {
            return Err(Failure::usage(
                "Use --expect-span, --expect-models, --expect-tool or --expect-session with --verify-trace and --after-check.",
            ));
        }
        Ok(expected)
    }

    fn strict(&self) -> bool {
        self.models.is_some() || self.tool.is_some() || self.session
    }

    pub(super) fn check(&self, rows: &[&Value]) -> Value {
        let models = rows.iter().filter(|s| s["kind"] == "llm").count();
        let tools = rows.iter().filter(|s| s["kind"] == "tool").count();
        let root = connected_root(rows);
        let grouped =
            root.is_some_and(|r| rows.len() > 1 && r["kind"] != "llm" && r["kind"] != "tool");
        let session = rows
            .iter()
            .filter_map(|s| s["session_id"].as_str())
            .find(|id| !id.trim().is_empty());
        let consistent = session.is_some()
            && (root.is_some_and(|r| r["session_id"].as_str() == session)
                || (models > 0
                    && rows
                        .iter()
                        .filter(|s| s["kind"] == "llm" || s["kind"] == "tool")
                        .all(|s| s["session_id"].as_str() == session)))
            && rows
                .iter()
                .all(|s| s["session_id"].is_null() || s["session_id"].as_str() == session);
        let reason = if self.strict() && !grouped {
            Some(
                "Expected one connected turn. Wrap the entire operation, including stream consumption, in a parent span.",
            )
        } else if self.models.is_some_and(|n| n != models as u64) {
            Some(
                "The model count differs from the expected turn. Check for missing, duplicated or separately traced calls.",
            )
        } else if self.tool.is_some_and(|name| {
            !rows
                .iter()
                .any(|s| s["kind"] == "tool" && s["name"] == name)
        }) {
            Some(
                "The expected tool span is missing. Check the executed tool and its parent context.",
            )
        } else if self.session && !consistent {
            Some(
                "A consistent session ID was not found. Pass the existing conversation ID to the turn span.",
            )
        } else {
            None
        };
        let message = reason.unwrap_or(if self.strict() {
            "Verified a fresh turn and the requested trace structure."
        } else if models == 1 && rows.len() == 1 {
            "Verified one model call. For a multi-step turn, check the parent, model count and tools with --expect-models and --expect-tool."
        } else {
            "Received a fresh matching operation from the application service."
        });
        let (mut coverage, warnings) = model_report(rows, models);
        coverage["models"] = json!(models);
        coverage["tools"] = json!(tools);
        coverage["grouped"] = json!(grouped);
        coverage["session"] = json!(consistent);
        coverage["structure_checked"] = json!(self.strict());
        json!({"verified":reason.is_none(),"status":if reason.is_none() {"verified"}else{"pending"},
            "warnings":warnings,"message":message,"coverage":coverage})
    }
}

fn model_report(rows: &[&Value], models: usize) -> (Value, Vec<&'static str>) {
    let mut tokens = 0;
    let mut priced = 0;
    let mut duplicates = 0;
    let mut failed = 0;
    let mut missing_model = 0;
    for row in rows.iter().filter(|s| s["kind"] == "llm") {
        if row["usage"]["role"] == "duplicate" {
            duplicates += 1;
            continue;
        }
        if row["status"] == "error" {
            failed += 1;
        }
        if row["model"].as_str().is_none_or(str::is_empty) {
            missing_model += 1;
        }
        if row["usage"]["total_tokens"].as_u64().unwrap_or_default() > 0 {
            tokens += 1;
        }
        if row["cost_usd"].is_number() {
            priced += 1;
        }
    }
    let counted = models - duplicates;
    let mut warnings = Vec::new();
    if duplicates > 0 {
        warnings.push("Duplicate model reports were excluded from totals. Check for overlapping instrumentation or reused response IDs.");
    }
    if missing_model > 0 {
        warnings.push("A model name is missing. Verify the provider adapter and request settings.");
    }
    if failed > 0 {
        warnings.push("A model call failed. Failed requests may report no usage.");
    }
    if tokens < counted {
        warnings.push("Some model calls have no positive token counts. Check SDK usage reporting and stream completion.");
    }
    if rows.iter().any(|s| {
        s["kind"] == "llm"
            && s["usage"]["role"] != "duplicate"
            && s["usage"]["total_tokens"].as_u64().is_some_and(|n| n > 0)
            && !s["cost_usd"].is_number()
    }) {
        warnings.push("Some calls reported tokens without a matching price. Check the provider and model or configure --prices (docs/agents.md#custom-model-prices).");
    }
    (
        json!({
            "with_tokens":tokens,"with_cost":priced,"duplicates":duplicates,"failed_models":failed,
            "missing_model_names":missing_model}),
        warnings,
    )
}

// Walk down from the only root so a disconnected cycle cannot count as part of
// a turn. Avoid recursion and repeated parent-chain scans for deep traces.
fn connected_root<'a>(rows: &[&'a Value]) -> Option<&'a Value> {
    let mut children: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut root = None;
    for &row in rows {
        let id = row["span_id"].as_str().filter(|id| !id.is_empty())?;
        if let Some(parent) = row["parent_span_id"].as_str().filter(|p| !p.is_empty()) {
            children.entry(parent).or_default().push(id);
        } else if root.replace(row).is_some() {
            return None;
        }
    }
    let mut stack = vec![root?["span_id"].as_str()?];
    let mut seen = std::collections::HashSet::new();
    while let Some(id) = stack.pop() {
        if !seen.insert(id) {
            return None;
        }
        if let Some(kids) = children.remove(id) {
            stack.extend(kids);
        }
    }
    (seen.len() == rows.len()).then_some(root?)
}
