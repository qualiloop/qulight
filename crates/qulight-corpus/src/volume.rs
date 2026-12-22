//! Volume mode: a deterministic stream of sessions from a weighted mix of OTLP sources and
//! workloads, written as OTLP request files for the storage bake-off.
//!
//! Output (in `out`):
//!
//! - `traces.pb`, `logs.pb`, `metrics.pb`: OTLP export requests, each prefixed by its length
//!   as a protobuf varint (prost `encode_length_delimited`), in arrival order.
//! - `traces.jsonl`, `logs.jsonl`, `metrics.jsonl`: the same requests as OTLP/JSON, one per
//!   line (when JSON output is on).
//! - `manifest.json`: seed, target, counts per source and workload, tokens and bytes.
//!
//! Memory stays bounded: one session is generated, rendered and written at a time.
//!
//! "Span equivalents" are spans plus log records, so log-only sources (Claude Code, Cline)
//! count towards the target. Metric points are reported separately.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};

use prost::Message as _;
use serde_json::{Value as J, json};

use crate::emit::{Bundle, Payload};
use crate::model::{Provider, Session, Usage};
use crate::rng::Rng;
use crate::scenarios::CORPUS_VERSION;
use crate::sources::{Opts, Source};
use crate::time::{BASE_NS, NS_PER_DAY};
use crate::workload::{Params, Workload, generate};

/// Output encodings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// Length-delimited protobuf only.
    Protobuf,
    /// OTLP/JSON lines only.
    Json,
    /// Both.
    Both,
}

/// Volume settings.
#[derive(Debug, Clone)]
pub struct VolumeOpts {
    /// Seed.
    pub seed: u64,
    /// Target span equivalents (spans + log records) for the whole period.
    pub target: u64,
    /// Period length in days; timestamps spread evenly over it from `start_ns`.
    pub days: u64,
    /// Start of the period, Unix nanoseconds (default 2026-12-01T00:00:00Z).
    pub start_ns: u64,
    /// Output directory.
    pub out: PathBuf,
    /// Encodings to write.
    pub format: Format,
    /// Sources to mix (`None` = every OTLP source with default weights).
    pub sources: Option<Vec<Source>>,
    /// Text size scale in percent (100 = realistic sizes).
    pub text_scale: u64,
    /// Percentage of sessions with content capture on.
    pub content_percent: u64,
    /// Length of the period in nanoseconds, instead of `days` (for a period shorter than a
    /// day, such as a busy last hour).
    pub period_ns: Option<u64>,
    /// Workloads for sessions that are not coding-agent sessions, with their default
    /// weights (`None` = all of them). Coding agents always use the coding workload.
    pub workloads: Option<Vec<Workload>>,
    /// Gemini models from the current price list (`gemini-3.1-pro-preview`,
    /// `gemini-3-flash-preview`) instead of `gemini-2.5-pro` and `gemini-2.5-flash`, so a
    /// server prices them. Off by default, so existing corpora stay the same.
    pub newer_gemini: bool,
}

impl VolumeOpts {
    /// Defaults: 30 days, both encodings, text at 25 % of full size, 70 % content capture.
    ///
    /// At full text size (`text_scale` 100) one span equivalent costs about 6.5 KB of
    /// protobuf, measured on a 200k run; at the default 25 % it is about 3.3 KB (most of it
    /// is chat history resent in every call), so 10M takes about 33 GB per encoding. Lower
    /// `text_scale` or `content_percent` for a smaller run; raise it when payload size itself
    /// is under test.
    #[must_use]
    pub fn new(seed: u64, target: u64, out: PathBuf) -> Self {
        Self {
            seed,
            target,
            days: 30,
            start_ns: BASE_NS,
            out,
            format: Format::Both,
            sources: None,
            text_scale: 25,
            content_percent: 70,
            period_ns: None,
            workloads: None,
            newer_gemini: false,
        }
    }
}

