//! Fragments (content of a span that arrived on its own, such as a content log event
//! with the span's ids) merged into their span, the same way the normaliser merges the
//! records of one request: the span's own fields win, empty ones are filled from the
//! fragments in end-time order, events are appended and content items are added once.
//!
//! Sealing merges the rows of a day this way; lookups merge whatever is still apart
//! (rows in the write buffer, part files, or a fragment stored on another day).

use serde_json::Value as Json;

use crate::record::{
    FLAG_FRAGMENT, FLAG_MISSING_USAGE, FLAG_NO_END, FLAG_NO_PRICE, FLAG_NO_START,
    FLAG_START_CLAMPED, SpanRecord, to_hex,
};

/// Same span: same trace id and span id.
pub(crate) type Key = ([u8; 16], [u8; 8]);

/// The key of a record.
pub(crate) fn key(r: &SpanRecord) -> Key {
    (r.trace_id, r.span_id)
}

/// The order records of one span are merged in: the span first (not a fragment), then by
/// end time.
pub(crate) fn order(r: &SpanRecord) -> (bool, u64) {
    (r.flags & FLAG_FRAGMENT != 0, r.end)
}

fn fill(a: &mut String, b: &str) {
    if a.is_empty() && !b.is_empty() {
        b.clone_into(a);
    }
}

fn merge_attrs(base: &mut String, f: &str) {
    if f.is_empty() || f == "{}" {
        return;
    }
    if base.is_empty() || base == "{}" {
        f.clone_into(base);
        return;
    }
    let (Ok(Json::Object(mut b)), Ok(Json::Object(x))) = (
        serde_json::from_str::<Json>(base),
        serde_json::from_str::<Json>(f),
    ) else {
        return;
    };
    for (k, v) in x {
        match (b.get_mut(&k), v) {
            // The same event twice (a span sent again) is kept once.
            (Some(Json::Array(a)), Json::Array(more)) if k == "events" => {
                for e in more {
                    if !a.contains(&e) {
                        a.push(e);
                    }
                }
            }
            (Some(Json::Object(a)), Json::Object(more)) if k == "attributes" => {
                for (k2, v2) in more {
                    a.entry(k2).or_insert(v2);
                }
            }
            (Some(_), _) => {}
            (None, v) => {
                b.insert(k, v);
            }
        }
    }
    *base = String::from_utf8(crate::record::canonical(&Json::Object(b))).unwrap_or_default();
}

/// Whether `a` and `b`, both spans (not fragments) with the same ids, are different spans
/// rather than one span sent again: another name, parent or start time. A start the
/// store set itself ([`FLAG_NO_START`], [`FLAG_START_CLAMPED`]: the time received) differs
/// between sends of one span, so it is not compared.
pub(crate) fn same_id_conflict(a: &SpanRecord, b: &SpanRecord) -> bool {
    let settled = |r: &SpanRecord| r.flags & (FLAG_NO_START | FLAG_START_CLAMPED) != 0;
    a.flags & FLAG_FRAGMENT == 0
        && b.flags & FLAG_FRAGMENT == 0
        && (a.name != b.name
            || a.parent_id != b.parent_id
            || (a.start != b.start && !settled(a) && !settled(b)))
}

/// Adds the [`qulight_normalise::SAME_ID_EVENT`] of `f` to `base`'s events (once): what
/// the other span said that the merged one does not show (as the normaliser does within
/// one request).
fn add_same_id_event(base: &mut String, f: &SpanRecord) {
    let mut a = serde_json::Map::new();
    a.insert("name".into(), Json::String(f.name.clone()));
    if f.parent_id != [0; 8] {
        a.insert("parent_span_id".into(), Json::String(to_hex(&f.parent_id)));
    }
    a.insert("span_kind".into(), Json::from(f.span_kind));
    a.insert("end_unix_nano".into(), Json::String(f.end.to_string()));
    if let Ok(Json::Object(mut o)) = serde_json::from_str::<Json>(&f.attrs)
        && let Some(Json::Object(attrs)) = o.remove("attributes")
    {
        for (k, v) in attrs {
            a.entry(k).or_insert(v);
        }
    }
    let ev = serde_json::json!({
        "name": qulight_normalise::SAME_ID_EVENT,
        "time": f.start,
        "attributes": Json::Object(a),
    });
    let ev = serde_json::json!({ "events": [ev] }).to_string();
    merge_attrs(base, &ev);
}

