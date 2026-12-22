//! Token usage reading: every key spelling and both cache conventions.

use serde_json::Value as Json;

use crate::keys;
use crate::model::{CacheConvention, Usage};
use crate::value::Attributes;

/// Counts as read, before conversion to the canonical convention.
#[derive(Debug, Clone, Default)]
pub(crate) struct RawUsage {
    pub input: Option<u64>,
    pub output: Option<u64>,
    pub cache_read: Option<u64>,
    pub cache_write: Option<u64>,
    pub cache_write_short: Option<u64>,
    pub cache_write_long: Option<u64>,
    pub reasoning: Option<u64>,
    pub total: Option<u64>,
    /// Convention implied by the key spelling itself (Anthropic raw keys), if any.
    pub implied: Option<CacheConvention>,
}

impl RawUsage {
    fn is_empty(&self) -> bool {
        self.input.is_none()
            && self.output.is_none()
            && self.cache_read.is_none()
            && self.cache_write.is_none()
            && self.cache_write_short.is_none()
            && self.cache_write_long.is_none()
            && self.reasoning.is_none()
            && self.total.is_none()
    }

    /// Fills fields that are still empty from `other`.
    pub(crate) fn fill_from(&mut self, other: &Self) {
        fn fill(a: &mut Option<u64>, b: Option<u64>) {
            if a.is_none() {
                *a = b;
            }
        }
        fill(&mut self.input, other.input);
        fill(&mut self.output, other.output);
        fill(&mut self.cache_read, other.cache_read);
        fill(&mut self.cache_write, other.cache_write);
        fill(&mut self.cache_write_short, other.cache_write_short);
        fill(&mut self.cache_write_long, other.cache_write_long);
        fill(&mut self.reasoning, other.reasoning);
        fill(&mut self.total, other.total);
        if self.implied.is_none() {
            self.implied = other.implied;
        }
    }

    /// Converts to the canonical model: input includes cache reads and writes, output
    /// includes reasoning.
    ///
    /// `convention` is the source's rule when known. When it is not, or when the counts
    /// contradict it (cached tokens larger than the whole input), input is taken as
    /// excluding cache tokens.
    pub(crate) fn finish(
        mut self,
        convention: Option<CacheConvention>,
        reasoning_in_output: bool,
    ) -> Option<Usage> {
        if self.is_empty() {
            return None;
        }
        if self.cache_write.is_none()
            && (self.cache_write_short.is_some() || self.cache_write_long.is_some())
        {
            self.cache_write = Some(
                self.cache_write_short
                    .unwrap_or(0)
                    .saturating_add(self.cache_write_long.unwrap_or(0)),
            );
        }
        // Counts are whatever the sender wrote, up to u64::MAX: saturate, never wrap.
        let cached = self
            .cache_read
            .unwrap_or(0)
            .saturating_add(self.cache_write.unwrap_or(0));
        let mut conv = self
            .implied
            .or(convention)
            .unwrap_or(CacheConvention::Included);
        if let Some(input) = self.input
            && cached > input
        {
            conv = CacheConvention::Separate;
        }
        // Unknown convention with a reported total: input + output + cache == total means
        // the input excluded cache.
        if convention.is_none()
            && self.implied.is_none()
            && cached > 0
            && let (Some(i), Some(o), Some(t)) = (self.input, self.output, self.total)
            && i.saturating_add(o).saturating_add(cached) == t
            && i.saturating_add(o) != t
        {
            conv = CacheConvention::Separate;
        }
        let input = match (conv, self.input) {
            (CacheConvention::Separate, Some(i)) => Some(i.saturating_add(cached)),
            (CacheConvention::Separate, None) if cached > 0 => Some(cached),
            (_, i) => i,
        };
        let output = match (reasoning_in_output, self.output, self.reasoning) {
            (false, Some(o), Some(r)) => Some(o.saturating_add(r)),
            (_, o, _) => o,
        };
        Some(Usage {
            input_tokens: input,
            output_tokens: output,
            cache_read_tokens: self.cache_read,
            cache_write_tokens: self.cache_write,
            cache_write_long_tokens: self.cache_write_long,
            reasoning_tokens: self.reasoning,
            total_tokens: self.total,
            input_convention: conv,
        })
    }
}