/// Default mix weight of a source (rough guess at how common each is, not measured).
#[must_use]
pub const fn default_weight(src: Source) -> u32 {
    match src {
        Source::OtelGenAi137 | Source::OpenLlmetry | Source::OpenInference => 12,
        Source::ClaudeCode | Source::VercelV7 | Source::Langfuse | Source::PydanticAi => 8,
        Source::OtelGenAi010 | Source::OtelGenAi128 | Source::LangSmith | Source::Codex => 5,
        Source::ClaudeCodeFull | Source::CopilotVsCode | Source::GeminiCli | Source::LogfireV2 => 4,
        Source::OtelGenAiEventOnly
        | Source::OpenInferenceGenAi
        | Source::VercelV5
        | Source::VercelV6 => 3,
        _ => 2,
    }
}

const GENERAL_WORKLOADS: [(Workload, u32); 9] = [
    (Workload::Single, 25),
    (Workload::MultiTurn, 20),
    (Workload::ToolLoop, 20),
    (Workload::Streaming, 10),
    (Workload::LongChat, 5),
    (Workload::SubAgents, 6),
    (Workload::MultiAgent, 6),
    (Workload::LargeBody, 3),
    (Workload::Errors, 5),
];

/// Provider and model a source is usually seen with.
fn provider_for(src: Source, newer_gemini: bool, rng: &mut Rng) -> (Provider, &'static str) {
    let anthropic = [
        (Provider::Anthropic, "claude-sonnet-4-5"),
        (Provider::Anthropic, "claude-haiku-4-5"),
        (Provider::Anthropic, "claude-opus-4-5"),
    ];
    let openai = [
        (Provider::OpenAi, "gpt-4.1"),
        (Provider::OpenAi, "gpt-4.1-mini"),
        (Provider::OpenAi, "gpt-5"),
        (Provider::OpenAi, "gpt-4o"),
    ];
    match src {
        Source::ClaudeCode
        | Source::ClaudeCodeFull
        | Source::LogfireV1
        | Source::LogfireV2
        | Source::ClineOtel
        | Source::CursorEnterprise => *rng.pick(&anthropic),
        Source::Codex => (Provider::OpenAi, "gpt-5-codex"),
        Source::GeminiCli | Source::AdkV1 | Source::AdkV2 if newer_gemini => *rng.pick(&[
            (Provider::Gemini, "gemini-3.1-pro-preview"),
            (Provider::Gemini, "gemini-3-flash-preview"),
        ]),
        Source::GeminiCli | Source::AdkV1 | Source::AdkV2 => *rng.pick(&[
            (Provider::Gemini, "gemini-2.5-pro"),
            (Provider::Gemini, "gemini-2.5-flash"),
        ]),
        Source::StrandsLegacy | Source::StrandsLatest => {
            (Provider::Bedrock, "us.anthropic.claude-sonnet-4-5-v1:0")
        }
        Source::OpenLlmetryLegacy => *rng.pick(&[
            (Provider::Ollama, "llama3.1:8b"),
            (Provider::Cohere, "command-r-plus"),
        ]),
        _ => {
            if rng.percent(50) {
                *rng.pick(&openai)
            } else {
                *rng.pick(&anthropic)
            }
        }
    }
}

/// Counts for one group.
#[derive(Debug, Clone, Copy, Default)]
struct Tally {
    sessions: u64,
    spans: u64,
    log_records: u64,
    metric_points: u64,
}

impl Tally {
    fn add(&mut self, spans: u64, logs: u64, points: u64) {
        self.sessions += 1;
        self.spans += spans;
        self.log_records += logs;
        self.metric_points += points;
    }

    fn json(self) -> J {
        json!({"sessions": self.sessions, "spans": self.spans, "log_records": self.log_records, "metric_points": self.metric_points})
    }
}

struct Sink {
    pb: Option<(BufWriter<File>, u64)>,
    js: Option<(BufWriter<File>, u64)>,
}

impl Sink {
    fn open(dir: &Path, name: &str, f: Format) -> io::Result<Self> {
        let pb = if f == Format::Json {
            None
        } else {
            Some((
                BufWriter::new(File::create(dir.join(format!("{name}.pb")))?),
                0,
            ))
        };
        let js = if f == Format::Protobuf {
            None
        } else {
            Some((
                BufWriter::new(File::create(dir.join(format!("{name}.jsonl")))?),
                0,
            ))
        };
        Ok(Self { pb, js })
    }

