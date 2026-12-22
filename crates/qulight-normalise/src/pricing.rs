//! Model price table and cost computation.
//!
//! The table is data, not code: `data/prices.json` in this crate, embedded at build time
//! and parsed on first use. A deployment can load its own table with
//! [`PriceTable::from_json`] and pass it to [`crate::Normaliser::with_prices`].
//!
//! # Updating prices
//!
//! 1. Open the provider's pricing page (each entry's `source` field holds the URL).
//! 2. For a price change, add a new entry with the same `id` and a `valid_from` date
//!    (`YYYY-MM-DD`, UTC) instead of editing the old one, so spans from before the change
//!    keep their old price. For a new model, add an entry without `valid_from` (it then
//!    applies to all dates); put other API spellings of the same model in `aliases`.
//! 3. Set `checked` to the date you read the page.
//! 4. Run `cargo test -p qulight-normalise`: the table tests check that every entry
//!    parses, that ids are unique per date and that prices are not negative.
//!
//! # Overriding or extending prices without a rebuild
//!
//! Write a JSON file in the same format as `data/prices.json` holding only the entries to
//! change or add (`{"models":[{"id":"my-model","input":1,"output":2}]}`; `source` and
//! `checked` are optional there). Read it at start-up and build the table with
//! [`PriceTable::bundled_with_overrides`], then pass it to
//! [`crate::Normaliser::with_prices`]. An entry with the same `id` and `valid_from` as a
//! bundled one replaces it; anything else is added, so a private or self-hosted model, a
//! negotiated rate or a newer price works the day it applies. To change a bundled price
//! only from a date on, give the override a `valid_from`. The host application decides where
//! the file lives (a `prices` path in its config is the natural place).
//!
//! # Hosts
//!
//! The same open-weight model costs different amounts on different hosts. An entry can
//! carry `"host": "api.groq.com"` (the API host, as in `server.address` or the base URL);
//! it is then used first for spans sent to that host. Next come entries whose `provider`
//! matches the span's provider, then entries for the model alone. Host-qualified entries
//! in custom tables require the matching host. Provider overrides are isolated by provider.
//! See [`PriceTable::lookup_for`].
//!
//! Prices are USD per million tokens, standard tier, text tokens. Not modelled: batch and
//! flex tiers, priority tiers, regional and data-residency uplifts, Bedrock and Vertex
//! partner pricing, audio and image token prices, cache storage per hour (Gemini) and tool
//! fees (web search, code execution).

use std::sync::OnceLock;

use serde_json::Value as Json;

use crate::model::{Cost, CostSource, Usage};
use crate::util::{parse_date, unix_nanos_to_days};

const BUNDLED: &str = include_str!("../data/prices.json");

/// Prices that apply above an input size (whole request).
#[derive(Debug, Clone, PartialEq)]
pub struct LongContextPrice {
    /// The tier applies when total input tokens are above this.
    pub above_input_tokens: u64,
    /// Input price.
    pub input: f64,
    /// Output price.
    pub output: f64,
    /// Cache read price; `None` falls back to the base cache read price.
    pub cache_read: Option<f64>,
    /// Short cache write price; `None` falls back to the base price.
    pub cache_write: Option<f64>,
    /// Long cache write price; `None` falls back to the base price.
    pub cache_write_long: Option<f64>,
}

/// One model's prices, USD per million tokens.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelPrice {
    /// True for entries loaded from the embedded table.
    pub bundled: bool,
    /// Canonical model id.
    pub id: String,
    /// Provider (OTel `gen_ai.provider.name` value).
    pub provider: String,
    /// API host this price is for (`api.groq.com`), lowercase, no scheme or port. `None`
    /// means the price is not tied to one host.
    pub host: Option<String>,
    /// Other ids that mean the same model.
    pub aliases: Vec<String>,
    /// First day the price applies, as days since 1970-01-01.
    pub valid_from_days: i64,
    /// Input (uncached).
    pub input: f64,
    /// Output (reasoning included).
    pub output: f64,
    /// Cache read; `None` means no discount (charged as input).
    pub cache_read: Option<f64>,
    /// Short-TTL cache write; `None` means charged as input.
    pub cache_write: Option<f64>,
    /// Long-TTL cache write; `None` falls back to the short write price.
    pub cache_write_long: Option<f64>,
    /// The long TTL (`1h`, `12h`).
    pub cache_write_long_ttl: Option<String>,
    /// Long-context tier.
    pub long_context: Option<LongContextPrice>,
    /// Where the price was read.
    pub source: String,
    /// When it was read.
    pub checked: String,
}

/// A price table problem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PriceTableError(pub String);

impl std::fmt::Display for PriceTableError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "price table: {}", self.0)
    }
}

impl std::error::Error for PriceTableError {}

/// A set of model prices.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PriceTable {
    entries: Vec<ModelPrice>,
}

fn f(o: &Json, key: &str) -> Option<f64> {
    o.get(key).and_then(Json::as_f64)
}

fn price(o: &Json, key: &str, id: &str) -> Result<f64, PriceTableError> {
    let v = f(o, key).ok_or_else(|| PriceTableError(format!("{id}: `{key}` missing")))?;
    if v.is_finite() && v >= 0.0 {
        Ok(v)
    } else {
        Err(PriceTableError(format!(
            "{id}: `{key}` must be a non-negative number"
        )))
    }
}

fn opt_price(o: &Json, key: &str, id: &str) -> Result<Option<f64>, PriceTableError> {
    match o.get(key) {
        None | Some(Json::Null) => Ok(None),
        Some(_) => price(o, key, id).map(Some),
    }
}

