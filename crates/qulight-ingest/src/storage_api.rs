//! `GET /v1/storage`: disk use, remote use, retention and tiering status as JSON.
//!
//! It needs a key that may read (scope `read` or `full`), like the query API: an
//! ingest-only key gets 403. With a key the answer covers that key's project. Without a
//! key (only accepted where requests without a key are, see `auth`) it covers every
//! project. Sizes and dates only, never stored content, credentials or file paths. The
//! `wal` object (state and size of the write-ahead log) is the same for every caller.

use bytes::Bytes;
use http::header::{CONTENT_TYPE, WWW_AUTHENTICATE};
use http::{HeaderValue, Request, Response, StatusCode};
use qulight_store::{DayUsage, StorageReport};
use serde_json::{Value, json};

use crate::body::RespBody;
use crate::server::{State, api_key, authenticate_read, reply_response};

/// Path of the endpoint.
pub(crate) const PATH: &str = "/v1/storage";

fn respond(status: StatusCode, v: &Value) -> Response<RespBody> {
    let mut r = Response::new(RespBody::data(Bytes::from(v.to_string())));
    *r.status_mut() = status;
    r.headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    if status == StatusCode::UNAUTHORIZED {
        r.headers_mut()
            .insert(WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    }
    r
}

fn day_json(d: &DayUsage) -> Value {
    json!({
        "date": d.date,
        "files": d.files,
        "local_bytes": d.local_bytes,
        "remote_bytes": d.remote_bytes,
        "sealed": d.sealed,
        "tiered": d.tiered,
        "buffered": d.buffered,
        "damaged": d.damaged,
    })
}

/// The write-ahead log: its state and size, shared by all projects.
pub(crate) fn wal_json(r: &crate::pressure::Report) -> Value {
    json!({
        "state": r.state.as_str(),
        "backlog_bytes": r.backlog_bytes,
        "backlog_limit_bytes": r.limit_bytes,
        "free_bytes": r.free_bytes,
    })
}

/// The report as JSON, for the projects `only` allows (all when `None`).
pub(crate) fn report_json(
    r: &StorageReport,
    names: &dyn Fn(i64) -> Option<String>,
    only: Option<i64>,
) -> Value {
    let projects: Vec<Value> = r
        .projects
        .iter()
        .filter(|p| only.is_none_or(|id| id == p.project))
        .map(|p| {
            json!({
                "project": names(p.project),
                "project_id": p.project,
                "retention_days": p.retention_days,
                "retention_max_bytes": p.retention_max_bytes,
                "local_bytes": p.local_bytes,
                "remote_bytes": p.remote_bytes,
                "oldest_day": p.days.first().map(|d| d.date.clone()),
                "newest_day": p.days.last().map(|d| d.date.clone()),
                "days": p.days.iter().map(day_json).collect::<Vec<_>>(),
            })
        })
        .collect();
    let all = only.is_none();
    json!({
        "local_bytes": if all { r.local_bytes } else { projects.iter().filter_map(|p| p["local_bytes"].as_u64()).sum() },
        "remote_bytes": if all { r.remote_bytes } else { projects.iter().filter_map(|p| p["remote_bytes"].as_u64()).sum() },
        "default_retention_days": r.default_retention_days,
        "retention_max_bytes": r.retention_max_bytes,
        "retention_max_bytes_setting": r.retention_max_bytes_setting.as_setting(),
        "store_local_bytes": if all { Some(r.local_bytes) } else { None },
        "days_dropped_for_size": r.days_dropped_for_size,
        "bytes_dropped_for_size": r.bytes_dropped_for_size,
        "tiering": {
            "enabled": r.remote.is_some(),
            "location": r.remote,
            "tier_after_days": r.tier_after_days,
            "days_tiered": r.days_tiered,
            "errors": r.tier_errors,
            "remote_orphans": r.remote_orphans,
        },
        "days_dropped": r.days_dropped,
        "last_error": if all { r.last_error.clone() } else { None },
        "same_id_spans": if all { Some(r.same_id_spans) } else { None },
        "spans_past_retention": if all { Some(r.spans_past_retention) } else { None },
        "hash_lists_unread": if all { Some(r.hash_lists_unread) } else { None },
        "projects": projects,
    })
}

/// Answers `GET /v1/storage`.
pub(crate) fn handle<B>(state: &State, req: &Request<B>) -> Response<RespBody> {
    let keyed = api_key(req.headers()).is_some();
    let caller = match authenticate_read(state, req) {
        Ok(caller) => caller,
        Err(reply) => return reply_response(reply, false),
    };
    let only = keyed.then_some(caller.project);
    let names: std::collections::HashMap<i64, String> = if keyed {
        [(caller.project, caller.project_name)].into()
    } else {
        state.catalog.projects().map_or_else(
            |_| std::collections::HashMap::new(),
            |v| v.into_iter().map(|p| (p.id, p.name)).collect(),
        )
    };
    let mut report = state.store.storage_report();
    // A new project can have a retention policy before it stores its first span.
    // Preserve the usual storage report and never list new names to anonymous clients.
    if (keyed || caller.access == "local")
        && req
            .uri()
            .query()
            .is_some_and(|q| q.split('&').any(|s| s == "include_empty=true"))
    {
        let stored: std::collections::HashSet<_> =
            report.projects.iter().map(|p| p.project).collect();
        for (&project, name) in &names {
            if !stored.contains(&project) {
                report.projects.push(qulight_store::ProjectUsage {
                    project,
                    retention_days: state
                        .config
                        .project_retention_days
                        .get(name)
                        .copied()
                        .unwrap_or(report.default_retention_days),
                    retention_max_bytes: state
                        .config
                        .project_retention_max_bytes
                        .get(name)
                        .copied()
                        .filter(|n| *n > 0),
                    local_bytes: 0,
                    remote_bytes: 0,
                    days: Vec::new(),
                });
            }
        }
        report.projects.sort_unstable_by_key(|p| p.project);
    }
    let mut v = report_json(&report, &|id| names.get(&id).cloned(), only);
    v["wal"] = wal_json(&state.pressure.report());
    respond(StatusCode::OK, &v)
}