/// Reads usage from flat attributes.
pub(crate) fn from_attributes(a: &Attributes) -> RawUsage {
    let mut u = RawUsage {
        input: a.first_u64(keys::INPUT_TOKENS),
        output: a.first_u64(keys::OUTPUT_TOKENS),
        cache_read: a.first_u64(keys::CACHE_READ_TOKENS),
        cache_write: a.first_u64(keys::CACHE_WRITE_TOKENS),
        cache_write_short: a.first_u64(keys::CACHE_WRITE_SHORT_TOKENS),
        cache_write_long: a.first_u64(keys::CACHE_WRITE_LONG_TOKENS),
        reasoning: a.first_u64(keys::REASONING_TOKENS),
        total: a.first_u64(keys::TOTAL_TOKENS),
        implied: None,
    };
    // LangSmith: cache and reasoning as Python dict text.
    if let Some(d) = a.first_json(&["gen_ai.usage.input_token_details"]) {
        let o = from_json(&d);
        if u.cache_read.is_none() {
            u.cache_read = o.cache_read;
        }
        if u.cache_write.is_none() {
            u.cache_write = o.cache_write;
        }
    }
    if let Some(d) = a.first_json(&["gen_ai.usage.output_token_details"])
        && u.reasoning.is_none()
    {
        u.reasoning = from_json(&d).reasoning;
    }
    u
}

/// Reads Pydantic AI's per-run usage (`gen_ai.aggregated_usage.*`).
pub(crate) fn aggregated(a: &Attributes) -> RawUsage {
    let p = keys::AGGREGATED_USAGE_PREFIX;
    let k = |s: &str| format!("{p}{s}");
    let get = |names: &[&str]| names.iter().find_map(|n| a.first_u64(&[k(n).as_str()]));
    RawUsage {
        input: get(&["input_tokens"]),
        output: get(&["output_tokens"]),
        cache_read: get(&["cache_read.input_tokens", "details.cache_read_tokens"]),
        cache_write: get(&["cache_creation.input_tokens", "details.cache_write_tokens"]),
        reasoning: get(&["reasoning.output_tokens", "details.reasoning_tokens"]),
        ..RawUsage::default()
    }
}

fn num(v: &Json) -> Option<u64> {
    match v {
        Json::Number(n) => n.as_u64().or_else(|| {
            n.as_f64().filter(|f| *f >= 0.0 && f.is_finite()).map(|f| {
                #[allow(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    reason = "non-negative finite token count"
                )]
                let x = f.round() as u64;
                x
            })
        }),
        Json::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn pick(o: &Json, paths: &[&str]) -> Option<u64> {
    paths.iter().find_map(|p| {
        if p.starts_with('/') {
            o.pointer(p).and_then(num)
        } else {
            o.get(*p).and_then(num)
        }
    })
}