/// Merges the fields of `f` into `base` (everything but the content items). Returns true
/// when `f` is a different span with the same ids ([`same_id_conflict`]); its name,
/// parent, kind, times and attributes are then kept in an event on `base`.
pub(crate) fn merge_meta(base: &mut SpanRecord, f: &SpanRecord) -> bool {
    let is_frag = |r: &SpanRecord| r.flags & FLAG_FRAGMENT != 0;
    let conflict = same_id_conflict(base, f);
    if is_frag(base) && !is_frag(f) {
        base.flags &= !FLAG_FRAGMENT;
    }
    for (a, b) in base.strings_mut().into_iter().zip(f.strings()) {
        fill(a, b);
    }
    if matches!(base.kind.as_str(), "span" | "event") && !f.kind.is_empty() {
        f.kind.clone_into(&mut base.kind);
    }
    if base.parent_id == [0; 8] {
        base.parent_id = f.parent_id;
    }
    if base.span_kind == 0 {
        base.span_kind = f.span_kind;
    }
    if base.status == 0 {
        base.status = f.status;
    }
    if base.tokens == [0; 5] && f.tokens != [0; 5] {
        base.tokens = f.tokens;
        base.usage_role = f.usage_role;
        base.flags = (base.flags & !(FLAG_NO_PRICE | FLAG_MISSING_USAGE))
            | (f.flags & (FLAG_NO_PRICE | FLAG_MISSING_USAGE));
    }
    if base.cost == 0.0 && f.cost != 0.0 {
        base.cost = f.cost;
        base.flags &= !(FLAG_NO_PRICE | FLAG_MISSING_USAGE);
    }
    let real_start = |r: &SpanRecord| r.start > 0 && r.flags & FLAG_NO_START == 0;
    if base.start == 0 || (base.flags & FLAG_NO_START != 0 && real_start(f)) {
        base.start = f.start;
        base.flags = (base.flags & !FLAG_NO_START) | (f.flags & FLAG_NO_START);
    }
    base.end = base.end.max(f.end);
    if !is_frag(f) && f.flags & FLAG_NO_END == 0 && f.end > 0 {
        base.flags &= !FLAG_NO_END;
    }
    merge_attrs(&mut base.attrs, &f.attrs);
    if conflict {
        add_same_id_event(&mut base.attrs, f);
    }
    conflict
}

/// Merges the records of each span (same trace and span id) into one, keeping the order
/// of first appearance. Content items equal to one already present are not repeated.
#[must_use]
pub fn merge_fragments(records: Vec<SpanRecord>) -> Vec<SpanRecord> {
    let mut order_of: Vec<Key> = Vec::new();
    let mut groups: std::collections::HashMap<Key, Vec<SpanRecord>> =
        std::collections::HashMap::new();
    for r in records {
        let k = key(&r);
        let g = groups.entry(k).or_default();
        if g.is_empty() {
            order_of.push(k);
        }
        g.push(r);
    }
    order_of
        .into_iter()
        .filter_map(|k| groups.remove(&k))
        .filter_map(merge_group)
        .collect()
}

/// Merges records of one span into one.
pub(crate) fn merge_group(mut group: Vec<SpanRecord>) -> Option<SpanRecord> {
    group.sort_by_key(order);
    let mut it = group.into_iter();
    let mut base = it.next()?;
    for f in it {
        let _ = merge_meta(&mut base, &f);
        for item in f.items {
            if !base.items.contains(&item) {
                base.items.push(item);
            }
        }
    }
    // Also for one row: rows merged at the seal hold the content of both records.
    let drop = echoed_tool_items(&base.items);
    remove_positions(&mut base.items, &drop);
    Some(base)
}

/// What the doubled tool result rule needs of one content item: for an input message
/// with `tool_result` parts, whether its role is `tool` and the ids of its results.
/// `None` for any other item. Only items that mention `tool_result` are parsed.
#[must_use]
pub fn tool_results_of(item: &[u8]) -> Option<(bool, Vec<String>)> {
    memchr::memmem::find(item, b"\"tool_result\"")?;
    let j: Json = serde_json::from_slice(item).ok()?;
    tool_results_in(&j)
}

/// [`tool_results_of`] of an item already parsed.
#[must_use]
pub fn tool_results_in(j: &Json) -> Option<(bool, Vec<String>)> {
    if j.get("t").and_then(Json::as_str) != Some("in") {
        return None;
    }
    let ids: Vec<String> = j
        .get("parts")
        .and_then(Json::as_array)
        .into_iter()
        .flatten()
        .filter(|p| p.get("type").and_then(Json::as_str) == Some("tool_result"))
        .filter_map(|p| p.get("id").and_then(Json::as_str).map(str::to_owned))
        .collect();
    if ids.is_empty() {
        return None;
    }
    Some((j.get("role").and_then(Json::as_str) == Some("tool"), ids))
}

