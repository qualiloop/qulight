//! Filters, trace and session summaries, lists with cursors, and usage totals.
//!
//! Lists read the store one UTC day at a time, newest first, without content (no content
//! block is read) unless a text search asks for it, so memory stays at one day's
//! summaries plus one row group.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};

use qulight_store::day::NS_PER_DAY;
use qulight_store::digest::{Tuple, field};
use qulight_store::engine::{SharedSpan, contains_ci};
use qulight_store::record::{FLAG_FRAGMENT, to_hex};
use qulight_store::{
    DayTotals, Digest, Engine, Facet, SpanRecord, SpanStore as _, TotalsRow, TraceEntry,
};
use serde_json::{Value as Json, json};

use crate::cancel::check;
use crate::params::{BadParam, Cursor, Query, ScanState, format_time};

/// Most rows a list returns per page.
pub const MAX_LIMIT: usize = 500;
/// Rows per page when `limit` is not given.
pub const DEFAULT_LIMIT: usize = 50;
/// Days a list or export covers when `from` is not given.
pub const DEFAULT_DAYS: u64 = 7;
/// Most sessions one session list keeps in memory while it reads its range.
pub const MAX_SESSIONS: usize = 200_000;

/// A failed query.
#[derive(Debug)]
pub enum QueryError {
    /// A bad parameter (400).
    Bad(BadParam),
    /// The answer would be over a memory bound (413 style; narrow the request).
    TooLarge(String),
    /// The list needs a multi-day row permit after all (503).
    Busy,
    /// Storage failed (500).
    Store(qulight_store::Error),
}

impl From<BadParam> for QueryError {
    fn from(e: BadParam) -> Self {
        Self::Bad(e)
    }
}

impl From<qulight_store::Error> for QueryError {
    fn from(e: qulight_store::Error) -> Self {
        match e {
            qulight_store::Error::RowLimit => Self::Busy,
            qulight_store::Error::Invalid(m) if m.starts_with(TOO_LARGE) => Self::TooLarge(m),
            e => Self::Store(e),
        }
    }
}

/// Prefix of the error a sink returns to stop a lookup that went over its memory bound.
pub(crate) const TOO_LARGE: &str = "too large: ";

/// Status filter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusFilter {
    /// Has an error span (lists) or is an error span (usage, export).
    Error,
    /// Has no error span (lists) or is not an error span (usage, export).
    Ok,
}

/// What to select. Span-level fields match single spans; a trace or session matches when
/// one of its spans does. `status`, cost and token bounds apply to the whole trace or
/// session in lists and to single spans in usage and export.
#[derive(Debug, Clone, Default)]
pub struct Filter {
    /// Refuse multi-day row reads when the list has no permit for them.
    pub single_row_day: bool,
    /// Start time, ns, inclusive.
    pub from: u64,
    /// End time, ns, exclusive.
    pub to: u64,
    /// Models (exact, case-insensitive).
    pub models: Vec<String>,
    /// Providers.
    pub providers: Vec<String>,
    /// `service.name` values.
    pub services: Vec<String>,
    /// Detected sources (`claude-code`, `openinference`, ...).
    pub sources: Vec<String>,
    /// Observation kinds (`llm`, `tool`, `agent`, ...).
    pub kinds: Vec<String>,
    /// Span names.
    pub names: Vec<String>,
    /// Agent names.
    pub agents: Vec<String>,
    /// User ids.
    pub users: Vec<String>,
    /// Session id.
    pub session: Option<String>,
    /// Status.
    pub status: Option<StatusFilter>,
    /// Cost bounds in USD, inclusive.
    pub min_cost: Option<f64>,
    /// Upper cost bound.
    pub max_cost: Option<f64>,
    /// Bounds on total tokens (input plus output), inclusive.
    pub min_tokens: Option<u64>,
    /// Upper token bound.
    pub max_tokens: Option<u64>,
    /// Text that must appear in the content (messages, tool calls, inputs, outputs).
    /// Kept JSON-escaped and lowercased, as it is searched in stored JSON.
    pub text: Option<Vec<u8>>,
    /// More text conditions besides `text` (`q_all`, `q_not`, `q_regex`).
    pub terms: TextTerms,
    /// A word search (`q_match=word`): the words of `text`, which must appear whole, in
    /// this order (see [`qulight_store::words`]). `None` for a contains search, and when
    /// `text` has no words.
    pub words: Option<Vec<Vec<u8>>>,
}

/// Most texts or regular expressions one of `q_all`, `q_not` and `q_regex` takes.
pub const MAX_TERMS: usize = 8;
/// Longest regular expression `q_regex` takes, in bytes.
pub const MAX_REGEX_LEN: usize = 1000;

/// Text conditions besides `q`: texts that must all appear (`q_all`), texts that must not
/// appear (`q_not`) and regular expressions that must match (`q_regex`). In lists they hold
/// for the whole trace or session (one span may have one text, another span the next); in
/// export for each span.
#[derive(Debug, Clone, Default)]
pub struct TextTerms {
    /// Texts that must all appear, JSON-escaped and lowercased like [`Filter::text`].
    pub all: Vec<Vec<u8>>,
    /// Texts none of which may appear, the same way.
    pub not: Vec<Vec<u8>>,
    /// Regular expressions that must each match a content item, as its stored JSON text.
    pub regex: Vec<regex_lite::Regex>,
}

/// How far a trace, session or span is in meeting [`TextTerms`], item by item.
#[derive(Debug, Default)]
pub struct TermsSeen {
    all: Vec<bool>,
    regex: Vec<bool>,
    not: bool,
}

/// The search text as stored content spells it: JSON-escaped and lowercased.
fn needle(t: &str) -> Vec<u8> {
    let esc = serde_json::to_string(&t.to_lowercase()).unwrap_or_default();
    esc.as_bytes()[1..esc.len() - 1].to_vec()
}

/// Whether a content item (stored JSON text) matches a regular expression.
fn regex_hit(re: &regex_lite::Regex, item: &[u8]) -> bool {
    std::str::from_utf8(item).is_ok_and(|s| re.is_match(s))
}

impl TextTerms {
    fn parse(q: &Query) -> Result<Self, BadParam> {
        let list = |k: &str| -> Result<Vec<String>, BadParam> {
            let v = q.all(k);
            if v.len() > MAX_TERMS {
                return Err(BadParam(format!("{k} takes at most {MAX_TERMS} values")));
            }
            Ok(v)
        };
        let mut regex = Vec::new();
        for p in list("q_regex")? {
            if p.len() > MAX_REGEX_LEN {
                return Err(BadParam(format!(
                    "q_regex is longer than {MAX_REGEX_LEN} bytes"
                )));
            }
            let re = regex_lite::RegexBuilder::new(&p)
                .size_limit(1 << 20)
                .nest_limit(64)
                .build()
                .map_err(|e| BadParam(format!("q_regex '{p}' is not a regular expression: {e}")))?;
            regex.push(re);
        }
        Ok(Self {
            all: list("q_all")?
                .iter()
                .map(String::as_str)
                .map(needle)
                .collect(),
            not: list("q_not")?
                .iter()
                .map(String::as_str)
                .map(needle)
                .collect(),
            regex,
        })
    }

    /// Whether there are no conditions.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.all.is_empty() && self.not.is_empty() && self.regex.is_empty()
    }

    /// Nothing seen yet.
    #[must_use]
    pub fn start(&self) -> TermsSeen {
        TermsSeen {
            all: vec![false; self.all.len()],
            regex: vec![false; self.regex.len()],
            not: false,
        }
    }

    /// Takes in the content items of one span.
    pub fn add(&self, seen: &mut TermsSeen, items: &[std::sync::Arc<[u8]>]) {
        if seen.not {
            return;
        }
        for (t, s) in self.all.iter().zip(&mut seen.all) {
            *s = *s || content_has(items, t);
        }
        for (re, s) in self.regex.iter().zip(&mut seen.regex) {
            *s = *s || items.iter().any(|i| regex_hit(re, i));
        }
        seen.not = self.not.iter().any(|t| content_has(items, t));
    }

    /// Whether what was seen meets every condition.
    #[must_use]
    pub fn met(&self, seen: &TermsSeen) -> bool {
        !seen.not && seen.all.iter().all(|x| *x) && seen.regex.iter().all(|x| *x)
    }

    /// Whether one span's content meets every condition (export).
    #[must_use]
    pub fn span_ok(&self, items: &[std::sync::Arc<[u8]>]) -> bool {
        if self.is_empty() {
            return true;
        }
        let mut seen = self.start();
        self.add(&mut seen, items);
        self.met(&seen)
    }
}

/// How a text search (`q`) found its rows, as a list answer reports it (`search_path`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchPath {
    /// A word search: sealed days are read only where their word index says the words
    /// may be, so a word in no trace is answered without reading content.
    WordIndex,
    /// A contains search (or a word search with no words in it): content is read,
    /// skipping only blocks the three-byte filters rule out. Slower on a large range.
    Read,
}

impl SearchPath {
    /// The name in answers.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::WordIndex => "word_index",
            Self::Read => "read",
        }
    }
}

/// Parameter names [`Filter::parse`] reads.
pub const FILTER_PARAMS: &[&str] = &[
    "from",
    "to",
    "model",
    "provider",
    "service",
    "source",
    "kind",
    "name",
    "agent",
    "user",
    "session_id",
    "status",
    "min_cost",
    "max_cost",
    "min_tokens",
    "max_tokens",
    "q",
    "q_all",
    "q_not",
    "q_regex",
    "q_match",
];

impl Filter {
    /// Reads the filter from query parameters. `now` is the current time in ns.
    ///
    /// # Errors
    ///
    /// For a bad value.
    pub fn parse(q: &Query, now: u64) -> Result<Self, BadParam> {
        let to = q.time("to")?.unwrap_or(now.saturating_add(NS_PER_DAY));
        let from = q
            .time("from")?
            .unwrap_or_else(|| to.saturating_sub(DEFAULT_DAYS * NS_PER_DAY));
        if from >= to {
            return Err(BadParam("from must be before to".into()));
        }
        let lower =
            |k: &str| -> Vec<String> { q.all(k).into_iter().map(|s| s.to_lowercase()).collect() };
        let status = match q.get("status") {
            None => None,
            Some("error") => Some(StatusFilter::Error),
            Some("ok") => Some(StatusFilter::Ok),
            Some(o) => return Err(BadParam(format!("status must be error or ok, not '{o}'"))),
        };
        let text = q.get("q").map(needle);
        let word = match q.get("q_match") {
            None | Some("contains") => false,
            Some("word") => true,
            Some(o) => {
                return Err(BadParam(format!(
                    "q_match must be contains or word, not '{o}'"
                )));
            }
        };
        let words = text
            .as_ref()
            .filter(|_| word)
            .map(|t| qulight_store::words::query_words(t))
            .filter(|w| !w.is_empty());
        Ok(Self {
            single_row_day: false,
            from,
            to,
            models: lower("model"),
            providers: lower("provider"),
            services: q.all("service"),
            sources: lower("source"),
            kinds: lower("kind"),
            names: q.all("name"),
            agents: q.all("agent"),
            users: q.all("user"),
            session: q.get("session_id").map(str::to_owned),
            status,
            min_cost: q.f64("min_cost")?,
            max_cost: q.f64("max_cost")?,
            min_tokens: q.u64("min_tokens")?,
            max_tokens: q.u64("max_tokens")?,
            text,
            terms: TextTerms::parse(q)?,
            words,
        })
    }

    /// How a text search finds its rows; `None` without one.
    #[must_use]
    pub fn search_path(&self) -> Option<SearchPath> {
        self.text.as_ref()?;
        Some(if self.words.is_some() {
            SearchPath::WordIndex
        } else {
            SearchPath::Read
        })
    }

    /// Whether a content item (stored JSON) matches the text search: it holds the words
    /// of a word search, or the text of a contains search. True without a text search.
    #[must_use]
    pub fn item_matches(&self, item: &[u8]) -> bool {
        match (&self.words, &self.text) {
            (Some(w), _) => qulight_store::words::has_words(item, w),
            (None, Some(t)) => contains_ci(item, t),
            (None, None) => true,
        }
    }

    /// Whether a record's content matches the text search (see [`Self::item_matches`]).
    /// True without a text search, also for a record without content.
    pub(crate) fn content_matches(&self, items: &[std::sync::Arc<[u8]>]) -> bool {
        self.text.is_none() || items.iter().any(|i| self.item_matches(i))
    }