    fn write(&mut self, pb: &[u8], js: impl FnOnce() -> J) -> io::Result<()> {
        if let Some((w, n)) = &mut self.pb {
            w.write_all(pb)?;
            *n += pb.len() as u64;
        }
        if let Some((w, n)) = &mut self.js {
            let mut line = serde_json::to_vec(&js()).map_err(io::Error::other)?;
            line.push(b'\n');
            w.write_all(&line)?;
            *n += line.len() as u64;
        }
        Ok(())
    }

    fn finish(self) -> io::Result<(u64, u64)> {
        let mut out = (0, 0);
        if let Some((mut w, n)) = self.pb {
            w.flush()?;
            out.0 = n;
        }
        if let Some((mut w, n)) = self.js {
            w.flush()?;
            out.1 = n;
        }
        Ok(out)
    }
}

/// Generate the volume corpus. `progress` is called after every session with the span
/// equivalents written so far.
///
/// # Errors
///
/// Any file system error.
pub fn run(o: &VolumeOpts, progress: &mut dyn FnMut(u64)) -> io::Result<J> {
    fs::create_dir_all(&o.out)?;
    let mut traces = Sink::open(&o.out, "traces", o.format)?;
    let mut logs = Sink::open(&o.out, "logs", o.format)?;
    let mut metrics = Sink::open(&o.out, "metrics", o.format)?;
    let st = generate_all(
        o,
        &render_full,
        &mut |payload| match payload {
            Payload::Traces(r) => traces.write(&r.encode_length_delimited_to_vec(), || {
                crate::otlp::json::traces(r)
            }),
            Payload::Logs(r) => logs.write(&r.encode_length_delimited_to_vec(), || {
                crate::otlp::json::logs(r)
            }),
            Payload::Metrics(r) => metrics.write(&r.encode_length_delimited_to_vec(), || {
                crate::otlp::json::metrics(r)
            }),
            _ => Ok(()),
        },
        progress,
    )?;
    let (tpb, tjs) = traces.finish()?;
    let (lpb, ljs) = logs.finish()?;
    let (mpb, mjs) = metrics.finish()?;
    let manifest = st.manifest(
        o,
        Some(json!({
            "traces.pb": tpb, "logs.pb": lpb, "metrics.pb": mpb,
            "traces.jsonl": tjs, "logs.jsonl": ljs, "metrics.jsonl": mjs,
        })),
    );
    fs::write(o.out.join("manifest.json"), crate::emit::pretty(&manifest))?;
    Ok(manifest)
}

/// Generate the same stream as [`run`] without writing files: `emit` gets every OTLP
/// request (traces, logs, metrics) in arrival order. `o.out` and `o.format` are not used.
/// Returns the manifest without the `bytes` field. A load generator uses this to send a
/// corpus far larger than the disk would hold.
///
/// # Errors
///
/// The first error `emit` returns.
pub fn stream(
    o: &VolumeOpts,
    emit: &mut dyn FnMut(&Payload) -> io::Result<()>,
    progress: &mut dyn FnMut(u64),
) -> io::Result<J> {
    Ok(generate_all(o, &render_full, emit, progress)?.manifest(o, None))
}

/// [`stream`] over the sources of [`Source::SMALL`] only (those of `o.sources` among them,
/// all four when it is `None`). It links only those sources' rendering code, so a binary
/// that embeds the generator (`qulight-demo`) stays small.
///
/// # Errors
///
/// The first error `emit` returns, or no source of [`Source::SMALL`] in `o.sources`.
pub fn stream_small(
    o: &VolumeOpts,
    emit: &mut dyn FnMut(&Payload) -> io::Result<()>,
    progress: &mut dyn FnMut(u64),
) -> io::Result<J> {
    let mut o = o.clone();
    o.sources = Some(
        Source::SMALL
            .into_iter()
            .filter(|s| o.sources.as_ref().is_none_or(|l| l.contains(s)))
            .collect(),
    );
    let render = |src: Source, sess: &Session, opts: &Opts| {
        src.render_small(std::slice::from_ref(sess), opts)
            .unwrap_or_default()
    };
    Ok(generate_all(&o, &render, emit, progress)?.manifest(&o, None))
}

