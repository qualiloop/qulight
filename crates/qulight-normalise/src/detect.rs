//! Source detection and per-source rules (cache convention, reasoning convention).

use crate::model::{CacheConvention, SemconvGeneration, Source};
use crate::value::{AnyValue, Attributes};

/// What detection looks at.
pub(crate) struct Probe<'a> {
    pub scope: &'a str,
    pub service: Option<&'a str>,
    pub name: &'a str,
    pub attrs: &'a Attributes,
    pub resource: &'a Attributes,
}

fn service_is(service: Option<&str>, names: &[&str]) -> bool {
    service.is_some_and(|s| names.iter().any(|n| s.eq_ignore_ascii_case(n)))
}

/// Detects the producing source. Order: coding agents by service name, then explicit
/// vendor markers (scope names, vendor key prefixes), then GenAI semconv generation.
pub(crate) fn detect(p: &Probe<'_>) -> Source {
    let a = p.attrs;
    let svc = p.service;
    if service_is(svc, &["claude-code", "claude-code-desktop"])
        || p.name.starts_with("claude_code.")
        || p.scope.starts_with("com.anthropic.claude_code")
    {
        return Source::ClaudeCode;
    }
    if service_is(svc, &["codex", "codex_cli_rs", "codex-cli", "codex_exec"])
        || p.name.starts_with("codex.")
    {
        return Source::CodexCli;
    }
    if service_is(svc, &["gemini-cli"]) || p.name.starts_with("gemini_cli.") {
        return Source::GeminiCli;
    }
    if service_is(svc, &["cursor"]) || p.scope == "cursor.telemetry" || a.has_prefix("cursor.") {
        return Source::Cursor;
    }
    if service_is(svc, &["copilot-chat", "github-copilot"])
        || p.scope.starts_with("github.copilot")
        || a.has_prefix("github.copilot.")
        || a.has_prefix("copilot_chat.")
    {
        return Source::Copilot;
    }
    if service_is(svc, &["cline"])
        || p.resource.first_text(&["service_name"]).as_deref() == Some("cline")
    {
        return Source::Cline;
    }
    if service_is(svc, &["opencode"]) || a.has_prefix("opencode.") {
        return Source::OpenCode;
    }
    if a.has("openinference.span.kind") || p.scope.starts_with("openinference.") {
        return Source::OpenInference;
    }
    if p.scope == "langfuse-sdk" || a.has_prefix("langfuse.observation.") {
        return Source::Langfuse;
    }
    if p.scope == "pydantic-ai"
        || a.has_prefix("pydantic_ai.")
        || a.has_prefix(crate::keys::AGGREGATED_USAGE_PREFIX)
    {
        return Source::PydanticAi;
    }
    if a.has_prefix("logfire.") || p.scope.starts_with("logfire") {
        return Source::Logfire;
    }
    if p.scope == "ai" || a.has("ai.operationId") || a.has_prefix("ai.usage.") {
        if a.has("ai.operationId") || a.has_prefix("ai.usage.") || a.has("ai.model.id") {
            return Source::VercelAiLegacy;
        }
        return Source::VercelAi;
    }
    if a.has_prefix("langsmith.") || p.scope == "langsmith" {
        return Source::LangSmith;
    }
    if p.scope == "gcp.vertex.agent" || a.has_prefix("gcp.vertex.agent.") {
        return Source::GoogleAdk;
    }
    if a.has_prefix("mastra.") || p.scope.contains("mastra") {
        return Source::Mastra;
    }
    let system = a
        .first_text(&["gen_ai.system", "gen_ai.provider.name"])
        .unwrap_or_default();
    if system == "strands-agents" || a.has("event_loop.cycle_id") || a.has("agent_loop.cycle_id") {
        return Source::Strands;
    }
    if system == "microsoft.agent_framework"
        || a.has("executor.id")
        || p.scope.contains("agent_framework")
        || p.scope.contains("Microsoft.Agents.AI")
    {
        return Source::MsAgentFramework;
    }
    if system == "autogen" || p.name.starts_with("autogen ") {
        return Source::AutoGen;
    }
    if a.has_prefix("traceloop.")
        || a.has("llm.request.type")
        || a.has_prefix("gen_ai.prompt.0.")
        || a.has_prefix("gen_ai.completion.0.")
        || p.scope.starts_with("opentelemetry.instrumentation.")
            && a.has("gen_ai.usage.total_tokens")
    {
        return Source::OpenLlmetry;
    }
    if a.has_prefix("crewai.") {
        return Source::CrewAi;
    }
    if a.has_prefix("gen_ai.") || p.name.starts_with("gen_ai.") {
        return Source::OtelGenAi(generation(a));
    }
    Source::Unknown
}

