//! Readable views of a trace or a session: spans with their content stored once.
//!
//! The store keeps each message once per project and day and a span refers to its
//! messages by hash. A view keeps that shape: `content` holds each distinct item once
//! and spans point into it by index, so a k-turn conversation is k messages in the
//! answer too, not k^2. `threads` rebuilds the conversation(s) in order from the spans'
//! input and output lists.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::Arc;

use qulight_store::engine::SharedSpan;
use qulight_store::record::{
    FLAG_FRAGMENT, FLAG_FROM_LOG, FLAG_IDS_SYNTHESIZED, FLAG_MISSING_USAGE, FLAG_NO_END,
    FLAG_NO_PRICE, FLAG_NO_START, FLAG_START_CLAMPED, to_hex,
};
use qulight_store::{Error, SpanRecord};
use serde_json::{Map, Value as Json, json};

use crate::params::format_time;
use crate::query::{
    Meta, SessionSummary, TOO_LARGE, Totals, TraceSummary, ms, round_usd, usage_json,
};

// Read the start day in batches. Digests lack the root status, so check the
// original rows for errors. Only requests for prompts need message content.
pub(crate) fn add_previews(
    store: &qulight_store::Engine,
    project: i64,
    rows: &[TraceSummary],
    data: &mut [Json],
    prompts: bool,
) -> qulight_store::Result<()> {
    let mut days = HashMap::<_, std::collections::HashSet<_>>::new();
    let mut chosen = HashMap::new();
    for (i, row) in rows.iter().enumerate() {
        let content = prompts && i < 50;
        if !content && (row.totals.errors == 0 || row.root_ok.is_some()) {
            continue;
        }
        if let Ok(day) = u32::try_from(row.totals.start / qulight_store::day::NS_PER_DAY) {
            days.entry((day, content)).or_default().insert(row.trace_id);
            chosen.insert(row.trace_id, (i, (true, u64::MAX)));
        }
    }
    for ((day, content), ids) in days {
        store.preview_traces(project, day, ids, content, &mut |s| {
            crate::cancel::check()?;
            let Some((i, best)) = chosen.get_mut(&s.rec.trace_id) else {
                return Ok(());
            };
            let parent = s.rec.parent_id == [0; 8] && s.rec.flags & FLAG_FRAGMENT == 0;
            if parent
                && s.rec.status == 1
                && rows[*i].totals.errors > 0
                && rows[*i].root_ok.is_none()
                && s.rec.name == rows[*i].name
            {
                data[*i]["recovered"] = Json::Bool(true);
            }
            if !content {
                return Ok(());
            }
            let root = parent && matches!(s.rec.kind.as_str(), "agent" | "chain");
            let rank = (!root, s.rec.start);
            if rank >= *best || (!root && s.rec.kind != "llm") {
                return Ok(());
            }
            for item in s.items.iter().rev() {
                if item.len() > 128 * 1024 {
                    continue;
                }
                let tag = item_tag(item);
                if tag != "in" && !(root && tag == "input_value") {
                    continue;
                }
                let v = clean_item(item);
                let text = if tag == "input_value" {
                    v["value"].as_str()
                } else if v["role"] == "user" {
                    v["parts"]
                        .as_array()
                        .and_then(|parts| parts.iter().find(|p| p["type"] == "text"))
                        .and_then(|p| p["text"].as_str())
                } else {
                    None
                };
                if let Some(t) = text.filter(|t| !t.trim().is_empty()) {
                    let prompt: String = t
                        .trim()
                        .chars()
                        .take(100)
                        .map(|c| if c.is_control() { ' ' } else { c })
                        .collect();
                    data[*i]["prompt_preview"] = Json::String(prompt);
                    *best = rank;
                    break;
                }
            }
            Ok(())
        })?;
    }
    Ok(())
}

fn markdown_cost(t: &Totals) -> String {
    if t.legacy_usage > 0 {
        format!("${:.6} (coverage unavailable)", t.cost)
    } else if t.unpriced == 0 {
        format!("${:.6}", t.cost)
    } else if t.unpriced == t.cost_calls {
        if t.tokens.iter().all(|n| *n == 0) {
            "no token usage reported"
        } else {
            "no matching rates"
        }
        .to_owned()
    } else {
        format!(
            "${:.6} known ({} of {} calls priced)",
            t.cost,
            t.cost_calls - t.unpriced,
            t.cost_calls
        )
    }
}

// Each tied ancestor is walked once, including on malformed cyclic input.
fn parent_ranks(ids: impl Iterator<Item = ([u8; 8], [u8; 8])>) -> HashMap<[u8; 8], usize> {
    let pairs: Vec<_> = ids.collect();
    let mut parents: HashMap<_, _> = pairs.iter().copied().collect();
    let mut ranks = HashMap::new();
    let mut path = Vec::new();
    for (mut id, _) in pairs {
        while let Some(parent) = parents.remove(&id) {
            path.push(id);
            id = parent;
        }
        for ancestor in path.drain(..).rev() {
            ranks.insert(ancestor, ranks.len());
        }
    }
    ranks
}

#[test]
fn nested_ties_are_parent_first() {
    let ranks = parent_ranks([([1; 8], [2; 8]), ([2; 8], [3; 8]), ([3; 8], [0; 8])].into_iter());
    assert!(ranks[&[3; 8]] < ranks[&[2; 8]] && ranks[&[2; 8]] < ranks[&[1; 8]]);
}

/// Which turn of a conversation a span belongs to, to tell a prompt sent again from a
/// second record of the same prompt (see [`Gathered::threads`]).
struct Turn {
    /// The prompt id, else the turn id the source sent.
    id: Option<String>,
    start: u64,
}

impl Turn {
    fn of(r: &SpanRecord) -> Self {
        let id = if r.attrs.contains("\"correlation\"") {
            serde_json::from_str::<Json>(&r.attrs).ok().and_then(|j| {
                let c = j.get("correlation")?;
                c.get("prompt_id")
                    .and_then(Json::as_str)
                    .or_else(|| c.get("turn_id").and_then(Json::as_str))
                    .map(str::to_owned)
            })
        } else {
            None
        };
        Self { id, start: r.start }
    }

