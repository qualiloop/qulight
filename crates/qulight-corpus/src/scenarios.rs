//! Each of the 40 fixture directories contains a payload and an `expected.json`.
//!
//! Layout written by [`write_all`]:
//!
//! ```text
//! <out>/index.json
//! <out>/NN-slug/[variant/]expected.json
//! <out>/NN-slug/[variant/]<payload files>
//! ```
//!
//! OTLP payloads are written twice, as OTLP/JSON (`.json`) and as protobuf (`.pb`), from the
//! same message.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write as _};
use std::path::Path;

use flate2::Compression;
use flate2::write::GzEncoder;
use prost::Message as _;
use serde_json::{Value as J, json};

use crate::emit::{Bundle, Counts, Item, Payload, pretty};
use crate::model::{Provider, Session};
use crate::otlp::build::{kv, kvlist, s, str_array};
use crate::otlp::{AnyValue, KeyValue, span_kind};
use crate::rng::{Rng, fnv1a};
use crate::sources::{Opts, Source};
use crate::time::{BASE_NS, NS_PER_DAY, NS_PER_MS};
use crate::workload::{Params, Workload, generate};

/// Bumped when a change to the generator changes committed fixtures on purpose.
pub const CORPUS_VERSION: u32 = 1;

/// Default seed for the committed fixtures.
pub const DEFAULT_SEED: u64 = 20_261_201;

/// One fixture directory.
#[derive(Debug, Clone)]
pub struct Fixture {
    /// Scenario number (1 to 40).
    pub scenario: u32,
    /// Relative directory, e.g. `01-otel-v0.1.0-chat` or `13-vercel-legacy/v5`.
    pub dir: String,
    /// Scenario title.
    pub title: &'static str,
    /// Source id, or `mixed`.
    pub source: String,
    /// Payloads.
    pub bundle: Bundle,
    /// Expected values.
    pub expected: J,
}

/// Scenario metadata.
#[derive(Debug, Clone, Copy)]
pub struct Scenario {
    /// Number in the fixture catalogue.
    pub number: u32,
    /// Directory slug.
    pub slug: &'static str,
    /// Title.
    pub title: &'static str,
}