    /// What the store's indexes rule blocks out by; `None` without a text search.
    fn needle(&self) -> Option<qulight_store::engine::Needle<'_>> {
        use qulight_store::engine::Needle;
        match (&self.words, &self.text) {
            (Some(w), _) => Some(Needle::Words(w)),
            (None, Some(t)) => Some(Needle::Text(t)),
            (None, None) => None,
        }
    }

    fn lists(&self, s: &TraceSummary, after: Option<&Cursor>) -> bool {
        let t = s.totals.start;
        t >= self.from
            && t < self.to
            && self.totals_pass(&s.totals)
            && after.is_none_or(|c| c.before(t, &to_hex(&s.trace_id)))
    }

    /// A text-only search can rule out a whole day before resolving traces
    /// spanning days. With span filters the later day may supply a matching
    /// tuple needed when listing an earlier one.
    fn sparse_hits(
        &self,
        engine: &Engine,
        project: i64,
        day: u32,
        stop: &dyn Fn() -> bool,
    ) -> qulight_store::Result<Option<HashSet<[u8; 16]>>> {
        if let Some(n) = self.needle()
            && self.models.is_empty()
            && self.providers.is_empty()
            && self.services.is_empty()
            && self.sources.is_empty()
            && self.kinds.is_empty()
            && self.names.is_empty()
            && self.session.is_none()
            && !self.needs_meta()
        {
            return engine.sparse_hits(project, day, n, stop);
        }
        Ok(None)
    }

    /// The key of the text search a cursor keeps (see [`ScanState::key`]): a contains
    /// search and a word search of the same text differ.
    fn scan_key(&self) -> Option<[u8; 8]> {
        let t = self.text.as_ref()?;
        Some(if self.words.is_some() {
            let mut k = b"\xffword\xff".to_vec();
            k.extend_from_slice(t);
            ScanState::key(&k)
        } else {
            ScanState::key(t)
        })
    }

    /// Whether span-level fields need the parsed metadata (agent or user).
    fn needs_meta(&self) -> bool {
        !self.agents.is_empty() || !self.users.is_empty()
    }

    /// Whether a span matches the span-level fields (time excluded).
    #[must_use]
    pub fn span_matches(&self, r: &SpanRecord, meta: &Meta) -> bool {
        let any = |list: &[String], v: &str| list.is_empty() || list.iter().any(|x| x == v);
        let any_ci = |list: &[String], v: &str| {
            list.is_empty() || list.iter().any(|x| x.eq_ignore_ascii_case(v))
        };
        any_ci(&self.models, &r.model)
            && any_ci(&self.providers, &r.provider)
            && any(&self.services, &r.service)
            && any_ci(&self.sources, &r.source)
            && any_ci(&self.kinds, &r.kind)
            && any(&self.names, &r.name)
            && self.session.as_ref().is_none_or(|s| *s == r.session)
            && (self.agents.is_empty() || meta.agent.as_ref().is_some_and(|a| any(&self.agents, a)))
            && (self.users.is_empty() || meta.user.as_ref().is_some_and(|u| any(&self.users, u)))
    }

    /// Span-level match including time, status, cost and token bounds on the span itself
    /// (usage and export).
    #[must_use]
    pub fn span_selected(&self, r: &SpanRecord) -> bool {
        if r.start < self.from || r.start >= self.to {
            return false;
        }
        let meta = if self.needs_meta() {
            Meta::of(r)
        } else {
            Meta::default()
        };
        self.span_matches(r, &meta)
            && self
                .status
                .is_none_or(|s| (r.status == 2) == (s == StatusFilter::Error))
            && self.min_cost.is_none_or(|c| r.cost >= c)
            && self.max_cost.is_none_or(|c| r.cost <= c)
            && self
                .min_tokens
                .is_none_or(|t| r.tokens[0].saturating_add(r.tokens[1]) >= t)
            && self
                .max_tokens
                .is_none_or(|t| r.tokens[0].saturating_add(r.tokens[1]) <= t)
    }

    /// Whether a trace or session total passes the whole-group bounds.
    fn totals_pass(&self, t: &Totals) -> bool {
        let tokens = t.tokens[0].saturating_add(t.tokens[1]);
        self.status
            .is_none_or(|s| (t.errors > 0) == (s == StatusFilter::Error))
            && self.min_cost.is_none_or(|c| t.cost >= c)
            && self.max_cost.is_none_or(|c| t.cost <= c)
            && self.min_tokens.is_none_or(|x| tokens >= x)
            && self.max_tokens.is_none_or(|x| tokens <= x)
    }

    /// The days to read, newest first, with all the log holds taken in first: a day whose
    /// first span was only just confirmed is there too.
    ///
    /// # Errors
    ///
    /// When the store cannot take the log in.
    pub(crate) fn days(&self, engine: &Engine, project: i64) -> qulight_store::Result<Vec<u32>> {
        engine.sync()?;
        Ok(self.known_days(engine, project))
    }

    // A queued list can gain unsealed days while waiting for a query slot.
    // Check the exact days to be read before allocating row accumulators.
    fn list_days(&self, engine: &Engine, project: i64) -> Result<Vec<u32>, QueryError> {
        let days = self.days(engine, project)?;
        if self.single_row_day && days.len() > 1 && engine.row_days(project, &days).len() > 1 {
            return Err(QueryError::Busy);
        }
        Ok(days)
    }

    /// [`Self::days`] as far as the log was taken in. Reads nothing.
    pub(crate) fn known_days(&self, engine: &Engine, project: i64) -> Vec<u32> {
        let first = u32::try_from(self.from / NS_PER_DAY).unwrap_or(u32::MAX);
        let last = u32::try_from(self.to.saturating_sub(1) / NS_PER_DAY).unwrap_or(u32::MAX);
        let mut d: Vec<u32> = engine
            .days(project)
            .into_iter()
            .filter(|d| (first..=last).contains(d))
            .collect();
        d.reverse();
        d
    }
}

/// Metadata fields read from a span's `attrs` JSON.
#[derive(Debug, Clone, Default)]
pub struct Meta {
    /// `agent.name`.
    pub agent: Option<String>,
    /// `user_id`.
    pub user: Option<String>,
}

impl Meta {
    /// Reads agent name and user id from a record's metadata. Cheap when absent: the
    /// JSON is only parsed when it names them.
    #[must_use]
    pub fn of(r: &SpanRecord) -> Self {
        let (agent, user) = qulight_store::digest::agent_user(&r.attrs);
        Self { agent, user }
    }
}

/// A small set of distinct strings, capped so a summary stays small.
#[derive(Debug, Clone, Default)]
pub struct Names(Vec<String>);

const MAX_NAMES: usize = 16;

impl Names {
    fn add(&mut self, s: &str) {
        if !s.is_empty() && self.0.len() < MAX_NAMES && !self.0.iter().any(|x| x == s) {
            // Most lists hold one name; a list that grows on its own starts at four.
            if self.0.is_empty() {
                self.0.reserve_exact(1);
            }
            self.0.push(s.to_owned());
        }
    }

    fn merge(&mut self, o: &Self) {
        for s in &o.0 {
            self.add(s);
        }
    }

    /// The names, in the order first seen.
    #[must_use]
    pub fn list(&self) -> &[String] {
        &self.0
    }
}

/// Totals over a trace or session.
#[derive(Debug, Clone, Default)]
pub struct Totals {
    /// Earliest span start.
    pub start: u64,
    /// Latest span end.
    pub end: u64,
    /// Spans (fragments not counted).
    pub spans: u64,
    /// Spans of kind `llm`.
    pub llm_calls: u64,
    /// Billable spans with usage or cost.
    pub cost_calls: u64,
    /// Of those, spans with unknown prices.
    pub unpriced: u64,
    /// Price coverage is unavailable for usage summarized before coverage was tracked.
    pub legacy_usage: u64,
    /// Error spans.
    pub errors: u64,
    /// Billable tokens: input, output, cache read, cache write, reasoning.
    pub tokens: [u64; 5],
    /// Billable cost, USD.
    pub cost: f64,
    /// Models seen.
    pub models: Names,
    /// Services seen.
    pub services: Names,
    /// Sources seen.
    pub sources: Names,
    /// Agents seen.
    pub agents: Names,
    /// Users seen.
    pub users: Names,
}

impl Totals {
    /// Adds one span.
    pub fn add(&mut self, r: &SpanRecord, meta: &Meta) {
        self.add_numbers(r);
        self.models.add(&r.model);
        self.services.add(&r.service);
        self.sources.add(&r.source);
        if let Some(a) = &meta.agent {
            self.agents.add(a);
        }
        if let Some(u) = &meta.user {
            self.users.add(u);
        }
    }

    /// Adds one span's counts and sums (not its names).
    fn add_numbers(&mut self, r: &SpanRecord) {
        if r.start > 0 && (self.start == 0 || r.start < self.start) {
            self.start = r.start;
        }
        self.end = self.end.max(r.end).max(r.start);
        if r.flags & FLAG_FRAGMENT == 0 {
            self.spans += 1;
        }
        if r.kind == "llm" && r.flags & FLAG_FRAGMENT == 0 {
            self.llm_calls += 1;
        }
        if r.status == 2 {
            self.errors += 1;
        }
        if r.counts_for_pricing() {
            self.cost_calls += 1;
            self.unpriced += u64::from(!r.cost_known());
        }
        if r.usage_role == 0 {
            for (a, b) in self.tokens.iter_mut().zip(r.tokens) {
                *a = a.saturating_add(b);
            }
            self.cost += r.cost;
        }
    }

    fn merge(&mut self, o: &Self) {
        if o.start > 0 && (self.start == 0 || o.start < self.start) {
            self.start = o.start;
        }
        self.end = self.end.max(o.end);
        self.spans += o.spans;
        self.llm_calls += o.llm_calls;
        self.cost_calls += o.cost_calls;
        self.unpriced += o.unpriced;
        self.legacy_usage += o.legacy_usage;
        self.errors += o.errors;
        for (a, b) in self.tokens.iter_mut().zip(o.tokens) {
            *a = a.saturating_add(b);
        }
        self.cost += o.cost;
        self.models.merge(&o.models);
        self.services.merge(&o.services);
        self.sources.merge(&o.sources);
        self.agents.merge(&o.agents);
        self.users.merge(&o.users);
    }

    /// The JSON fields of the totals.
    fn put(&self, m: &mut serde_json::Map<String, Json>) {
        m.insert("start_time".into(), json!(format_time(self.start)));
        m.insert("end_time".into(), json!(format_time(self.end)));
        m.insert(
            "duration_ms".into(),
            json!(ms(self.end.saturating_sub(self.start))),
        );
        m.insert(
            "status".into(),
            json!(if self.errors > 0 { "error" } else { "ok" }),
        );
        m.insert("span_count".into(), json!(self.spans));
        m.insert("llm_call_count".into(), json!(self.llm_calls));
        m.insert("error_count".into(), json!(self.errors));
        m.insert("usage".into(), usage_json(&self.tokens));
        m.insert("cost_call_count".into(), json!(self.cost_calls));
        m.insert(
            "pricing_incomplete".into(),
            json!(self.legacy_usage > 0 || self.unpriced > 0),
        );
        m.insert("unpriced_count".into(), json!(self.unpriced));
        m.insert(
            "cost_usd".into(),
            json!(known_cost(
                self.cost,
                self.cost_calls,
                self.unpriced,
                self.legacy_usage
            )),
        );
        m.insert("models".into(), json!(self.models.list()));
        m.insert("services".into(), json!(self.services.list()));
        m.insert("sources".into(), json!(self.sources.list()));
        m.insert("agents".into(), json!(self.agents.list()));
        m.insert("user_ids".into(), json!(self.users.list()));
    }
}

/// Milliseconds from ns, as a decimal.
#[must_use]
#[allow(
    clippy::cast_precision_loss,
    reason = "durations are far below 2^52 ns"
)]
pub fn ms(ns: u64) -> f64 {
    (ns as f64) / 1e6
}

/// Rounds USD to 1e-9 so sums print without float noise.
#[must_use]
pub fn round_usd(x: f64) -> f64 {
    (x * 1e9).round() / 1e9
}

// A known free call is different from having no price for any billable call.
fn known_cost(cost: f64, calls: u64, unpriced: u64, legacy: u64) -> Option<f64> {
    (cost != 0.0 || calls > unpriced || (calls == 0 && legacy == 0)).then(|| round_usd(cost))
}

/// The usage object of a token array.
#[must_use]
pub fn usage_json(t: &[u64; 5]) -> Json {
    json!({
        "input_tokens": t[0],
        "output_tokens": t[1],
        "cache_read_tokens": t[2],
        "cache_write_tokens": t[3],
        "reasoning_tokens": t[4],
        "total_tokens": t[0].saturating_add(t[1]),
    })
}

/// One trace in a list.
#[derive(Debug, Clone, Default)]
pub struct TraceSummary {
    /// Trace id.
    pub trace_id: [u8; 16],
    /// Session id (of the first span that has one).
    pub session: String,
    /// Name of the root span, else of the earliest span.
    pub name: String,
    name_is_root: bool,
    name_start: u64,
    pub(crate) root_ok: Option<bool>,
    /// Totals.
    pub totals: Totals,
}

impl TraceSummary {
    /// Adds one span.
    pub fn add(&mut self, r: &SpanRecord, meta: &Meta) {
        self.trace_id = r.trace_id;
        if self.session.is_empty() {
            self.session.clone_from(&r.session);
        }
        let root = r.parent_id == [0; 8] && r.flags & FLAG_FRAGMENT == 0;
        if self.name.is_empty()
            || (root && !self.name_is_root)
            || (root == self.name_is_root && r.start < self.name_start)
        {
            self.name.clone_from(&r.name);
            self.name_is_root = root;
            self.root_ok = root.then_some(r.status == 1);
            self.name_start = r.start;
        }
        self.totals.add(r, meta);
    }

    /// JSON form.
    #[must_use]
    pub fn to_json(&self) -> Json {
        let mut m = serde_json::Map::new();
        m.insert("trace_id".into(), json!(to_hex(&self.trace_id)));
        m.insert(
            "session_id".into(),
            if self.session.is_empty() {
                Json::Null
            } else {
                json!(self.session)
            },
        );
        m.insert("name".into(), json!(self.name));
        if self.root_ok == Some(true) && self.totals.errors > 0 {
            m.insert("recovered".into(), Json::Bool(true));
        }
        self.totals.put(&mut m);
        Json::Object(m)
    }
}

/// One session in a list.
#[derive(Debug, Clone, Default)]
pub struct SessionSummary {
    /// Session id.
    pub session: String,
    /// Distinct traces.
    pub traces: HashSet<[u8; 16]>,
    /// Distinct traces counted from day totals that no other day holds (not in
    /// `traces`).
    pub local_traces: u64,
    /// Totals.
    pub totals: Totals,
}

impl SessionSummary {
    /// Adds one span.
    pub fn add(&mut self, r: &SpanRecord, meta: &Meta) {
        if self.session.is_empty() {
            self.session.clone_from(&r.session);
        }
        self.traces.insert(r.trace_id);
        self.totals.add(r, meta);
    }

    /// JSON form.
    #[must_use]
    pub fn to_json(&self) -> Json {
        let mut m = serde_json::Map::new();
        m.insert("session_id".into(), json!(self.session));
        m.insert(
            "trace_count".into(),
            json!(self.local_traces + self.traces.len() as u64),
        );
        self.totals.put(&mut m);
        Json::Object(m)
    }
}

/// A page of a list.
#[derive(Debug)]
pub struct Page<T> {
    /// The rows.
    pub rows: Vec<T>,
    /// Cursor of the next page, when there may be more.
    pub next: Option<Cursor>,
    /// A text search ran out of time before the page was full: `next` goes on from where
    /// it stopped, and older items may still match.
    pub partial: bool,
}