    /// Same turn: the same id when both have one, else starts within 2 seconds.
    fn same(&self, o: &Self) -> bool {
        match (&self.id, &o.id) {
            (Some(a), Some(b)) => a == b,
            _ => self.start.abs_diff(o.start) <= 2_000_000_000,
        }
    }
}

/// Most content bytes a trace or session view holds (after storing each item once), and
/// most bytes it answers with, in every format. Larger answers are refused; the streaming
/// export has no such bound.
pub const MAX_VIEW_BYTES: usize = 24 << 20;

/// What a view knows of a content item besides its bytes, found when the item is first
/// seen. A page of a session keeps the bytes of its own items only, but rebuilds the
/// conversations from every span of the session: this is what that needs.
#[derive(Debug, Clone)]
struct ItemInfo {
    /// Content hash (the item's `id`).
    hash: [u8; 16],
    /// Kind tag (see [`item_tag`]).
    tag: &'static str,
    /// Message identity of a message item (see [`message_key_of`]).
    key: Option<[u8; 16]>,
    /// Tool results it carries (see [`qulight_store::merge::tool_results_of`]).
    tools: Option<(bool, Vec<String>)>,
    /// A user message (a prompt).
    user: bool,
    /// Rank of the first trace of the page that refers to it; `u32::MAX` when none does
    /// (its bytes are not kept).
    rank: u32,
}

impl ItemInfo {
    /// Messages are parsed once, for their identity and their tool results.
    fn of(b: &[u8], hash: [u8; 16]) -> Self {
        let tag = item_tag(b);
        let (key, tools) = if matches!(tag, "in" | "out") {
            match serde_json::from_slice::<Json>(b) {
                Ok(Json::Object(o)) => {
                    let mut j = Json::Object(o);
                    let tools = qulight_store::merge::tool_results_in(&j);
                    (message_key_of(&mut j), tools)
                }
                _ => (None, None),
            }
        } else {
            (None, None)
        };
        Self {
            hash,
            tag,
            key,
            tools,
            user: b.ends_with(br#""role":"user","t":"in"}"#),
            rank: u32::MAX,
        }
    }
}

/// Message identity: role, name and parts (not the in/out tag or the finish reason, so a
/// reply and the same message sent back next turn are one). Takes the two out of `j`.
fn message_key_of(j: &mut Json) -> Option<[u8; 16]> {
    let Json::Object(o) = j else {
        return None;
    };
    o.remove("t");
    o.remove("finish_reason");
    Some(qulight_store::record::hash(
        &qulight_store::record::canonical(j),
    ))
}

/// One page of a session view: the traces it may hold and how much it holds.
#[derive(Debug, Default)]
struct PageState {
    /// Rank (place in start order) of each trace the page may hold.
    ranks: HashMap<[u8; 16], u32>,
    /// Traces of rank `cutoff` and later are left for the next page.
    cutoff: u32,
    /// Most bytes of content and span fields the page keeps when it has two traces or
    /// more; a page of one trace may keep up to the view bound.
    budget: usize,
    /// Bytes kept now: content items and span fields of the page's spans.
    kept: usize,
    /// Bytes of span fields kept, by rank.
    meta_by_rank: Vec<usize>,
}

/// Spans of one trace or session with their content items stored once.
#[derive(Debug, Default)]
pub struct Gathered {
    /// Spans, content replaced by indexes into `items`.
    pub spans: Vec<(SpanRecord, Vec<u32>)>,
    /// Distinct content items (canonical JSON). On a page, items no page span refers to
    /// are empty.
    pub items: Vec<Arc<[u8]>>,
    /// What is known of each item, by the same index.
    info: Vec<ItemInfo>,
    /// Item index by content hash.
    index: HashMap<[u8; 16], u32>,
    /// Item index by allocation: the store shares equal items of a day, so most repeats
    /// are found without hashing. Holding the `Arc` keeps the address from being reused.
    /// Only items whose bytes are kept are here.
    by_ptr: HashMap<usize, (Arc<[u8]>, u32)>,
    bytes: usize,
    /// Bytes of span fields and metadata (a fixed cost per span plus its `attrs`).
    meta: usize,
    limit: usize,
    /// Set for one page of a session (see [`Gathered::page`]).
    page: Option<PageState>,
}

impl Gathered {
    /// An empty gathering bounded to `limit` bytes of content and metadata.
    #[must_use]
    pub fn new(limit: usize) -> Self {
        Self {
            limit,
            ..Self::default()
        }
    }

    /// An empty gathering of one page of a session: every span of the session is taken
    /// in (the conversations and totals cover the whole session), but content is kept
    /// only for the traces in `traces` (in start order), and only for as many of them as
    /// fit in `budget` bytes. The rest are left for the next page
    /// ([`Gathered::page_end`]). Span fields of the whole session stay within `limit`,
    /// and so does a page of one trace.
    #[must_use]
    pub fn page(limit: usize, budget: usize, traces: &[[u8; 16]]) -> Self {
        let ranks: HashMap<[u8; 16], u32> = traces
            .iter()
            .enumerate()
            .map(|(i, t)| (*t, u32::try_from(i).unwrap_or(u32::MAX)))
            .collect();
        let n = u32::try_from(traces.len()).unwrap_or(u32::MAX);
        Self {
            limit,
            page: Some(PageState {
                ranks,
                cutoff: n,
                budget: budget.min(limit),
                kept: 0,
                meta_by_rank: vec![0; traces.len()],
            }),
            ..Self::default()
        }
    }

    /// How many of the page's traces it holds (the next page starts with the trace of
    /// this rank); `None` when this is not a page.
    #[must_use]
    pub fn page_end(&self) -> Option<usize> {
        self.page.as_ref().map(|p| p.cutoff as usize)
    }

    /// Rank of a trace on this page, when the page holds it.
    fn rank_of(&self, trace: &[u8; 16]) -> Option<u32> {
        let p = self.page.as_ref()?;
        p.ranks.get(trace).copied().filter(|&r| r < p.cutoff)
    }