/// The 40 fixture scenarios.
pub const SCENARIOS: [Scenario; 40] = [
    sc(
        1,
        "otel-v0.1.0-chat",
        "OTel GenAI v0.1.0: structured messages, cache read and write, reasoning",
    ),
    sc(
        2,
        "otel-1.37-chat",
        "OTel GenAI 1.37 to 1.41: JSON string messages, cache_creation, token metric",
    ),
    sc(
        3,
        "otel-1.28-events",
        "OTel GenAI 1.28 to 1.36: span without content plus per-message log events",
    ),
    sc(
        4,
        "otel-1.26-span-events",
        "OTel GenAI 1.26: gen_ai.prompt / gen_ai.completion span events",
    ),
    sc(
        5,
        "otel-event-only",
        "Content only in the operation.details log event (EVENT_ONLY)",
    ),
    sc(6, "otel-content-off", "Content capture off: tokens only"),
    sc(
        7,
        "event-name-forms",
        "Event name in the OTLP eventName field and in the event.name attribute",
    ),
    sc(
        8,
        "openllmetry",
        "OpenLLMetry migrated OpenAI package with traceloop workflow and task spans",
    ),
    sc(
        9,
        "openllmetry-legacy",
        "OpenLLMetry legacy package with flattened gen_ai.prompt.{i}.* keys",
    ),
    sc(
        10,
        "openinference",
        "OpenInference LLM span with tools, cache inside prompt, llm.cost.*, session.id",
    ),
    sc(
        11,
        "openinference-genai",
        "OpenInference with GenAI semconv on: both dialects on one span",
    ),
    sc(
        12,
        "vercel-v7",
        "Vercel AI SDK v7 invoke_agent / step / chat / execute_tool plus duration metric",
    ),
    sc(
        13,
        "vercel-legacy",
        "Vercel AI SDK v5 generateText and v6 streamText legacy ai.* spans",
    ),
    sc(
        14,
        "langfuse",
        "Langfuse SDK v5 generation with usage_details and cost_details",
    ),
    sc(15, "logfire", "Logfire instrument_anthropic v1 and v2"),
    sc(
        16,
        "pydantic-ai",
        "Pydantic AI agent run with nested chat spans and aggregated usage",
    ),
    sc(
        17,
        "openai-agents",
        "OpenAI Agents SDK native JSON batch and the OpenInference-bridged OTLP run",
    ),
    sc(
        18,
        "langsmith",
        "LangGraph via LangSmith OTel with thread_id and str(dict) token details",
    ),
    sc(
        19,
        "crewai",
        "CrewAI via OpenLLMetry: crew, task, agent and LLM spans",
    ),
    sc(20, "adk", "Google ADK schema v2 multi-agent and legacy v1"),
    sc(
        21,
        "agent-framework",
        "Microsoft Agent Framework workflow with executor spans",
    ),
    sc(
        22,
        "strands",
        "Strands swarm, content in span events (legacy) and attributes (opt-in)",
    ),
    sc(23, "mastra", "Mastra agent plus workflow with threadId"),
    sc(
        24,
        "claude-code-default",
        "Claude Code: delta metrics plus log events, content off",
    ),
    sc(
        25,
        "claude-code-full",
        "Claude Code: all content flags on, sub-agent, beta traces",
    ),
    sc(
        26,
        "claude-code-hooks",
        "Claude Code hooks only plus transcript JSONL",
    ),
    sc(
        27,
        "codex",
        "Codex CLI logs, traces, metrics and rollout JSONL",
    ),
    sc(
        28,
        "gemini-cli",
        "Gemini CLI logs, gen_ai.client metrics and traces",
    ),
    sc(
        29,
        "cursor",
        "Cursor hooks session and Enterprise protobuf log and metric push",
    ),
    sc(
        30,
        "copilot",
        "Copilot VS Code and Copilot CLI: same session, two service names",
    ),
    sc(31, "cline", "Cline OTel logs and Cline / Roo task folder"),
    sc(32, "aider", "Aider history files and analytics JSONL"),
    sc(
        33,
        "opencode",
        "OpenCode v2 HTTP JSON traces and logs with opencode.usage.cost_usd",
    ),
    sc(
        34,
        "long-chat",
        "Long conversation (20+ turns) resending full history",
    ),
    sc(
        35,
        "out-of-order",
        "One session over traces, logs and metrics, arriving out of order",
    ),
    sc(
        36,
        "large-bodies",
        "Tool output over 64 KB plus image blob and uri parts",
    ),
    sc(
        37,
        "unknown-attributes",
        "Unknown attributes and unknown span names",
    ),
    sc(
        38,
        "malformed",
        "Malformed input: bad JSON, missing trace id, wrong types, huge values, gzip",
    ),
    sc(
        39,
        "streaming",
        "Streaming with time to first token and partial or missing usage",
    ),
    sc(
        40,
        "errors",
        "Provider error span, Claude Code api_error, tool failure",
    ),
];

const fn sc(number: u32, slug: &'static str, title: &'static str) -> Scenario {
    Scenario {
        number,
        slug,
        title,
    }
}

/// Text size for fixtures in percent: small files, same shapes.
const FIXTURE_TEXT_SCALE: u64 = 25;

struct Ctx {
    seed: u64,
}

impl Ctx {
    fn seed_for(&self, n: u32) -> u64 {
        Rng::new(self.seed ^ fnv1a(&format!("scenario-{n}"))).next_u64()
    }

    #[allow(
        clippy::unused_self,
        reason = "a method so every scenario reads cx.params, cx.session, cx.coding"
    )]
    fn params(&self, n: u32, provider: Provider, model: &str, app: &str) -> Params {
        let mut p = Params::new(
            provider,
            model,
            app,
            BASE_NS + u64::from(n) * NS_PER_DAY / 8,
        );
        p.text_scale = FIXTURE_TEXT_SCALE;
        p
    }

    fn session(&self, n: u32, kind: Workload, p: &Params) -> Session {
        generate(kind, self.seed_for(n), p)
    }

    fn coding(&self, n: u32, provider: Provider, model: &str, app: &str, sub: bool) -> Session {
        let mut p = self.params(n, provider, model, app);
        p.coding = true;
        p.coding_subagent = sub;
        p.turns = Some(2);
        if matches!(provider, Provider::OpenAi | Provider::Gemini) {
            p.reasoning = true;
        }
        self.session(n, Workload::Coding, &p)
    }
}

fn render(n: u32, dir: &str, src: Source, sessions: &[Session], opts: &Opts) -> Fixture {
    let (bundle, exp) = src.render(sessions, opts);
    Fixture {
        scenario: n,
        dir: dir.to_owned(),
        title: SCENARIOS[(n - 1) as usize].title,
        source: src.id().to_owned(),
        bundle,
        expected: exp.to_json(),
    }
}

