//! The setup recipes: for a language and an LLM SDK, the packages to add, a startup snippet
//! and the environment variables. `qulight init`, the `qulight-setup` agent skill (through
//! `qulight init --json`) and the recipe table in `docs/send-data.md` all come from this
//! table.
//!
//! A recipe is only marked as checked for an SDK when that path was run against Qulight:
//! against the local fake model server (the SDK coverage runs, no model called) or against a
//! real model. Everything else says it was not run.

use std::fmt::Write as _;

/// How a recipe was checked for one SDK.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Checked {
    /// Run against a local fake model server, with what was run.
    FakeModel(&'static str),
    /// Run against a real model, with what was run.
    RealModel(&'static str),
    /// Not run with Qulight.
    No,
}

impl Checked {
    /// Short label: `fake-model`, `real-model` or `not-run`.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::FakeModel(_) => "fake-model",
            Self::RealModel(_) => "real-model",
            Self::No => "not-run",
        }
    }

    /// What was run, empty when nothing was.
    #[must_use]
    pub fn detail(self) -> &'static str {
        match self {
            Self::FakeModel(d) | Self::RealModel(d) => d,
            Self::No => "",
        }
    }

    /// True when the path was run against Qulight.
    #[must_use]
    pub fn verified(self) -> bool {
        !matches!(self, Self::No)
    }
}

/// One setup recipe.
#[derive(Debug, Clone, Copy)]
pub struct Recipe {
    /// Stable id, like `python-openllmetry`.
    pub id: &'static str,
    /// `python`, `node`, `go` or `java`.
    pub language: &'static str,
    /// The tracing library, for people.
    pub title: &'static str,
    /// SDK ids it covers (see [`crate::detect::SDKS`]) and how each was checked. The first
    /// recipe of a language that lists an SDK is the one `init` picks for it.
    pub sdks: &'static [(&'static str, Checked)],
    /// Install command. Never run by Qulight.
    pub install: &'static str,
    /// Code to add. `{service}` is the service name.
    pub snippet: &'static str,
    /// Where the snippet goes.
    pub snippet_where: &'static str,
    /// Environment variables. `{endpoint}` is the server URL, `{service}` the service name
    /// and `{key}` the API key; a variable with `{key}` is only set when a key is needed.
    pub env: &'static [(&'static str, &'static str)],
    /// What to know.
    pub notes: &'static [&'static str],
}