    /// Takes in one record from a lookup.
    ///
    /// # Errors
    ///
    /// When the bound is passed (stops the lookup).
    pub fn add(&mut self, span: SharedSpan) -> qulight_store::Result<()> {
        if self.page.is_some() {
            return self.add_to_page(span);
        }
        let SharedSpan { rec: r, items } = span;
        let mut refs = Vec::with_capacity(items.len());
        for it in items {
            let ptr = it.as_ptr() as usize;
            if let Some((_, i)) = self.by_ptr.get(&ptr) {
                refs.push(*i);
                continue;
            }
            let h = qulight_store::record::hash(&it);
            let n = u32::try_from(self.items.len()).unwrap_or(u32::MAX);
            let i = *self.index.entry(h).or_insert_with(|| {
                self.items.push(Arc::clone(&it));
                self.info.push(ItemInfo::of(&it, h));
                n
            });
            self.bytes += it.len();
            self.by_ptr.insert(ptr, (it, i));
            refs.push(i);
        }
        let meta = r.attrs.len() + SPAN_BYTES;
        self.meta += meta;
        self.bytes += meta;
        if self.bytes > self.limit {
            return Err(Error::Invalid(format!(
                "{TOO_LARGE}over {} MiB of content: read a session in pages (limit and cursor), or use /api/v1/export to stream it",
                self.limit >> 20
            )));
        }
        self.spans.push((r, refs));
        Ok(())
    }

    /// [`Gathered::add`] for a page.
    fn add_to_page(&mut self, span: SharedSpan) -> qulight_store::Result<()> {
        let SharedSpan { rec: r, items } = span;
        let rank = self.rank_of(&r.trace_id);
        let mut refs = Vec::with_capacity(items.len());
        let mut added = 0;
        for it in items {
            let ptr = it.as_ptr() as usize;
            let found = self.by_ptr.get(&ptr).map(|(_, i)| *i);
            let i = if let Some(i) = found {
                i
            } else {
                let h = qulight_store::record::hash(&it);
                let n = u32::try_from(self.items.len()).unwrap_or(u32::MAX);
                *self.index.entry(h).or_insert_with(|| {
                    self.items.push(Arc::from(&[][..]));
                    self.info.push(ItemInfo::of(&it, h));
                    n
                })
            };
            if let Some(rank) = rank {
                let k = i as usize;
                if self.items[k].is_empty() && !it.is_empty() {
                    self.items[k] = Arc::clone(&it);
                    added += it.len();
                    self.by_ptr.insert(ptr, (it, i));
                }
                self.info[k].rank = self.info[k].rank.min(rank);
            }
            refs.push(i);
        }
        let meta = r.attrs.len() + SPAN_BYTES;
        self.meta += meta;
        if self.meta > self.limit {
            return Err(Error::Invalid(format!(
                "{TOO_LARGE}over {} MiB of span fields: use /api/v1/export to stream it",
                self.limit >> 20
            )));
        }
        if let (Some(rank), Some(p)) = (rank, self.page.as_mut()) {
            p.kept += added + meta;
            if let Some(m) = p.meta_by_rank.get_mut(rank as usize) {
                *m += meta;
            }
        }
        self.spans.push((r, refs));
        self.fit_page()
    }

    /// Leaves the last traces of the page for the next one until the page fits its
    /// budget. A page always keeps its first trace, up to the view bound.
    fn fit_page(&mut self) -> qulight_store::Result<()> {
        loop {
            let Some(p) = self.page.as_mut() else {
                return Ok(());
            };
            if p.kept <= p.budget {
                return Ok(());
            }
            if p.cutoff <= 1 {
                if p.kept > self.limit {
                    return Err(Error::Invalid(format!(
                        "{TOO_LARGE}one trace of this session has over {} MiB of content: use /api/v1/export to stream it",
                        self.limit >> 20
                    )));
                }
                return Ok(());
            }
            // The last trace the page holds goes: its span fields and the items no
            // earlier trace refers to.
            let cut = p.cutoff - 1;
            p.cutoff = cut;
            p.kept = p
                .kept
                .saturating_sub(p.meta_by_rank.get(cut as usize).copied().unwrap_or(0));
            let mut freed = 0;
            for (b, info) in self.items.iter_mut().zip(&mut self.info) {
                if info.rank >= cut && info.rank != u32::MAX {
                    info.rank = u32::MAX;
                    freed += b.len();
                    *b = Arc::from(&[][..]);
                }
            }
            p.kept = p.kept.saturating_sub(freed);
            let items = &self.items;
            self.by_ptr
                .retain(|_, (_, i)| items.get(*i as usize).is_some_and(|b| !b.is_empty()));
        }
    }

    /// Refuses a JSON view (trace or session) whose answer would pass the bound. The bound
    /// in [`Gathered::add`] counts each distinct item once, but a trace of N model calls
    /// that each send the history so far refers to about N^2 / 2 items, and the view
    /// writes one number per reference (in `spans` and in `threads`) on top of the content
    /// table and the span fields.
    ///
    /// # Errors
    ///
    /// When the answer would pass the bound.
    pub fn check_expanded(&self) -> qulight_store::Result<()> {
        let mut bytes = self
            .items
            .iter()
            .fold(self.meta, |n, b| n.saturating_add(b.len() + ITEM_BYTES));
        for (_, refs) in &self.spans {
            bytes = bytes.saturating_add(refs.len() * REF_BYTES);
            if bytes > self.limit {
                return Err(self.too_large());
            }
        }
        if bytes > self.limit {
            return Err(self.too_large());
        }
        Ok(())
    }

    /// The most bytes an answer may have.
    #[must_use]
    pub fn limit(&self) -> usize {
        self.limit
    }

    /// Bytes of span fields and metadata of all spans.
    #[must_use]
    pub fn meta_bytes(&self) -> usize {
        self.meta
    }

    /// Bytes of the items `refs` points to, each written out in full.
    #[must_use]
    pub fn written_bytes(&self, refs: &[u32]) -> usize {
        refs.iter().fold(0usize, |n, &i| {
            n.saturating_add(self.items.get(i as usize).map_or(0, |b| b.len()) + REF_BYTES)
        })
    }