/// How long one page of a text search reads before it returns what it found so far (it
/// always finishes the first day it reads, so each page gets further).
pub const SEARCH_TIME: std::time::Duration = std::time::Duration::from_secs(2);

/// Whether a record's content holds a text (`q_all`, `q_not`). Non-ASCII letters match as
/// written (only ASCII is folded).
fn content_has(items: &[std::sync::Arc<[u8]>], text: &[u8]) -> bool {
    items.iter().any(|i| contains_ci(i, text))
}

/// The strings and tuples of span fields of a day digest or day totals.
trait Tuples {
    fn tuple_count(&self) -> usize;
    fn tuple(&self, i: u32) -> Tuple;
    fn str(&self, i: u32) -> &str;
}

impl Tuples for Digest {
    fn tuple_count(&self) -> usize {
        Digest::tuple_count(self)
    }
    fn tuple(&self, i: u32) -> Tuple {
        Digest::tuple(self, i)
    }
    fn str(&self, i: u32) -> &str {
        Digest::str(self, i)
    }
}

impl Tuples for DayTotals {
    fn tuple_count(&self) -> usize {
        DayTotals::tuple_count(self)
    }
    fn tuple(&self, i: u32) -> Tuple {
        DayTotals::tuple(self, i)
    }
    fn str(&self, i: u32) -> &str {
        DayTotals::str(self, i)
    }
}

/// Span fields of a digest facet, as a record [`Filter::span_matches`] and
/// [`GroupBy::key`] can read (time, status and numbers are not filled in).
fn facet_record(d: &dyn Tuples, t: Tuple) -> (SpanRecord, Meta) {
    let s = |i: usize| d.str(t[i]).to_owned();
    let opt = |i: usize| {
        Some(d.str(t[i]))
            .filter(|x| !x.is_empty())
            .map(str::to_owned)
    };
    (
        SpanRecord {
            session: s(field::SESSION),
            name: s(field::NAME),
            service: s(field::SERVICE),
            source: s(field::SOURCE),
            kind: s(field::KIND),
            provider: s(field::PROVIDER),
            model: s(field::MODEL),
            ..SpanRecord::default()
        },
        Meta {
            agent: opt(field::AGENT),
            user: opt(field::USER),
        },
    )
}

/// A test on one span field's value.
type FieldCheck<'a> = Box<dyn Fn(&str) -> bool + 'a>;

/// Per digest: whether each tuple passes the span-level fields of a filter (as
/// [`Filter::span_matches`]). Each distinct string is checked once per field.
fn tuple_matches(f: &Filter, d: &dyn Tuples) -> Vec<bool> {
    let n = d.tuple_count();
    let any = |list: &[String], v: &str| list.iter().any(|x| x == v);
    let any_ci = |list: &[String], v: &str| list.iter().any(|x| x.eq_ignore_ascii_case(v));
    let mut checks: Vec<(usize, FieldCheck<'_>)> = Vec::new();
    for (field, list, ci) in [
        (field::MODEL, &f.models, true),
        (field::PROVIDER, &f.providers, true),
        (field::SERVICE, &f.services, false),
        (field::SOURCE, &f.sources, true),
        (field::KIND, &f.kinds, true),
        (field::NAME, &f.names, false),
    ] {
        if !list.is_empty() {
            checks.push((
                field,
                Box::new(move |v: &str| if ci { any_ci(list, v) } else { any(list, v) }),
            ));
        }
    }
    // An absent agent or user (index 0, the empty string) never matches a list.
    for (field, list) in [(field::AGENT, &f.agents), (field::USER, &f.users)] {
        if !list.is_empty() {
            checks.push((
                field,
                Box::new(move |v: &str| !v.is_empty() && any(list, v)),
            ));
        }
    }
    if let Some(s) = &f.session {
        checks.push((field::SESSION, Box::new(move |v: &str| v == s)));
    }
    if checks.is_empty() {
        return vec![true; n];
    }
    let mut seen: Vec<HashMap<u32, bool>> = vec![HashMap::new(); checks.len()];
    (0..n)
        .map(|i| {
            let t = d.tuple(u32::try_from(i).unwrap_or(u32::MAX));
            checks.iter().zip(&mut seen).all(|((field, check), seen)| {
                *seen
                    .entry(t[*field])
                    .or_insert_with(|| check(d.str(t[*field])))
            })
        })
        .collect()
}

/// Whether a facet's spans are cut by the range `[from, to)` (some in, some out).
fn facet_cut(x: &Facet, from: u64, to: u64) -> bool {
    let inside = |t: u64| t >= from && t < to;
    inside(x.min_start) != inside(x.max_start) || (x.min_start < from && x.max_start >= to)
}

/// Whether all of a facet's spans start in `[from, to)`.
fn facet_inside(x: &Facet, from: u64, to: u64) -> bool {
    x.min_start >= from && x.max_start < to
}

/// Whether a day totals row's spans are cut by the range `[from, to)`.
fn row_cut(x: &TotalsRow, from: u64, to: u64) -> bool {
    let inside = |t: u64| t >= from && t < to;
    inside(x.min_start) != inside(x.max_start) || (x.min_start < from && x.max_start >= to)
}

/// The totals of a day when they alone answer for it in the range (see
/// [`Engine::day_totals`]): none of their rows is cut by the range.
fn whole_totals(
    engine: &Engine,
    project: i64,
    day: u32,
    f: &Filter,
) -> qulight_store::Result<Option<DayTotals>> {
    Ok(engine
        .day_totals(project, day)?
        .filter(|t| t.inside(f.from, f.to) || !t.rows().any(|r| row_cut(&r, f.from, f.to))))
}

/// The traces of a day's totals to count by id (they may be on other days too): the
/// day's own multi-day traces, and those of `ids` the day holds (found by the day's
/// filters and digest). By ordinal.
fn by_id(
    engine: &Engine,
    project: i64,
    day: u32,
    t: &DayTotals,
    ids: &mut dyn Iterator<Item = [u8; 16]>,
) -> qulight_store::Result<HashMap<u32, [u8; 16]>> {
    let mut out: HashMap<u32, [u8; 16]> = t.multi().iter().copied().collect();
    let own: HashSet<[u8; 16]> = out.values().copied().collect();
    let cand: Vec<[u8; 16]> = ids.filter(|x| !own.contains(x)).collect();
    if !cand.is_empty() {
        out.extend(engine.trace_ordinals(project, day, &cand)?);
    }
    Ok(out)
}

impl Totals {
    /// Adds the spans of one digest facet.
    fn add_facet(&mut self, d: &Digest, x: &Facet) {
        self.add_facet_numbers(x);
        self.add_facet_names(d, x);
    }

    /// Adds the counts and sums of one digest facet.
    fn add_facet_numbers(&mut self, x: &Facet) {
        if x.min_start > 0 && (self.start == 0 || x.min_start < self.start) {
            self.start = x.min_start;
        }
        self.end = self.end.max(x.max_end);
        self.spans += u64::from(x.spans);
        self.llm_calls += u64::from(x.llm_calls);
        self.cost_calls += u64::from(x.cost_calls);
        self.unpriced += u64::from(x.unpriced);
        self.legacy_usage += u64::from(x.legacy_usage);
        if x.error {
            self.errors += u64::from(x.rows);
        }
        for (a, b) in self.tokens.iter_mut().zip(x.tokens) {
            *a = a.saturating_add(b);
        }
        self.cost += x.cost;
    }

    /// Adds the counts and sums of one day totals row.
    fn add_row_numbers(&mut self, x: &TotalsRow) {
        if x.min_start > 0 && (self.start == 0 || x.min_start < self.start) {
            self.start = x.min_start;
        }
        self.end = self.end.max(x.max_end);
        self.spans += x.spans;
        self.llm_calls += x.llm_calls;
        self.cost_calls += x.cost_calls;
        self.unpriced += x.unpriced;
        self.legacy_usage += u64::from(x.legacy_usage);
        if x.error {
            self.errors += x.rows;
        }
        for (a, b) in self.tokens.iter_mut().zip(x.tokens) {
            *a = a.saturating_add(b);
        }
        self.cost += x.cost;
    }

    /// Adds the names of the span fields of `tuple`.
    fn add_tuple_names(&mut self, d: &dyn Tuples, tuple: u32) {
        let t = d.tuple(tuple);
        self.models.add(d.str(t[field::MODEL]));
        self.services.add(d.str(t[field::SERVICE]));
        self.sources.add(d.str(t[field::SOURCE]));
        self.agents.add(d.str(t[field::AGENT]));
        self.users.add(d.str(t[field::USER]));
    }

    /// Adds the names (models, services and so on) of one digest facet.
    fn add_facet_names(&mut self, d: &Digest, x: &Facet) {
        let t = d.tuple(x.tuple);
        self.models.add(d.str(t[field::MODEL]));
        self.services.add(d.str(t[field::SERVICE]));
        self.sources.add(d.str(t[field::SOURCE]));
        self.agents.add(d.str(t[field::AGENT]));
        self.users.add(d.str(t[field::USER]));
    }
}

impl TraceSummary {
    /// The counts and sums of a digest's trace entry (that day's spans of the trace),
    /// without names (see [`Self::add_names`]), and whether one of its spans matches the
    /// filter's span fields.
    fn of_entry(e: &TraceEntry, matches: &[bool]) -> (Self, bool) {
        let mut s = Self {
            trace_id: e.trace_id,
            name_is_root: e.name_is_root,
            name_start: e.name_start,
            ..Self::default()
        };
        let mut m = false;
        for x in &e.facets {
            s.totals.add_facet_numbers(x);
            m |= matches.get(x.tuple as usize).copied().unwrap_or(false);
        }
        s.totals.start = e.start;
        s.totals.end = e.end;
        (s, m)
    }

    /// Adds the names of a digest's trace entry, for a summary from [`Self::of_entry`].
    fn add_names(&mut self, d: &Digest, e: &TraceEntry) {
        d.str(e.session).clone_into(&mut self.session);
        d.str(e.name).clone_into(&mut self.name);
        for x in &e.facets {
            self.totals.add_facet_names(d, x);
        }
    }

    /// Sorts before `cut` (start, trace id) in a list, newest first.
    fn before(&self, cut: Option<(u64, [u8; 16])>) -> bool {
        cut.is_none_or(|(t, id)| {
            self.totals.start > t || (self.totals.start == t && self.trace_id < id)
        })
    }
}

/// One day's traces while a list is built.
#[derive(Default)]
struct DayTraces {
    /// Complete traces that pass the filter (at most twice what the page needs).
    cands: Vec<TraceSummary>,
    /// Once `cands` was cut to the page: the last one kept (start, trace id). Traces
    /// sorting after it cannot make the page.
    cut: Option<(u64, [u8; 16])>,
    /// Every trace id in the day's digest.
    digest_ids: Vec<[u8; 16]>,
    /// Traces another day's files may hold (fuse filters): checked at the end, with
    /// their summary when they would be listed on this day's spans alone.
    suspects: Vec<([u8; 16], Option<TraceSummary>)>,
    /// Traces of the rows not in the digest: counts only, names come later for those
    /// that make the page.
    live: HashMap<[u8; 16], LiveTrace>,
}

/// The counts and sums of a trace's rows not in a digest, and whether one matched: the
/// numbers of [`Totals`] without its names (a quarter of its size).
#[derive(Default)]
struct LiveTrace {
    start: u64,
    end: u64,
    spans: u64,
    llm_calls: u64,
    cost_calls: u64,
    unpriced: u64,
    legacy_usage: u64,
    errors: u64,
    tokens: [u64; 5],
    cost: f64,
    matched: bool,
}

impl LiveTrace {
    fn add(&mut self, r: &SpanRecord, matched: bool) {
        let mut t = self.totals();
        t.add_numbers(r);
        *self = Self {
            start: t.start,
            end: t.end,
            spans: t.spans,
            llm_calls: t.llm_calls,
            cost_calls: t.cost_calls,
            unpriced: t.unpriced,
            legacy_usage: t.legacy_usage,
            errors: t.errors,
            tokens: t.tokens,
            cost: t.cost,
            matched: self.matched || matched,
        };
    }

    fn totals(&self) -> Totals {
        Totals {
            start: self.start,
            end: self.end,
            spans: self.spans,
            llm_calls: self.llm_calls,
            cost_calls: self.cost_calls,
            unpriced: self.unpriced,
            legacy_usage: self.legacy_usage,
            errors: self.errors,
            tokens: self.tokens,
            cost: self.cost,
            ..Totals::default()
        }
    }

    /// A summary with the counts only (no names).
    fn summary(&self, id: [u8; 16]) -> TraceSummary {
        TraceSummary {
            trace_id: id,
            totals: self.totals(),
            ..TraceSummary::default()
        }
    }
}

thread_local! {
    static DAY_LISTS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// How many times this thread has listed the traces of a day for a list of traces (a
/// large part of a search page's time on a big day); for tests of what a page reads.
#[doc(hidden)]
#[must_use]
pub fn day_lists_on_this_thread() -> u64 {
    DAY_LISTS.with(std::cell::Cell::get)
}

/// The traces of one day for a list: those whose earliest span is on the day and that
/// pass, at most about `want` of them unless `use_cut` is off. `None` when a cut had to
/// be undone (read again without). Traces known from rows not in a digest come with
/// counts only; [`name_traces`] fills in the names of those that make the page.
#[allow(
    clippy::too_many_lines,
    clippy::too_many_arguments,
    reason = "gather, settle the traces on other days, complete, name"
)]
fn day_traces(
    engine: &Engine,
    project: i64,
    day: u32,
    f: &Filter,
    passes: &dyn Fn(&TraceSummary) -> bool,
    want: usize,
    use_cut: bool,
    earlier: &mut HashMap<u32, Vec<[u8; 16]>>,
    text_hits: Option<&HashSet<[u8; 16]>>,
) -> Result<Option<DayList>, QueryError> {
    DAY_LISTS.with(|n| n.set(n.get() + 1));
    let keep = |st: &mut DayTraces, s: TraceSummary| {
        if !s.before(st.cut) {
            return;
        }
        st.cands.push(s);
        if use_cut && st.cands.len() > want.saturating_mul(2).max(256) {
            st.cands.sort_by(trace_order);
            st.cands.truncate(want);
            st.cut = st.cands.last().map(|c| (c.totals.start, c.trace_id));
        }
    };
    let others = engine.other_days(project, day);
    let st: RefCell<DayTraces> = RefCell::default();
    let mut digest_read = false;
    let only = if text_hits.is_some() {
        None
    } else {
        only_traces(engine, project, day, f, earlier)?
    };
    engine.read_day(
        project,
        day,
        &|_| true,
        &mut |d| {
            digest_read = true;
            let matches = tuple_matches(f, d);
            let mut st = st.borrow_mut();
            let mut walk = |e: &TraceEntry| -> qulight_store::Result<()> {
                check()?;
                st.digest_ids.push(e.trace_id);
                // Names only for traces that may be listed.
                let (mut s, m) = TraceSummary::of_entry(e, &matches);
                let listed = m && passes(&s) && s.before(st.cut);
                if listed {
                    s.add_names(d, e);
                }
                if others.may_have(&e.trace_id) {
                    st.suspects.push((e.trace_id, listed.then_some(s)));
                } else if listed {
                    keep(&mut st, s);
                }
                Ok(())
            };
            if let Some(ids) = text_hits {
                let mut ids: Vec<_> = ids.iter().copied().collect();
                ids.sort_unstable();
                let ords: Vec<_> = d.ordinals(&ids)?.into_iter().flatten().collect();
                return d.for_each_trace_at(&ords, &mut walk);
            }
            match &only {
                Some((ords, _)) => d.for_each_trace_at(ords, &mut walk),
                None => d.for_each_trace(&mut walk),
            }
        },
        &mut |s| {
            check()?;
            let r = &s.rec;
            let meta = if f.needs_meta() {
                Meta::of(r)
            } else {
                Meta::default()
            };
            let m = f.span_matches(r, &meta);
            st.borrow_mut()
                .live
                .entry(r.trace_id)
                .or_default()
                .add(r, m);
            Ok(())
        },
    )?;
    let mut st = st.into_inner();
    if let Some((_, extra)) = only {
        // Traces not walked that other days hold: they may match there.
        st.suspects.extend(extra.into_iter().map(|id| (id, None)));
    }
    st.digest_ids.sort_unstable();
    // Traces to read whole: on other days too, or both sealed and late on this one.
    let mut whole: Vec<[u8; 16]> = Vec::new();
    // Traces of the rows kept with counts only.
    let mut unnamed: HashSet<[u8; 16]> = HashSet::new();
    for (id, lt) in std::mem::take(&mut st.live) {
        if st.digest_ids.binary_search(&id).is_ok() {
            let n = st.cands.len();
            st.cands.retain(|c| c.trace_id != id);
            if st.cands.len() != n && st.cut.is_some() {
                return Ok(None);
            }
            st.suspects.retain(|x| x.0 != id);
            whole.push(id);
        } else {
            let s = lt.summary(id);
            let listed = lt.matched && passes(&s);
            if listed {
                unnamed.insert(id);
            }
            if others.may_have(&id) {
                st.suspects.push((id, listed.then_some(s)));
            } else if listed {
                keep(&mut st, s);
            }
        }
    }
    let ids: Vec<[u8; 16]> = st.suspects.iter().map(|x| x.0).collect();
    let on_others = others.confirm(&ids)?;
    for (id, s) in std::mem::take(&mut st.suspects) {
        if on_others.contains(&id) {
            whole.push(id);
        } else if let Some(s) = s {
            keep(&mut st, s);
        }
    }
    whole.sort_unstable();
    whole.dedup();
    for id in whole {
        let mut w = TraceSummary::default();
        let mut m = false;
        engine.trace_rows(project, &id, &mut |s| {
            check()?;
            let r = &s.rec;
            let meta = Meta::of(r);
            w.add(r, &meta);
            m |= f.span_matches(r, &meta);
            Ok(())
        })?;
        // Listed under its earliest day.
        let first = w.totals.start / NS_PER_DAY;
        if first == u64::from(day) {
            if m && passes(&w) {
                unnamed.remove(&id);
                keep(&mut st, w);
            }
        } else if let Ok(first) = u32::try_from(first) {
            // Its earliest day is read later: there it is a trace to check even when that
            // day's own spans do not match.
            earlier.entry(first).or_default().push(id);
        }
    }
    unnamed.retain(|id| st.cands.iter().any(|c| c.trace_id == *id));
    Ok(Some(DayList {
        cands: st.cands,
        unnamed,
        digest_read,
    }))
}

