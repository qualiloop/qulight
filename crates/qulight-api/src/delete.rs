//! `DELETE /api/v1/traces` and `POST /api/v1/purge`: deleting stored data.
//!
//! A delete names whole traces: by id, by the list filters (the traces a list would show
//! for them, over all time unless a range is given), or all of a project's data. The store
//! hides them from every read when the call returns and removes them from disk when their
//! day is next written again (see `qulight_store::engine::delete`). Filter deletes page
//! through the list and delete [`qulight_store::engine::MAX_IDS`] traces at a time, so
//! memory stays bounded however many traces match.
//!
//! The server checks who may delete and passes [`WriteHooks`]: `before` runs ahead of each
//! change (the server starts a new log segment there, so the spans leave its log too), and
//! `audit` gets one JSON object per delete or purge: when, who, which project, what was
//! asked (texts searched for are replaced by their length, as they may be the secret being
//! deleted), and how many traces and days.

use std::collections::BTreeSet;
use std::sync::Arc;

use qulight_store::Engine;
use qulight_store::day::{NS_PER_DAY, civil};
use qulight_store::engine::MAX_IDS;
use serde_json::{Value as Json, json};

use crate::params::{self, BadParam, Query};
use crate::query::{self, Filter, GroupBy, MAX_LIMIT, QueryError};
use crate::routes::FILTERS;
use crate::{Caller, Reply, now};

/// Most trace ids one delete request takes by `trace_id`.
pub const MAX_DELETE_IDS: usize = 500;

/// Called with each audit line.
pub type Audit = Arc<dyn Fn(&Json) + Send + Sync>;
/// Called before data changes; an error stops the delete.
pub type Before = Arc<dyn Fn() -> Result<(), String> + Send + Sync>;

/// What the server does around a delete.
#[derive(Clone, Default)]
pub struct WriteHooks {
    /// Gets one line per delete or purge (not for dry runs).
    pub audit: Option<Audit>,
    /// Runs before the store changes.
    pub before: Option<Before>,
}

impl std::fmt::Debug for WriteHooks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WriteHooks")
            .field("audit", &self.audit.is_some())
            .field("before", &self.before.is_some())
            .finish()
    }
}

/// Parameters whose values are texts searched for in the content: never written to the
/// audit log.
const TEXT_PARAMS: &[&str] = &["q", "q_all", "q_not", "q_regex"];

/// `YYYY-MM-DD` of a day number.
#[must_use]
pub fn day_text(day: u32) -> String {
    let (y, m, d) = civil(day);
    format!("{y:04}-{m:02}-{d:02}")
}

fn flag(q: &Query, name: &str) -> Result<bool, BadParam> {
    match q.get(name) {
        None | Some("false") => Ok(false),
        Some("true") => Ok(true),
        Some(o) => Err(BadParam(format!("{name} must be true or false, not '{o}'"))),
    }
}

/// What the request asked for, as written to the audit log.
pub(crate) fn asked(q: &Query) -> Json {
    let mut m = serde_json::Map::new();
    for k in q.keys() {
        if matches!(k, "dry_run") || m.contains_key(k) {
            continue;
        }
        let values = q.all(k);
        let shown: Vec<Json> = values
            .iter()
            .map(|v| {
                if TEXT_PARAMS.contains(&k) {
                    json!(format!("<redacted, {} bytes>", v.len()))
                } else {
                    json!(v)
                }
            })
            .collect();
        let v = if shown.len() == 1 {
            shown.into_iter().next().unwrap_or(Json::Null)
        } else {
            Json::Array(shown)
        };
        m.insert(k.to_owned(), v);
    }
    Json::Object(m)
}

fn audit(hooks: &WriteHooks, caller: &Caller, who: &str, action: &str, line: Json) {
    let Some(a) = &hooks.audit else { return };
    let mut entry = json!({
        "time": params::format_time(now()),
        "who": who,
        "project": caller.project_name,
        "action": action,
    });
    if let (Json::Object(e), Json::Object(l)) = (&mut entry, line) {
        e.extend(l);
    }
    a(&entry);
}

fn before(hooks: &WriteHooks) -> Result<(), QueryError> {
    match &hooks.before {
        Some(b) => b().map_err(|e| QueryError::Store(qulight_store::Error::Invalid(e))),
        None => Ok(()),
    }
}

/// Whether a store error is a day busy being tiered (409, try again).
fn busy(e: &QueryError) -> bool {
    matches!(e, QueryError::Store(qulight_store::Error::Invalid(m)) if m.contains("try again"))
}