    /// The error of an answer over the bound once written out.
    #[must_use]
    pub fn too_large(&self) -> Error {
        Error::Invalid(format!(
            "{TOO_LARGE}over {} MiB once each span's content is written out: read a session in pages (limit and cursor), or use /api/v1/export to stream it",
            self.limit >> 20
        ))
    }

    /// Merges fragments (content that arrived apart from its span) into their span and
    /// sorts spans by start time, with parents first for ties within a trace.
    pub fn finish(&mut self) {
        let spans = std::mem::take(&mut self.spans);
        let mut out: Vec<(SpanRecord, Vec<u32>)> = Vec::with_capacity(spans.len());
        let mut at: HashMap<([u8; 16], [u8; 8]), usize> = HashMap::new();
        let mut frags = Vec::new();
        for (r, refs) in spans {
            if r.flags & FLAG_FRAGMENT != 0 {
                frags.push((r, refs));
            } else {
                at.insert((r.trace_id, r.span_id), out.len());
                out.push((r, refs));
            }
        }
        for (r, refs) in frags {
            if let Some(&i) = at.get(&(r.trace_id, r.span_id)) {
                let base = &mut out[i];
                for x in refs {
                    if !base.1.contains(&x) {
                        base.1.push(x);
                    }
                }
                if base.0.model.is_empty() {
                    base.0.model.clone_from(&r.model);
                }
                if base.0.tokens == [0; 5]
                    && r.usage_role == 0
                    && (r.tokens != [0; 5] || r.cost != 0.0 || !r.cost_known())
                {
                    base.0.tokens = r.tokens;
                    base.0.cost = r.cost;
                    base.0.flags = (base.0.flags & !(FLAG_NO_PRICE | FLAG_MISSING_USAGE))
                        | (r.flags & (FLAG_NO_PRICE | FLAG_MISSING_USAGE));
                }
            } else {
                at.insert((r.trace_id, r.span_id), out.len());
                out.push((r, refs));
            }
        }
        self.drop_echoed_tool_results(&mut out);
        out.sort_by(|a, b| {
            (a.0.start, a.0.trace_id, a.0.span_id).cmp(&(b.0.start, b.0.trace_id, b.0.span_id))
        });
        for group in out.chunk_by_mut(|a, b| a.0.start == b.0.start && a.0.trace_id == b.0.trace_id)
        {
            if group.len() < 2 {
                continue;
            }
            let ranks = parent_ranks(group.iter().map(|(r, _)| (r.span_id, r.parent_id)));
            group.sort_by_key(|(r, _)| ranks.get(&r.span_id).copied());
        }
        self.spans = out;
    }

    /// Applies the store's doubled tool result rule
    /// ([`qulight_store::merge::echoed_tool_positions`]) to each span: rows of one span
    /// stored apart (log records that came in a later request) are merged by reference,
    /// so the rule of the normaliser never saw them together. Each distinct item is
    /// looked at once.
    fn drop_echoed_tool_results(&self, spans: &mut [(SpanRecord, Vec<u32>)]) {
        for (_, refs) in spans.iter_mut() {
            if refs.len() < 2 {
                continue;
            }
            let of: Vec<Option<&(bool, Vec<String>)>> = refs
                .iter()
                .map(|&i| self.info.get(i as usize).and_then(|x| x.tools.as_ref()))
                .collect();
            if of.iter().flatten().count() < 2 {
                continue;
            }
            let drop = qulight_store::merge::echoed_tool_positions(&of);
            if !drop.is_empty() {
                let mut k = 0;
                refs.retain(|_| {
                    k += 1;
                    !drop.contains(&(k - 1))
                });
            }
        }
    }

    /// Item bytes of index `i`.
    fn bytes_of(&self, i: u32) -> &[u8] {
        self.items.get(i as usize).map_or(&[][..], |b| &b[..])
    }
}

/// Bytes counted per span for its fields, besides its `attrs`.
const SPAN_BYTES: usize = 256;
/// Bytes counted per content item for its `id` and punctuation.
const ITEM_BYTES: usize = 64;
/// Bytes counted per reference to an item (an index, or the punctuation around an item).
const REF_BYTES: usize = 16;

type Pair = (Arc<[u8]>, Arc<[u8]>);

/// Cleaned item JSON (see [`clean_item`]) by item allocation, for exports where the same
/// shared item comes with many spans. Bounded; starts over when full.
#[derive(Default)]
pub struct CleanCache {
    /// Allocation address to (the item, kept alive so the address stays unique; its
    /// cleaned JSON).
    map: HashMap<usize, Pair>,
    bytes: usize,
}

/// Bytes of cleaned items a [`CleanCache`] keeps.
const CLEAN_CACHE_BYTES: usize = 2 << 20;

impl CleanCache {
    /// The cleaned JSON of an item.
    pub fn clean(&mut self, item: &Arc<[u8]>) -> Arc<[u8]> {
        let ptr = item.as_ptr() as usize;
        if let Some((_, c)) = self.map.get(&ptr) {
            return Arc::clone(c);
        }
        let c: Arc<[u8]> = serde_json::to_vec(&clean_item(item))
            .unwrap_or_default()
            .into();
        if self.bytes + c.len() + item.len() > CLEAN_CACHE_BYTES {
            self.map.clear();
            self.bytes = 0;
        }
        self.bytes += c.len() + item.len();
        self.map.insert(ptr, (Arc::clone(item), Arc::clone(&c)));
        c
    }
}

/// Writes a span's content as JSON object members (`"system":..,"input":[..],...`) from
/// cleaned items, with a leading comma when `comma` is set. Returns whether anything was
/// written.
pub fn write_content(
    out: &mut Vec<u8>,
    items: &[Arc<[u8]>],
    cache: &mut CleanCache,
    mut comma: bool,
) -> bool {
    let mut wrote = false;
    let mut member = |out: &mut Vec<u8>, key: &str, tags: &[&str], array: bool| {
        let picked: Vec<&Arc<[u8]>> = items
            .iter()
            .filter(|b| tags.contains(&item_tag(b)))
            .collect();
        let picked: Vec<&Arc<[u8]>> = if array {
            picked
        } else {
            picked.last().copied().into_iter().collect()
        };
        if picked.is_empty() {
            return;
        }
        if comma {
            out.push(b',');
        }
        comma = true;
        wrote = true;
        out.push(b'"');
        out.extend_from_slice(key.as_bytes());
        out.extend_from_slice(b"\":");
        if array {
            out.push(b'[');
        }
        for (n, b) in picked.iter().enumerate() {
            if n > 0 {
                out.push(b',');
            }
            out.extend_from_slice(&cache.clean(b));
        }
        if array {
            out.push(b']');
        }
    };
    member(out, "system", &["system"], false);
    member(out, "tool_definitions", &["tool_def"], true);
    member(out, "input", &["in"], true);
    member(out, "output", &["out"], true);
    member(out, "tool_call", &["tool"], false);
    member(out, "input_value", &["input_value"], false);
    member(out, "output_value", &["output_value"], false);
    wrote
}

/// Status name of a status code.
#[must_use]
pub fn status_name(s: u8) -> &'static str {
    match s {
        1 => "ok",
        2 => "error",
        _ => "unset",
    }
}