/// Every recipe. Order matters: the first recipe of a language that covers an SDK is the
/// default for it; later ones are alternatives.
pub const RECIPES: &[Recipe] = &[
    Recipe {
        id: "python-qulight",
        language: "python",
        title: "Qulight Python (bundled, no new dependencies)",
        sdks: &[
            (
                "openai",
                Checked::FakeModel(
                    "OpenAI Python 3.66.0, Chat Completions and Responses, sync and async, local HTTP and SSE",
                ),
            ),
            (
                "anthropic",
                Checked::FakeModel("Anthropic Python 2.19.0, Messages, local HTTP and SSE"),
            ),
            (
                "gemini",
                Checked::FakeModel("google-genai 3.12.0, GenerateContent and streaming"),
            ),
            (
                "ollama",
                Checked::FakeModel("ollama 0.6.5, chat and generate with NDJSON streaming"),
            ),
            (
                "bedrock",
                Checked::FakeModel("boto3 1.44.22, Converse and ConverseStream"),
            ),
            (
                "litellm",
                Checked::FakeModel("litellm 1.114.2, completion and acompletion"),
            ),
            (
                "langchain",
                Checked::FakeModel("langchain-core 1.9.6, chat and tools"),
            ),
            (
                "langgraph",
                Checked::FakeModel("langgraph 1.3.5, tool agent and nested planner"),
            ),
        ],
        install: "qulight init --install-python",
        snippet: r#"import logging
from pathlib import Path
import qulight

env_path = Path(qulight.__file__).resolve().parent / ".env"
if not qulight.init(service_name="{service}", env_file=env_path):
    reason = qulight.stats().get("last_error")
    if reason:
        logging.getLogger(__name__).warning("Qulight tracing inactive (%s). Check the env file and QULIGHT_TRACE_ENDPOINT.", reason)"#,
        snippet_where: "at startup before importing the model client. Keep the env file next to qulight.py or adapt env_path to the app's configuration",
        env: &[
            ("QULIGHT_TRACE_ENDPOINT", "{endpoint}"),
            ("QULIGHT_TRACE_HEADERS", "x-api-key={key}"),
        ],
        notes: &[
            "For a multi-step request wrap the whole turn in with qulight.span(\"turn\", session_id=conversation_id): including tool execution and stream consumption. Omit session_id when unavailable. For an HTTP request without an existing parent, app.add_middleware(qulight.ASGI) can group calls instead.",
            "Use @qulight.tool on application tools without existing spans. Verify one turn with --expect-models N, --expect-tool NAME and --expect-session where applicable. A single model span only confirms that call.",
            "Keep the current interpreter and launch command. No package install or OpenTelemetry version change. Copy the module once into the import path of the app.",
            "Azure OpenAI uses the openai adapter. Import Qulight and initialize it before importing provider functions. Adapters load with the app SDKs. Use providers=() for manual spans only.",
            "The .env reader loads only QULIGHT_TRACE_* settings. Set QULIGHT_TRACE_CONTENT=false for metadata only. Content includes messages and tool data by default.",
            "Do not stack with another SDK wrapping the same clients. Use qulight.stats() to check provider detection and delivery errors. For short scripts call qulight.flush().",
        ],
    },
    Recipe {
        id: "python-openllmetry",
        language: "python",
        title: "OpenLLMetry (traceloop-sdk)",
        sdks: &[
            (
                "openai",
                Checked::FakeModel(
                    "traceloop-sdk 0.63.1, OpenAI Chat and Responses; sdk-coverage runs, December 2026: openai 3.66.0; this install line with opentelemetry-sdk 1.45.3 and 1.42.1, openai 3.68.0",
                ),
            ),
            (
                "anthropic",
                Checked::FakeModel(
                    "traceloop-sdk 0.63.1; sdk-coverage runs, December 2026: anthropic 2.19.0",
                ),
            ),
            (
                "langchain",
                Checked::FakeModel(
                    "traceloop-sdk 0.63.1, langchain-openai 1.8.8, langchain-anthropic 1.9.0; sdk-coverage runs, December 2026",
                ),
            ),
            (
                "langgraph",
                Checked::FakeModel(
                    "traceloop-sdk 0.63.1, langgraph 1.3: tool agent, planner and worker; sdk-coverage runs, December 2026",
                ),
            ),
            (
                "bedrock",
                Checked::RealModel(
                    "traceloop-sdk 0.63.1 on Amazon Bedrock (Nova Micro and Lite), December 2026",
                ),
            ),
            (
                "ollama",
                Checked::RealModel(
                    "traceloop-sdk 0.63.1 with ollama 0.6.5 and langchain-ollama 1.2.0 on Ollama 0.40.22 in Docker (qwen2.5:0.5b): chat, streamed chat, generate; local-models runs, December 2026",
                ),
            ),
            ("gemini", Checked::No),
            ("gemini-legacy", Checked::No),
            ("mistral", Checked::No),
            ("litellm", Checked::No),
        ],
        install: "pip install \"traceloop-sdk==0.63.1\" \"opentelemetry-sdk<1.46\" \"opentelemetry-exporter-otlp-proto-http<1.46\"",
        snippet: "from traceloop.sdk import Traceloop\n\nTraceloop.init(app_name=\"{service}\")",
        snippet_where: "at program start, before the first model client is created",
        env: &[
            ("TRACELOOP_BASE_URL", "{endpoint}"),
            ("TRACELOOP_HEADERS", "x-api-key={key}"),
        ],
        notes: &[
            "traceloop-sdk 0.63.1 does not import with opentelemetry-sdk 1.46 (no LogExporter), and no longer installs with <1.40 (its LiteLLM instrumentation needs opentelemetry-semantic-conventions 0.63b1): keep the <1.46 pins (checked with 1.45.3 and 1.42.1).",
            "On Windows, test imports in an isolated environment before changing the app. aiohttp loads TLS certificates on import. If Python cannot read the Windows certificate store, importing the model SDK can fail even with tracing off. Check ssl.create_default_context(), repair the certificate configuration or use a working Python environment, and keep certificate verification enabled.",
            "Optional integration with many dependencies. Test a separate optional requirements file in a new disposable environment. Existing opentelemetry-api versions 1.46 or later can be downgraded. Check the dependency resolver plan first.",
            "Pass api_endpoint explicitly if the app uses its own configuration loader. In 0.63.1 the telemetry_enabled argument is unused. TRACELOOP_METRICS_ENABLED=false disables the separate metrics exporter.",
            "It records prompts and answers; TRACELOOP_TRACE_CONTENT=false leaves them out.",
            "A short script that exits at once: Traceloop.init(..., disable_batch=True) sends each span when it ends.",
            "Anthropic SDK 2.x under LangChain: set ANTHROPIC_OPEN_TELEMETRY=false, or each call is counted twice.",
            "Local models: calls through the ollama library cost $0; calls to Ollama or LM Studio through the OpenAI SDK show provider openai and no price.",
        ],
    },
    Recipe {
        id: "python-otel-genai",
        language: "python",
        title: "OpenTelemetry GenAI instrumentation (opentelemetry-instrumentation-openai-v2)",
        sdks: &[(
            "openai",
            Checked::FakeModel(
                "opentelemetry-instrumentation-openai-v2 2.4b0 with opentelemetry-util-genai 1.1b0 or 0.4b0, OpenAI Chat only; sdk-coverage runs and the quickstart, December 2026",
            ),
        )],
        install: "pip install httpx opentelemetry-distro opentelemetry-exporter-otlp-proto-http opentelemetry-instrumentation-openai-v2 \"opentelemetry-util-genai==1.1b0\"",
        snippet: "opentelemetry-instrument python app.py",
        snippet_where: "the start command: run the program under opentelemetry-instrument (no code change)",
        env: &[
            ("OTEL_EXPORTER_OTLP_ENDPOINT", "{endpoint}"),
            ("OTEL_EXPORTER_OTLP_PROTOCOL", "http/protobuf"),
            ("OTEL_SERVICE_NAME", "{service}"),
            ("OTEL_LOGS_EXPORTER", "otlp"),
            (
                "OTEL_SEMCONV_STABILITY_OPT_IN",
                "gen_ai_latest_experimental",
            ),
            (
                "OTEL_INSTRUMENTATION_GENAI_CAPTURE_MESSAGE_CONTENT",
                "SPAN_ONLY",
            ),
            ("OTEL_EXPORTER_OTLP_HEADERS", "x-api-key={key}"),
        ],
        notes: &[
            "Keep the opentelemetry-util-genai==1.1b0 pin and httpx: with 1.2b0 or 1.3b0 (what pip picks without the pin), or without httpx, no span is sent and nothing says so.",
            "The OpenAI Responses API gets no span from 2.4b0, and no cached or reasoning token counts are sent: use python-openllmetry for those.",
        ],
    },
    Recipe {
        id: "python-openinference-llamaindex",
        language: "python",
        title: "OpenInference for LlamaIndex",
        sdks: &[(
            "llamaindex",
            Checked::FakeModel(
                "openinference-instrumentation-llama-index 4.7.13, llama-index-core 0.14.26 on OpenAI: RAG query engine, streamed query, chat engine; sdk-coverage runs, December 2026",
            ),
        )],
        install: "pip install opentelemetry-sdk opentelemetry-exporter-otlp-proto-http openinference-instrumentation-llama-index",
        snippet: "from opentelemetry.exporter.otlp.proto.http.trace_exporter import OTLPSpanExporter\nfrom opentelemetry.sdk.resources import Resource\nfrom opentelemetry.sdk.trace import TracerProvider\nfrom opentelemetry.sdk.trace.export import BatchSpanProcessor\nfrom openinference.instrumentation.llama_index import LlamaIndexInstrumentor\n\nprovider = TracerProvider(resource=Resource.create({\"service.name\": \"{service}\"}))\nprovider.add_span_processor(BatchSpanProcessor(OTLPSpanExporter()))\nLlamaIndexInstrumentor().instrument(tracer_provider=provider)",
        snippet_where: "at program start, before LlamaIndex is used; call provider.force_flush() before a short script exits",
        env: &[
            ("OTEL_EXPORTER_OTLP_ENDPOINT", "{endpoint}"),
            ("OTEL_EXPORTER_OTLP_HEADERS", "x-api-key={key}"),
        ],
        notes: &[
            "Streamed answers and OpenInference's embedding spans carry no token counts.",
            "OpenLLMetry's LlamaIndex instrumentation made no spans with llama-index-core 0.14.26, so this recipe uses OpenInference.",
        ],
    },
    Recipe {
        id: "python-strands",
        language: "python",
        title: "Strands Agents telemetry",
        sdks: &[(
            "strands",
            Checked::RealModel(
                "strands-agents 1.69.0 on Amazon Bedrock (Nova Micro), December 2026",
            ),
        )],
        install: "pip install strands-agents",
        snippet: "from strands.telemetry import StrandsTelemetry\n\nStrandsTelemetry().setup_otlp_exporter()",
        snippet_where: "at program start, before the first Agent is created",
        env: &[
            ("OTEL_EXPORTER_OTLP_ENDPOINT", "{endpoint}"),
            ("OTEL_SERVICE_NAME", "{service}"),
            (
                "OTEL_SEMCONV_STABILITY_OPT_IN",
                "gen_ai_latest_experimental",
            ),
            ("OTEL_EXPORTER_OTLP_HEADERS", "x-api-key={key}"),
        ],
        notes: &[
            "Strands sends over HTTP/protobuf only: do not set OTEL_EXPORTER_OTLP_PROTOCOL=grpc.",
            "Pass trace_attributes={\"session.id\": ...} to Agent(...) to group a conversation as a session.",
        ],
    },
    Recipe {
        id: "python-logfire",
        language: "python",
        title: "Logfire (Pydantic AI)",
        sdks: &[("pydantic-ai", Checked::No)],
        install: "pip install logfire",
        snippet: "import logfire\n\nlogfire.configure(send_to_logfire=False, service_name=\"{service}\")\nlogfire.instrument_pydantic_ai()",
        snippet_where: "at program start",
        env: &[
            ("OTEL_EXPORTER_OTLP_ENDPOINT", "{endpoint}"),
            ("OTEL_EXPORTER_OTLP_HEADERS", "x-api-key={key}"),
        ],
        notes: &["Not run with Qulight: from Logfire's documentation."],
    },
    Recipe {
        id: "python-openinference-openai-agents",
        language: "python",
        title: "OpenInference for the OpenAI Agents SDK",
        sdks: &[("openai-agents", Checked::No)],
        install: "pip install opentelemetry-sdk opentelemetry-exporter-otlp-proto-http openinference-instrumentation-openai-agents",
        snippet: "from opentelemetry.exporter.otlp.proto.http.trace_exporter import OTLPSpanExporter\nfrom opentelemetry.sdk.resources import Resource\nfrom opentelemetry.sdk.trace import TracerProvider\nfrom opentelemetry.sdk.trace.export import BatchSpanProcessor\nfrom openinference.instrumentation.openai_agents import OpenAIAgentsInstrumentor\n\nprovider = TracerProvider(resource=Resource.create({\"service.name\": \"{service}\"}))\nprovider.add_span_processor(BatchSpanProcessor(OTLPSpanExporter()))\nOpenAIAgentsInstrumentor().instrument(tracer_provider=provider)",
        snippet_where: "at program start",
        env: &[
            ("OTEL_EXPORTER_OTLP_ENDPOINT", "{endpoint}"),
            ("OTEL_EXPORTER_OTLP_HEADERS", "x-api-key={key}"),
        ],
        notes: &["Not run with Qulight: from OpenInference's documentation."],
    },
    Recipe {
        id: "node-vercel-ai",
        language: "node",
        title: "Vercel AI SDK with @ai-sdk/otel",
        sdks: &[(
            "vercel-ai",
            Checked::RealModel(
                "ai 7.1.3, @ai-sdk/otel 1.0.193 with @ai-sdk/amazon-bedrock 5.0.158 (Nova Micro), December 2026",
            ),
        )],
        install: "npm install @opentelemetry/sdk-node @opentelemetry/exporter-trace-otlp-proto @ai-sdk/otel",
        snippet: "import { NodeSDK } from '@opentelemetry/sdk-node';\nimport { OTLPTraceExporter } from '@opentelemetry/exporter-trace-otlp-proto';\nimport { registerTelemetry } from 'ai';\nimport { OpenTelemetry } from '@ai-sdk/otel';\n\nconst sdk = new NodeSDK({ serviceName: '{service}', traceExporter: new OTLPTraceExporter() });\nsdk.start();\nregisterTelemetry(new OpenTelemetry());",
        snippet_where: "at program start, before the first generateText or streamText call; await sdk.shutdown() before a short script exits",
        env: &[
            ("OTEL_EXPORTER_OTLP_ENDPOINT", "{endpoint}"),
            ("OTEL_EXPORTER_OTLP_HEADERS", "x-api-key={key}"),
        ],
        notes: &[
            "Session ids reach Qulight only with LegacyOpenTelemetry from @ai-sdk/otel (runtimeContext: { sessionId } and telemetry: { includeRuntimeContext: { sessionId: true } }).",
            "Older AI SDK versions without registerTelemetry: pass experimental_telemetry: { isEnabled: true } to each call instead.",
        ],
    },
    Recipe {
        id: "node-openllmetry",
        language: "node",
        title: "OpenLLMetry for Node.js (@traceloop/node-server-sdk)",
        sdks: &[
            (
                "openai",
                Checked::FakeModel(
                    "@traceloop/node-server-sdk 0.27.0 with openai 6.49.0, OpenAI Chat, CommonJS; qulight-for-agents run, December 2026",
                ),
            ),
            ("anthropic", Checked::No),
            ("langchain", Checked::No),
            ("llamaindex", Checked::No),
        ],
        install: "npm install @traceloop/node-server-sdk",
        snippet: "const traceloop = require('@traceloop/node-server-sdk');\n\ntraceloop.initialize({ appName: '{service}', disableBatch: true });",
        snippet_where: "at program start, before the SDK module is required (CommonJS). ES modules: import * as traceloop from '@traceloop/node-server-sdk' and pass instrumentModules to initialize, for example { openAI: OpenAI }",
        env: &[
            ("TRACELOOP_BASE_URL", "{endpoint}"),
            // Without TRACELOOP_HEADERS it sends `Authorization: Bearer undefined`, which a
            // keyless Qulight refuses as a wrong key; any other header avoids that.
            ("TRACELOOP_HEADERS", "x-api-key={key}||x-qulight-keyless=1"),
        ],
        notes: &[
            "Its OpenAI instrumentation (0.27.0) patches openai >=4 <7: calls through openai 7 are not traced and nothing says so. Use openai 6 (checked with 6.49.0) until a newer release supports 7.",
            "Keep TRACELOOP_HEADERS set even on a server without keys: without it the SDK sends a wrong Authorization header and the server refuses the spans.",
            "Anthropic, LangChain and LlamaIndex: not run with Qulight, from OpenLLMetry's documentation.",
        ],
    },
    Recipe {
        id: "go-otel",
        language: "go",
        title: "OpenTelemetry Go SDK (no GenAI instrumentation)",
        sdks: &[
            ("openai", Checked::No),
            ("anthropic", Checked::No),
            ("langchain", Checked::No),
            ("gemini", Checked::No),
        ],
        install: "go get go.opentelemetry.io/otel/sdk go.opentelemetry.io/otel/exporters/otlp/otlptrace/otlptracehttp",
        snippet: "exp, _ := otlptracehttp.New(ctx)\ntp := sdktrace.NewTracerProvider(sdktrace.WithBatcher(exp))\notel.SetTracerProvider(tp)\ndefer tp.Shutdown(ctx)",
        snippet_where: "in main, before the first model call; spans of model calls carry gen_ai.* attributes you set",
        env: &[
            ("OTEL_EXPORTER_OTLP_ENDPOINT", "{endpoint}"),
            ("OTEL_SERVICE_NAME", "{service}"),
            ("OTEL_EXPORTER_OTLP_HEADERS", "x-api-key={key}"),
        ],
        notes: &[
            "Not run with Qulight (no Go toolchain on the test machine). No Go GenAI instrumentation was checked: Qulight reads spans with OpenTelemetry GenAI attributes (gen_ai.*) that you make.",
        ],
    },
    Recipe {
        id: "java-otel-agent",
        language: "java",
        title: "OpenTelemetry Java agent",
        sdks: &[
            ("openai", Checked::No),
            ("langchain", Checked::No),
            ("spring-ai", Checked::No),
            ("anthropic", Checked::No),
        ],
        install: "download opentelemetry-javaagent.jar from the opentelemetry-java-instrumentation releases",
        snippet: "java -javaagent:opentelemetry-javaagent.jar -jar app.jar",
        snippet_where: "the start command",
        env: &[
            ("OTEL_EXPORTER_OTLP_ENDPOINT", "{endpoint}"),
            ("OTEL_SERVICE_NAME", "{service}"),
            ("OTEL_EXPORTER_OTLP_HEADERS", "x-api-key={key}"),
        ],
        notes: &["Not run with Qulight (no Java toolchain on the test machine)."],
    },
];