/// The trace ordinals a list walks in a day's digest, and the trace ids it adds unwalked.
type WalkPlan = (Vec<u32>, Vec<[u8; 16]>);

/// For a sealed day that its totals answer for (see [`Engine::day_totals`]), the traces
/// a list needs to walk in its digest: those with a span that matches the filter's span
/// fields (and, with `status=error`, an error span), when they are under half the day's
/// traces; and the traces not walked that other days hold (the day's multi-day traces,
/// and those newer days found to start here). `None`: walk every trace.
fn only_traces(
    engine: &Engine,
    project: i64,
    day: u32,
    f: &Filter,
    earlier: &HashMap<u32, Vec<[u8; 16]>>,
) -> qulight_store::Result<Option<WalkPlan>> {
    let Some(t) = engine.day_totals(project, day)? else {
        return Ok(None);
    };
    let matches = tuple_matches(f, &t);
    let mut ords: Vec<u32> = Vec::new();
    let mut errors: Vec<u32> = Vec::new();
    let need_error = f.status == Some(StatusFilter::Error);
    for x in t.rows() {
        if matches.get(x.tuple as usize).copied().unwrap_or(false) {
            t.ordinals(&x, &mut |o| ords.push(o));
        }
        if need_error && x.error {
            t.ordinals(&x, &mut |o| errors.push(o));
        }
    }
    ords.sort_unstable();
    ords.dedup();
    if need_error {
        errors.sort_unstable();
        errors.dedup();
        ords.retain(|o| errors.binary_search(o).is_ok());
    }
    if ords.len() as u64 * 2 > t.traces {
        return Ok(None);
    }
    let mut extra: Vec<[u8; 16]> = t.multi().iter().map(|x| x.1).collect();
    extra.extend(earlier.get(&day).into_iter().flatten().copied());
    extra.sort_unstable();
    extra.dedup();
    Ok(Some((ords, extra)))
}

/// A day's candidates from [`day_traces`].
struct DayList {
    cands: Vec<TraceSummary>,
    /// Candidates with counts only (from rows not in a digest).
    unnamed: HashSet<[u8; 16]>,
    /// Whether the day's digest was read (so its rows are not read again for names).
    digest_read: bool,
}

/// Fills in the names of the candidates in `rows` that came with counts only, reading
/// the rows of just those traces.
fn name_traces(
    engine: &Engine,
    project: i64,
    day: u32,
    list: &DayList,
    rows: &mut [TraceSummary],
) -> Result<(), QueryError> {
    let ids: HashSet<[u8; 16]> = rows
        .iter()
        .map(|c| c.trace_id)
        .filter(|id| list.unnamed.contains(id))
        .collect();
    if ids.is_empty() {
        return Ok(());
    }
    let mut named: HashMap<[u8; 16], TraceSummary> = HashMap::new();
    engine.read_day_traces(project, day, &ids, list.digest_read, &mut |s| {
        check()?;
        let r = &s.rec;
        named.entry(r.trace_id).or_default().add(r, &Meta::of(r));
        Ok(())
    })?;
    for c in rows {
        if let Some(n) = named.remove(&c.trace_id) {
            *c = n;
        }
    }
    Ok(())
}

fn trace_order(a: &TraceSummary, b: &TraceSummary) -> std::cmp::Ordering {
    b.totals
        .start
        .cmp(&a.totals.start)
        .then_with(|| a.trace_id.cmp(&b.trace_id))
}

/// Candidates of a day searched first, when it may fill the page: the newest ones, so a
/// text found in many traces does not read the whole day.
const SEARCH_FIRST: usize = 64;

/// How many candidates of a day were searched, the hits among them, and where the
/// search of the rest stopped.
type DayHits = (usize, HashSet<[u8; 16]>, Option<ScanState>);

/// Searches the content of `cands` (in list order) on `day` for the text of `f`, the newest
/// [`SEARCH_FIRST`] first, then the rest unless those filled `need` or `out_of_time`
/// says so. Returns how many candidates (from the front) were searched, the hits, and,
/// when the search of the rest ran out of time, where it stopped (with at most `keep`
/// of its newest hits).
#[allow(clippy::too_many_arguments, reason = "a search with its time limit")]
fn search_newest_first(
    engine: &Engine,
    project: i64,
    day: u32,
    cands: &[TraceSummary],
    f: &Filter,
    need: usize,
    keep: usize,
    out_of_time: &dyn Fn() -> bool,
) -> Result<DayHits, QueryError> {
    let (Some(needle), Some(key)) = (f.needle(), f.scan_key()) else {
        return Ok((
            cands.len(),
            cands.iter().map(|s| s.trace_id).collect(),
            None,
        ));
    };
    let hit = |b: &[u8]| f.item_matches(b);
    let end = cands.len().min(SEARCH_FIRST);
    let want: HashSet<[u8; 16]> = cands[..end].iter().map(|s| s.trace_id).collect();
    let mut found = engine.search_day(project, day, &want, needle, &hit)?.hits;
    if end == cands.len() || found.len() >= need || out_of_time() {
        return Ok((end, found, None));
    }
    let want: HashSet<[u8; 16]> = cands[end..]
        .iter()
        .map(|s| s.trace_id)
        .filter(|t| !found.contains(t))
        .collect();
    let r = engine.search_day_from(project, day, Some(&want), needle, &hit, None, out_of_time)?;
    found.extend(r.hits);
    let stopped = r.stopped.map(|pos| (pos, key));
    Ok(settle(cands, end, found, stopped, false, keep))
}

/// The end of a search of the rest of a day (`cands[read..]`) with its hits in `found`:
/// all of `cands` read when it got to the end; else how far the newest pass read, its
/// hits, and the place it stopped (with the key of the text searched) with the newest
/// `keep` hits of the rest (`cut` when older ones were left out, here or on an earlier
/// page).
fn settle(
    cands: &[TraceSummary],
    read: usize,
    mut found: HashSet<[u8; 16]>,
    stopped: Option<(qulight_store::engine::DayScanPos, [u8; 8])>,
    mut cut: bool,
    keep: usize,
) -> DayHits {
    let Some((pos, text)) = stopped else {
        return (cands.len(), found, None);
    };
    let mut hits: Vec<&TraceSummary> = cands[read..]
        .iter()
        .filter(|s| found.contains(&s.trace_id))
        .collect();
    hits.sort_by(|a, b| trace_order(a, b));
    if hits.len() > keep {
        hits.truncate(keep);
        cut = true;
    }
    let state = ScanState {
        pos,
        hits: hits.iter().map(|s| s.trace_id).collect(),
        cut,
        text,
    };
    found.retain(|t| cands[..read].iter().any(|s| s.trace_id == *t));
    (read, found, Some(state))
}

/// Where a text search that went on inside a day got to on this page.
enum Resumed {
    /// Out of time, with no more hits than a cursor carries.
    Carry(ScanState),
    /// The day is done without hits.
    Empty,
    /// Hits to check against the day's candidates: the day is done (no place), or there
    /// are more than a cursor carries.
    Hits(HashSet<[u8; 16]>, Option<ScanState>),
}

/// A text search that stopped inside the rest of `day` on an earlier page (`r`), going
/// on there. Every trace of the day is searched, so the day's list of candidates (a
/// large part of the time of a page on a big day) is not needed to go on: the hits are
/// checked against it only when the day is done with some, or when there are more than
/// `keep` to carry.
fn resume_day(
    engine: &Engine,
    project: i64,
    day: u32,
    f: &Filter,
    r: &ScanState,
    keep: usize,
    out_of_time: &dyn Fn() -> bool,
) -> Result<Resumed, QueryError> {
    let Some(needle) = f.needle() else {
        return Ok(Resumed::Empty);
    };
    let hit = |b: &[u8]| f.item_matches(b);
    let mut found: HashSet<[u8; 16]> = r.hits.iter().copied().collect();
    // Traces left out of the hits carried may be needed now (a larger page): the rest
    // of the day is read again from its start.
    let again = r.cut && keep > r.hits.len();
    let from = (!again).then_some(&r.pos);
    let s = engine.search_day_from(project, day, None, needle, &hit, from, out_of_time)?;
    found.extend(s.hits);
    let stopped = s.stopped.map(|pos| {
        let mut hits: Vec<[u8; 16]> = found.iter().copied().collect();
        hits.sort_unstable();
        ScanState {
            pos,
            hits,
            cut: r.cut && !again,
            text: r.text,
        }
    });
    Ok(match stopped {
        Some(scan) if scan.hits.len() <= keep => Resumed::Carry(scan),
        None if found.is_empty() => Resumed::Empty,
        scan => Resumed::Hits(found, scan),
    })
}

/// Where a page of a text search stops after `day` (searched up to `cands[..read]`, and
/// `scan` when out of time in the rest of it), if it does.
fn stop_place(
    cands: &[TraceSummary],
    read: usize,
    after: Option<&Cursor>,
    day: u32,
    scan: Option<ScanState>,
    more_days: bool,
    out_of_time: &dyn Fn() -> bool,
) -> Option<Cursor> {
    if let Some(scan) = scan {
        // Out of time in the rest of the day: the next page goes on in its files.
        let (time, id) = match (cands[..read].last(), after) {
            (Some(s), _) => (s.totals.start, to_hex(&s.trace_id)),
            (None, Some(c)) => (c.time, c.id.clone()),
            (None, None) => ((u64::from(day) + 1) * NS_PER_DAY - 1, String::new()),
        };
        Some(Cursor {
            time,
            id,
            scan: Some(scan),
        })
    } else if read < cands.len() {
        // Out of time inside the day: the next page goes on after the last candidate
        // read.
        cands[..read]
            .last()
            .map(|s| Cursor::at(s.totals.start, to_hex(&s.trace_id)))
    } else if out_of_time() && more_days {
        Some(day_start(day))
    } else {
        None
    }
}