/// Turns the outcome of a delete into the answer, auditing real deletes (and their
/// failures).
pub(crate) fn finish(
    hooks: &WriteHooks,
    caller: &Caller,
    who: &str,
    action: &str,
    q: &Query,
    res: Result<Json, QueryError>,
) -> Reply {
    let dry = q.get("dry_run") == Some("true");
    let asked = asked(q);
    match res {
        Ok(body) => {
            if !dry {
                let mut line = json!({"asked": asked, "result": "ok"});
                for k in ["traces", "days", "purged"] {
                    if let Some(v) = body.get(k) {
                        line[k] = v.clone();
                    }
                }
                audit(hooks, caller, who, action, line);
            }
            Reply::json(200, &body)
        }
        Err(e) => {
            let r = if busy(&e) {
                Reply::error(
                    409,
                    "busy",
                    "some days were busy (being moved to object storage); nothing more was deleted, try again",
                )
            } else {
                Reply::from(e)
            };
            // A request refused before anything changed (400) needs no line.
            if !dry && (r.status >= 500 || r.status == 409) {
                audit(
                    hooks,
                    caller,
                    who,
                    action,
                    json!({"asked": asked, "result": format!("failed ({})", r.status)}),
                );
            }
            r
        }
    }
}

/// Whether a trace has a span stored (reads no content, stops at the first span).
fn exists(store: &Engine, p: i64, id: &[u8; 16]) -> Result<bool, QueryError> {
    const FOUND: &str = "found";
    match store.trace_rows(p, id, &mut |_| {
        Err(qulight_store::Error::Invalid(FOUND.into()))
    }) {
        Ok(()) => Ok(false),
        Err(qulight_store::Error::Invalid(m)) if m == FOUND => Ok(true),
        Err(e) => Err(e.into()),
    }
}

/// The traces a whole project holds, from the usage totals (digests of sealed days).
fn project_traces(store: &Engine, p: i64) -> Result<u64, QueryError> {
    let mut f = Filter::parse(&Query::parse(""), now())?;
    f.from = 0;
    f.to = u64::MAX;
    let (by, then) = GroupBy::parse_pair(None)?;
    let body: Json = serde_json::from_slice(&query::usage_body(store, p, &f, by, then)?)
        .map_err(|e| QueryError::Store(qulight_store::Error::Invalid(e.to_string())))?;
    Ok(body["total"]["trace_count"].as_u64().unwrap_or(0))
}

/// Deletes traces by id (those that have a span); returns how many.
fn by_ids(
    store: &Engine,
    hooks: &WriteHooks,
    p: i64,
    ids: &[String],
    dry: bool,
    days: &mut BTreeSet<u32>,
    preview: &mut Option<Vec<[u8; 16]>>,
) -> Result<u64, QueryError> {
    if ids.len() > MAX_DELETE_IDS {
        return Err(BadParam(format!(
            "a delete takes at most {MAX_DELETE_IDS} trace ids; use filters for more"
        ))
        .into());
    }
    let mut found: Vec<[u8; 16]> = Vec::with_capacity(ids.len());
    for t in ids {
        let id = params::trace_id(t)
            .ok_or_else(|| BadParam("trace_id must be 32 hex characters".into()))?;
        if !found.contains(&id) && exists(store, p, &id)? {
            found.push(id);
        }
    }
    if dry {
        *preview = Some(found.clone());
    }
    if !dry && !found.is_empty() {
        before(hooks)?;
        days.extend(store.delete_traces(p, &found)?.days);
    }
    Ok(found.len() as u64)
}

/// Deletes every trace a list with the request's filters shows (over all time unless a
/// range is given), [`MAX_IDS`] at a time; returns how many.
fn by_filter(
    store: &Engine,
    hooks: &WriteHooks,
    p: i64,
    q: &Query,
    dry: bool,
    days: &mut BTreeSet<u32>,
    preview: &mut Option<Vec<[u8; 16]>>,
) -> Result<u64, QueryError> {
    let mut f = Filter::parse(q, now())?;
    if q.get("from").is_none() {
        f.from = 0;
    }
    if q.get("to").is_none() {
        f.to = u64::MAX;
    }
    let mut traces = 0u64;
    let mut started = false;
    let mut cursor = None;
    let mut batch: Vec<[u8; 16]> = Vec::new();
    loop {
        let page = query::list_traces(store, p, &f, cursor.as_ref(), MAX_LIMIT)?;
        traces += page.rows.len() as u64;
        if dry {
            // Never offer a truncated snapshot as a complete confirmation.
            if traces > 10_000 {
                *preview = None;
            }
            if let Some(ids) = preview {
                ids.extend(page.rows.iter().map(|r| r.trace_id));
            }
            // A dry run counts the days too, from the trace's earliest span.
            days.extend(
                page.rows
                    .iter()
                    .map(|r| u32::try_from(r.totals.start / NS_PER_DAY).unwrap_or(u32::MAX)),
            );
        } else {
            batch.extend(page.rows.iter().map(|r| r.trace_id));
        }
        cursor = page.next;
        if !batch.is_empty() && (batch.len() + MAX_LIMIT > MAX_IDS || cursor.is_none()) {
            if !started {
                started = true;
                before(hooks)?;
            }
            days.extend(store.delete_traces(p, &batch)?.days);
            batch.clear();
        }
        if cursor.is_none() {
            return Ok(traces);
        }
    }
}