fn dir(n: u32) -> String {
    format!("{n:02}-{}", SCENARIOS[(n - 1) as usize].slug)
}

fn sub(n: u32, variant: &str) -> String {
    format!("{}/{variant}", dir(n))
}

fn no_content() -> Opts {
    Opts {
        content: false,
        ..Opts::default()
    }
}

/// Build every fixture for a seed.
#[must_use]
#[allow(
    clippy::too_many_lines,
    reason = "the catalogue reads best as one list"
)]
pub fn fixtures(seed: u64) -> Vec<Fixture> {
    let cx = Ctx { seed };
    let on = Opts::default();
    let mut out = Vec::new();

    // 1-7: semconv generations, all from one tool-loop session with cache and reasoning.
    let mut p = cx.params(1, Provider::Anthropic, "claude-sonnet-4-5", "support-bot");
    p.reasoning = true;
    p.text_scale = 60;
    let base = vec![cx.session(1, Workload::ToolLoop, &p)];
    out.push(render(1, &dir(1), Source::OtelGenAi010, &base, &on));
    out.push(render(2, &dir(2), Source::OtelGenAi137, &base, &on));
    out.push(render(3, &dir(3), Source::OtelGenAi128, &base, &on));
    out.push(render(4, &dir(4), Source::OtelGenAi126, &base, &on));
    out.push(render(5, &dir(5), Source::OtelGenAiEventOnly, &base, &on));
    out.push(render(
        6,
        &dir(6),
        Source::OtelGenAi137,
        &base,
        &no_content(),
    ));
    out.push(render(
        7,
        &sub(7, "event-name-field"),
        Source::OtelGenAi128,
        &base,
        &on,
    ));
    out.push(render(
        7,
        &sub(7, "event-name-attribute"),
        Source::OtelGenAi128,
        &base,
        &Opts {
            event_name_attr: true,
            ..on
        },
    ));

    // 8-16: libraries.
    let openai_tools = vec![cx.session(
        8,
        Workload::ToolLoop,
        &cx.params(8, Provider::OpenAi, "gpt-4.1", "order-assistant"),
    )];
    out.push(render(8, &dir(8), Source::OpenLlmetry, &openai_tools, &on));
    let ollama = vec![cx.session(
        9,
        Workload::MultiTurn,
        &cx.params(9, Provider::Ollama, "llama3.1:8b", "local-chat"),
    )];
    out.push(render(9, &dir(9), Source::OpenLlmetryLegacy, &ollama, &on));
    let oi = vec![cx.session(
        10,
        Workload::ToolLoop,
        &cx.params(10, Provider::OpenAi, "gpt-4.1", "rag-service"),
    )];
    out.push(render(10, &dir(10), Source::OpenInference, &oi, &on));
    out.push(render(11, &dir(11), Source::OpenInferenceGenAi, &oi, &on));
    let v7 = vec![cx.session(
        12,
        Workload::ToolLoop,
        &cx.params(12, Provider::OpenAi, "gpt-4.1", "next-app"),
    )];
    out.push(render(12, &dir(12), Source::VercelV7, &v7, &on));
    let v5 = vec![cx.session(
        13,
        Workload::ToolLoop,
        &cx.params(13, Provider::OpenAi, "gpt-4o", "next-app"),
    )];
    out.push(render(
        13,
        &sub(13, "v5-generate-text"),
        Source::VercelV5,
        &v5,
        &on,
    ));
    let v6 = vec![cx.session(
        113,
        Workload::Streaming,
        &cx.params(13, Provider::Anthropic, "claude-sonnet-4-5", "next-app"),
    )];
    out.push(render(
        13,
        &sub(13, "v6-stream-text"),
        Source::VercelV6,
        &v6,
        &on,
    ));
    let lf = vec![cx.session(
        14,
        Workload::MultiTurn,
        &cx.params(14, Provider::OpenAi, "gpt-4.1-mini", "help-desk"),
    )];
    out.push(render(14, &dir(14), Source::Langfuse, &lf, &on));
    let anth = vec![cx.session(
        15,
        Workload::ToolLoop,
        &cx.params(15, Provider::Anthropic, "claude-sonnet-4-5", "fastapi-app"),
    )];
    out.push(render(15, &sub(15, "v1"), Source::LogfireV1, &anth, &on));
    out.push(render(15, &sub(15, "v2"), Source::LogfireV2, &anth, &on));
    let pai = vec![cx.session(
        16,
        Workload::SubAgents,
        &cx.params(16, Provider::OpenAi, "gpt-4.1", "research-agent"),
    )];
    out.push(render(16, &dir(16), Source::PydanticAi, &pai, &on));

    // 17-23: agent frameworks.
    let oa = vec![cx.session(
        17,
        Workload::MultiAgent,
        &cx.params(17, Provider::OpenAi, "gpt-4.1", "customer-service"),
    )];
    out.push(render(
        17,
        &sub(17, "native"),
        Source::OpenAiAgentsNative,
        &oa,
        &on,
    ));
    out.push(render(
        17,
        &sub(17, "openinference"),
        Source::OpenAiAgentsOpenInference,
        &oa,
        &on,
    ));
    let lg = vec![cx.session(
        18,
        Workload::ToolLoop,
        &cx.params(
            18,
            Provider::Anthropic,
            "claude-sonnet-4-5",
            "langgraph-app",
        ),
    )];
    out.push(render(18, &dir(18), Source::LangSmith, &lg, &on));
    let crew = vec![cx.session(
        19,
        Workload::MultiAgent,
        &cx.params(19, Provider::OpenAi, "gpt-4o-mini", "crew"),
    )];
    out.push(render(19, &dir(19), Source::CrewAiOpenLlmetry, &crew, &on));
    let adk = vec![cx.session(
        20,
        Workload::MultiAgent,
        &cx.params(20, Provider::Gemini, "gemini-2.5-flash", "adk-app"),
    )];
    out.push(render(20, &sub(20, "v2"), Source::AdkV2, &adk, &on));
    out.push(render(20, &sub(20, "v1"), Source::AdkV1, &adk, &on));
    let maf = vec![cx.session(
        21,
        Workload::MultiAgent,
        &cx.params(21, Provider::OpenAi, "gpt-4.1", "maf-workflow"),
    )];
    out.push(render(21, &dir(21), Source::AgentFramework, &maf, &on));
    let strands = vec![cx.session(
        22,
        Workload::MultiAgent,
        &cx.params(
            22,
            Provider::Bedrock,
            "us.anthropic.claude-sonnet-4-5-v1:0",
            "strands-swarm",
        ),
    )];
    out.push(render(
        22,
        &sub(22, "legacy-span-events"),
        Source::StrandsLegacy,
        &strands,
        &on,
    ));
    out.push(render(
        22,
        &sub(22, "latest-attributes"),
        Source::StrandsLatest,
        &strands,
        &on,
    ));
    let mastra = vec![cx.session(
        23,
        Workload::MultiAgent,
        &cx.params(23, Provider::OpenAi, "gpt-4.1-mini", "mastra-app"),
    )];
    out.push(render(23, &dir(23), Source::Mastra, &mastra, &on));

    // 24-33: coding agents.
    let cc = vec![cx.coding(
        24,
        Provider::Anthropic,
        "claude-sonnet-4-5",
        "claude-code",
        false,
    )];
    out.push(render(24, &dir(24), Source::ClaudeCode, &cc, &no_content()));
    let ccf = vec![cx.coding(
        25,
        Provider::Anthropic,
        "claude-sonnet-4-5",
        "claude-code",
        true,
    )];
    out.push(render(25, &dir(25), Source::ClaudeCodeFull, &ccf, &on));
    let cch = vec![cx.coding(
        26,
        Provider::Anthropic,
        "claude-opus-4-5",
        "claude-code",
        true,
    )];
    out.push(render(26, &dir(26), Source::ClaudeCodeHooks, &cch, &on));
    let codex = vec![cx.coding(27, Provider::OpenAi, "gpt-5-codex", "codex", true)];
    out.push(render(27, &dir(27), Source::Codex, &codex, &on));
    let gem = vec![cx.coding(28, Provider::Gemini, "gemini-2.5-pro", "gemini-cli", true)];
    out.push(render(28, &dir(28), Source::GeminiCli, &gem, &on));
    let cur = vec![cx.coding(29, Provider::Anthropic, "claude-sonnet-4-5", "cursor", true)];
    out.push(render(
        29,
        &sub(29, "hooks"),
        Source::CursorHooks,
        &cur,
        &on,
    ));
    out.push(render(
        29,
        &sub(29, "enterprise-push"),
        Source::CursorEnterprise,
        &cur,
        &no_content(),
    ));
    let cop = vec![cx.coding(
        30,
        Provider::Anthropic,
        "claude-sonnet-4-5",
        "copilot",
        true,
    )];
    out.push(render(
        30,
        &sub(30, "vscode"),
        Source::CopilotVsCode,
        &cop,
        &no_content(),
    ));
    out.push(render(
        30,
        &sub(30, "cli"),
        Source::CopilotCli,
        &cop,
        &no_content(),
    ));
    let mut cline = cx.coding(31, Provider::Anthropic, "claude-sonnet-4-5", "cline", false);
    cline.conversation_id = crate::time::unix_ms(cline.start_ns).to_string();
    let cline = vec![cline];
    out.push(render(31, &sub(31, "otel"), Source::ClineOtel, &cline, &on));
    out.push(render(
        31,
        &sub(31, "task-files"),
        Source::ClineTaskFiles,
        &cline,
        &on,
    ));
    let aider = vec![cx.coding(32, Provider::Anthropic, "claude-sonnet-4-5", "aider", false)];
    out.push(render(32, &dir(32), Source::Aider, &aider, &on));
    let oc = vec![cx.coding(
        33,
        Provider::Anthropic,
        "claude-sonnet-4-5",
        "opencode",
        true,
    )];
    out.push(render(33, &dir(33), Source::OpenCode, &oc, &on));

    // 34-40: cross-cutting and robustness.
    let mut lp = cx.params(
        34,
        Provider::Anthropic,
        "claude-haiku-4-5",
        "companion-chat",
    );
    lp.turns = Some(22);
    let long = vec![cx.session(34, Workload::LongChat, &lp)];
    out.push(render(34, &dir(34), Source::OtelGenAi137, &long, &on));
    out.push(out_of_order(&cx));
    let big = vec![cx.session(
        36,
        Workload::LargeBody,
        &cx.params(36, Provider::OpenAi, "gpt-4.1", "doc-analyzer"),
    )];
    out.push(render(
        36,
        &sub(36, "otel-v0.1.0"),
        Source::OtelGenAi010,
        &big,
        &on,
    ));
    out.push(render(
        36,
        &sub(36, "otel-1.37"),
        Source::OtelGenAi137,
        &big,
        &on,
    ));
    out.push(unknown_attributes(&cx));
    out.extend(malformed(&cx));
    let stream = vec![cx.session(
        39,
        Workload::Streaming,
        &cx.params(39, Provider::OpenAi, "gpt-4.1", "chat-ui"),
    )];
    out.push(render(
        39,
        &sub(39, "otel-1.37"),
        Source::OtelGenAi137,
        &stream,
        &on,
    ));
    out.push(render(
        39,
        &sub(39, "openllmetry"),
        Source::OpenLlmetry,
        &stream,
        &on,
    ));
    let errs = vec![cx.session(
        40,
        Workload::Errors,
        &cx.params(40, Provider::Anthropic, "claude-sonnet-4-5", "billing-bot"),
    )];
    out.push(render(
        40,
        &sub(40, "otel-1.37"),
        Source::OtelGenAi137,
        &errs,
        &on,
    ));
    out.push(render(
        40,
        &sub(40, "claude-code"),
        Source::ClaudeCodeFull,
        &errs,
        &on,
    ));
    out
}