/// A cursor at the start of `day` (in list order, before all its traces).
fn day_start(day: u32) -> Cursor {
    Cursor::at(
        (u64::from(day) * NS_PER_DAY).saturating_sub(1),
        String::new(),
    )
}

/// Lists traces whose earliest span is in the range and that match the filter, newest
/// first. Each trace is listed under the UTC day of its earliest span; a trace that has
/// spans on other days too is completed with a lookup, so its totals are whole. Sealed
/// days are read from their digests, the rest from the span rows.
///
/// Memory: per day, 16 bytes per trace of its digest, the traces of its rows not sealed
/// yet, and twice the page's worth of candidates (all candidates with a text search).
///
/// # Errors
///
/// On storage errors.
pub fn list_traces(
    engine: &Engine,
    project: i64,
    f: &Filter,
    after: Option<&Cursor>,
    limit: usize,
) -> Result<Page<TraceSummary>, QueryError> {
    list_traces_until(engine, project, f, after, limit, None)
}

/// [`list_traces`] that, with a text search, stops once past `deadline` and returns a
/// partial page (see [`Page::partial`]): after the newest candidates of a day, or after a
/// whole day. Its cursor is the last candidate read (or the start of that day), so the
/// next page reads on from there.
///
/// Text search checks each day's newest candidates first. For sealed days it
/// reads only the row groups and content blocks that the day's text index
/// identifies as possible matches.
///
/// # Errors
///
/// On storage errors.
pub fn list_traces_until(
    engine: &Engine,
    project: i64,
    f: &Filter,
    after: Option<&Cursor>,
    limit: usize,
    deadline: Option<std::time::Instant>,
) -> Result<Page<TraceSummary>, QueryError> {
    let out_of_time = || deadline.is_some_and(|d| std::time::Instant::now() >= d);
    list_traces_while(engine, project, f, after, limit, &out_of_time)
}

// Only read cross-day content for possible starts on the day the page reached.
// Each sealed pair is recorded by the later seal. Collect that metadata once
// in descending date order, including later days outside the start range.
#[derive(Default)]
struct CrossDays {
    pending: Vec<u32>,
    candidates: HashMap<u32, HashSet<[u8; 16]>>,
    newest: u32,
    verify: HashSet<[u8; 16]>,
}

impl CrossDays {
    fn new(engine: &Engine, project: i64, f: &Filter) -> Self {
        if f.text.is_none() {
            return Self::default();
        }
        let mut pending = engine.days(project);
        pending.sort_unstable();
        let newest = pending.last().copied().unwrap_or_default();
        Self {
            pending,
            newest,
            ..Self::default()
        }
    }

    fn keys(
        &mut self,
        engine: &Engine,
        project: i64,
        day: u32,
    ) -> Result<HashSet<[u8; 16]>, QueryError> {
        if day >= self.newest {
            return Ok(HashSet::new());
        }
        let start = self.pending.partition_point(|&d| d < day);
        let candidates = if engine.row_days(project, &self.pending[start..]).len() > 1 {
            engine.spanning_keys(project, day, true)?
        } else {
            for later in self.pending.drain(start..) {
                for id in engine.spanning_keys(project, later, false)? {
                    let dates = engine.trace_days(project, &id)?;
                    for &d in &dates {
                        if d <= day && dates.iter().any(|&x| x > d) {
                            self.candidates.entry(d).or_default().insert(id);
                        }
                    }
                }
            }
            self.candidates.remove(&day).unwrap_or_default()
        };
        self.verify.extend(&candidates);
        Ok(candidates)
    }
}

fn add_cross_hits(
    extra: &HashSet<[u8; 16]>,
    day: u32,
    earlier: &mut HashMap<u32, Vec<[u8; 16]>>,
    sparse: &mut Option<HashSet<[u8; 16]>>,
) {
    if !extra.is_empty() {
        earlier.entry(day).or_default().extend(extra);
        if let Some(ids) = sparse {
            ids.extend(extra);
        }
    }
}

/// [`list_traces_until`] with the time limit as a function: `out_of_time` says when a
/// text search stops (asked after the newest candidates of a day, after each row group
/// read in the rest of a day, and after each day).
///
/// # Errors
///
/// On storage errors.
pub fn list_traces_while(
    engine: &Engine,
    project: i64,
    f: &Filter,
    after: Option<&Cursor>,
    limit: usize,
    out_of_time: &dyn Fn() -> bool,
) -> Result<Page<TraceSummary>, QueryError> {
    let mut rows: Vec<TraceSummary> = Vec::new();
    // Traces whose earliest day is older than the day that found them, by that day.
    let mut earlier: HashMap<u32, Vec<[u8; 16]>> = HashMap::new();
    let cursor_day = after.map(|c| u32::try_from(c.time / NS_PER_DAY).unwrap_or(u32::MAX));
    // A text search that stopped inside the rest of the cursor's day goes on there, if
    // it is the same text: with another, the page goes on from the cursor's time and id
    // without the state (its hits are of the other text).
    let resume = after
        .and_then(|c| c.scan.as_ref())
        .filter(|r| f.scan_key() == Some(r.text));
    let passes = |s: &TraceSummary| f.lists(s, after);
    let days = f.list_days(engine, project)?;
    let mut cross = CrossDays::new(engine, project, f);
    // Where a partial page stopped: everything before it in list order was read.
    let mut stopped: Option<Cursor> = None;
    for (i, &day) in days.iter().enumerate() {
        if cursor_day.is_some_and(|c| day > c) {
            continue;
        }
        check()?;
        // Going on inside the cursor's day: the search comes first, and the day's
        // candidates are listed only when its hits need them.
        let here = after.filter(|_| cursor_day == Some(day));
        let mut resumed = None;
        let mut sparse = None;
        if let (Some(c), Some(r)) = (here, resume) {
            match resume_day(engine, project, day, f, r, limit + 1, out_of_time)? {
                Resumed::Carry(scan) => {
                    stopped = Some(Cursor {
                        scan: Some(scan),
                        ..c.clone()
                    });
                    break;
                }
                Resumed::Empty => sparse = Some(HashSet::new()),
                Resumed::Hits(found, scan) => resumed = Some((found, scan)),
            }
        } else if here.is_none_or(|c| c.id.is_empty())
            || f.text.as_ref().is_some_and(|t| t.len() <= 4)
        {
            sparse = f.sparse_hits(engine, project, day, out_of_time)?;
        }
        let extra = cross.keys(engine, project, day)?;
        add_cross_hits(&extra, day, &mut earlier, &mut sparse);
        if sparse.as_ref().is_some_and(HashSet::is_empty) {
            if out_of_time() && i + 1 < days.len() {
                stopped = Some(day_start(day));
                break;
            }
            continue;
        }
        // A text search drops candidates after this, so it keeps them all.
        let want = f
            .text
            .as_ref()
            .map_or(limit + 1 - rows.len(), |_| usize::MAX);
        // A cut is undone only when late rows join a trace already kept (rare): then
        // the day is read again without one.
        let mut candidates = |cut| {
            day_traces(
                engine,
                project,
                day,
                f,
                &passes,
                want,
                cut,
                &mut earlier,
                sparse.as_ref(),
            )
        };
        let Some(mut list) = (match candidates(true)? {
            Some(c) => Some(c),
            None => candidates(false)?,
        }) else {
            continue;
        };
        let mut cands = std::mem::take(&mut list.cands);
        cands.sort_by(trace_order);
        if f.text.is_some() {
            let (read, found, scan) = match resumed.or_else(|| sparse.map(|ids| (ids, None))) {
                Some((found, scan)) => {
                    let (pos, cut) = scan.map_or((None, false), |s| (Some((s.pos, s.text)), s.cut));
                    settle(&cands, 0, found, pos, cut, limit + 1)
                }
                None => search_newest_first(
                    engine,
                    project,
                    day,
                    &cands,
                    f,
                    limit + 1 - rows.len(),
                    limit + 1,
                    out_of_time,
                )?,
            };
            let more_days = i + 1 < days.len();
            stopped = stop_place(&cands, read, after, day, scan, more_days, out_of_time);
            cands.truncate(read);
            cands.retain(|s| found.contains(&s.trace_id) || extra.contains(&s.trace_id));
        }
        cands.truncate(limit + 1 - rows.len());
        name_traces(engine, project, day, &list, &mut cands)?;
        rows.extend(cands);
        // Out of time: the page goes on from where the search stopped.
        if rows.len() > limit || stopped.is_some() {
            break;
        }
    }
    let (next, partial) = trace_cursor(&mut rows, limit, stopped);
    refine_traces(engine, project, f, rows, next, partial, &cross.verify)
}

fn trace_cursor(
    rows: &mut Vec<TraceSummary>,
    limit: usize,
    stopped: Option<Cursor>,
) -> (Option<Cursor>, bool) {
    let mut partial = false;
    let next = if rows.len() > limit {
        rows.truncate(limit);
        rows.last()
            .map(|s| Cursor::at(s.totals.start, to_hex(&s.trace_id)))
    } else if let Some(c) = stopped {
        // Everything before `c` in list order was read: the next page takes what comes
        // after it (at a day's start, an empty id sorts before every trace id).
        partial = true;
        Some(c)
    } else {
        None
    };
    (next, partial)
}

/// Keeps the traces of a page that meet [`Filter::terms`]. Reads the content of the page's
/// traces only, one day at a time, and the day's text index rules out blocks without a
/// text. The next page goes on after the last trace read, so a page that lost traces and
/// has a next page is marked partial: clients ask on.
fn refine_traces(
    engine: &Engine,
    project: i64,
    f: &Filter,
    mut rows: Vec<TraceSummary>,
    next: Option<Cursor>,
    mut partial: bool,
    verify: &HashSet<[u8; 16]>,
) -> Result<Page<TraceSummary>, QueryError> {
    use qulight_store::engine::Needle;
    let t = &f.terms;
    if (t.is_empty() && verify.is_empty()) || rows.is_empty() {
        return Ok(Page {
            rows,
            next,
            partial,
        });
    }
    let mut by_day: std::collections::BTreeMap<u32, HashSet<[u8; 16]>> =
        std::collections::BTreeMap::new();
    for s in &rows {
        let day = u32::try_from(s.totals.start / NS_PER_DAY).unwrap_or(u32::MAX);
        by_day.entry(day).or_default().insert(s.trace_id);
    }
    let mut keep: HashSet<[u8; 16]> = HashSet::new();
    for (day, mut want) in by_day {
        check()?;
        let others = engine.other_days(project, day);
        let maybe: Vec<_> = want
            .iter()
            .filter(|id| others.may_have(id))
            .copied()
            .collect();
        let mut whole = others.confirm(&maybe)?;
        whole.extend(want.intersection(verify).copied());
        for id in whole {
            want.remove(&id);
            let mut seen = t.start();
            let mut text_match = !verify.contains(&id);
            engine.trace_shared(project, &id, &mut |sp| {
                check()?;
                t.add(&mut seen, &sp.items);
                if !text_match {
                    text_match = f.content_matches(&sp.items);
                }
                Ok(())
            })?;
            if text_match && t.met(&seen) {
                keep.insert(id);
            }
        }
        for n in &t.all {
            if !want.is_empty() {
                want = engine
                    .search_day(project, day, &want, Needle::Text(n), &|b| contains_ci(b, n))?
                    .hits;
            }
        }
        for n in &t.not {
            if !want.is_empty() {
                let hits = engine
                    .search_day(project, day, &want, Needle::Text(n), &|b| contains_ci(b, n))?
                    .hits;
                want.retain(|x| !hits.contains(x));
            }
        }
        for re in &t.regex {
            if !want.is_empty() {
                want = engine
                    .search_day(project, day, &want, Needle::Text(b""), &|b| {
                        regex_hit(re, b)
                    })?
                    .hits;
            }
        }
        keep.extend(want);
    }
    let before = rows.len();
    rows.retain(|s| keep.contains(&s.trace_id));
    partial |= rows.len() < before && next.is_some();
    Ok(Page {
        rows,
        next,
        partial,
    })
}

/// A session that may have spans on more than one day of the range, while a list is
/// built.
struct SessionAcc {
    summary: SessionSummary,
    matched: bool,
    /// Older days of the range that may hold it (fuse filters) and are not read yet.
    days: Vec<u32>,
}