/// Detects which OTel GenAI generation a record follows.
pub(crate) fn generation(a: &Attributes) -> SemconvGeneration {
    let structured = |k: &str| matches!(a.get(k), Some(AnyValue::Array(_) | AnyValue::Map(_)));
    if a.has("gen_ai.usage.cache_write.input_tokens")
        || structured("gen_ai.input.messages")
        || structured("gen_ai.output.messages")
    {
        return SemconvGeneration::Genai0_1;
    }
    if a.has("gen_ai.input.messages")
        || a.has("gen_ai.output.messages")
        || a.has("gen_ai.provider.name")
        || a.has("gen_ai.usage.cache_creation.input_tokens")
    {
        return SemconvGeneration::V1_37;
    }
    if a.has("gen_ai.usage.prompt_tokens") || a.has("gen_ai.prompt") || a.has("gen_ai.completion") {
        return SemconvGeneration::V1_26;
    }
    if a.has("gen_ai.system") || a.has("gen_ai.usage.input_tokens") {
        return SemconvGeneration::V1_28;
    }
    SemconvGeneration::Unknown
}

/// How the source counts input tokens relative to cache tokens. `None` means unknown: the
/// usage reader then decides per record (if cached tokens exceed the input count, input
/// cannot include them).
pub(crate) fn cache_convention(source: Source) -> Option<CacheConvention> {
    match source {
        // Anthropic-style raw usage: input excludes cache reads and writes. (Langfuse
        // `usage_details` is Separate too; that is set where it is read, because Langfuse
        // spans may also carry `gen_ai.usage.*`, which is Included.)
        Source::ClaudeCode | Source::Cline => Some(CacheConvention::Separate),
        // UNVERIFIED: Strands (Bedrock usage), Cursor and OpenCode do not
        // document it. Decided per record.
        Source::Strands | Source::Cursor | Source::OpenCode | Source::Unknown => None,
        _ => Some(CacheConvention::Included),
    }
}

/// Whether the source's output count already includes reasoning tokens. Gemini reports
/// thoughts apart from candidate tokens.
pub(crate) fn reasoning_in_output(source: Source) -> bool {
    !matches!(source, Source::GeminiCli)
}

/// Provider names normalised to OTel `gen_ai.provider.name` values. Framework names that
/// some sources put in `gen_ai.system` (`strands-agents`, `langchain`, ...) are not
/// providers and give `None`.
pub(crate) fn normalise_provider(raw: &str) -> Option<String> {
    let lower = raw.trim().to_ascii_lowercase();
    // Vercel `ai.model.provider` / legacy `gen_ai.system`: `openai.chat`, `anthropic.messages`.
    let head = match lower.split_once('.') {
        Some((h, _))
            if matches!(
                h,
                "openai"
                    | "anthropic"
                    | "google"
                    | "mistral"
                    | "cohere"
                    | "groq"
                    | "xai"
                    | "deepseek"
                    | "perplexity"
                    | "amazon-bedrock"
                    | "bedrock"
                    | "azure-openai"
                    | "vertex"
                    | "google-vertex"
                    | "fireworks"
                    | "togetherai"
                    | "ollama"
            ) && !lower.starts_with("google.vertex") =>
        {
            h.to_owned()
        }
        _ => lower.clone(),
    };
    let mapped = match head.as_str() {
        "openai" => "openai",
        "anthropic" => "anthropic",
        "az.ai.openai" | "azure.ai.openai" | "azure-openai" | "azure_openai" => "azure.ai.openai",
        "az.ai.inference" | "azure.ai.inference" | "azure" => "azure.ai.inference",
        "aws.bedrock" | "bedrock" | "amazon-bedrock" | "aws" | "amazon" => "aws.bedrock",
        "gcp.gemini"
        | "gemini"
        | "google"
        | "google.generative-ai"
        | "google-genai"
        | "google_genai" => "gcp.gemini",
        "gcp.vertex_ai" | "vertex_ai" | "vertexai" | "vertex" | "google-vertex"
        | "google.vertex" | "google.vertex.chat" => "gcp.vertex_ai",
        "gcp.gen_ai" => "gcp.gen_ai",
        "mistral" | "mistral_ai" | "mistralai" => "mistral",
        "xai" | "x_ai" => "x_ai",
        "ibm.watsonx.ai" | "watsonx" | "ibm" => "ibm.watsonx.ai",
        "moonshot" | "moonshot_ai" => "moonshot_ai",
        "cohere" | "deepseek" | "groq" | "perplexity" | "ollama" | "fireworks" | "together"
        | "cerebras" | "openrouter" => head.as_str(),
        "togetherai" => "together",
        "lm_studio" | "lmstudio" | "lm-studio" => "lm_studio",
        // Frameworks and agents, not model providers.
        "strands-agents"
        | "autogen"
        | "crewai"
        | "langchain"
        | "langgraph"
        | "microsoft.agent_framework"
        | "pydantic-ai"
        | "mastra"
        | "" => return None,
        other => other,
    };
    Some(mapped.to_owned())
}