/// Scenario 35: one Claude Code session over three signals, batched per turn, delivered in a
/// shuffled order (metrics first, then traces of later turns before logs of earlier ones).
fn out_of_order(cx: &Ctx) -> Fixture {
    let s = vec![cx.coding(
        35,
        Provider::Anthropic,
        "claude-sonnet-4-5",
        "claude-code",
        true,
    )];
    let mut f = render(
        35,
        &dir(35),
        Source::ClaudeCodeFull,
        &s,
        &Opts {
            per_turn_batches: true,
            ..Opts::default()
        },
    );
    let mut rng = Rng::new(cx.seed_for(35)).fork("arrival");
    let mut items = std::mem::take(&mut f.bundle.items);
    // Fisher-Yates with our own generator, so the order is stable.
    for i in (1..items.len()).rev() {
        let j = rng.index(i + 1);
        items.swap(i, j);
    }
    f.bundle.items = items
        .into_iter()
        .enumerate()
        .map(|(i, it)| Item {
            name: format!("arrival-{i:02}-{}", it.name),
            payload: it.payload,
        })
        .collect();
    if let Some(notes) = f.expected.get_mut("notes").and_then(J::as_array_mut) {
        notes.push(J::String("Files are numbered in arrival order: logs, metrics and traces of different turns are interleaved and later turns can arrive first. The result must not depend on the order.".into()));
    }
    f
}