/// `OTel` span kind name.
#[must_use]
pub fn span_kind_name(k: u8) -> &'static str {
    match k {
        1 => "internal",
        2 => "server",
        3 => "client",
        4 => "producer",
        5 => "consumer",
        _ => "unspecified",
    }
}

fn opt_str(s: &str) -> Json {
    if s.is_empty() {
        Json::Null
    } else {
        Json::String(s.to_owned())
    }
}

/// The fixed fields of a span as JSON (no content).
#[must_use]
pub fn span_head(r: &SpanRecord) -> Map<String, Json> {
    let mut m = Map::new();
    m.insert("trace_id".into(), json!(to_hex(&r.trace_id)));
    m.insert("span_id".into(), json!(to_hex(&r.span_id)));
    m.insert(
        "parent_span_id".into(),
        if r.parent_id == [0; 8] {
            Json::Null
        } else {
            json!(to_hex(&r.parent_id))
        },
    );
    m.insert("session_id".into(), opt_str(&r.session));
    m.insert("name".into(), json!(r.name));
    m.insert("kind".into(), json!(r.kind));
    m.insert("model".into(), opt_str(&r.model));
    m.insert("provider".into(), opt_str(&r.provider));
    m.insert("operation".into(), opt_str(&r.operation));
    m.insert("service".into(), opt_str(&r.service));
    m.insert("source".into(), json!(r.source));
    m.insert("span_kind".into(), json!(span_kind_name(r.span_kind)));
    m.insert("status".into(), json!(status_name(r.status)));
    let ended = r.flags & FLAG_NO_END == 0;
    m.insert("start_time".into(), json!(format_time(r.start)));
    m.insert(
        "end_time".into(),
        if ended {
            json!(format_time(r.end))
        } else {
            Json::Null
        },
    );
    m.insert("start_unix_nano".into(), json!(r.start.to_string()));
    m.insert(
        "end_unix_nano".into(),
        if ended {
            json!(r.end.to_string())
        } else {
            Json::Null
        },
    );
    m.insert(
        "duration_ms".into(),
        if ended {
            json!(ms(r.end.saturating_sub(r.start)))
        } else {
            Json::Null
        },
    );
    let mut usage = usage_json(&r.tokens);
    if let Json::Object(u) = &mut usage {
        u.insert(
            "role".into(),
            json!(match r.usage_role {
                1 => "aggregate",
                2 => "duplicate",
                _ => "billable",
            }),
        );
    }
    m.insert("usage".into(), usage);
    m.insert(
        "cost_usd".into(),
        if r.cost_known() {
            json!(round_usd(r.cost))
        } else {
            Json::Null
        },
    );
    let mut flags = Vec::new();
    if r.flags & FLAG_FRAGMENT != 0 {
        flags.push("fragment");
    }
    if r.flags & FLAG_IDS_SYNTHESIZED != 0 {
        flags.push("ids_synthesized");
    }
    if r.flags & FLAG_FROM_LOG != 0 {
        flags.push("from_log");
    }
    if r.flags & FLAG_MISSING_USAGE != 0 {
        flags.push("missing_usage");
    } else if r.flags & FLAG_NO_PRICE != 0 {
        flags.push("no_price");
    }
    if r.flags & FLAG_NO_START != 0 {
        flags.push("no_start_time");
    }
    if r.flags & FLAG_START_CLAMPED != 0 {
        flags.push("start_clamped");
    }
    if r.flags & FLAG_NO_END != 0 {
        flags.push("no_end_time");
    }
    if !flags.is_empty() {
        m.insert("flags".into(), json!(flags));
    }
    m.insert(
        "metadata".into(),
        serde_json::from_str(&r.attrs).unwrap_or_else(|_| json!({})),
    );
    m
}

/// The kind tag of a stored content item (`t` field). Items are canonical JSON (keys
/// sorted), so `t` is the last key of every kind except `input_value` and
/// `output_value`, where it is the first: no parsing needed.
#[must_use]
pub fn item_tag(b: &[u8]) -> &'static str {
    for tag in ["input_value", "output_value"] {
        let head = format!("{{\"t\":\"{tag}\"");
        if b.starts_with(head.as_bytes()) {
            return tag;
        }
    }
    for tag in ["system", "tool_def", "in", "out", "tool"] {
        let tail = format!("\"t\":\"{tag}\"}}");
        if b.ends_with(tail.as_bytes()) {
            return tag;
        }
    }
    ""
}

