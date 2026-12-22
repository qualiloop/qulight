//! Known GenAI and coding-agent metric series to [`UsagePoint`]s.
//!
//! Only series that measure usage, cost or coding activity are kept; every other metric
//! name is listed in [`MetricsOutput::skipped`]. Values keep the source's temporality
//! (Claude Code and Cursor default to delta); turning deltas and cumulative sums into
//! per-interval numbers is the storage layer's job.

use crate::detect::{self, Probe};
use crate::input::{MetricBatch, MetricData, Temporality};
use crate::keys;
use crate::model::{MetricsOutput, PointKind, Source, TokenType, UsagePoint};
use crate::value::Attributes;

fn token_type(raw: &str) -> TokenType {
    match raw.to_ascii_lowercase().as_str() {
        "input" | "prompt" => TokenType::Input,
        "output" | "completion" => TokenType::Output,
        "cacheread" | "cache_read" | "cache" | "cached" => TokenType::CacheRead,
        "cachecreation" | "cache_creation" | "cache_write" | "cachewrite" => TokenType::CacheWrite,
        "thought" | "thoughts" | "reasoning" => TokenType::Reasoning,
        "tool" => TokenType::Tool,
        other => TokenType::Other(other.to_owned()),
    }
}

/// How one metric name maps. `None` from the closure means "skip this point".
enum Rule {
    /// Token count, type from one of these attribute keys.
    TokensByAttr(&'static [&'static str]),
    /// Token count of a fixed type.
    Tokens(TokenType),
    /// A fixed kind, value multiplied by the factor.
    Fixed(PointKind, f64),
}

fn rule(name: &str) -> Option<Rule> {
    use PointKind as P;
    Some(match name {
        "claude_code.token.usage" | "gemini_cli.token.usage" | "codex.turn.token_usage" => {
            Rule::TokensByAttr(&["type", "token_type", "gen_ai.token.type"])
        }
        "gen_ai.client.token.usage" => Rule::TokensByAttr(&["gen_ai.token.type"]),
        "cursor.token.usage" => Rule::TokensByAttr(&["cursor.token.type"]),
        "gen_ai.client.inference.usage.input_tokens" | "strands.event_loop.input.tokens" => {
            Rule::Tokens(TokenType::Input)
        }
        "gen_ai.client.inference.usage.output_tokens" | "strands.event_loop.output.tokens" => {
            Rule::Tokens(TokenType::Output)
        }
        "gen_ai.client.inference.usage.cache_read.input_tokens"
        | "strands.event_loop.cache_read.input.tokens" => Rule::Tokens(TokenType::CacheRead),
        "gen_ai.client.inference.usage.cache_write.input_tokens"
        | "strands.event_loop.cache_write.input.tokens" => Rule::Tokens(TokenType::CacheWrite),
        "gen_ai.client.inference.usage.reasoning.output_tokens" => {
            Rule::Tokens(TokenType::Reasoning)
        }
        "claude_code.cost.usage" | "cursor.cost.usage" | "operation.cost" => {
            Rule::Fixed(P::CostUsd, 1.0)
        }
        "codex.turn.cost_microusd" => Rule::Fixed(P::CostUsd, 1e-6),
        "claude_code.session.count" | "gemini_cli.session.count" => Rule::Fixed(P::Sessions, 1.0),
        "claude_code.lines_of_code.count" | "gemini_cli.lines.changed" => {
            Rule::Fixed(P::LinesOfCode, 1.0)
        }
        "claude_code.active_time.total" => Rule::Fixed(P::ActiveSeconds, 1.0),
        "claude_code.commit.count" => Rule::Fixed(P::Commits, 1.0),
        "claude_code.pull_request.count" => Rule::Fixed(P::PullRequests, 1.0),
        "cursor.tool.calls"
        | "gemini_cli.tool.call.count"
        | "codex.tool.call"
        | "strands.tool.call_count" => Rule::Fixed(P::ToolCalls, 1.0),
        _ => return None,
    })
}

/// Whether input token points of a source include cache tokens.
fn input_includes_cache(source: Source, metric: &str) -> Option<bool> {
    match source {
        Source::ClaudeCode => Some(false),
        Source::Cursor => None,
        _ if metric.starts_with("strands.") => None,
        _ => Some(true),
    }
}

/// Converts the known series of a batch.
#[allow(
    clippy::too_many_lines,
    reason = "one flat pass over the record reads best"
)]
pub(crate) fn build_all(batch: MetricBatch) -> MetricsOutput {
    let mut out = MetricsOutput::default();
    for rm in batch.resource_metrics {
        let resource = &rm.resource;
        let service = resource.first_text(&["service.name"]);
        for sm in rm.scope_metrics {
            for m in sm.metrics {
                let Some(rule) = rule(&m.name) else {
                    if !out.skipped.contains(&m.name) {
                        out.skipped.push(m.name.clone());
                    }
                    continue;
                };
                let empty = Attributes::new();
                let source = detect::detect(&Probe {
                    scope: &sm.scope.name,
                    service: service.as_deref(),
                    name: &m.name,
                    attrs: &empty,
                    resource,
                });
                let points: Vec<(Attributes, u64, u64, f64, Temporality)> = match m.data {
                    MetricData::Sum {
                        points,
                        temporality,
                        ..
                    } => points
                        .into_iter()
                        .map(|p| {
                            (
                                p.attributes,
                                p.start_time_unix_nano,
                                p.time_unix_nano,
                                p.value,
                                temporality,
                            )
                        })
                        .collect(),
                    MetricData::Gauge { points } => points
                        .into_iter()
                        .map(|p| {
                            (
                                p.attributes,
                                p.start_time_unix_nano,
                                p.time_unix_nano,
                                p.value,
                                Temporality::Unspecified,
                            )
                        })
                        .collect(),
                    MetricData::Histogram {
                        points,
                        temporality,
                    } => points
                        .into_iter()
                        .filter_map(|p| {
                            p.sum.map(|s| {
                                (
                                    p.attributes,
                                    p.start_time_unix_nano,
                                    p.time_unix_nano,
                                    s,
                                    temporality,
                                )
                            })
                        })
                        .collect(),
                    MetricData::Other => Vec::new(),
                };
                for (attrs, start, time, value, temporality) in points {
                    let (kind, value) = match &rule {
                        Rule::TokensByAttr(keys) => {
                            let Some(t) = attrs.first_text(keys) else {
                                continue;
                            };
                            (PointKind::Tokens(token_type(&t)), value)
                        }
                        Rule::Tokens(t) => (PointKind::Tokens(t.clone()), value),
                        Rule::Fixed(k, factor) => (k.clone(), value * factor),
                    };
                    if !value.is_finite() {
                        continue;
                    }
                    let includes = matches!(kind, PointKind::Tokens(TokenType::Input))
                        .then(|| input_includes_cache(source, &m.name))
                        .flatten();
                    out.points.push(UsagePoint {
                        metric: m.name.clone(),
                        kind,
                        value,
                        start_unix_nano: start,
                        time_unix_nano: time,
                        temporality,
                        input_includes_cache: includes,
                        model: attrs.first_text(&[
                            "model",
                            "gen_ai.response.model",
                            "gen_ai.request.model",
                            "cursor.model.name",
                        ]),
                        session_id: attrs
                            .first_text(keys::SESSION)
                            .or_else(|| resource.first_text(keys::SESSION)),
                        user_id: attrs
                            .first_text(keys::USER)
                            .or_else(|| resource.first_text(keys::USER)),
                        source,
                        attributes: attrs,
                        service_name: service.clone(),
                    });
                }
            }
        }
    }
    out
}