fn text(o: &Json, key: &str) -> String {
    o.get(key)
        .and_then(Json::as_str)
        .unwrap_or_default()
        .to_owned()
}

impl PriceTable {
    /// The table shipped with this crate (`data/prices.json`).
    ///
    /// # Panics
    ///
    /// Never in practice: the bundled table is checked by the crate's tests. If it were
    /// broken an empty table is returned instead.
    #[must_use]
    pub fn bundled() -> &'static Self {
        static TABLE: OnceLock<PriceTable> = OnceLock::new();
        TABLE.get_or_init(|| {
            let mut table = Self::from_json(BUNDLED).unwrap_or_default();
            for entry in &mut table.entries {
                entry.bundled = true;
            }
            table
        })
    }

    /// Parses a table in the `data/prices.json` format.
    ///
    /// # Errors
    ///
    /// When the text is not JSON or an entry lacks `id`, `input`, `output` or a valid
    /// `valid_from` date, or a price is negative.
    pub fn from_json(text_in: &str) -> Result<Self, PriceTableError> {
        let root: Json =
            serde_json::from_str(text_in).map_err(|e| PriceTableError(e.to_string()))?;
        let models = root
            .get("models")
            .and_then(Json::as_array)
            .ok_or_else(|| PriceTableError("`models` array missing".into()))?;
        let mut entries = Vec::with_capacity(models.len());
        for m in models {
            let id = text(m, "id");
            if id.is_empty() {
                return Err(PriceTableError("entry without `id`".into()));
            }
            let valid_from = m
                .get("valid_from")
                .and_then(Json::as_str)
                .unwrap_or("1970-01-01");
            let valid_from_days = parse_date(valid_from)
                .ok_or_else(|| PriceTableError(format!("{id}: bad `valid_from` {valid_from}")))?;
            let long_context = match m.get("long_context") {
                Some(lc @ Json::Object(_)) => Some(LongContextPrice {
                    above_input_tokens: lc
                        .get("above_input_tokens")
                        .and_then(Json::as_u64)
                        .ok_or_else(|| {
                            PriceTableError(format!(
                                "{id}: long_context.above_input_tokens missing"
                            ))
                        })?,
                    input: price(lc, "input", &id)?,
                    output: price(lc, "output", &id)?,
                    cache_read: opt_price(lc, "cache_read", &id)?,
                    cache_write: opt_price(lc, "cache_write", &id)?,
                    cache_write_long: opt_price(lc, "cache_write_long", &id)?,
                }),
                _ => None,
            };
            entries.push(ModelPrice {
                bundled: false,
                aliases: m
                    .get("aliases")
                    .and_then(Json::as_array)
                    .map_or_default(|a| {
                        a.iter()
                            .filter_map(Json::as_str)
                            .map(str::to_ascii_lowercase)
                            .collect()
                    }),
                provider: text(m, "provider").to_ascii_lowercase(),
                host: match m.get("host") {
                    None | Some(Json::Null) => None,
                    Some(h) => Some(
                        h.as_str()
                            .map(normalise_host)
                            .filter(|h| !h.is_empty())
                            .ok_or_else(|| PriceTableError(format!("{id}: bad `host`")))?,
                    ),
                },
                valid_from_days,
                input: price(m, "input", &id)?,
                output: price(m, "output", &id)?,
                cache_read: opt_price(m, "cache_read", &id)?,
                cache_write: opt_price(m, "cache_write", &id)?,
                cache_write_long: opt_price(m, "cache_write_long", &id)?,
                cache_write_long_ttl: m
                    .get("cache_write_long_ttl")
                    .and_then(Json::as_str)
                    .map(str::to_owned),
                long_context,
                source: text(m, "source"),
                checked: text(m, "checked"),
                id: id.to_ascii_lowercase(),
            });
        }
        Ok(Self { entries })
    }

    /// Replaces rates for the same model, host, provider and effective date.
    /// A generic override can still replace the bundled default for a model.
    #[must_use]
    pub fn merged_with(mut self, overrides: Self) -> Self {
        for o in overrides.entries {
            match self.entries.iter_mut().find(|e| {
                e.id == o.id
                    && e.host == o.host
                    && e.valid_from_days == o.valid_from_days
                    && (e.provider == o.provider || (e.bundled && o.provider.is_empty()))
            }) {
                Some(slot) => *slot = o,
                None => self.entries.push(o),
            }
        }
        self
    }

    /// The bundled table with the entries of `overrides_json` applied on top. The text uses
    /// the `data/prices.json` format and may hold only the entries to change or add, so a
    /// deployment can fix or extend prices from a config file without a rebuild. See
    /// [`merged_with`](Self::merged_with) for the merge rule.
    ///
    /// # Errors
    ///
    /// When `overrides_json` is not a valid table (see [`from_json`](Self::from_json)).
    pub fn bundled_with_overrides(overrides_json: &str) -> Result<Self, PriceTableError> {
        Ok(Self::bundled()
            .clone()
            .merged_with(Self::from_json(overrides_json)?))
    }

    /// All entries.
    #[must_use]
    pub fn entries(&self) -> &[ModelPrice] {
        &self.entries
    }

    /// Finds the price for a model name as sent by any source, in force at `at_unix_nano`
    /// (0 means "latest"), ignoring where the model runs. Same as
    /// [`lookup_for`](Self::lookup_for) with no host and no provider.
    #[must_use]
    pub fn lookup(&self, model: &str, at_unix_nano: u64) -> Option<&ModelPrice> {
        self.lookup_for(model, None, None, at_unix_nano)
    }

    /// Finds the price for a model as served by a host and provider. The same open-weight
    /// model costs different amounts on different hosts, so the order is:
    ///
    /// 1. an entry for this API host (`host` from `server.address` or the base URL) and model;
    /// 2. an entry for this provider (`gen_ai.provider.name` / `gen_ai.system`) and model;
    /// 3. an entry for the model alone. Entries tied to a host are never used here: a
    ///    host price is not guessed for a span that does not say where it ran.
    ///
    /// Each step tries the literal model before [`normalise_model`]. An exact id
    /// or alias match wins, else the longest id that the name starts with, as long as the rest
    /// is not a version number (`claude-opus-4` does not match `claude-opus-4-8`). `host` may
    /// be a bare host, `host:port` or a URL; `provider` is as normalised on the span.
    #[must_use]
    pub fn lookup_for(
        &self,
        model: &str,
        host: Option<&str>,
        provider: Option<&str>,
        at_unix_nano: u64,
    ) -> Option<&ModelPrice> {
        let name = normalise_model(model);
        if name.is_empty() {
            return None;
        }
        let day = if at_unix_nano == 0 {
            i64::MAX
        } else {
            unix_nanos_to_days(at_unix_nano)
        };
        let host = host.map(normalise_host).filter(|h| !h.is_empty());
        let provider = provider
            .map(|p| p.trim().to_ascii_lowercase())
            .filter(|p| !p.is_empty());
        let raw = model.trim();
        let find = |allowed: &dyn Fn(&ModelPrice) -> bool| self.find(raw, &name, day, allowed);
        if let Some(h) = &host
            && let Some(e) = find(&|e| {
                e.host.as_deref() == Some(h)
                    && (e.bundled
                        || e.provider.is_empty()
                        || provider.as_ref().is_none_or(|p| *p == e.provider))
            })
        {
            return Some(e);
        }
        if let Some(p) = &provider
            && let Some(e) = find(&|e| e.provider == *p && (e.host.is_none() || e.bundled))
        {
            return Some(e);
        }
        find(&|e| e.host.is_none() && (e.bundled || e.provider.is_empty()))
    }

    /// The best entry among those `allowed` for a normalised model name.
    fn find(
        &self,
        raw: &str,
        name: &str,
        day: i64,
        allowed: &dyn Fn(&ModelPrice) -> bool,
    ) -> Option<&ModelPrice> {
        let name = name.to_owned();
        let matches = |e: &ModelPrice| e.id == name || e.aliases.contains(&name);
        // The entry in force on `day`; a span older than every entry gets the earliest.
        let in_force = |pred: &dyn Fn(&ModelPrice) -> bool| {
            let candidates = || self.entries.iter().filter(|e| allowed(e) && pred(e));
            candidates()
                .filter(|e| e.valid_from_days <= day)
                .max_by_key(|e| e.valid_from_days)
                .or_else(|| candidates().min_by_key(|e| e.valid_from_days))
        };
        if !raw.eq_ignore_ascii_case(&name)
            && let Some(e) = in_force(&|e| {
                e.id.eq_ignore_ascii_case(raw)
                    || e.aliases
                        .iter()
                        .any(|alias| alias.eq_ignore_ascii_case(raw))
            })
        {
            return Some(e);
        }
        if let Some(e) = in_force(&matches) {
            return Some(e);
        }
        // Prefix match: the longest id or alias the name starts with.
        let prefix_len = |e: &ModelPrice| -> usize {
            if !allowed(e) {
                return 0;
            }
            std::iter::once(&e.id)
                .chain(e.aliases.iter())
                .filter(|k| {
                    name.strip_prefix(k.as_str()).is_some_and(|rest| {
                        rest.starts_with('-')
                            && !rest[1..].starts_with(|c: char| c.is_ascii_digit())
                    })
                })
                .map(String::len)
                .max()
                .unwrap_or(0)
        };
        let best = self.entries.iter().map(prefix_len).max().unwrap_or(0);
        if best == 0 {
            return None;
        }
        in_force(&|e: &ModelPrice| prefix_len(e) == best)
    }

    /// Computes the cost of one call from canonical usage (input includes cache tokens).
    /// `None` when the model is not in the table or usage has no counts.
    #[must_use]
    pub fn cost(&self, model: &str, usage: &Usage, at_unix_nano: u64) -> Option<Cost> {
        self.cost_for(model, None, None, usage, at_unix_nano)
    }

    /// Like [`cost`](Self::cost) but with the host and provider the call went to, so a
    /// host-specific price is used (see [`lookup_for`](Self::lookup_for)).
    #[must_use]
    pub fn cost_for(
        &self,
        model: &str,
        host: Option<&str>,
        provider: Option<&str>,
        usage: &Usage,
        at_unix_nano: u64,
    ) -> Option<Cost> {
        if usage.input_tokens.is_none() && usage.output_tokens.is_none() {
            return None;
        }
        match self.lookup_for(model, host, provider, at_unix_nano) {
            // Partner hosts set their own rates. Avoid silently quoting a direct
            // vendor's price for an Azure or Bedrock deployment.
            Some(p)
                if p.host.is_none()
                    && !p.provider.is_empty()
                    && provider.is_some_and(|v| {
                        matches!(
                            v,
                            "aws.bedrock"
                                | "bedrock"
                                | "azure.ai.openai"
                                | "azure.ai.inference"
                                | "azure"
                        ) && !p.provider.eq_ignore_ascii_case(v)
                    }) =>
            {
                None
            }
            Some(p) => Some(p.cost(usage)),
            None => local_runtime_cost(model, host, provider),
        }
    }
}