/// The recipe with this id.
#[must_use]
pub fn by_id(id: &str) -> Option<&'static Recipe> {
    RECIPES.iter().find(|r| r.id == id)
}

/// The default recipe for an SDK in a language.
#[must_use]
pub fn default_for(language: &str, sdk: &str) -> Option<&'static Recipe> {
    RECIPES
        .iter()
        .find(|r| r.language == language && r.sdks.iter().any(|(s, _)| *s == sdk))
}

/// Other recipes of the language that cover the SDK.
#[must_use]
pub fn alternatives(language: &str, sdk: &str) -> Vec<&'static Recipe> {
    RECIPES
        .iter()
        .filter(|r| r.language == language && r.sdks.iter().any(|(s, _)| *s == sdk))
        .skip(1)
        .collect()
}

/// How a recipe was checked for an SDK.
#[must_use]
pub fn checked(recipe: &Recipe, sdk: &str) -> Checked {
    recipe
        .sdks
        .iter()
        .find(|(s, _)| *s == sdk)
        .map_or(Checked::No, |(_, c)| *c)
}

/// Fills `{endpoint}`, `{service}` and `{key}`.
#[must_use]
pub fn fill(text: &str, endpoint: &str, service: &str, key: &str) -> String {
    text.replace("{endpoint}", endpoint)
        .replace("{service}", service)
        .replace("{key}", key)
}