/// Whether a model name is a Bedrock model or inference profile id: a vendor prefix
/// (`amazon.`, `anthropic.`, `meta.`, ...), after an optional region prefix (`us.`, `eu.`,
/// `global.`, ...). The vendor's own APIs never use these names.
fn is_bedrock_id(m: &str) -> bool {
    const REGIONS: [&str; 8] = [
        "us.", "eu.", "apac.", "global.", "jp.", "au.", "ca.", "us-gov.",
    ];
    const VENDORS: [&str; 11] = [
        "amazon.",
        "anthropic.",
        "meta.",
        "mistral.",
        "cohere.",
        "ai21.",
        "deepseek.",
        "qwen.",
        "writer.",
        "openai.",
        "stability.",
    ];
    let rest = REGIONS.iter().find_map(|r| m.strip_prefix(r)).unwrap_or(m);
    VENDORS.iter().any(|v| rest.starts_with(v))
}

/// The provider of a LlamaIndex model call from its span name. OpenInference's LlamaIndex
/// instrumentation sends no provider; it names the span after the LLM class and method
/// (`Ollama.chat`, `OpenAI.complete`). Read before the model name, so `gpt-oss:20b` run by
/// Ollama is not taken for an OpenAI call.
pub(crate) fn provider_from_llamaindex_class(scope: &str, span_name: &str) -> Option<String> {
    if !scope.contains("llama_index") && !scope.contains("llama-index") {
        return None;
    }
    let (class, _) = span_name.split_once('.')?;
    let p = match class {
        "Ollama" => "ollama",
        "LMStudio" => "lm_studio",
        "OpenAI" => "openai",
        "AzureOpenAI" => "azure.ai.openai",
        "Anthropic" => "anthropic",
        "Bedrock" | "BedrockConverse" => "aws.bedrock",
        "GoogleGenAI" | "Gemini" => "gcp.gemini",
        "Vertex" => "gcp.vertex_ai",
        "MistralAI" => "mistral",
        "Groq" => "groq",
        _ => return None,
    };
    Some(p.to_owned())
}

/// Guesses the provider from a model name when no provider key was sent.
pub(crate) fn provider_from_model(model: &str) -> Option<&'static str> {
    let m = model.to_ascii_lowercase();
    let m = m.rsplit('/').next().unwrap_or(&m);
    if is_bedrock_id(m) {
        Some("aws.bedrock")
    } else if m.contains("claude") {
        Some("anthropic")
    } else if m.starts_with("gpt-")
        || m.starts_with("o1")
        || m.starts_with("o3")
        || m.starts_with("o4")
        || m.starts_with("text-embedding-")
        || m.starts_with("chatgpt")
    {
        Some("openai")
    } else if m.starts_with("gemini") {
        Some("gcp.gemini")
    } else {
        None
    }
}