/// Runs `DELETE /api/v1/traces` (on a blocking thread).
pub(crate) fn delete_traces(
    store: &Engine,
    hooks: &WriteHooks,
    caller: &Caller,
    q: &Query,
) -> Result<Json, QueryError> {
    let p = caller.project;
    let dry = flag(q, "dry_run")?;
    let purge = flag(q, "purge")?;
    let all = flag(q, "all")?;
    let ids = q.all("trace_id");
    // An empty selector (`user=`) would otherwise match every trace: a delete must say
    // what it takes, and everything is only `all=true`.
    for k in q.keys() {
        if (k == "trace_id" || FILTERS.iter().any(|f| f.name == k)) && q.all(k).is_empty() {
            return Err(BadParam(format!(
                "{k} is empty: give a value (all=true deletes everything)"
            ))
            .into());
        }
    }
    let filtered = q
        .keys()
        .any(|k| k != "q_match" && FILTERS.iter().any(|f| f.name == k));
    let ways = usize::from(all) + usize::from(!ids.is_empty()) + usize::from(filtered);
    if ways == 0 {
        return Err(BadParam(
            "say what to delete: trace_id, all=true, or list filters (user, session_id, service, source, from and to, ...)".into(),
        )
        .into());
    }
    if ways > 1 {
        return Err(BadParam(
            "use one of trace_id, all=true and the list filters, not several".into(),
        )
        .into());
    }
    let mut days: BTreeSet<u32> = BTreeSet::new();
    if all {
        // Takes the log in, so the days of a dry run include one just sent.
        let traces = project_traces(store, p)?;
        if dry {
            days.extend(store.days(p));
        } else {
            before(hooks)?;
            // The days that went, also one whose first span came after the count.
            days = store.delete_days(p, 0, u32::MAX)?;
        }
        return Ok(answer(store, p, dry, traces, &days, !dry));
    }
    let mut preview = (dry && q.get("session_id").is_some()).then(Vec::new);
    let traces = if ids.is_empty() {
        by_filter(store, hooks, p, q, dry, &mut days, &mut preview)?
    } else {
        by_ids(store, hooks, p, &ids, dry, &mut days, &mut preview)?
    };
    let mut purged = false;
    if purge && !dry && !days.is_empty() {
        for d in &days {
            store.purge_day(p, *d)?;
        }
        purged = true;
    }
    let mut result = answer(store, p, dry, traces, &days, purged);
    if let Some(ids) = preview {
        result["trace_ids"] = json!(
            ids.iter()
                .map(|id| qulight_store::record::to_hex(id))
                .collect::<Vec<_>>()
        );
        result["project"] = json!(caller.project_name);
    }
    Ok(result)
}

fn answer(
    store: &Engine,
    p: i64,
    dry: bool,
    traces: u64,
    days: &BTreeSet<u32>,
    purged: bool,
) -> Json {
    let by = (!dry && !purged)
        .then(|| {
            store
                .pending_deletes()
                .into_iter()
                .filter(|d| d.project == p && days.contains(&d.day))
                .map(|d| d.purge_at)
                .max()
        })
        .flatten()
        .map(params::format_time);
    json!({
        "dry_run": dry,
        "traces": traces,
        "days": days.iter().map(|d| day_text(*d)).collect::<Vec<_>>(),
        "purged": purged,
        "removed_from_disk_by": by,
    })
}

/// Runs `POST /api/v1/purge` (on a blocking thread).
pub(crate) fn purge(
    store: &Engine,
    hooks: &WriteHooks,
    caller: &Caller,
    q: &Query,
) -> Result<Json, QueryError> {
    let p = caller.project;
    let days: Vec<u32> = match q.get("day") {
        Some(d) => {
            let ns = params::parse_time(d)
                .filter(|_| d.len() == 10)
                .ok_or_else(|| BadParam(format!("day must be YYYY-MM-DD, not '{d}'")))?;
            vec![u32::try_from(ns / NS_PER_DAY).unwrap_or(u32::MAX)]
        }
        None => store
            .pending_deletes()
            .into_iter()
            .filter(|d| d.project == p)
            .map(|d| d.day)
            .collect(),
    };
    let mut done = Vec::new();
    if !days.is_empty() {
        before(hooks)?;
    }
    for d in days {
        if store.purge_day(p, d)? {
            done.push(day_text(d));
        }
    }
    Ok(json!({"days": done}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audit_lines_never_hold_searched_text() {
        let q = Query::parse("q=sk-live-123&user=u1&q_all=a,bb&dry_run=true");
        let a = asked(&q);
        let text = a.to_string();
        assert!(!text.contains("sk-live"), "{text}");
        assert_eq!(a["user"], "u1");
        assert_eq!(a["q"], "<redacted, 11 bytes>");
        assert!(a.get("dry_run").is_none());
        assert_eq!(day_text(20_803), "2026-12-16");
    }
}