fn unknown_kvs() -> Vec<KeyValue> {
    vec![
        kv("acme.request.tier", s("gold")),
        kv(
            "acme.feature_flags",
            str_array(&["new-router", "beta-cache"]),
        ),
        kv(
            "acme.debug",
            kvlist(vec![
                kv("node", s("ip-10-0-3-17")),
                kv("retries", crate::otlp::build::int(2)),
            ]),
        ),
        kv("x-custom-weird.key with spaces", s("kept as is")),
        kv("acme.empty", AnyValue { value: None }),
    ]
}

/// Scenario 37: a normal 1.37 run plus unknown attributes on every span and resource, and
/// spans with names and keys no mapping knows.
fn unknown_attributes(cx: &Ctx) -> Fixture {
    let sessions = vec![cx.session(
        37,
        Workload::ToolLoop,
        &cx.params(37, Provider::OpenAi, "gpt-4.1", "acme-api"),
    )];
    let mut f = render(
        37,
        &dir(37),
        Source::OtelGenAi137,
        &sessions,
        &Opts::default(),
    );
    for it in &mut f.bundle.items {
        if let Payload::Traces(r) = &mut it.payload {
            for rs in &mut r.resource_spans {
                if let Some(res) = &mut rs.resource {
                    res.attributes.push(kv("acme.cluster", s("eu-west-3")));
                }
                for ss in &mut rs.scope_spans {
                    let mut extra = Vec::new();
                    for sp in &mut ss.spans {
                        sp.attributes.extend(unknown_kvs());
                        if sp.parent_span_id.is_empty() {
                            let id = crate::sources::derived_id(&sp.span_id, "unknown");
                            extra.push(
                                crate::otlp::build::SpanB::new(
                                    &sp.trace_id,
                                    &id,
                                    &sp.span_id,
                                    "acme.internal.cache_lookup",
                                    span_kind::INTERNAL,
                                )
                                .time(
                                    sp.start_time_unix_nano + NS_PER_MS,
                                    sp.start_time_unix_nano + 3 * NS_PER_MS,
                                )
                                .attrs(vec![
                                    kv("acme.cache.hit", crate::otlp::build::boolean(true)),
                                    kv("db.system.name", s("redis")),
                                ])
                                .build(),
                            );
                        }
                    }
                    ss.spans.extend(extra);
                }
            }
        }
    }
    f.expected = refresh_counts(f.expected, &f.bundle);
    if let Some(notes) = f.expected.get_mut("notes").and_then(J::as_array_mut) {
        notes.push(J::String("Every span has acme.* and oddly named attributes (one with no value); each root has an extra acme.internal.cache_lookup child span. Keep them raw, count no extra LLM calls, do not crash.".into()));
    }
    f
}