/// Puts a span's content into `m`: each item's stored bytes and how it is shown.
fn put_content(m: &mut Map<String, Json>, items: &[(&[u8], Json)]) {
    let mut system = Vec::new();
    let mut tools = Vec::new();
    let mut input = Vec::new();
    let mut output = Vec::new();
    for (b, v) in items {
        match item_tag(b) {
            "system" => system.push(v.clone()),
            "tool_def" => tools.push(v.clone()),
            "in" => input.push(v.clone()),
            "out" => output.push(v.clone()),
            "tool" => {
                m.insert("tool_call".into(), v.clone());
            }
            "input_value" => {
                m.insert("input_value".into(), v.clone());
            }
            "output_value" => {
                m.insert("output_value".into(), v.clone());
            }
            _ => {}
        }
    }
    if let Some(s) = system.pop() {
        m.insert("system".into(), s);
    }
    for (k, v) in [
        ("tool_definitions", tools),
        ("input", input),
        ("output", output),
    ] {
        if !v.is_empty() {
            m.insert(k.into(), Json::Array(v));
        }
    }
}

/// A content item as shown: its fields without the internal `t` tag, with `type`.
#[must_use]
pub fn clean_item(b: &[u8]) -> Json {
    let mut v: Json = serde_json::from_slice(b).unwrap_or(Json::Null);
    if let Json::Object(o) = &mut v {
        let t = o.remove("t");
        let ty = match t.as_ref().and_then(Json::as_str) {
            Some("in" | "out") => "message",
            Some("tool_def") => "tool_definition",
            Some("tool") => "tool_call",
            Some(other) => other,
            None => "unknown",
        };
        o.retain(|_, x| !x.is_null());
        let mut out = Map::new();
        out.insert("type".into(), json!(ty));
        out.extend(std::mem::take(o));
        return Json::Object(out);
    }
    v
}

/// One span with its content inline as a JSON line (export form), newline included.
pub fn write_span_line(out: &mut Vec<u8>, s: &SharedSpan, cache: &mut CleanCache) {
    let start = out.len();
    let _ = serde_json::to_writer(&mut *out, &Json::Object(span_head(&s.rec)));
    if out.len() > start && out.last() == Some(&b'}') {
        out.pop();
        write_content(out, &s.items, cache, true);
        out.push(b'}');
    }
    out.push(b'\n');
}

impl Gathered {
    /// A span with content as indexes into `content`.
    fn span_refs(&self, r: &SpanRecord, refs: &[u32]) -> Json {
        let mut m = span_head(r);
        let items: Vec<(&[u8], Json)> =
            refs.iter().map(|&i| (self.bytes_of(i), json!(i))).collect();
        put_content(&mut m, &items);
        Json::Object(m)
    }

    /// One entry of the content table.
    fn content_item(&self, i: u32) -> Json {
        let mut v = clean_item(self.bytes_of(i));
        if let (Json::Object(o), Some(info)) = (&mut v, self.info.get(i as usize)) {
            o.insert("id".into(), json!(to_hex(&info.hash)));
        }
        v
    }

    /// The content table.
    fn content(&self) -> Json {
        Json::Array(
            (0..self.items.len())
                .map(|i| self.content_item(u32::try_from(i).unwrap_or(u32::MAX)))
                .collect(),
        )
    }

    /// Rebuilds conversations from the spans' message lists, in time order. A span whose
    /// input continues a thread extends it; otherwise it starts a new thread (a sub-agent,
    /// a new conversation, or a history that was compacted). Each thread lists content
    /// indexes.
    #[must_use]
    pub fn threads(&self) -> Vec<Vec<u32>> {
        self.threads_by_span()
            .into_iter()
            .map(|t| t.into_iter().map(|m| m.0).collect())
            .collect()
    }