/// Providers that run models on the user's own machine (`gen_ai.provider.name` as
/// normalised on the span). Their calls cost nothing per token.
const LOCAL_RUNTIMES: &[&str] = &["ollama", "lm_studio"];

/// Zero cost for a call to a local runtime that the price table has no entry for (an entry,
/// say an override for your own hardware, still wins). Ollama's cloud models
/// (`gpt-oss:120b-cloud`) and its API on `ollama.com` run on Ollama's servers under a paid
/// plan, so they get no price rather than zero. Calls to a local runtime through the OpenAI
/// SDK carry the provider `openai`: those get no price, as nothing on the span tells a local
/// server from a proxy in front of a paid API.
fn local_runtime_cost(model: &str, host: Option<&str>, provider: Option<&str>) -> Option<Cost> {
    let provider = provider?.trim().to_ascii_lowercase();
    if !LOCAL_RUNTIMES.contains(&provider.as_str()) {
        return None;
    }
    let cloud = model.to_ascii_lowercase().contains("-cloud")
        || host.is_some_and(|h| {
            let h = normalise_host(h);
            h == "ollama.com" || h.ends_with(".ollama.com")
        });
    if cloud {
        return None;
    }
    Some(Cost {
        rates: None,
        total_usd: 0.0,
        input_usd: Some(0.0),
        output_usd: Some(0.0),
        cache_read_usd: Some(0.0),
        cache_write_usd: Some(0.0),
        source: CostSource::Computed(format!("local:{provider}")),
    })
}