fn refresh_counts(mut exp: J, bundle: &Bundle) -> J {
    let c: Counts = bundle.counts();
    exp["records"] = json!({"spans": c.spans, "log_records": c.log_records, "metric_points": c.metric_points, "other": c.other_records});
    exp
}

#[allow(clippy::too_many_lines, reason = "one malformed case per block")]
fn malformed(cx: &Ctx) -> Vec<Fixture> {
    let s = vec![cx.session(
        38,
        Workload::Single,
        &cx.params(38, Provider::OpenAi, "gpt-4.1-mini", "fragile-app"),
    )];
    let good = render(38, &dir(38), Source::OtelGenAi137, &s, &Opts::default());
    let Some(Payload::Traces(req)) = good
        .bundle
        .items
        .iter()
        .find_map(|i| matches!(i.payload, Payload::Traces(_)).then(|| i.payload.clone()))
    else {
        return Vec::new();
    };
    let base = crate::otlp::json::traces(&req);
    let mut cases: Vec<(String, Payload, &str)> = Vec::new();

    // Bad JSON inside a message attribute.
    let mut bad = base.clone();
    for_each_attr(&mut bad, &mut |k, v| {
        if k == "gen_ai.input.messages"
            && let Some(text) = v.get("stringValue").and_then(J::as_str)
        {
            let cut: String = text.chars().take(text.chars().count() / 2).collect();
            *v = json!({"stringValue": cut});
        }
    });
    cases.push((
        "bad-json-in-message-attribute".into(),
        Payload::Json(bad),
        "accept the request; keep the span and the raw attribute text; mark messages unparsed",
    ));

    // Missing trace id on one span, empty span id on another.
    let mut missing = base.clone();
    if let Some(spans) = missing
        .pointer_mut("/resourceSpans/0/scopeSpans/0/spans")
        .and_then(J::as_array_mut)
    {
        if let Some(sp) = spans.first_mut() {
            sp["traceId"] = J::String(String::new());
        }
        if let Some(sp) = spans.get_mut(1) {
            sp.as_object_mut().map(|o| o.remove("spanId"));
        }
    }
    cases.push((
        "missing-trace-id".into(),
        Payload::Json(missing),
        "reject or drop the spans without ids (partial success with rejectedSpans); keep the rest",
    ));

    // Wrong types: token counts as strings in stringValue, intValue as a JSON number,
    // a boolean as a string.
    let mut wrong = base.clone();
    for_each_attr(&mut wrong, &mut |k, v| {
        if k.starts_with("gen_ai.usage.")
            && let Some(n) = v.get("intValue").and_then(J::as_str).map(str::to_owned)
        {
            *v = if k.ends_with("input_tokens") {
                json!({"stringValue": n})
            } else {
                json!({"intValue": n.parse::<u64>().unwrap_or(0)})
            };
        }
        if k == "gen_ai.request.temperature" {
            *v = json!({"stringValue": "0.7"});
        }
    });
    cases.push(("wrong-types".into(), Payload::Json(wrong), "accept; parse \"123\" strings and bare JSON numbers as ints (lenient), keep the original type in raw"));

    // Huge attribute value (256 KiB) on one span.
    let mut huge = base.clone();
    let blob: String = "lorem ipsum dolor sit amet "
        .repeat(256 * 1024 / 27 + 1)
        .chars()
        .take(256 * 1024)
        .collect();
    if let Some(attrs) = huge
        .pointer_mut("/resourceSpans/0/scopeSpans/0/spans/0/attributes")
        .and_then(J::as_array_mut)
    {
        attrs.push(json!({"key": "app.debug.dump", "value": {"stringValue": blob}}));
    }
    cases.push(("huge-attribute".into(), Payload::Json(huge), "accept; store or truncate the 256 KiB value by the configured limit without failing the request"));

    // Gzip bodies (Content-Encoding: gzip) of a valid request, both encodings.
    cases.push((
        "traces.json.gz".into(),
        Payload::Raw(gzip(&serde_json::to_vec(&base).unwrap_or_default())),
        "accept with Content-Encoding: gzip, Content-Type: application/json",
    ));
    cases.push((
        "traces.pb.gz".into(),
        Payload::Raw(gzip(&req.encode_to_vec())),
        "accept with Content-Encoding: gzip, Content-Type: application/x-protobuf",
    ));

    // Truncated protobuf and truncated JSON.
    let pb = req.encode_to_vec();
    cases.push((
        "truncated.pb.bin".into(),
        Payload::Raw(pb[..pb.len() / 2].to_vec()),
        "reject with 400 Bad Request; no partial write",
    ));
    let js = serde_json::to_string(&base).unwrap_or_default();
    cases.push((
        "truncated.json.bin".into(),
        Payload::Raw(js.as_bytes()[..js.len() / 3].to_vec()),
        "reject with 400 Bad Request; no partial write",
    ));

    let mut bundle = Bundle::default();
    let mut list = Vec::new();
    for (name, payload, expect) in cases {
        let file = match &payload {
            Payload::Json(_) => format!("{name}.json"),
            _ => name.clone(),
        };
        list.push(json!({"file": file, "expect": expect}));
        bundle.push(name, payload);
    }
    vec![Fixture {
        scenario: 38,
        dir: dir(38),
        title: SCENARIOS[37].title,
        source: "otel-genai-1.37".into(),
        expected: json!({
            "source": "otel-genai-1.37",
            "cases": list,
            "valid_counterpart": good.expected,
            "notes": ["Each file is one request body. All are derived from the valid request whose expected values are under valid_counterpart. Expectations are the receiver behaviour the OTLP spec asks for; the exact limits are Qulight decisions still open."],
        }),
        bundle,
    }]
}