    /// [`Gathered::threads`], each message with the span that added it to its thread
    /// and that span's own item for it: (item shown, span index, the span's item). The
    /// item shown is the first one seen of that message, maybe from another span.
    ///
    /// A span whose only content is one user message (a prompt record: sources such as
    /// Codex log the prompts without the history) goes on the thread of the prompts
    /// before it, so a chat recorded that way is one conversation. The same prompt again
    /// is shown again, unless it is a second record of the same turn: both carry the same
    /// prompt or turn id, or, when either has none, they started within 2 seconds of each
    /// other (a span and a log event of one turn).
    #[allow(
        clippy::too_many_lines,
        reason = "one pass over the spans, prompts and calls side by side"
    )]
    fn threads_by_span(&self) -> Vec<Vec<(u32, usize, u32)>> {
        struct Thread {
            keys: Vec<[u8; 16]>,
            msgs: Vec<(u32, usize, u32)>,
        }
        let mut threads: Vec<Thread> = Vec::new();
        let mut prompts: Option<usize> = None;
        let mut first_of: HashMap<[u8; 16], u32> = HashMap::new();
        let turns: Vec<Turn> = self.spans.iter().map(|(r, _)| Turn::of(r)).collect();
        for (si, (_, refs)) in self.spans.iter().enumerate() {
            let mut input = Vec::new();
            let mut output = Vec::new();
            for &i in refs {
                let Some(info) = self.info.get(i as usize) else {
                    continue;
                };
                match info.tag {
                    "in" => input.push(i),
                    "out" => output.push(i),
                    _ => {}
                }
            }
            if input.is_empty() && output.is_empty() {
                continue;
            }
            let mut keyed = |list: &[u32]| -> Vec<([u8; 16], u32, u32)> {
                list.iter()
                    .filter_map(|&i| {
                        let k = self.info.get(i as usize)?.key?;
                        Some((k, *first_of.entry(k).or_insert(i), i))
                    })
                    .collect()
            };
            let ins = keyed(&input);
            let outs = keyed(&output);
            let prompt_only = outs.is_empty()
                && ins.len() == 1
                && input.len() == 1
                && self.info.get(input[0] as usize).is_some_and(|x| x.user);
            if prompt_only {
                let (k, i, own) = ins[0];
                let seen = threads.iter().any(|t| {
                    t.keys
                        .iter()
                        .zip(&t.msgs)
                        .any(|(x, m)| *x == k && turns[m.1].same(&turns[si]))
                });
                if seen {
                    continue;
                }
                let t = prompts.unwrap_or_else(|| {
                    threads.push(Thread {
                        keys: Vec::new(),
                        msgs: Vec::new(),
                    });
                    threads.len() - 1
                });
                prompts = Some(t);
                let th = &mut threads[t];
                th.keys.push(k);
                th.msgs.push((i, si, own));
                continue;
            }
            // A replay (a retry, or the same call reported twice) adds nothing.
            let replay = threads.iter().any(|t| {
                ins.len() + outs.len() <= t.keys.len()
                    && ins
                        .iter()
                        .chain(&outs)
                        .zip(&t.keys)
                        .all(|((a, _, _), b)| a == b)
            });
            if replay {
                continue;
            }
            let best = threads
                .iter()
                .enumerate()
                .filter(|(_, t)| {
                    !t.keys.is_empty()
                        && t.keys.len() <= ins.len()
                        && t.keys.iter().zip(&ins).all(|(a, (b, _, _))| a == b)
                })
                .max_by_key(|(_, t)| t.keys.len())
                .map(|(i, _)| i);
            let t = if let Some(i) = best {
                i
            } else {
                threads.push(Thread {
                    keys: Vec::new(),
                    msgs: Vec::new(),
                });
                threads.len() - 1
            };
            let th = &mut threads[t];
            for (k, i, own) in ins.iter().skip(th.keys.len()).chain(&outs) {
                th.keys.push(*k);
                th.msgs.push((*i, si, *own));
            }
        }
        threads.into_iter().map(|t| t.msgs).collect()
    }

    /// The trace view.
    #[must_use]
    pub fn trace_json(&self) -> Json {
        let mut s = TraceSummary::default();
        for (r, _) in &self.spans {
            s.add(r, &Meta::of(r));
        }
        json!({
            "trace": s.to_json(),
            "spans": self.spans.iter().map(|(r, refs)| self.span_refs(r, refs)).collect::<Vec<_>>(),
            "content": self.content(),
            "threads": self.threads().into_iter().map(|m| json!({"messages": m})).collect::<Vec<_>>(),
        })
    }

    /// Per-trace summaries in time order.
    fn trace_summaries(&self) -> Vec<TraceSummary> {
        let mut by: HashMap<[u8; 16], TraceSummary> = HashMap::new();
        for (r, _) in &self.spans {
            by.entry(r.trace_id).or_default().add(r, &Meta::of(r));
        }
        let mut v: Vec<TraceSummary> = by.into_values().collect();
        v.sort_by(|a, b| {
            a.totals
                .start
                .cmp(&b.totals.start)
                .then_with(|| a.trace_id.cmp(&b.trace_id))
        });
        v
    }

    /// The session view.
    #[must_use]
    pub fn session_json(&self, session: &str) -> Json {
        let mut s = SessionSummary::default();
        for (r, _) in &self.spans {
            s.add(r, &Meta::of(r));
        }
        session.clone_into(&mut s.session);
        json!({
            "session": s.to_json(),
            "traces": self.trace_summaries().iter().map(TraceSummary::to_json).collect::<Vec<_>>(),
            "spans": self.spans.iter().map(|(r, refs)| self.span_refs(r, refs)).collect::<Vec<_>>(),
            "content": self.content(),
            "threads": self.threads().into_iter().map(|m| json!({"messages": m})).collect::<Vec<_>>(),
        })
    }

    /// One page of the session view ([`Gathered::page`]): the session's totals, traces and
    /// threads as in the whole view, but only the spans of the page's traces, the content
    /// they refer to, and in each thread the messages those spans added to it. Threads
    /// keep their place on every page, so the pages' threads put side by side give the
    /// whole conversations.
    ///
    /// # Errors
    ///
    /// When the page's answer would pass the bound.
    pub fn session_page_json(&self, session: &str) -> qulight_store::Result<Json> {
        let mut s = SessionSummary::default();
        for (r, _) in &self.spans {
            s.add(r, &Meta::of(r));
        }
        session.clone_into(&mut s.session);
        let on_page: Vec<bool> = self
            .spans
            .iter()
            .map(|(r, _)| self.rank_of(&r.trace_id).is_some())
            .collect();
        // Page items get their own numbers, in order of first use.
        let mut local: HashMap<u32, u32> = HashMap::new();
        let mut order: Vec<u32> = Vec::new();
        let mut num = |i: u32| -> u32 {
            *local.entry(i).or_insert_with(|| {
                order.push(i);
                u32::try_from(order.len() - 1).unwrap_or(u32::MAX)
            })
        };
        let mut bytes = 0usize;
        let mut spans = Vec::new();
        for ((r, refs), _) in self.spans.iter().zip(&on_page).filter(|(_, on)| **on) {
            let mut m = span_head(r);
            let items: Vec<(&[u8], Json)> = refs
                .iter()
                .map(|&i| (self.bytes_of(i), json!(num(i))))
                .collect();
            put_content(&mut m, &items);
            bytes = bytes.saturating_add(r.attrs.len() + SPAN_BYTES + refs.len() * REF_BYTES);
            spans.push(Json::Object(m));
        }
        let threads: Vec<Json> = self
            .threads_by_span()
            .into_iter()
            .map(|t| {
                let msgs: Vec<u32> = t
                    .into_iter()
                    .filter(|m| on_page.get(m.1).copied().unwrap_or(false))
                    .map(|(shown, _, own)| {
                        // The first record of a message may be on an earlier page.
                        num(if self.bytes_of(shown).is_empty() {
                            own
                        } else {
                            shown
                        })
                    })
                    .collect();
                bytes = bytes.saturating_add(msgs.len() * REF_BYTES);
                json!({ "messages": msgs })
            })
            .collect();
        for &i in &order {
            bytes = bytes.saturating_add(self.bytes_of(i).len() + ITEM_BYTES);
        }
        if bytes > self.limit {
            return Err(self.too_large());
        }
        let content: Vec<Json> = order.iter().map(|&i| self.content_item(i)).collect();
        Ok(json!({
            "session": s.to_json(),
            "traces": self.trace_summaries().iter().map(TraceSummary::to_json).collect::<Vec<_>>(),
            "spans": spans,
            "content": content,
            "threads": threads,
        }))
    }

    /// A Markdown transcript: the conversation(s) in order, then a table of spans.
    ///
    /// # Errors
    ///
    /// When the transcript passes the bound: a message shared by several threads (calls
    /// that start from one history and go different ways) is written once per thread, so
    /// the size is checked as it is written.
    pub fn markdown(&self, title: &str) -> qulight_store::Result<String> {
        let mut s = SessionSummary::default();
        for (r, _) in &self.spans {
            s.add(r, &Meta::of(r));
        }
        let t = &s.totals;
        let mut out = String::with_capacity(4096);
        let _ = writeln!(out, "# {title}\n");
        let _ = writeln!(
            out,
            "- Time: {} to {} ({:.1} s)\n- Traces: {}, spans: {}, model calls: {}, errors: {}\n- Tokens: {} in, {} out ({} cache read, {} cache write)\n- Cost: {}",
            format_time(t.start),
            format_time(t.end),
            ms(t.end.saturating_sub(t.start)) / 1000.0,
            s.traces.len(),
            t.spans,
            t.llm_calls,
            t.errors,
            t.tokens[0],
            t.tokens[1],
            t.tokens[2],
            t.tokens[3],
            markdown_cost(t)
        );
        if !t.models.list().is_empty() {
            let _ = writeln!(out, "- Models: {}", t.models.list().join(", "));
        }
        let threads = self.threads();
        let mut system_shown = false;
        for (n, thread) in threads.iter().enumerate() {
            if threads.len() > 1 {
                let _ = writeln!(out, "\n## Conversation {}\n", n + 1);
            } else {
                let _ = writeln!(out, "\n## Conversation\n");
            }
            if !system_shown && let Some(sys) = self.items.iter().find(|b| item_tag(b) == "system")
            {
                let v = clean_item(sys);
                let _ = writeln!(out, "**system**\n");
                write_parts(&mut out, v.get("parts"));
                system_shown = true;
            }
            for &i in thread {
                let v = clean_item(self.bytes_of(i));
                let role = v.get("role").and_then(Json::as_str).unwrap_or("message");
                match v.get("name").and_then(Json::as_str) {
                    Some(name) => {
                        let _ = writeln!(out, "**{role}** ({name})\n");
                    }
                    None => {
                        let _ = writeln!(out, "**{role}**\n");
                    }
                }
                write_parts(&mut out, v.get("parts"));
                if out.len() > self.limit {
                    return Err(self.too_large());
                }
            }
        }
        let _ = writeln!(
            out,
            "\n## Spans\n\n| Start | Kind | Name | Model | Tokens in/out | Cost USD | Status |\n|---|---|---|---|---|---|---|"
        );
        for (r, _) in &self.spans {
            let _ = writeln!(
                out,
                "| {} | {} | {} | {} | {}/{} | {} | {} |",
                format_time(r.start),
                r.kind,
                cell(&r.name),
                cell(&r.model),
                r.tokens[0],
                r.tokens[1],
                if r.cost_known() {
                    format!("{:.6}", r.cost)
                } else if r.flags & FLAG_MISSING_USAGE != 0 {
                    "usage missing".to_owned()
                } else {
                    "no price".to_owned()
                },
                span_status(r)
            );
            if out.len() > self.limit {
                return Err(self.too_large());
            }
        }
        Ok(out)
    }
}