/// Lists sessions with spans in the range that match the filter, ordered by their
/// earliest span in the range, newest first. Totals cover the range.
///
/// Days are read newest first, one at a time (digests for sealed days). A session on one
/// day is complete when that day is read; a session that may be on other days of the
/// range (their fuse filters say so) waits until those are read. Once the page is full
/// with sessions newer than the day just read, older days cannot change it and reading
/// stops. A sealed day with many sessions is read in pieces of hours, newest first, by the
/// hour a session starts in (each piece's sessions whole), and reading stops the same way
/// after a piece. Memory: one piece's sessions (one day's for a day not sealed), the
/// sessions spread over several days, and the page.
///
/// # Errors
///
/// On storage errors.
#[allow(
    clippy::too_many_lines,
    reason = "one pass over the days: gather, settle, page"
)]
pub fn list_sessions(
    engine: &Engine,
    project: i64,
    f: &Filter,
    after: Option<&Cursor>,
    limit: usize,
) -> Result<Page<SessionSummary>, QueryError> {
    let days = f.list_days(engine, project)?;
    let in_range: HashSet<u32> = days.iter().copied().collect();
    // With a text search the page cannot be cut early: candidates are searched in page
    // order until it is full.
    let keep_all = f.text.is_some() || !f.terms.is_empty();
    let want = if keep_all { usize::MAX } else { limit + 1 };
    let mut page: Vec<SessionSummary> = Vec::new();
    let mut spread: HashMap<String, SessionAcc> = HashMap::new();
    let order = |a: &SessionSummary, b: &SessionSummary| {
        b.totals
            .start
            .cmp(&a.totals.start)
            .then_with(|| a.session.cmp(&b.session))
    };
    let settle = |s: SessionSummary, matched: bool, page: &mut Vec<SessionSummary>| {
        if !matched
            || !f.totals_pass(&s.totals)
            || after.is_some_and(|c| !c.before(s.totals.start, &s.session))
        {
            return;
        }
        page.push(s);
        if page.len() > want.saturating_mul(2).max(64) {
            page.sort_by(order);
            page.truncate(want);
        }
    };
    let mut sessions_seen = 0usize;
    'days: for (i, &day) in days.iter().enumerate() {
        let mut totals = whole_totals(engine, project, day, f)?;
        // Traces already seen on other days are counted by id.
        let mut ids = match &totals {
            Some(t) => {
                let mut seen_ids = spread
                    .values()
                    .flat_map(|a| a.summary.traces.iter().copied());
                by_id(engine, project, day, t, &mut seen_ids)?
            }
            None => HashMap::new(),
        };
        let mut matches = totals
            .as_ref()
            .map_or_else(Vec::new, |t| tuple_matches(f, t));
        // The whole day at once while it has no more sessions than a piece; past that, in
        // pieces.
        let piece = PIECE_SESSIONS.load(Ordering::Relaxed);
        let mut whole = None;
        let (first, pieces) = match &totals {
            Some(t) => match sessions_of_totals(t, f, &matches, &ids, &|_| true, piece)? {
                Some(all) => {
                    whole = Some(all);
                    (Vec::new(), vec![(0, 23)])
                }
                None => session_pieces(t, f, day, piece)?,
            },
            None => (Vec::new(), vec![(0, 23)]),
        };
        let mut others = None;
        let day_start = u64::from(day) * NS_PER_DAY;
        for (k, &(lo, hi)) in pieces.iter().enumerate() {
            let last = k + 1 == pieces.len();
            let today: RefCell<HashMap<String, (SessionSummary, bool)>> = RefCell::default();
            let mut cut: Vec<[u8; 16]> = Vec::new();
            let in_time =
                |r: &SpanRecord| !r.session.is_empty() && r.start >= f.from && r.start < f.to;
            if let Some(t) = &totals {
                *today.borrow_mut() = if let Some(all) = whole.take() {
                    all
                } else {
                    let keep = |sid: u32| piece_has(&first, sid, lo, hi);
                    sessions_of_totals(t, f, &matches, &ids, &keep, usize::MAX)?.unwrap_or_default()
                };
            } else {
                engine.read_day(
                    project,
                    day,
                    &in_time,
                    &mut |d| {
                        let matches = tuple_matches(f, d);
                        let mut today = today.borrow_mut();
                        d.for_each_trace(&mut |e| {
                            check()?;
                            if e.facets.iter().any(|x| facet_cut(x, f.from, f.to)) {
                                cut.push(e.trace_id);
                                return Ok(());
                            }
                            for x in &e.facets {
                                let t = d.tuple(x.tuple);
                                if t[field::SESSION] == 0 || !facet_inside(x, f.from, f.to) {
                                    continue;
                                }
                                let id = d.str(t[field::SESSION]);
                                let s = match today.get_mut(id) {
                                    Some(s) => s,
                                    None => today.entry(id.to_owned()).or_default(),
                                };
                                if s.0.session.is_empty() {
                                    id.clone_into(&mut s.0.session);
                                }
                                s.0.traces.insert(e.trace_id);
                                s.0.totals.add_facet(d, x);
                                s.1 |= matches.get(x.tuple as usize).copied().unwrap_or(false);
                            }
                            Ok(())
                        })
                    },
                    &mut |s| {
                        check()?;
                        let r = &s.rec;
                        let meta = Meta::of(r);
                        let mut today = today.borrow_mut();
                        let e = today.entry(r.session.clone()).or_default();
                        e.0.add(r, &meta);
                        e.1 |= f.span_matches(r, &meta);
                        Ok(())
                    },
                )?;
            }
            // The day's totals (several MB at 10M spans a month) are not needed past the last
            // piece: gone before older days' digests are opened below.
            if last {
                totals = None;
                ids = HashMap::new();
                matches = Vec::new();
            }
            let mut today = today.into_inner();
            // Traces whose spans the range cuts within one digest facet: their rows.
            for id in cut {
                engine.trace_rows(project, &id, &mut |s| {
                    check()?;
                    let r = &s.rec;
                    if r.start / NS_PER_DAY == u64::from(day) && in_time(r) {
                        let meta = Meta::of(r);
                        let e = today.entry(r.session.clone()).or_default();
                        e.0.add(r, &meta);
                        e.1 |= f.span_matches(r, &meta);
                    }
                    Ok(())
                })?;
            }
            sessions_seen += today.len();
            if keep_all && sessions_seen > MAX_SESSIONS {
                return Err(QueryError::TooLarge(format!(
                    "more than {MAX_SESSIONS} sessions in the range: narrow it with from and to"
                )));
            }
            // Older days of the range that hold each new session, checked exactly (a filter's
            // false positive would keep the session in memory until that day is read).
            let mut fresh: Vec<(String, (SessionSummary, bool))> = Vec::new();
            for (id, (s, m)) in today {
                if let Some(acc) = spread.get_mut(&id) {
                    acc.summary.add_part(&s);
                    acc.matched |= m;
                } else {
                    fresh.push((id, (s, m)));
                }
            }
            let earlier_day = |d: u32| d < day && in_range.contains(&d);
            let others = others.get_or_insert_with(|| engine.other_days(project, day));
            let names: Vec<&str> = fresh
                .iter()
                .map(|x| x.0.as_str())
                .filter(|id| others.may_have_session(id))
                .collect();
            let found = others.session_days(&names, &earlier_day)?;
            let mut on_older: HashMap<String, Vec<u32>> = names
                .iter()
                .zip(found)
                .filter(|x| !x.1.is_empty())
                .map(|(n, d)| ((*n).to_owned(), d))
                .collect();
            drop(names);
            check()?;
            for (id, (s, m)) in fresh {
                let before = on_older.remove(&id).unwrap_or_default();
                if before.is_empty() {
                    settle(s, m, &mut page);
                } else {
                    spread.insert(
                        id,
                        SessionAcc {
                            summary: s,
                            matched: m,
                            days: before,
                        },
                    );
                }
            }
            if last {
                // This day is read: sessions that waited for it (whether or not it held them)
                // and wait for nothing else are complete.
                let done: Vec<String> = spread
                    .iter_mut()
                    .filter_map(|(id, acc)| {
                        acc.days.retain(|d| *d != day);
                        acc.days.is_empty().then(|| id.clone())
                    })
                    .collect();
                for id in done {
                    if let Some(acc) = spread.remove(&id) {
                        settle(acc.summary, acc.matched, &mut page);
                    }
                }
            }
            // Sessions not read yet start before this piece (sessions still waiting for an
            // older day or for an older piece of this day, too, when they have spans there):
            // once the page is full with sessions from this piece or later, nothing older
            // gets in.
            page.sort_by(order);
            page.truncate(want);
            let piece_start = day_start + u64::from(lo) * NS_PER_HOUR;
            let full =
                page.len() >= want && page.last().is_some_and(|s| s.totals.start >= piece_start);
            if full && (!last || i + 1 < days.len()) {
                // Sessions still waiting: a lookup tells whether they have spans before this
                // piece in the range (then they sort below the page) or not (a fuse filter
                // false positive, or all their spans of this day in pieces read: they are
                // complete).
                for (id, acc) in std::mem::take(&mut spread) {
                    let mut earlier = false;
                    engine.session_rows(project, &id, &mut |sp| {
                        check()?;
                        let r = &sp.rec;
                        earlier |= r.start >= f.from && r.start < piece_start;
                        Ok(())
                    })?;
                    if !earlier {
                        settle(acc.summary, acc.matched, &mut page);
                    }
                }
                break 'days;
            }
        }
    }
    // Sessions that waited for days that held none of their spans in the range.
    for (_, acc) in spread {
        settle(acc.summary, acc.matched, &mut page);
    }
    page.sort_by(order);
    let mut cands = page;
    if keep_all {
        // Search the content of candidates in page order until the page is full.
        let mut kept = Vec::new();
        for s in cands {
            let mut hit = f.text.is_none();
            let mut seen = f.terms.start();
            engine.session_shared(project, &s.session, &mut |sp| {
                check()?;
                let r = &sp.rec;
                if r.start >= f.from && r.start < f.to {
                    if !hit && f.content_matches(&sp.items) {
                        hit = true;
                    }
                    f.terms.add(&mut seen, &sp.items);
                }
                Ok(())
            })?;
            if hit && f.terms.met(&seen) {
                kept.push(s);
                if kept.len() > limit {
                    break;
                }
            }
        }
        cands = kept;
    }
    let next = if cands.len() > limit {
        cands.truncate(limit);
        cands
            .last()
            .map(|s| Cursor::at(s.totals.start, s.session.clone()))
    } else {
        None
    };
    Ok(Page {
        rows: cands,
        next,
        partial: false,
    })
}

/// About the most sessions of a day [`list_sessions`] holds at once (an hour's sessions
/// are read together): a day with more is read in pieces of hours, newest first.
static PIECE_SESSIONS: AtomicUsize = AtomicUsize::new(4096);

/// Sets the number of sessions [`list_sessions`] reads a day in pieces of. For tests: the
/// answers are the same for any number.
#[doc(hidden)]
pub fn set_piece_sessions(n: usize) {
    PIECE_SESSIONS.store(n.max(1), Ordering::Relaxed);
}

const NS_PER_HOUR: u64 = NS_PER_DAY / 24;

/// A day's start hour by session (string index) and its pieces (see [`session_pieces`]).
type Pieces = (Vec<u8>, Vec<(u8, u8)>);

/// The pieces a day's sessions are read in from its totals, newest first: ranges of the
/// hour of the day (0 to 23) of a session's earliest span in the range, with that hour by
/// session (string index; empty when the day is one piece). So a piece's sessions start
/// before those of the pieces read before it.
fn session_pieces(
    t: &DayTotals,
    f: &Filter,
    day: u32,
    piece: usize,
) -> qulight_store::Result<Pieces> {
    const UNSEEN: u8 = u8::MAX;
    const NO_START: u8 = 24;
    let whole = (Vec::new(), vec![(0, 23)]);
    let day_hour = u64::from(day) * 24;
    let mut first: Vec<u8> = Vec::new();
    for (n, x) in t.rows().enumerate() {
        if n % 4096 == 0 {
            check()?;
        }
        let sid = t.tuple(x.tuple)[field::SESSION] as usize;
        if sid == 0 || x.min_start < f.from || x.max_start >= f.to {
            continue;
        }
        if first.len() <= sid {
            first.resize(sid + 1, UNSEEN);
        }
        // A row with no start does not move the session's start (see `add_row_numbers`).
        let h = if x.min_start > 0 {
            u8::try_from((x.min_start / NS_PER_HOUR).saturating_sub(day_hour).min(23)).unwrap_or(23)
        } else {
            NO_START
        };
        let c = &mut first[sid];
        if *c == UNSEEN || *c == NO_START || (h != NO_START && h < *c) {
            *c = h;
        }
    }
    let mut count = [0usize; 24];
    for c in &mut first {
        if *c == NO_START {
            // Start 0: sorts after all others, so read last.
            *c = 0;
        }
        if let Some(n) = count.get_mut(usize::from(*c)) {
            *n += 1;
        }
    }
    let mut pieces = Vec::new();
    let (mut hi, mut n) = (23u8, 0usize);
    for h in (0..24u8).rev() {
        n += count[usize::from(h)];
        if h == 0 {
            pieces.push((0, hi));
        } else if n >= piece {
            pieces.push((h, hi));
            (hi, n) = (h - 1, 0);
        }
    }
    if pieces.len() == 1 {
        return Ok(whole);
    }
    Ok((first, pieces))
}

/// Whether a session (string index) is read in the piece of hours `lo..=hi` (see
/// [`session_pieces`]).
fn piece_has(first: &[u8], sid: u32, lo: u8, hi: u8) -> bool {
    first
        .get(sid as usize)
        .is_none_or(|h| (lo..=hi).contains(h))
}

/// The sessions of one day from its totals, as [`list_sessions`] gathers them from a
/// digest: spans of the range with a session, whether one matched the filter (`matches`,
/// by tuple). Only the sessions `keep` takes (by string index); `None` once there are more
/// than `cap`. Traces in `by_id` are counted by id, the others by ordinal.
fn sessions_of_totals(
    t: &DayTotals,
    f: &Filter,
    matches: &[bool],
    by_id: &HashMap<u32, [u8; 16]>,
    keep: &dyn Fn(u32) -> bool,
    cap: usize,
) -> qulight_store::Result<Option<HashMap<String, (SessionSummary, bool)>>> {
    let mut acc: HashMap<u32, (SessionSummary, bool, Vec<u32>)> = HashMap::new();
    for (n, x) in t.rows().enumerate() {
        if n % 4096 == 0 {
            check()?;
        }
        let sid = t.tuple(x.tuple)[field::SESSION];
        if sid == 0 || x.min_start < f.from || x.max_start >= f.to || !keep(sid) {
            continue;
        }
        let e = acc.entry(sid).or_default();
        e.0.totals.add_row_numbers(&x);
        e.0.totals.add_tuple_names(t, x.tuple);
        e.1 |= matches.get(x.tuple as usize).copied().unwrap_or(false);
        t.ordinals(&x, &mut |o| match by_id.get(&o) {
            Some(id) => {
                e.0.traces.insert(*id);
            }
            None => e.2.push(o),
        });
        if acc.len() > cap {
            return Ok(None);
        }
    }
    Ok(Some(
        acc.into_iter()
            .map(|(sid, (mut s, m, mut ords))| {
                ords.sort_unstable();
                ords.dedup();
                s.local_traces = ords.len() as u64;
                t.str(sid).clone_into(&mut s.session);
                (s.session.clone(), (s, m))
            })
            .collect(),
    ))
}