impl ModelPrice {
    /// Cost of one call (canonical usage). Long-context prices apply to the whole call when
    /// its input is above the threshold; a long-context field that the table leaves out
    /// falls back to the base price.
    #[must_use]
    pub fn cost(&self, usage: &Usage) -> Cost {
        #[allow(
            clippy::cast_precision_loss,
            reason = "token counts are far below 2^52"
        )]
        let tok = |n: u64| n as f64 / 1_000_000.0;
        let input_total = usage.input_tokens.unwrap_or(0);
        let lc = self
            .long_context
            .as_ref()
            .filter(|lc| input_total > lc.above_input_tokens);
        let input_p = lc.map_or(self.input, |l| l.input);
        let output_p = lc.map_or(self.output, |l| l.output);
        let read_price = lc
            .and_then(|l| l.cache_read)
            .or(self.cache_read)
            .unwrap_or(input_p);
        let write_price = lc
            .and_then(|l| l.cache_write)
            .or(self.cache_write)
            .unwrap_or(input_p);
        let write_long_price = lc
            .and_then(|l| l.cache_write_long)
            .or(self.cache_write_long)
            .unwrap_or(write_price);
        let read = usage.cache_read_tokens.unwrap_or(0);
        let write = usage.cache_write_tokens.unwrap_or(0);
        let long = usage.cache_write_long_tokens.unwrap_or(0).min(write);
        let uncached = usage.uncached_input_tokens().unwrap_or(0);
        let input_usd = tok(uncached) * input_p;
        let output_usd = tok(usage.output_tokens.unwrap_or(0)) * output_p;
        let cache_read_usd = tok(read) * read_price;
        let cache_write_usd = tok(write - long) * write_price + tok(long) * write_long_price;
        Cost {
            rates: Some(Box::new(crate::model::Rates {
                bundled: self.bundled,
                provider: self.provider.clone(),
                checked: self.checked.clone(),
                input: input_p,
                output: output_p,
                read: (read > 0).then_some(read_price),
                write: (write > long).then_some(write_price),
                long: (long > 0).then_some(write_long_price),
            })),
            total_usd: input_usd + output_usd + cache_read_usd + cache_write_usd,
            input_usd: Some(input_usd),
            output_usd: Some(output_usd),
            cache_read_usd: Some(cache_read_usd),
            cache_write_usd: Some(cache_write_usd),
            source: CostSource::Computed(self.id.clone()),
        }
    }
}

/// Reduces an API host to the form used in the table: lowercase, without scheme, user info,
/// port, path or trailing dot. Accepts a bare host, `host:port` or a URL. A few well-known
/// alternate hosts of one service map to the table's host (`api.together.ai`).
#[must_use]
pub fn normalise_host(raw: &str) -> String {
    let mut h = raw.trim().to_ascii_lowercase();
    if let Some(i) = h.find("://") {
        h.drain(..i + 3);
    }
    if let Some(i) = h.find(['/', '?', '#']) {
        h.truncate(i);
    }
    if let Some(i) = h.rfind('@') {
        h.drain(..=i);
    }
    if !h.starts_with('[')
        && let Some(i) = h.rfind(':')
    {
        h.truncate(i);
    }
    while h.ends_with('.') {
        h.pop();
    }
    match h.as_str() {
        "api.together.ai" => "api.together.xyz".to_owned(),
        _ => h,
    }
}