fn span_status(r: &SpanRecord) -> String {
    let mut out = status_name(r.status).to_owned();
    if r.status != 2 && !r.attrs.contains("gen_ai.client.retry") {
        return out;
    }
    let Ok(v) = serde_json::from_str::<Json>(&r.attrs) else {
        return out;
    };
    let attrs = &v["attributes"];
    for field in [
        &v["error_type"],
        &attrs["qulight.error.code"],
        &attrs["qulight.error.summary"],
        &attrs["http.response.status_code"],
        &attrs["http.status_code"],
    ] {
        if let Some(text) = field.as_str() {
            let short: String = text.chars().filter(|c| !c.is_control()).take(100).collect();
            if !short.is_empty() {
                let _ = write!(out, " / {}", cell(&short));
            }
        } else if let Some(code) = field.as_u64() {
            let _ = write!(out, " / HTTP {code}");
        }
    }
    let delays: Vec<_> = v["events"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|e| e["name"] == "gen_ai.client.retry")
        .filter_map(|e| e["attributes"]["retry.delay_ms"].as_u64())
        .take(32)
        .map(|d| format!("{d} ms"))
        .collect();
    if !delays.is_empty() {
        let _ = write!(out, " / retries {} ({})", delays.len(), delays.join(", "));
    }
    out
}

fn cell(s: &str) -> String {
    s.replace('|', "\\|").replace('\n', " ")
}

/// Longest text shown per part in a transcript.
const MAX_PART_CHARS: usize = 20_000;

fn write_parts(out: &mut String, parts: Option<&Json>) {
    let Some(Json::Array(parts)) = parts else {
        out.push('\n');
        return;
    };
    for p in parts {
        let ty = p.get("type").and_then(Json::as_str).unwrap_or("");
        match ty {
            "text" | "reasoning" => {
                let text = p.get("text").and_then(Json::as_str).unwrap_or("");
                let text = clip(text);
                if ty == "reasoning" {
                    let _ = writeln!(out, "> (reasoning) {}\n", text.replace('\n', "\n> "));
                } else {
                    let _ = writeln!(out, "{text}\n");
                }
            }
            "tool_call" => {
                let name = p.get("name").and_then(Json::as_str).unwrap_or("tool");
                let args = p.get("arguments").map_or_default(Json::to_string);
                let _ = writeln!(
                    out,
                    "Tool call `{name}`:\n\n```json\n{}\n```\n",
                    clip(&args)
                );
            }
            "tool_result" => {
                let resp = match p.get("response") {
                    Some(Json::String(s)) => s.clone(),
                    Some(v) => v.to_string(),
                    None => String::new(),
                };
                let _ = writeln!(out, "Tool result:\n\n```\n{}\n```\n", clip(&resp));
            }
            other => {
                let _ = writeln!(out, "({other} part)\n");
            }
        }
    }
}

fn clip(s: &str) -> String {
    if s.chars().count() <= MAX_PART_CHARS {
        return s.to_owned();
    }
    let mut t: String = s.chars().take(MAX_PART_CHARS).collect();
    t.push_str(" [...]");
    t
}