fn for_each_attr(v: &mut J, f: &mut dyn FnMut(&str, &mut J)) {
    match v {
        J::Object(o) => {
            if let (Some(J::String(k)), Some(_)) = (o.get("key").cloned(), o.get("value")) {
                if let Some(val) = o.get_mut("value") {
                    f(&k, val);
                }
                return;
            }
            for x in o.values_mut() {
                for_each_attr(x, f);
            }
        }
        J::Array(a) => {
            for x in a {
                for_each_attr(x, f);
            }
        }
        _ => {}
    }
}

fn gzip(bytes: &[u8]) -> Vec<u8> {
    let mut e = GzEncoder::new(Vec::new(), Compression::new(6));
    if e.write_all(bytes).is_err() {
        return Vec::new();
    }
    e.finish().unwrap_or_default()
}

/// Every file of the fixture corpus for a seed: relative path (with `/`) and bytes, sorted.
///
/// # Errors
///
/// A JSON encoding error.
pub fn corpus_files(seed: u64) -> io::Result<BTreeMap<String, Vec<u8>>> {
    let mut all = BTreeMap::new();
    let mut index = Vec::new();
    for f in fixtures(seed) {
        let mut files = Vec::new();
        for (rel, bytes) in f.bundle.files()? {
            all.insert(format!("{}/{rel}", f.dir), bytes);
            files.push(rel);
        }
        all.insert(format!("{}/expected.json", f.dir), pretty(&f.expected));
        files.push("expected.json".into());
        let c = f.bundle.counts();
        index.push(json!({
            "scenario": f.scenario,
            "dir": f.dir,
            "title": f.title,
            "source": f.source,
            "files": files,
            "records": {"spans": c.spans, "log_records": c.log_records, "metric_points": c.metric_points, "other": c.other_records},
        }));
    }
    let idx = json!({
        "generator": "qulight-corpus",
        "corpus_version": CORPUS_VERSION,
        "seed": seed,
        "synthetic": true,
        "prices": "illustrative, not vendor prices",
        "fixtures": index,
    });
    all.insert("index.json".into(), pretty(&idx));
    Ok(all)
}