impl SessionSummary {
    /// Adds another part of the same session (other days).
    fn add_part(&mut self, o: &Self) {
        if self.session.is_empty() {
            self.session.clone_from(&o.session);
        }
        self.traces.extend(o.traces.iter().copied());
        self.local_traces += o.local_traces;
        self.totals.merge(&o.totals);
    }
}

/// Usage grouping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupBy {
    /// One total.
    None,
    /// By model.
    Model,
    /// By provider.
    Provider,
    /// By service.
    Service,
    /// By source.
    Source,
    /// By kind.
    Kind,
    /// By agent name.
    Agent,
    /// By user id.
    User,
    /// By session.
    Session,
    /// By UTC day.
    Day,
    /// By UTC hour.
    Hour,
}

impl GroupBy {
    /// Parses a `group_by` value.
    ///
    /// # Errors
    ///
    /// For an unknown value.
    pub fn parse(s: Option<&str>) -> Result<Self, BadParam> {
        Ok(match s {
            None | Some("none") => Self::None,
            Some("model") => Self::Model,
            Some("provider") => Self::Provider,
            Some("service") => Self::Service,
            Some("source") => Self::Source,
            Some("kind") => Self::Kind,
            Some("agent") => Self::Agent,
            Some("user") => Self::User,
            Some("session") => Self::Session,
            Some("day") => Self::Day,
            Some("hour") => Self::Hour,
            Some(o) => {
                return Err(BadParam(format!(
                    "group_by must be one of {}, not '{o}'",
                    GROUP_BY_VALUES.join(", ")
                )));
            }
        })
    }

    /// Parses a `group_by` value of one field or two separated by a comma.
    ///
    /// # Errors
    ///
    /// For an unknown field or more than two.
    pub fn parse_pair(s: Option<&str>) -> Result<(Self, Option<Self>), BadParam> {
        let Some(s) = s else {
            return Ok((Self::None, None));
        };
        let mut parts = s.split(',').map(str::trim);
        let first = Self::parse(parts.next())?;
        let second = parts.next().map(|p| Self::parse(Some(p))).transpose()?;
        if parts.next().is_some() {
            return Err(BadParam("group_by takes at most two fields".into()));
        }
        Ok((first, second.filter(|s| *s != Self::None)))
    }

    /// The `group_by` name.
    #[must_use]
    pub fn name(self) -> &'static str {
        GROUP_BY_VALUES
            .iter()
            .find(|v| Self::parse(Some(v)).ok() == Some(self))
            .copied()
            .unwrap_or("none")
    }

    fn key(self, r: &SpanRecord, meta: &Meta) -> String {
        match self {
            Self::None => String::new(),
            Self::Model => r.model.clone(),
            Self::Provider => r.provider.clone(),
            Self::Service => r.service.clone(),
            Self::Source => r.source.clone(),
            Self::Kind => r.kind.clone(),
            Self::Agent => meta.agent.clone().unwrap_or_default(),
            Self::User => meta.user.clone().unwrap_or_default(),
            Self::Session => r.session.clone(),
            Self::Day => format_time(r.start - r.start % NS_PER_DAY)[..10].to_owned(),
            Self::Hour => {
                let t = format_time(r.start - r.start % 3_600_000_000_000);
                format!("{}:00:00Z", &t[..13])
            }
        }
    }
}

/// Accepted `group_by` values.
pub const GROUP_BY_VALUES: &[&str] = &[
    "none", "model", "provider", "service", "source", "kind", "agent", "user", "session", "day",
    "hour",
];

/// Most groups a usage answer holds.
pub const MAX_GROUPS: usize = 100_000;

/// Usage and cost totals of the spans the filter selects, grouped by one field or, with
/// `then`, by two (each group then has `key` and `key2`). Tokens and cost count billable
/// spans only (not aggregate or duplicate reports of the same usage), and the rows of one
/// span (fragments, or a span sent again) count once.
///
/// Sealed days are read from their digests; cost and token bounds on single spans need
/// the rows. A trace is counted once per group: within a day by the digest, across days
/// through the traces the digests mark as stored on more than one day.
///
/// # Errors
///
/// On storage errors, or more than [`MAX_GROUPS`] groups.
pub fn usage(
    engine: &Engine,
    project: i64,
    f: &Filter,
    by: GroupBy,
    then: Option<GroupBy>,
) -> Result<Json, QueryError> {
    let body = usage_body(engine, project, f, by, then)?;
    serde_json::from_slice(&body)
        .map_err(|e| QueryError::Store(qulight_store::Error::Invalid(e.to_string())))
}

// Usage excludes setup traffic. Trace lookups and explicit service filters still
// expose the probes for diagnostics. Test once per tuple for sealed days.
fn usage_matches(f: &Filter, d: &dyn Tuples) -> Vec<bool> {
    let mut selected = tuple_matches(f, d);
    if f.services.is_empty() {
        for (i, keep) in selected.iter_mut().enumerate() {
            let t = d.tuple(u32::try_from(i).unwrap_or(u32::MAX));
            if d.str(t[field::NAME]) == "qulight init check"
                && d.str(t[field::SERVICE]).starts_with("qulight-init/")
            {
                *keep = false;
            }
        }
    }
    selected
}
fn usage_selected(f: &Filter, r: &SpanRecord) -> bool {
    !(f.services.is_empty()
        && r.name == "qulight init check"
        && r.service.starts_with("qulight-init/"))
        && f.span_selected(r)
}

/// [`usage`] as the bytes of its JSON answer, written one group at a time: a group's
/// answer is a few hundred bytes, never the tree of a JSON value for every group (about
/// 1 KiB each, so 100 MiB at the group limit).
///
/// # Errors
///
/// As for [`usage`].
#[allow(
    clippy::too_many_lines,
    reason = "digests, rows and cut facets in one pass"
)]
pub fn usage_body(
    engine: &Engine,
    project: i64,
    f: &Filter,
    by: GroupBy,
    then: Option<GroupBy>,
) -> Result<Vec<u8>, QueryError> {
    let days = f.list_days(engine, project)?;
    let span_bounds = f.min_cost.is_some()
        || f.max_cost.is_some()
        || f.min_tokens.is_some()
        || f.max_tokens.is_some();
    // Traces that may be stored on more than one day of the range are counted once over
    // the whole range; the others once per day.
    let mut multi: HashSet<[u8; 16]> = HashSet::new();
    if !span_bounds {
        for &day in &days {
            check()?;
            if let Some(m) = engine.day_multi(project, day)? {
                multi.extend(m);
                continue;
            }
            engine.day_digest(project, day, &mut |d| {
                multi.extend(d.multi_traces().iter().copied());
                Ok(())
            })?;
        }
    }
    let st = RefCell::new(UsageState::default());
    let status_ok = |error: bool| f.status.is_none_or(|s| error == (s == StatusFilter::Error));
    let needs_time = matches!(by, GroupBy::Day | GroupBy::Hour)
        || matches!(then, Some(GroupBy::Day | GroupBy::Hour));
    // How each day was read, for traces counted again at the end (see `recount`).
    let mut seen = Seen::default();
    for &day in &days {
        check()?;
        let totals = if span_bounds {
            None
        } else {
            whole_totals(engine, project, day, f)?
        };
        if let Some(t) = totals {
            let ids = by_id(engine, project, day, &t, &mut multi.iter().copied())?;
            usage_of_totals(&t, f, by, then, &ids, &mut st.borrow_mut())?;
            seen.digest_days.insert(day);
            note_orphans(
                engine,
                project,
                day,
                t.orphans().to_vec(),
                &multi,
                &mut seen,
            )?;
            continue;
        }
        let mut cut: Vec<[u8; 16]> = Vec::new();
        let mut local: HashSet<(usize, [u8; 16])> = HashSet::new();
        // Traces with a fragment whose span is not on this day.
        let mut orphans: Vec<[u8; 16]> = Vec::new();
        let mut digest_read = false;
        let mut on_digest = |d: &Digest| -> qulight_store::Result<()> {
            digest_read = true;
            let matches = usage_matches(f, d);
            let mut keys: HashMap<u32, (String, String)> = HashMap::new();
            let mut st = st.borrow_mut();
            d.for_each_trace(&mut |e| {
                check()?;
                if e.facets.iter().any(|x| x.rows > x.spans) {
                    orphans.push(e.trace_id);
                }
                if e.facets.iter().any(|x| facet_cut(x, f.from, f.to)) {
                    cut.push(e.trace_id);
                    return Ok(());
                }
                for x in &e.facets {
                    if !facet_inside(x, f.from, f.to)
                        || !status_ok(x.error)
                        || !matches.get(x.tuple as usize).copied().unwrap_or(false)
                    {
                        continue;
                    }
                    let k = if needs_time {
                        facet_key(d, x, by, then)
                    } else {
                        keys.entry(x.tuple)
                            .or_insert_with(|| facet_key(d, x, by, then))
                            .clone()
                    };
                    let g = st.group(k)?;
                    st.groups[g].0.add_facet(x);
                    if multi.contains(&e.trace_id) {
                        st.global.insert((g, e.trace_id));
                    } else {
                        local.insert((g, e.trace_id));
                    }
                }
                Ok(())
            })
        };
        // Traces of the rows (not in a digest), per group: counted once per day unless
        // another day holds them too (settled after the day is read).
        let mut row_traces: HashSet<(usize, [u8; 16])> = HashSet::new();
        let mut row_orphans: Vec<[u8; 16]> = Vec::new();
        let mut on_row = |s: SharedSpan| -> qulight_store::Result<()> {
            check()?;
            let g = st.borrow_mut().add_row(&s.rec, by, then)?;
            row_traces.insert((g, s.rec.trace_id));
            if s.rec.flags & FLAG_FRAGMENT != 0 {
                row_orphans.push(s.rec.trace_id);
            }
            Ok(())
        };
        let selected = |r: &SpanRecord| usage_selected(f, r);
        if span_bounds {
            engine.read_day_rows(project, day, &selected, &mut on_row)?;
        } else {
            engine.read_day(project, day, &selected, &mut on_digest, &mut on_row)?;
        }
        orphans.extend(row_orphans);
        if digest_read {
            seen.digest_days.insert(day);
        }
        note_orphans(engine, project, day, orphans, &multi, &mut seen)?;
        // Traces whose spans the range cuts within one digest facet: their rows.
        for &id in &cut {
            seen.cut.insert((day, id));
        }
        for id in cut {
            engine.trace_rows(project, &id, &mut |s| {
                check()?;
                let r = &s.rec;
                if r.start / NS_PER_DAY == u64::from(day) && usage_selected(f, r) {
                    let mut st = st.borrow_mut();
                    let g = st.add_row(r, by, then)?;
                    st.global.insert((g, r.trace_id));
                }
                Ok(())
            })?;
        }
        let mut st = st.borrow_mut();
        if !row_traces.is_empty() {
            // Which traces of the rows other days hold too: those are counted over the
            // whole range, with this day's digest entries of the same traces.
            let others = engine.other_days(project, day);
            let mut ids: Vec<[u8; 16]> = row_traces
                .iter()
                .map(|x| x.1)
                .filter(|t| !multi.contains(t) && others.may_have(t))
                .collect();
            ids.sort_unstable();
            ids.dedup();
            let spread = others.confirm(&ids)?;
            let is_multi = |t: &[u8; 16]| multi.contains(t) || spread.contains(t);
            local.retain(|x| {
                if spread.contains(&x.1) {
                    st.global.insert(*x);
                    return false;
                }
                true
            });
            for x in row_traces {
                if is_multi(&x.1) {
                    st.global.insert(x);
                } else {
                    local.insert(x);
                }
            }
        }
        for (g, _) in local {
            st.groups[g].1 += 1;
        }
    }
    let mut st = st.into_inner();
    recount(engine, project, f, by, then, &days, &seen, &mut st)?;
    usage_write(st, f, by, then)
}

/// Fragments whose span is on another day: their traces are counted again at the end
/// from their rows merged over all days, so the span and its fragment count once (rare:
/// a fragment stored the day after its span, say).
fn note_orphans(
    engine: &Engine,
    project: i64,
    day: u32,
    mut orphans: Vec<[u8; 16]>,
    multi: &HashSet<[u8; 16]>,
    seen: &mut Seen,
) -> qulight_store::Result<()> {
    if orphans.is_empty() {
        return Ok(());
    }
    orphans.sort_unstable();
    orphans.dedup();
    let others = engine.other_days(project, day);
    orphans.retain(|t| multi.contains(t) || others.may_have(t));
    seen.orphans.extend(others.confirm(&orphans)?);
    seen.orphans
        .extend(orphans.iter().filter(|t| multi.contains(*t)));
    Ok(())
}

/// The part of a usage group key that one field takes from a totals row: the string
/// index of the field, or the hour or day.
fn key_part(by: GroupBy, t: &Tuple, hour: u32) -> u32 {
    match by {
        GroupBy::None => 0,
        GroupBy::Model => t[field::MODEL],
        GroupBy::Provider => t[field::PROVIDER],
        GroupBy::Service => t[field::SERVICE],
        GroupBy::Source => t[field::SOURCE],
        GroupBy::Kind => t[field::KIND],
        GroupBy::Agent => t[field::AGENT],
        GroupBy::User => t[field::USER],
        GroupBy::Session => t[field::SESSION],
        GroupBy::Day => hour / 24,
        GroupBy::Hour => hour,
    }
}