/// Renders one session with every source's code.
fn render_full(src: Source, sess: &Session, opts: &Opts) -> Bundle {
    src.render(std::slice::from_ref(sess), opts).0
}

/// Totals over a generated stream.
#[derive(Default)]
struct Totals {
    by_source: BTreeMap<&'static str, Tally>,
    by_workload: BTreeMap<&'static str, Tally>,
    total: Tally,
    usage: Usage,
    cost: f64,
    llm_calls: u64,
    written: u64,
}

impl Totals {
    fn manifest(self, o: &VolumeOpts, bytes: Option<J>) -> J {
        let mut m = json!({
            "generator": "qulight-corpus",
            "corpus_version": CORPUS_VERSION,
            "seed": o.seed,
            "target_span_equivalents": o.target,
            "days": o.days,
            "period_start": crate::time::iso_ms(o.start_ns),
            "text_scale_percent": o.text_scale,
            "content_percent": o.content_percent,
            "synthetic": true,
            "totals": self.total.json(),
            "span_equivalents": self.written,
            "llm_calls": self.llm_calls,
            "tokens": {"input": self.usage.input, "output": self.usage.output, "cache_read": self.usage.cache_read, "cache_write": self.usage.cache_write, "reasoning": self.usage.reasoning},
            "cost_usd_illustrative": crate::expected::round8(self.cost),
        });
        if let (Some(b), Some(obj)) = (bytes, m.as_object_mut()) {
            obj.insert("bytes".to_owned(), b);
        }
        if let Some(obj) = m.as_object_mut() {
            obj.insert(
                "by_source".to_owned(),
                self.by_source
                    .into_iter()
                    .map(|(k, v)| (k.to_owned(), v.json()))
                    .collect::<serde_json::Map<_, _>>()
                    .into(),
            );
            obj.insert(
                "by_workload".to_owned(),
                self.by_workload
                    .into_iter()
                    .map(|(k, v)| (k.to_owned(), v.json()))
                    .collect::<serde_json::Map<_, _>>()
                    .into(),
            );
            obj.insert(
                "notes".to_owned(),
                json!([
                    "Synthetic text: word salad from a fixed vocabulary. It compresses differently from real prompts, so storage sizes from this corpus are indicative only.",
                    "Requests are batched per turn per signal. Files hold length-delimited protobuf (varint length prefix) and/or one OTLP/JSON request per line.",
                    "Source and workload weights are guesses, not measurements. Costs use illustrative prices.",
                ]),
            );
        }
        m
    }
}