/// Reduces a model name from any source to the price table's form: lowercase, without a
/// provider path (`openai/gpt-5`, `models/gemini-3-flash`), Bedrock region and vendor
/// prefixes (`us.anthropic.`), version suffixes (`-v1:0`, `@20250929`), the `[1m]` context
/// marker and a trailing date (`-20250929`, `-2025-08-07`).
#[must_use]
pub fn normalise_model(model: &str) -> String {
    let mut m = model.trim().to_ascii_lowercase();
    if let Some(i) = m.rfind('/') {
        m = m[i + 1..].to_owned();
    }
    for prefix in [
        "us.", "eu.", "apac.", "global.", "jp.", "au.", "ca.", "us-gov.",
    ] {
        if let Some(rest) = m.strip_prefix(prefix) {
            m = rest.to_owned();
            break;
        }
    }
    for prefix in ["anthropic.", "amazon.", "meta.", "openai.", "google."] {
        if let Some(rest) = m.strip_prefix(prefix) {
            m = rest.to_owned();
            break;
        }
    }
    if let Some(i) = m.find('@') {
        m.truncate(i);
    }
    if let Some(i) = m.find(':') {
        m.truncate(i);
    }
    if let Some(rest) = m.strip_suffix("[1m]") {
        m = rest.to_owned();
    }
    if let Some(rest) = m.strip_suffix("-v1").or_else(|| m.strip_suffix("-v2")) {
        m = rest.to_owned();
    }
    strip_date(&m).to_owned()
}