/// Reads usage from a JSON object in any provider or SDK spelling: OpenAI chat and
/// Responses, Anthropic, Gemini, Bedrock, Vercel, LangChain `usage_metadata`, Langfuse
/// `usage_details`, Codex token counts.
#[allow(
    clippy::too_many_lines,
    reason = "one flat pass over the record reads best"
)]
pub(crate) fn from_json(v: &Json) -> RawUsage {
    let v = match v {
        Json::String(s) => match crate::value::decode_json_text(s) {
            Some(d) => d,
            None => return RawUsage::default(),
        },
        other => other.clone(),
    };
    if !v.is_object() {
        return RawUsage::default();
    }
    // Anthropic raw usage keeps cache counts beside an input that excludes them.
    let anthropic = v.get("cache_read_input_tokens").is_some()
        || v.get("cache_creation_input_tokens").is_some()
        || v.get("cacheReadInputTokens").is_some()
            && v.get("inputTokens").is_some()
            && v.get("totalTokens").is_none();
    RawUsage {
        input: pick(
            &v,
            &[
                "input_tokens",
                "prompt_tokens",
                "inputTokens",
                "promptTokens",
                "promptTokenCount",
                "input_token_count",
                "input",
            ],
        ),
        output: pick(
            &v,
            &[
                "output_tokens",
                "completion_tokens",
                "outputTokens",
                "completionTokens",
                "candidatesTokenCount",
                "output_token_count",
                "output",
            ],
        ),
        cache_read: pick(
            &v,
            &[
                "cache_read_input_tokens",
                "cached_input_tokens",
                "cachedInputTokens",
                "cacheReadInputTokens",
                "cachedContentTokenCount",
                "input_cached_tokens",
                "input_cache_read",
                "cache_read_tokens",
                "cache_read",
                "/prompt_tokens_details/cached_tokens",
                "/input_tokens_details/cached_tokens",
                "/input_token_details/cache_read",
                "/inputTokenDetails/cacheReadTokens",
            ],
        ),
        cache_write: pick(
            &v,
            &[
                "cache_creation_input_tokens",
                "cache_write_input_tokens",
                "cacheCreationInputTokens",
                "cacheWriteInputTokens",
                "input_cache_creation",
                "input_cache_write",
                "cache_creation_tokens",
                "cache_write_tokens",
                "cache_creation",
                "/input_token_details/cache_creation",
                "/inputTokenDetails/cacheWriteTokens",
            ],
        ),
        cache_write_short: pick(
            &v,
            &[
                "/cache_creation/ephemeral_5m_input_tokens",
                "input_cache_creation_5m",
            ],
        ),
        cache_write_long: pick(
            &v,
            &[
                "/cache_creation/ephemeral_1h_input_tokens",
                "input_cache_creation_1h",
            ],
        ),
        reasoning: pick(
            &v,
            &[
                "reasoning_tokens",
                "reasoning_output_tokens",
                "reasoningTokens",
                "thoughtsTokenCount",
                "output_reasoning_tokens",
                "output_reasoning",
                "/completion_tokens_details/reasoning_tokens",
                "/output_tokens_details/reasoning_tokens",
                "/output_token_details/reasoning",
                "/outputTokenDetails/reasoningTokens",
            ],
        ),
        total: pick(
            &v,
            &["total_tokens", "totalTokens", "totalTokenCount", "total"],
        ),
        implied: anthropic.then_some(CacheConvention::Separate),
    }
}

/// Cache counts hidden in Vercel AI SDK `ai.response.providerMetadata` (before v6 cache
/// writes exist only there).
pub(crate) fn from_vercel_provider_metadata(v: &Json) -> RawUsage {
    let mut u = RawUsage::default();
    if let Some(a) = v.get("anthropic") {
        u.cache_write = pick(a, &["cacheCreationInputTokens"]);
        u.cache_read = pick(a, &["cacheReadInputTokens"]);
    }
    if let Some(o) = v.get("openai") {
        u.cache_read = u.cache_read.or_else(|| pick(o, &["cachedPromptTokens"]));
        u.reasoning = pick(o, &["reasoningTokens"]);
    }
    if let Some(b) = v.get("bedrock") {
        u.cache_read = u
            .cache_read
            .or_else(|| pick(b, &["/usage/cacheReadInputTokens"]));
        u.cache_write = u
            .cache_write
            .or_else(|| pick(b, &["/usage/cacheWriteInputTokens"]));
    }
    if let Some(g) = v.get("google").or_else(|| v.get("vertex")) {
        u.cache_read = u
            .cache_read
            .or_else(|| pick(g, &["/usageMetadata/cachedContentTokenCount"]));
        u.reasoning = u
            .reasoning
            .or_else(|| pick(g, &["/usageMetadata/thoughtsTokenCount"]));
    }
    u
}