/// Write the fixture corpus under `out`, replacing what is there. Returns the file count.
///
/// # Errors
///
/// Any file system error.
pub fn write_all(out: &Path, seed: u64) -> io::Result<usize> {
    let files = corpus_files(seed)?;
    if out.exists() {
        fs::remove_dir_all(out)?;
    }
    for (rel, bytes) in &files {
        let path = out.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, bytes)?;
    }
    Ok(files.len())
}

/// Compare a committed corpus with a fresh one. Returns the differing, missing and extra
/// paths (empty when the corpus is up to date).
///
/// # Errors
///
/// Any file system error other than a missing file.
pub fn check(dir: &Path, seed: u64) -> io::Result<Vec<String>> {
    let fresh = corpus_files(seed)?;
    let mut diffs = Vec::new();
    for (rel, bytes) in &fresh {
        match fs::read(dir.join(rel)) {
            Ok(old) if old == *bytes => {}
            Ok(_) => diffs.push(format!("changed: {rel}")),
            Err(e) if e.kind() == io::ErrorKind::NotFound => diffs.push(format!("missing: {rel}")),
            Err(e) => return Err(e),
        }
    }
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = fs::read_dir(&d) else { continue };
        for entry in rd {
            let p = entry?.path();
            if p.is_dir() {
                stack.push(p);
            } else if let Ok(rel) = p.strip_prefix(dir) {
                let rel = rel.to_string_lossy().replace('\\', "/");
                if !fresh.contains_key(&rel) {
                    diffs.push(format!("extra: {rel}"));
                }
            }
        }
    }
    diffs.sort();
    Ok(diffs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_scenario_has_a_fixture_and_36_is_large() {
        let all = fixtures(DEFAULT_SEED);
        for s in SCENARIOS {
            assert!(
                all.iter().any(|f| f.scenario == s.number),
                "scenario {} missing",
                s.number
            );
        }
        for f in &all {
            assert!(!f.bundle.items.is_empty(), "{}", f.dir);
        }
        let f = all.iter().find(|f| f.scenario == 36).expect("36");
        let big = f.bundle.items.iter().any(|it| match &it.payload {
            Payload::Traces(r) => r.encoded_len() > 64 * 1024,
            _ => false,
        });
        assert!(big);
    }
}
