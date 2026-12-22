//! Local models. Recorded December 2026 from apps calling Ollama 0.40.22 (in Docker, model
//! `qwen2.5:0.5b`): the `ollama` Python library 0.6.5 and the OpenAI SDK 3.69.1 traced by
//! OpenLLMetry (traceloop-sdk 0.63.1, instrumentations 0.64.1); LangChain (langchain-ollama
//! 1.2.0) and LlamaIndex (llama-index-llms-ollama 0.12.0) traced by OpenInference. The token
//! counts below are the ones Ollama answered. LM Studio was not run: its fixture comes from a
//! fake server answering in LM Studio's OpenAI-compatible shape (23 and 8 tokens).

#![allow(clippy::doc_markdown, reason = "prose names products")]

use crate::common;

use common::{fixture, text};
use qulight_normalise::model::{CostSource, ObservationKind, Span, UsageRole};
use qulight_normalise::{Normaliser, otlp_json};

const ANSWER: &str = "The capital of France is Paris.";

fn calls(name: &str) -> Vec<Span> {
    let traces = otlp_json::parse_traces(&fixture(&format!("{name}.traces.json"))).unwrap();
    Normaliser::new()
        .normalise_traces(traces)
        .into_iter()
        .filter(|s| s.kind == ObservationKind::Llm && s.usage_role == UsageRole::Billable)
        .collect()
}

fn tokens(s: &Span) -> (Option<u64>, Option<u64>) {
    s.usage
        .as_ref()
        .map_or((None, None), |u| (u.input_tokens, u.output_tokens))
}

fn answer(s: &Span) -> String {
    s.output.iter().map(text).collect()
}

fn assert_free(s: &Span) {
    let c = s.cost.as_ref().expect("a cost");
    assert!(c.total_usd == 0.0, "{c:?}");
    assert_eq!(c.source, CostSource::Computed("local:ollama".to_owned()));
}

/// The `ollama` library: chat, streamed chat and generate, each a free Ollama call.
#[test]
fn ollama_library_with_openllmetry() {
    let spans = calls("local_ollama_traceloop_native");
    assert_eq!(spans.len(), 3, "{spans:#?}");
    for s in &spans {
        assert_eq!(s.request_model.as_deref(), Some("qwen2.5:0.5b"));
        assert_eq!(s.provider.as_deref(), Some("ollama"));
        assert_eq!(tokens(s), (Some(42), Some(8)), "{}", s.name);
        assert_eq!(answer(s), ANSWER, "{}", s.name);
        assert!(
            text(&s.input[0]).contains("capital of France"),
            "{}",
            s.name
        );
        assert_free(s);
    }
    let names: Vec<&str> = spans.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(
        names.iter().filter(|n| **n == "ollama.chat").count(),
        2,
        "{names:?}"
    );
    assert!(names.contains(&"ollama.completion"), "{names:?}");
}

/// The OpenAI SDK pointed at Ollama's `/v1`: tokens and content, provider `openai` and no
/// price (nothing tells a local server from a proxy to a paid API). A stream without
/// `include_usage` carries no tokens.
#[test]
fn openai_sdk_on_ollama() {
    let spans = calls("local_ollama_traceloop_openai");
    assert_eq!(spans.len(), 3, "{spans:#?}");
    for s in &spans {
        assert_eq!(s.request_model.as_deref(), Some("qwen2.5:0.5b"));
        assert_eq!(s.provider.as_deref(), Some("openai"));
        assert_eq!(answer(s), ANSWER);
        assert!(s.cost.is_none(), "{:?}", s.cost);
    }
    let mut counted: Vec<_> = spans.iter().map(tokens).collect();
    counted.sort();
    assert_eq!(
        counted,
        [(None, None), (Some(42), Some(8)), (Some(42), Some(8))]
    );
}

/// LangChain `ChatOllama` under OpenInference: `llm.provider` says `ollama`.
#[test]
fn langchain_chat_ollama_with_openinference() {
    let spans = calls("local_ollama_oi_langchain");
    assert_eq!(spans.len(), 1, "{spans:#?}");
    let s = &spans[0];
    assert_eq!(s.provider.as_deref(), Some("ollama"));
    assert_eq!(
        s.request_model.as_deref().or(s.response_model.as_deref()),
        Some("qwen2.5:0.5b")
    );
    assert_eq!(tokens(s), (Some(42), Some(8)));
    assert_eq!(answer(s), ANSWER);
    assert_free(s);
}

/// LlamaIndex `Ollama` under OpenInference sends no provider: it is read from the span
/// name (`Ollama.chat`).
#[test]
fn llamaindex_ollama_with_openinference() {
    let spans = calls("local_ollama_oi_llamaindex");
    assert_eq!(spans.len(), 1, "{spans:#?}");
    let s = &spans[0];
    assert_eq!(s.name, "Ollama.chat");
    assert_eq!(s.provider.as_deref(), Some("ollama"));
    assert_eq!(tokens(s), (Some(42), Some(8)));
    assert_eq!(answer(s), ANSWER);
    assert_free(s);
}

/// LM Studio's OpenAI-compatible server (fake, see the module notes) through the OpenAI SDK.
#[test]
fn lm_studio_openai_shape() {
    let spans = calls("local_lmstudio_fake_traceloop_openai");
    assert_eq!(spans.len(), 3, "{spans:#?}");
    for s in &spans {
        assert_eq!(s.request_model.as_deref(), Some("qwen2.5-0.5b-instruct"));
        assert_eq!(s.provider.as_deref(), Some("openai"));
        assert_eq!(answer(s), "Paris is the capital of France.");
        assert!(s.cost.is_none(), "{:?}", s.cost);
    }
    let with_usage = spans
        .iter()
        .filter(|s| tokens(s) == (Some(23), Some(8)))
        .count();
    assert_eq!(with_usage, 2);
}