fn strip_date(m: &str) -> &str {
    let b = m.as_bytes();
    let digits = |s: &[u8]| s.iter().all(u8::is_ascii_digit);
    // -YYYYMMDD
    if b.len() > 9 && b[b.len() - 9] == b'-' && digits(&b[b.len() - 8..]) {
        return &m[..m.len() - 9];
    }
    // -YYYY-MM-DD
    if b.len() > 11
        && b[b.len() - 11] == b'-'
        && digits(&b[b.len() - 10..b.len() - 6])
        && b[b.len() - 6] == b'-'
        && digits(&b[b.len() - 5..b.len() - 3])
        && b[b.len() - 3] == b'-'
        && digits(&b[b.len() - 2..])
    {
        return &m[..m.len() - 11];
    }
    m
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::CacheConvention;

    #[test]
    fn custom_rates_match_displayed_ids_and_stay_in_scope() {
        let id = "global.openai.gpt-6-luna";
        for entry in [
            r#""id":"global.openai.gpt-6-luna""#,
            r#""id":"gpt-6-luna""#,
            r#""id":"internal","aliases":["global.openai.gpt-6-luna"]"#,
        ] {
            for host in ["", r#","host":"one.example""#] {
                let t=PriceTable::bundled_with_overrides(&format!(r#"{{"models":[{{{entry},"provider":"aws.bedrock","input":0.125,"output":0.5{host}}}]}}"#)).unwrap();
                let u = usage(1_000_000, 0, 0, 0, 0);
                let rate = |h, p, m| t.cost_for(m, Some(h), Some(p), &u, 0).map(|c| c.total_usd);
                assert_eq!(rate("one.example", "aws.bedrock", id), Some(0.125));
                assert_eq!(
                    rate("two.example", "aws.bedrock", id),
                    host.is_empty().then_some(0.125)
                );
                assert_eq!(rate("api.openai.com", "openai", "gpt-6-luna"), Some(0.20));
                assert_eq!(rate("one.example", "openai", "gpt-6-luna"), Some(0.20));
            }
        }
    }

    #[test]
    fn partner_cost_requires_a_matching_rate() {
        let usage = usage(1_000_000, 0, 0, 0, 0);
        let t = PriceTable::bundled();
        assert!(
            t.cost_for("gpt-4o", None, Some("aws.bedrock"), &usage, 0)
                .is_none()
        );
        let t = PriceTable::bundled_with_overrides(r#"{"models":[{"id":"gpt-4o","host":"bedrock.local","provider":"aws.bedrock","input":0.125,"output":1}]}"#).unwrap();
        let cost = t
            .cost_for(
                "gpt-4o",
                Some("bedrock.local"),
                Some("aws.bedrock"),
                &usage,
                0,
            )
            .unwrap();
        assert_eq!(cost.total_usd, 0.125);
        assert!(!cost.rates.unwrap().bundled);
    }

    fn usage(input: u64, output: u64, read: u64, write: u64, long: u64) -> Usage {
        Usage {
            input_tokens: Some(input),
            output_tokens: Some(output),
            cache_read_tokens: Some(read),
            cache_write_tokens: Some(write),
            cache_write_long_tokens: Some(long),
            reasoning_tokens: None,
            total_tokens: None,
            input_convention: CacheConvention::Included,
        }
    }

    #[test]
    fn bundled_table_parses_and_is_sane() {
        let t = PriceTable::from_json(BUNDLED).unwrap();
        assert!(t.entries().len() > 40);
        let mut seen = std::collections::HashSet::new();
        for e in t.entries() {
            assert!(
                seen.insert((e.id.clone(), e.host.clone(), e.valid_from_days)),
                "duplicate {}",
                e.id
            );
            assert!(!e.source.is_empty() && !e.checked.is_empty(), "{}", e.id);
            assert!(e.input >= 0.0 && e.output >= 0.0);
            if let Some(cr) = e.cache_read {
                assert!(cr <= e.input, "{} cache read above input", e.id);
            }
            if let (Some(w), Some(l)) = (e.cache_write, e.cache_write_long) {
                assert!(l >= w, "{} long write below short write", e.id);
            }
        }
    }

    #[test]
    fn every_bundled_entry_is_well_formed() {
        const PROVIDERS: [&str; 9] = [
            "anthropic",
            "openai",
            "gcp.gemini",
            "deepseek",
            "x_ai",
            "together",
            "groq",
            "fireworks",
            "aws.bedrock",
        ];
        let t = PriceTable::from_json(BUNDLED).unwrap();
        let mut owner: std::collections::HashMap<String, String> = std::collections::HashMap::new();
        let ids: std::collections::HashSet<&str> =
            t.entries().iter().map(|e| e.id.as_str()).collect();
        let good = |p: f64| p.is_finite() && p >= 0.0;
        for e in t.entries() {
            let id = &e.id;
            assert!(
                !id.is_empty()
                    && id.bytes().all(|b| b.is_ascii_lowercase()
                        || b.is_ascii_digit()
                        || b"-._".contains(&b)),
                "{id}: id must be lowercase without spaces"
            );
            assert!(
                PROVIDERS.contains(&e.provider.as_str()),
                "{id}: provider {}",
                e.provider
            );
            assert!(
                e.source.starts_with("https://"),
                "{id}: source must be an https URL"
            );
            assert!(
                parse_date(&e.checked).is_some_and(|d| d >= parse_date("2026-01-01").unwrap()),
                "{id}: `checked` must be a YYYY-MM-DD date"
            );
            assert!(good(e.input) && good(e.output), "{id}: bad price");
            assert!(
                e.input > 0.0 || e.output > 0.0,
                "{id}: free model needs an override, not an entry"
            );
            for p in [e.cache_read, e.cache_write, e.cache_write_long]
                .into_iter()
                .flatten()
            {
                assert!(good(p), "{id}: bad cache price");
            }
            assert_eq!(
                e.cache_write_long.is_some(),
                e.cache_write_long_ttl.is_some(),
                "{id}: cache_write_long and cache_write_long_ttl go together"
            );
            if let Some(lc) = &e.long_context {
                assert!(
                    lc.above_input_tokens >= 1000,
                    "{id}: long-context threshold"
                );
                assert!(
                    lc.input >= e.input && lc.output >= e.output,
                    "{id}: long tier cheaper than base"
                );
                for p in [lc.cache_read, lc.cache_write, lc.cache_write_long]
                    .into_iter()
                    .flatten()
                {
                    assert!(good(p), "{id}: bad long-context cache price");
                }
                if let Some(cr) = lc.cache_read {
                    assert!(cr <= lc.input, "{id}: long-context cache read above input");
                }
            }
            for a in &e.aliases {
                assert!(
                    a == &a.to_ascii_lowercase() && !a.is_empty(),
                    "{id}: alias {a}"
                );
                assert!(
                    !ids.contains(a.as_str()),
                    "{id}: alias {a} is another entry's id"
                );
                let prev = owner.entry(a.clone()).or_insert_with(|| id.clone());
                assert_eq!(prev, id, "alias {a} used by two models");
            }
            if let Some(h) = &e.host {
                assert_eq!(h, &normalise_host(h), "{id}: host form");
            }
            // Every entry must resolve to itself (or an entry with the same id), asking
            // for its host.
            assert_eq!(
                t.lookup_for(id, e.host.as_deref(), Some(&e.provider), 0)
                    .map(|m| m.id.as_str()),
                Some(id.as_str()),
                "{id}"
            );
        }
    }

    #[test]
    fn new_models_are_priced() {
        let t = PriceTable::bundled();
        let p = |m: &str| t.lookup(m, 0).expect("model in bundled table");
        assert!((p("gpt-4.1-nano-2025-04-14").input - 0.1).abs() < 1e-9);
        assert!((p("o4-mini").output - 4.4).abs() < 1e-9);
        assert!((p("o3-mini").cache_read.unwrap() - 0.55).abs() < 1e-9);
        assert!((p("o1").input - 15.0).abs() < 1e-9);
        assert!((p("gemini-4-carbon").output - 20.0).abs() < 1e-9);
        assert!((p("models/gemini-2.5-flash-lite").input - 0.1).abs() < 1e-9);
        assert!((p("grok-4.3").input - 1.25).abs() < 1e-9);
        assert!((p("deepseek-v4-pro").input - 1.32).abs() < 1e-9);
    }

    #[test]
    fn overrides_replace_and_extend() {
        let json = r#"{"models":[
            {"id":"gpt-5","input":1,"output":2},
            {"id":"my-model","aliases":["My-Alias"],"input":0.5,"output":1,"cache_read":0.05},
            {"id":"claude-sonnet-4-5","valid_from":"2030-01-01","input":9,"output":9}
        ]}"#;
        let base = PriceTable::bundled();
        let t = PriceTable::bundled_with_overrides(json).unwrap();
        assert_eq!(t.entries().len(), base.entries().len() + 2);
        assert!((t.lookup("gpt-5", 0).unwrap().input - 1.0).abs() < 1e-9);
        assert_eq!(t.lookup("my-alias", 0).unwrap().id, "my-model");
        // A dated override leaves the bundled price in force before its date.
        let before = 1_796_000_000_000_000_000; // 2026-11-29
        assert!((t.lookup("claude-sonnet-4-5", before).unwrap().input - 3.0).abs() < 1e-9);
        assert!((t.lookup("claude-sonnet-4-5", 0).unwrap().input - 9.0).abs() < 1e-9);
        assert!(PriceTable::bundled_with_overrides("nope").is_err());
    }

    /// Models run on the user's own machine (Ollama, LM Studio) cost nothing per token: the
    /// names these runtimes use must never pick up a hosted API's price.
    #[test]
    fn local_models_cost_zero_or_nothing() {
        let t = PriceTable::bundled();
        let names = [
            // Ollama library tags.
            "qwen2.5:0.5b",
            "qwen3:0.6b",
            "llama3.2:1b",
            "llama3.1:8b",
            "gemma3:270m",
            "gemma3:4b",
            "gpt-oss:20b",
            "gpt-oss:120b",
            "deepseek-r1:7b",
            "mistral:7b",
            "mistral-small3.2:24b",
            "phi4-mini:3.8b",
            "smollm2:135m",
            "nomic-embed-text:latest",
            // LM Studio model keys.
            "qwen2.5-0.5b-instruct",
            "openai/gpt-oss-20b",
            "openai/gpt-oss-120b",
            "meta-llama-3.1-8b-instruct",
            "llama-3.2-1b-instruct",
            "google/gemma-3-12b",
            "mistralai/mistral-small-3.2",
            "deepseek/deepseek-r1-0528-qwen3-8b",
            "qwen/qwen3-4b-2507",
        ];
        let u = usage(1_000, 100, 0, 0, 0);
        for name in names {
            for host in [Some("localhost:11434"), Some("127.0.0.1:1234"), None] {
                // Through the OpenAI SDK: no price (a local proxy to a paid API looks the same).
                assert_eq!(
                    t.cost_for(name, host, Some("openai"), &u, 0),
                    None,
                    "{name} on {host:?} got a price"
                );
                // Through the runtime's own API: zero.
                for local in ["ollama", "lm_studio"] {
                    let c = t.cost_for(name, host, Some(local), &u, 0).unwrap();
                    assert!(c.total_usd == 0.0, "{name} on {local}: {c:?}");
                    assert_eq!(c.source, CostSource::Computed(format!("local:{local}")));
                }
            }
        }
        // Ollama's cloud models run on its servers under a paid plan: no price, not zero.
        assert_eq!(
            t.cost_for("gpt-oss:120b-cloud", None, Some("ollama"), &u, 0),
            None
        );
        assert_eq!(
            t.cost_for(
                "gpt-oss:120b",
                Some("https://ollama.com"),
                Some("ollama"),
                &u,
                0
            ),
            None
        );
        // No usage, no cost.
        assert_eq!(
            t.cost_for("qwen2.5:0.5b", None, Some("ollama"), &Usage::default(), 0),
            None
        );
        // A price entry for a local model (to count your own hardware) wins over zero.
        let t = PriceTable::bundled_with_overrides(
            r#"{"models":[{"id":"qwen2.5","provider":"ollama","input":0.01,"output":0.02}]}"#,
        )
        .unwrap();
        let c = t
            .cost_for("qwen2.5:0.5b", None, Some("ollama"), &u, 0)
            .unwrap();
        assert!(c.total_usd > 0.0);
    }

    #[test]
    fn same_model_costs_differ_per_host() {
        let t = PriceTable::bundled();
        let price = |model: &str, host: Option<&str>, provider: Option<&str>| {
            let e = t.lookup_for(model, host, provider, 0);
            e.map(|e| (e.input, e.output))
        };
        // Together and Groq both serve gpt-oss-120b, at different prices.
        assert_eq!(
            price("openai/gpt-oss-120b", Some("api.together.xyz"), None),
            Some((0.15, 0.60))
        );
        assert_eq!(
            price("openai/gpt-oss-120b", Some("api.groq.com"), None),
            Some((0.33, 0.71))
        );
        // The host wins over a conflicting provider.
        assert_eq!(
            price(
                "openai/gpt-oss-120b",
                Some("api.groq.com"),
                Some("together")
            ),
            Some((0.33, 0.71))
        );
        // Without a host the provider decides; hosts are read from URLs and ports too.
        assert_eq!(
            price("gpt-oss-120b", None, Some("groq")),
            Some((0.33, 0.71))
        );
        assert_eq!(
            price("gpt-oss-120b", None, Some("together")),
            Some((0.15, 0.60))
        );
        assert_eq!(
            price(
                "gpt-oss-120b",
                Some("https://API.Together.ai:443/v1/"),
                None
            ),
            Some((0.15, 0.60))
        );
        // A host the table does not know falls back to the provider.
        assert_eq!(
            price("gpt-oss-120b", Some("proxy.internal"), Some("groq")),
            Some((0.33, 0.71))
        );
        // No host and no provider: host prices are never guessed.
        assert_eq!(price("gpt-oss-120b", None, None), None);
        assert_eq!(price("gpt-oss-120b", Some("proxy.internal"), None), None);
        // A host-less model still falls back to the model alone.
        let gpt5 = t.lookup("gpt-5", 0).unwrap();
        assert_eq!(
            t.lookup_for("gpt-5", Some("api.groq.com"), Some("azure.ai.openai"), 0),
            Some(gpt5)
        );
        // Cost follows the host.
        let u = usage(1_000_000, 1_000_000, 0, 0, 0);
        let c = |h: &str| {
            t.cost_for("gpt-oss-120b", Some(h), None, &u, 0)
                .unwrap()
                .total_usd
        };
        assert!((c("api.together.xyz") - 0.75).abs() < 1e-9);
        assert!((c("api.groq.com") - 1.04).abs() < 1e-9);
    }

    #[test]
    fn host_entries_in_overrides() {
        let json = r#"{"models":[
            {"id":"gpt-oss-120b","provider":"groq","host":"API.groq.com","input":1,"output":2},
            {"id":"gpt-oss-120b","provider":"acme","host":"llm.acme.test:8443","input":3,"output":4}
        ]}"#;
        let base = PriceTable::bundled();
        let t = PriceTable::bundled_with_overrides(json).unwrap();
        // The groq host entry is replaced, the other one is added.
        assert_eq!(t.entries().len(), base.entries().len() + 1);
        let at = |h: &str| {
            t.lookup_for("gpt-oss-120b", Some(h), None, 0)
                .unwrap()
                .input
        };
        assert!((at("api.groq.com") - 1.0).abs() < 1e-9);
        assert!((at("llm.acme.test") - 3.0).abs() < 1e-9);
        assert!((at("api.together.xyz") - 0.15).abs() < 1e-9);
        assert!(
            PriceTable::from_json(r#"{"models":[{"id":"x","host":5,"input":1,"output":1}]}"#)
                .is_err()
        );
    }

    #[test]
    fn normalises_hosts() {
        assert_eq!(normalise_host("api.groq.com"), "api.groq.com");
        assert_eq!(
            normalise_host(" HTTPS://User@API.Groq.com:443/openai/v1 "),
            "api.groq.com"
        );
        assert_eq!(normalise_host("api.together.ai."), "api.together.xyz");
        assert_eq!(normalise_host("localhost:11434"), "localhost");
        assert_eq!(normalise_host(""), "");
    }

    #[test]
    fn normalises_model_spellings() {
        assert_eq!(
            normalise_model("claude-sonnet-4-5-20250929"),
            "claude-sonnet-4-5"
        );
        assert_eq!(
            normalise_model("us.anthropic.claude-sonnet-4-5-20250929-v1:0"),
            "claude-sonnet-4-5"
        );
        assert_eq!(
            normalise_model("claude-sonnet-4-5@20250929"),
            "claude-sonnet-4-5"
        );
        assert_eq!(normalise_model("openai/gpt-4o-2024-08-06"), "gpt-4o");
        assert_eq!(
            normalise_model("models/gemini-3-flash-preview"),
            "gemini-3-flash-preview"
        );
        assert_eq!(normalise_model("claude-opus-4-6[1m]"), "claude-opus-4-6");
        assert_eq!(normalise_model("GPT-5"), "gpt-5");
    }

    #[test]
    fn lookup_exact_prefix_and_versions() {
        let t = PriceTable::bundled();
        assert_eq!(
            t.lookup("claude-opus-4-8", 0).unwrap().id,
            "claude-opus-4-8"
        );
        assert_eq!(
            t.lookup("claude-opus-4-20250514", 0).unwrap().id,
            "claude-opus-4"
        );
        // A newer minor version must not fall back to an older one.
        assert!(t.lookup("claude-opus-4-9", 0).is_none());
        assert_eq!(
            t.lookup("gpt-4o-mini-2024-07-18", 0).unwrap().id,
            "gpt-4o-mini"
        );
        assert_eq!(
            t.lookup("claude-mythos-5-2", 0).unwrap().id,
            "claude-fable-5-2"
        );
        assert_eq!(
            t.lookup("gemini-3.1-pro", 0).unwrap().id,
            "gemini-3.1-pro-preview"
        );
        assert!(t.lookup("llama-3-70b", 0).is_none());
        assert!(t.lookup("", 0).is_none());
    }

    #[test]
    fn lookup_honours_valid_from() {
        let t = PriceTable::bundled();
        let dec_2026 = 1_796_000_000_000_000_000; // 2026-11-29
        let feb_2027 = 1_801_000_000_000_000_000; // 2027-01-26
        assert!((t.lookup("gemini-3.6-flash", dec_2026).unwrap().input - 0.75).abs() < 1e-9);
        assert!((t.lookup("gemini-3.6-flash", feb_2027).unwrap().input - 1.5).abs() < 1e-9);
        // Older than every entry: the earliest entry.
        let old = 1_600_000_000_000_000_000; // 2020-09-13
        assert!((t.lookup("gemini-3.6-flash", old).unwrap().input - 0.75).abs() < 1e-9);
    }

    #[test]
    fn cost_with_cache_and_long_ttl() {
        let t = PriceTable::bundled();
        // claude-sonnet-4-5: 3 in, 15 out, 0.30 read, 3.75 write, 6 write 1h.
        // 1M input of which 400k read, 200k written (50k of them 1h): uncached 400k.
        let u = usage(1_000_000, 100_000, 400_000, 200_000, 50_000);
        let c = t.cost("claude-sonnet-4-5", &u, 0).unwrap();
        let expected = 0.4 * 3.0 + 0.1 * 15.0 + 0.4 * 0.3 + 0.15 * 3.75 + 0.05 * 6.0;
        assert!(
            (c.total_usd - expected).abs() < 1e-9,
            "{} vs {expected}",
            c.total_usd
        );
        assert_eq!(c.source, CostSource::Computed("claude-sonnet-4-5".into()));
    }

    #[test]
    fn cost_long_context_tier() {
        let t = PriceTable::bundled();
        // gpt-5.4 above 272k input: 5 in, 22.5 out, 0.5 read.
        let u = usage(300_000, 10_000, 100_000, 0, 0);
        let c = t.cost("gpt-5.4", &u, 0).unwrap();
        let expected = 0.2 * 5.0 + 0.01 * 22.5 + 0.1 * 0.5;
        assert!((c.total_usd - expected).abs() < 1e-9);
        let small = usage(1_000, 1_000, 0, 0, 0);
        let c = t.cost("gpt-5.4", &small, 0).unwrap();
        assert!((c.total_usd - (0.001 * 2.5 + 0.001 * 15.0)).abs() < 1e-12);
    }

    #[test]
    fn rejects_bad_tables() {
        assert!(PriceTable::from_json("nope").is_err());
        assert!(PriceTable::from_json("{}").is_err());
        assert!(PriceTable::from_json(r#"{"models":[{"id":"x","input":-1,"output":1}]}"#).is_err());
        assert!(PriceTable::from_json(r#"{"models":[{"id":"x","input":1}]}"#).is_err());
        let ok = PriceTable::from_json(r#"{"models":[{"id":"x","input":1,"output":2}]}"#).unwrap();
        assert_eq!(ok.lookup("x", 0).unwrap().cache_read, None);
    }
}