#[allow(
    clippy::many_single_char_names,
    reason = "short names in the generation loop, as before the split"
)]
fn generate_all(
    o: &VolumeOpts,
    render: &dyn Fn(Source, &Session, &Opts) -> Bundle,
    emit: &mut dyn FnMut(&Payload) -> io::Result<()>,
    progress: &mut dyn FnMut(u64),
) -> io::Result<Totals> {
    let mix: Vec<Source> = o
        .sources
        .clone()
        .unwrap_or_else(|| Source::ALL.into_iter().filter(|s| s.is_otlp()).collect());
    let mix: Vec<Source> = mix.into_iter().filter(|s| s.is_otlp()).collect();
    if mix.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "no OTLP source in the mix",
        ));
    }
    let weights: Vec<u32> = mix.iter().map(|s| default_weight(*s)).collect();
    let workloads: Vec<(Workload, u32)> = GENERAL_WORKLOADS
        .into_iter()
        .filter(|(w, _)| o.workloads.as_ref().is_none_or(|l| l.contains(w)))
        .collect();
    if workloads.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "no general workload in the mix",
        ));
    }
    let wl_weights: Vec<u32> = workloads.iter().map(|w| w.1).collect();
    let period = o.period_ns.unwrap_or(o.days.max(1) * NS_PER_DAY).max(1);
    let root = Rng::new(o.seed);
    let mut t = Totals::default();
    let mut i = 0u64;
    while t.written < o.target {
        let mut rng = root.fork(&format!("session-{i}"));
        let src = mix[rng.weighted(&weights)];
        let kind = if src.is_coding_agent() {
            Workload::Coding
        } else {
            workloads[rng.weighted(&wl_weights)].0
        };
        let (provider, model) = provider_for(src, o.newer_gemini, &mut rng);
        // Spread start times by progress towards the target, plus jitter.
        let progress_ns =
            u64::try_from(u128::from(t.written) * u128::from(period) / u128::from(o.target.max(1)))
                .unwrap_or(period);
        let start = o.start_ns + progress_ns.min(period) + rng.below(60_000_000_000);
        let mut p = Params::new(provider, model, &format!("app-{}", rng.below(40)), start);
        p.text_scale = o.text_scale;
        p.coding = kind == Workload::Coding;
        p.reasoning = matches!(
            model,
            "gpt-5" | "gpt-5-codex" | "gemini-2.5-pro" | "gemini-3.1-pro-preview"
        ) || rng.percent(10);
        p.cache = rng.percent(80);
        let sess = generate(kind, rng.next_u64(), &p);
        let opts = Opts {
            content: rng.percent(o.content_percent),
            event_name_attr: rng.percent(30),
            per_turn_batches: true,
        };
        let bundle = render(src, &sess, &opts);
        let c = bundle.counts();
        for it in &bundle.items {
            emit(&it.payload)?;
        }
        t.by_source
            .entry(src.id())
            .or_default()
            .add(c.spans, c.log_records, c.metric_points);
        t.by_workload
            .entry(kind.name())
            .or_default()
            .add(c.spans, c.log_records, c.metric_points);
        t.total.add(c.spans, c.log_records, c.metric_points);
        t.usage.add(&sess.usage());
        t.cost += sess.cost_usd();
        t.llm_calls += sess.llm_calls().len() as u64;
        t.written += c.spans + c.log_records;
        i += 1;
        progress(t.written);
    }
    Ok(t)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("qulight-corpus-test-{name}-{}", std::process::id()))
    }

    #[test]
    fn hits_target_and_is_deterministic() {
        let a = tmp("a");
        let b = tmp("b");
        let mut oa = VolumeOpts::new(5, 3_000, a.clone());
        oa.text_scale = 10;
        let mut ob = oa.clone();
        ob.out.clone_from(&b);
        let ma = run(&oa, &mut |_| {}).expect("run a");
        let mb = run(&ob, &mut |_| {}).expect("run b");
        assert!(ma["span_equivalents"].as_u64().unwrap_or(0) >= 3_000);
        assert_eq!(ma["totals"], mb["totals"]);
        let fa = fs::read(a.join("traces.pb")).expect("a");
        let fb = fs::read(b.join("traces.pb")).expect("b");
        assert_eq!(fa, fb);
        // Length-delimited frames decode back.
        let mut buf = &fa[..];
        let mut n = 0;
        while !buf.is_empty() {
            let r = crate::otlp::ExportTraceServiceRequest::decode_length_delimited(&mut buf)
                .expect("frame");
            n += r.resource_spans.len();
        }
        assert!(n > 0);
        let _ = fs::remove_dir_all(a);
        let _ = fs::remove_dir_all(b);
    }

    #[test]
    fn small_stream_uses_only_the_small_sources() {
        let o = VolumeOpts::new(5, 2_000, PathBuf::new());
        let mut n = 0;
        let m = stream_small(
            &o,
            &mut |_| {
                n += 1;
                Ok(())
            },
            &mut |_| {},
        )
        .expect("stream");
        assert!(n > 0);
        assert!(m["span_equivalents"].as_u64().unwrap_or(0) >= 2_000);
        let used: Vec<&str> = m["by_source"]
            .as_object()
            .expect("by_source")
            .keys()
            .map(String::as_str)
            .collect();
        let small: Vec<&str> = Source::SMALL.iter().map(|s| s.id()).collect();
        assert_eq!(used.len(), small.len(), "{used:?}");
        assert!(used.iter().all(|u| small.contains(u)), "{used:?}");
        // Same sessions as the full renderer for those sources.
        let mut full = o.clone();
        full.sources = Some(Source::SMALL.to_vec());
        let mf = stream(&full, &mut |_| Ok(()), &mut |_| {}).expect("full");
        assert_eq!(mf["totals"], m["totals"]);
    }
}