/// The positions of input messages that only repeat tool results another input message
/// of the span carries: the normaliser's rule for instrumentations (the OpenTelemetry
/// Bedrock one) that send each tool result as a `tool` message and again inside the user
/// message that takes it to the model. The normaliser applies it to the records of one
/// request; this applies it when records of one span from several requests are put
/// together (the store's merge, and views that merge content of rows sealed apart).
/// `info` is [`tool_results_of`] of each item.
#[must_use]
pub fn echoed_tool_positions(info: &[Option<&(bool, Vec<String>)>]) -> Vec<usize> {
    let carried: std::collections::HashSet<&str> = info
        .iter()
        .flatten()
        .filter(|(tool, _)| !tool)
        .flat_map(|(_, ids)| ids.iter().map(String::as_str))
        .collect();
    if carried.is_empty() {
        return Vec::new();
    }
    info.iter()
        .enumerate()
        .filter_map(|(i, x)| match x {
            Some((true, ids)) if ids.iter().all(|id| carried.contains(id.as_str())) => Some(i),
            _ => None,
        })
        .collect()
}

/// [`echoed_tool_positions`] of raw items.
#[must_use]
pub fn echoed_tool_items<T: AsRef<[u8]>>(items: &[T]) -> Vec<usize> {
    let info: Vec<Option<(bool, Vec<String>)>> =
        items.iter().map(|b| tool_results_of(b.as_ref())).collect();
    if info.iter().flatten().count() < 2 {
        return Vec::new();
    }
    let refs: Vec<Option<&(bool, Vec<String>)>> = info.iter().map(Option::as_ref).collect();
    echoed_tool_positions(&refs)
}

/// Removes the items at `drop` (positions, ascending or not).
pub(crate) fn remove_positions<T>(items: &mut Vec<T>, drop: &[usize]) {
    if drop.is_empty() {
        return;
    }
    let mut i = 0;
    items.retain(|_| {
        i += 1;
        !drop.contains(&(i - 1))
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn span_wins_and_fragments_fill_in() {
        let span = SpanRecord {
            trace_id: [1; 16],
            span_id: [2; 8],
            name: "chat".into(),
            kind: "llm".into(),
            start: 10,
            end: 20,
            tokens: [5, 6, 0, 0, 0],
            attrs: r#"{"attributes":{"a":1},"events":[{"name":"x"}]}"#.into(),
            items: vec![b"m1".to_vec()],
            ..SpanRecord::default()
        };
        let frag = SpanRecord {
            trace_id: [1; 16],
            span_id: [2; 8],
            name: "details".into(),
            kind: "llm".into(),
            session: "s".into(),
            flags: FLAG_FRAGMENT,
            start: 15,
            end: 25,
            tokens: [9, 9, 0, 0, 0],
            attrs: r#"{"attributes":{"a":2,"b":3},"events":[{"name":"y"}],"log_event":"e"}"#.into(),
            items: vec![b"m1".to_vec(), b"m2".to_vec()],
            ..SpanRecord::default()
        };
        let other = SpanRecord {
            trace_id: [1; 16],
            span_id: [3; 8],
            ..SpanRecord::default()
        };
        let out = merge_fragments(vec![frag, other.clone(), span]);
        assert_eq!(out.len(), 2);
        let m = &out[0];
        assert_eq!(m.flags & FLAG_FRAGMENT, 0);
        assert_eq!((m.name.as_str(), m.session.as_str()), ("chat", "s"));
        assert_eq!((m.start, m.end, m.tokens[0]), (10, 25, 5));
        assert_eq!(m.items, vec![b"m1".to_vec(), b"m2".to_vec()]);
        assert_eq!(
            m.attrs,
            r#"{"attributes":{"a":1,"b":3},"events":[{"name":"x"},{"name":"y"}],"log_event":"e"}"#
        );
        assert_eq!(out[1], other);
        // Fragments alone stay fragments.
        let f = SpanRecord {
            flags: FLAG_FRAGMENT,
            ..SpanRecord::default()
        };
        let out = merge_fragments(vec![f.clone(), f]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].flags, FLAG_FRAGMENT);
    }

    #[test]
    fn a_span_sent_again_without_a_start_time_is_not_another_span() {
        let a = SpanRecord {
            trace_id: [1; 16],
            span_id: [2; 8],
            name: "chat".into(),
            start: 100,
            flags: FLAG_NO_START,
            ..SpanRecord::default()
        };
        // Received later: the store gave it another start.
        let b = SpanRecord {
            start: 200,
            ..a.clone()
        };
        assert!(!same_id_conflict(&a, &b));
        let clamped = SpanRecord {
            flags: FLAG_START_CLAMPED,
            ..b.clone()
        };
        assert!(!same_id_conflict(&a, &clamped));
        let mut base = a.clone();
        assert!(!merge_meta(&mut base, &b));
        // Starts both sent: a different start is another span.
        let sent = SpanRecord { flags: 0, ..a };
        let other = SpanRecord { flags: 0, ..b };
        assert!(same_id_conflict(&sent, &other));
    }
}