/// Counts one day from its totals, as [`usage_body`] counts a digest: rows of the range,
/// status and span fields, traces once per group (by id for those in `by_id`, the
/// others by ordinal within the day).
#[allow(
    clippy::many_single_char_names,
    reason = "short names as in usage_body"
)]
fn usage_of_totals(
    t: &DayTotals,
    f: &Filter,
    by: GroupBy,
    then: Option<GroupBy>,
    by_id: &HashMap<u32, [u8; 16]>,
    st: &mut UsageState,
) -> qulight_store::Result<()> {
    let matches = usage_matches(f, t);
    let status_ok = |error: bool| f.status.is_none_or(|s| error == (s == StatusFilter::Error));
    let mut keys: HashMap<(u32, u32), usize> = HashMap::new();
    // (group, ordinal) of the traces counted within the day.
    let mut pairs: Vec<u64> = Vec::new();
    for (n, x) in t.rows().enumerate() {
        if n % 4096 == 0 {
            check()?;
        }
        if x.min_start < f.from
            || x.max_start >= f.to
            || !status_ok(x.error)
            || !matches.get(x.tuple as usize).copied().unwrap_or(false)
        {
            continue;
        }
        let tu = t.tuple(x.tuple);
        let part = (
            key_part(by, &tu, x.hour),
            then.map_or(0, |b| key_part(b, &tu, x.hour)),
        );
        let g = if let Some(&g) = keys.get(&part) {
            g
        } else {
            let (mut r, meta) = facet_record(t, tu);
            r.start = u64::from(x.hour) * 3_600_000_000_000;
            let k = (
                by.key(&r, &meta),
                then.map_or_else(String::new, |b| b.key(&r, &meta)),
            );
            let g = st.group(k)?;
            keys.insert(part, g);
            g
        };
        st.groups[g].0.add_totals_row(&x);
        let g64 = (g as u64) << 32;
        let global = &mut st.global;
        t.ordinals(&x, &mut |o| match by_id.get(&o) {
            Some(id) => {
                global.insert((g, *id));
            }
            None => pairs.push(g64 | u64::from(o)),
        });
    }
    pairs.sort_unstable();
    pairs.dedup();
    for p in pairs {
        st.groups[usize::try_from(p >> 32).unwrap_or(usize::MAX)].1 += 1;
    }
    Ok(())
}

/// The JSON answer of [`usage_body`] from its counted groups, one group at a time.
fn usage_write(
    st: UsageState,
    f: &Filter,
    by: GroupBy,
    then: Option<GroupBy>,
) -> Result<Vec<u8>, QueryError> {
    let UsageState {
        ids,
        mut groups,
        global,
    } = st;
    for (g, _) in global {
        groups[g].1 += 1;
    }
    // Without grouping there is one group, so its traces are the total's: each counted once.
    let traces_total =
        (by == GroupBy::None && then.is_none()).then(|| groups.first().map_or(0, |g| g.1));
    let mut sorted: Vec<((String, String), usize)> = ids.into_iter().collect();
    sorted.sort();
    let mut total = Counts::default();
    let mut rows: Vec<u8> = Vec::new();
    for (n, ((k, k2), i)) in sorted.into_iter().enumerate() {
        check()?;
        let (t, traces) = &groups[i];
        total.merge(t);
        let mut g = json!({
            "key": k,
            "span_count": t.spans,
            "trace_count": traces,
            "llm_call_count": t.llm_calls,
            "cost_call_count": t.cost_calls,
            "unpriced_count": t.unpriced,
            "pricing_incomplete": t.legacy_usage > 0 || t.unpriced > 0,
            "error_count": t.errors,
            "usage": usage_json(&t.tokens),
            "cost_usd": known_cost(t.cost,t.cost_calls,t.unpriced,t.legacy_usage),
        });
        if then.is_some() {
            g["key2"] = json!(k2);
        }
        if n > 0 {
            rows.push(b',');
        }
        serde_json::to_writer(&mut rows, &g)
            .map_err(|e| QueryError::Store(qulight_store::Error::Invalid(e.to_string())))?;
    }
    drop(groups);
    let mut group_by = by.name().to_owned();
    if let Some(t) = then {
        group_by.push(',');
        group_by.push_str(t.name());
    }
    // The answer around an empty group list, then the groups put in its place.
    let mut head = json!({
        "from": format_time(f.from),
        "to": format_time(f.to),
        "group_by": group_by,
        "total": {
            "span_count": total.spans,
            "llm_call_count": total.llm_calls,
            "cost_call_count": total.cost_calls,
            "unpriced_count": total.unpriced,
            "pricing_incomplete": total.legacy_usage > 0 || total.unpriced > 0,
            "error_count": total.errors,
            "usage": usage_json(&total.tokens),
            "cost_usd": known_cost(total.cost,total.cost_calls,total.unpriced,total.legacy_usage),
        },
        "groups": [],
    });
    if let Some(n) = traces_total {
        head["total"]["trace_count"] = json!(n);
    }
    let head = serde_json::to_vec(&head).unwrap_or_default();
    let mark: &[u8] = b"\"groups\":[]";
    let Some(at) = head.windows(mark.len()).position(|w| w == mark) else {
        return Err(QueryError::Store(qulight_store::Error::Invalid(
            "usage answer without its group list".to_owned(),
        )));
    };
    let split = at + mark.len() - 1;
    let mut out = Vec::with_capacity(head.len() + rows.len());
    out.extend_from_slice(&head[..split]);
    out.append(&mut rows);
    out.extend_from_slice(&head[split..]);
    Ok(out)
}

/// The counts and sums of a usage group: what its answer shows (no names, no times), so
/// a group is small even when there are many.
#[derive(Debug, Clone, Default)]
struct Counts {
    spans: u64,
    llm_calls: u64,
    cost_calls: u64,
    unpriced: u64,
    legacy_usage: u64,
    errors: u64,
    tokens: [u64; 5],
    cost: f64,
}

impl Counts {
    fn add_row(&mut self, r: &SpanRecord) {
        if r.flags & FLAG_FRAGMENT == 0 {
            self.spans += 1;
            if r.kind == "llm" {
                self.llm_calls += 1;
            }
        }
        if r.status == 2 {
            self.errors += 1;
        }
        if r.counts_for_pricing() {
            self.cost_calls += 1;
            self.unpriced += u64::from(!r.cost_known());
        }
        if r.usage_role == 0 {
            for (a, b) in self.tokens.iter_mut().zip(r.tokens) {
                *a = a.saturating_add(b);
            }
            self.cost += r.cost;
        }
    }

    fn add_totals_row(&mut self, x: &TotalsRow) {
        self.spans += x.spans;
        self.llm_calls += x.llm_calls;
        self.cost_calls += x.cost_calls;
        self.unpriced += x.unpriced;
        self.legacy_usage += u64::from(x.legacy_usage);
        if x.error {
            self.errors += x.rows;
        }
        for (a, b) in self.tokens.iter_mut().zip(x.tokens) {
            *a = a.saturating_add(b);
        }
        self.cost += x.cost;
    }

    fn add_facet(&mut self, x: &Facet) {
        self.spans += u64::from(x.spans);
        self.llm_calls += u64::from(x.llm_calls);
        self.cost_calls += u64::from(x.cost_calls);
        self.unpriced += u64::from(x.unpriced);
        self.legacy_usage += u64::from(x.legacy_usage);
        if x.error {
            self.errors += u64::from(x.rows);
        }
        for (a, b) in self.tokens.iter_mut().zip(x.tokens) {
            *a = a.saturating_add(b);
        }
        self.cost += x.cost;
    }

    fn merge(&mut self, o: &Self) {
        self.spans += o.spans;
        self.llm_calls += o.llm_calls;
        self.cost_calls += o.cost_calls;
        self.unpriced += o.unpriced;
        self.legacy_usage += o.legacy_usage;
        self.errors += o.errors;
        for (a, b) in self.tokens.iter_mut().zip(o.tokens) {
            *a = a.saturating_add(b);
        }
        self.cost += o.cost;
    }

    /// Takes away counts added before (see `recount`).
    fn take(&mut self, o: &Self) {
        self.spans = self.spans.saturating_sub(o.spans);
        self.llm_calls = self.llm_calls.saturating_sub(o.llm_calls);
        self.cost_calls = self.cost_calls.saturating_sub(o.cost_calls);
        self.unpriced = self.unpriced.saturating_sub(o.unpriced);
        self.legacy_usage = self.legacy_usage.saturating_sub(o.legacy_usage);
        self.errors = self.errors.saturating_sub(o.errors);
        for (a, b) in self.tokens.iter_mut().zip(o.tokens) {
            *a = a.saturating_sub(b);
        }
        self.cost -= o.cost;
    }
}

/// What usage noted while reading the days, to count some traces again.
#[derive(Default)]
struct Seen {
    /// Days read from their digest.
    digest_days: HashSet<u32>,
    /// (day, trace) of traces the range cuts within a digest facet (counted from their
    /// rows merged over all days).
    cut: HashSet<(u32, [u8; 16])>,
    /// Traces with a fragment stored on another day than its span.
    orphans: HashSet<[u8; 16]>,
}

/// Counts again the traces that have a fragment stored on another day than its span:
/// takes away what each day counted for them (the day's digest entry and rows, as read)
/// and adds their rows merged over all days, so a span and its fragment count once.
#[allow(
    clippy::too_many_arguments,
    reason = "the usage query's own state, passed on"
)]
fn recount(
    engine: &Engine,
    project: i64,
    f: &Filter,
    by: GroupBy,
    then: Option<GroupBy>,
    days: &[u32],
    seen: &Seen,
    st: &mut UsageState,
) -> Result<(), QueryError> {
    let mut ids: Vec<[u8; 16]> = seen.orphans.iter().copied().collect();
    ids.sort_unstable();
    let status_ok = |error: bool| f.status.is_none_or(|s| error == (s == StatusFilter::Error));
    for t in ids {
        check()?;
        let mut merged: Vec<SpanRecord> = Vec::new();
        engine.trace_rows(project, &t, &mut |s| {
            merged.push(s.rec);
            Ok(())
        })?;
        let on: Vec<u32> = engine
            .trace_days(project, &t)?
            .into_iter()
            .filter(|d| days.contains(d))
            .collect();
        // What each day counted.
        let mut counted: Vec<((String, String), Counts)> = Vec::new();
        let row = |r: &SpanRecord, counted: &mut Vec<((String, String), Counts)>| {
            if usage_selected(f, r) {
                let mut c = Counts::default();
                c.add_row(r);
                counted.push((UsageState::key(r, by, then), c));
            }
        };
        for &day in &on {
            if !seen.digest_days.contains(&day) {
                let one: HashSet<[u8; 16]> = HashSet::from([t]);
                engine.read_day_traces(project, day, &one, false, &mut |s| {
                    row(&s.rec, &mut counted);
                    Ok(())
                })?;
                continue;
            }
            if seen.cut.contains(&(day, t)) {
                for r in merged
                    .iter()
                    .filter(|r| r.start / NS_PER_DAY == u64::from(day))
                {
                    row(r, &mut counted);
                }
                continue;
            }
            let mut facets: Vec<((String, String), Counts)> = Vec::new();
            engine.day_digest(project, day, &mut |d| {
                if let Some(e) = d.trace(&t)? {
                    let matches = usage_matches(f, d);
                    for x in &e.facets {
                        if facet_inside(x, f.from, f.to)
                            && status_ok(x.error)
                            && matches.get(x.tuple as usize).copied().unwrap_or(false)
                        {
                            let mut c = Counts::default();
                            c.add_facet(x);
                            facets.push((facet_key(d, x, by, then), c));
                        }
                    }
                }
                Ok(())
            })?;
            counted.extend(facets);
            let one: HashSet<[u8; 16]> = HashSet::from([t]);
            engine.read_day_traces(project, day, &one, true, &mut |s| {
                row(&s.rec, &mut counted);
                Ok(())
            })?;
        }
        for (k, c) in counted {
            if let Some(&g) = st.ids.get(&k) {
                st.groups[g].0.take(&c);
            }
        }
        for r in merged.iter().filter(|r| usage_selected(f, r)) {
            st.add_row(r, by, then)?;
        }
    }
    Ok(())
}

/// Groups of a usage answer while it is built.
#[derive(Default)]
struct UsageState {
    ids: HashMap<(String, String), usize>,
    /// Counts and traces counted per group.
    groups: Vec<(Counts, u64)>,
    /// (group, trace) pairs counted over the whole range.
    global: HashSet<(usize, [u8; 16])>,
}

impl UsageState {
    /// The group of a key. Past [`MAX_GROUPS`] the read stops at once with an error that
    /// becomes `413`, so a query with too many groups never holds more than that.
    fn group(&mut self, k: (String, String)) -> qulight_store::Result<usize> {
        if let Some(&i) = self.ids.get(&k) {
            return Ok(i);
        }
        if self.ids.len() >= MAX_GROUPS {
            return Err(qulight_store::Error::Invalid(format!(
                "{TOO_LARGE}more than {MAX_GROUPS} groups: narrow the range or group by something coarser"
            )));
        }
        self.ids.insert(k, self.groups.len());
        self.groups.push((Counts::default(), 0));
        Ok(self.groups.len() - 1)
    }

    /// The group key of a span. An answer has no names, so the metadata is read only to
    /// group by agent or user.
    fn key(r: &SpanRecord, by: GroupBy, then: Option<GroupBy>) -> (String, String) {
        let meta = if [Some(by), then]
            .iter()
            .any(|g| matches!(g, Some(GroupBy::Agent | GroupBy::User)))
        {
            Meta::of(r)
        } else {
            Meta::default()
        };
        (
            by.key(r, &meta),
            then.map_or_else(String::new, |t| t.key(r, &meta)),
        )
    }

    /// Adds a span read from the rows (not in a digest) and returns its group; the caller
    /// counts its trace.
    fn add_row(
        &mut self,
        r: &SpanRecord,
        by: GroupBy,
        then: Option<GroupBy>,
    ) -> qulight_store::Result<usize> {
        let g = self.group(Self::key(r, by, then))?;
        self.groups[g].0.add_row(r);
        Ok(g)
    }
}

/// The group key of a digest facet.
fn facet_key(d: &Digest, x: &Facet, by: GroupBy, then: Option<GroupBy>) -> (String, String) {
    let (mut r, meta) = facet_record(d, d.tuple(x.tuple));
    r.start = u64::from(x.hour) * 3_600_000_000_000;
    (
        by.key(&r, &meta),
        then.map_or_else(String::new, |t| t.key(&r, &meta)),
    )
}