/// The recipe table as Markdown, for `docs/send-data.md`.
#[must_use]
pub fn markdown_table() -> String {
    let mut out = String::from(
        "| Language | SDK or framework | Recipe | Checked with Qulight |\n|---|---|---|---|\n",
    );
    for r in RECIPES {
        for (sdk, check) in r.sdks {
            let detail = check.detail();
            let checked = match check {
                Checked::FakeModel(_) => format!("fake model server: {detail}"),
                Checked::RealModel(_) => format!("real model: {detail}"),
                Checked::No => "not run".to_owned(),
            };
            let _ = writeln!(
                out,
                "| {} | {} | `{}` | {} |",
                r.language,
                crate::detect::sdk_name(sdk),
                r.id,
                checked.replace('|', "\\|")
            );
        }
    }
    out.push_str("\n| Recipe | Packages |\n|---|---|\n");
    for r in RECIPES {
        let _ = writeln!(out, "| `{}` | `{}` |", r.id, r.install.replace('|', "\\|"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_unique_and_sdks_known() {
        let mut ids: Vec<&str> = RECIPES.iter().map(|r| r.id).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), RECIPES.len());
        for r in RECIPES {
            assert!(r.id.starts_with(r.language), "{}", r.id);
            for (sdk, _) in r.sdks {
                assert!(
                    crate::detect::SDKS.iter().any(|s| s.0 == *sdk),
                    "{}: {sdk}",
                    r.id
                );
            }
            for (name, value) in r.env {
                assert!(
                    name.chars().all(|c| c.is_ascii_uppercase() || c == '_'),
                    "{name}"
                );
                // A key only ever goes in a header variable.
                if value.contains("{key}") {
                    assert!(name.ends_with("HEADERS"), "{name}");
                }
            }
            // Not checked means the notes say so.
            if r.sdks.iter().all(|(_, c)| !c.verified()) {
                assert!(r.notes.iter().any(|n| n.starts_with("Not run")), "{}", r.id);
            }
        }
    }

    #[test]
    fn defaults_and_alternatives() {
        assert_eq!(
            default_for("python", "openai").unwrap().id,
            "python-qulight"
        );
        assert_eq!(alternatives("python", "openai")[0].id, "python-openllmetry");
        assert_eq!(
            default_for("python", "llamaindex").unwrap().id,
            "python-openinference-llamaindex"
        );
        assert_eq!(
            default_for("node", "vercel-ai").unwrap().id,
            "node-vercel-ai"
        );
        assert_eq!(
            default_for("python", "ollama").unwrap().id,
            "python-qulight"
        );
        assert!(default_for("python", "nothing").is_none());
    }
}
