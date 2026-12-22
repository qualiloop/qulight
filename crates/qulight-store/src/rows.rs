//! Row groups: span rows stored column by column (dictionary codes for trace ids and
//! short strings, deltas for times, parents as row references, content references as
//! "shared prefix with the previous row plus new ordinals"), then compressed as one zstd
//! frame by the segment writer.

use std::collections::HashMap;

use crate::codec::{Reader, put_bytes, put_var, unzigzag, zigzag};
use crate::error::{Error, Result};
use crate::record::SpanRecord;

/// A stored span without its content: the content is referenced by item ordinals of the
/// span's project and day.
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct Row {
    /// Every field except `items`, which stays empty.
    pub(crate) rec: SpanRecord,
    /// Ordinals of the span's content items, in item order.
    pub(crate) refs: Vec<u32>,
}

impl Row {
    /// Rough size in memory.
    pub(crate) fn approx_bytes(&self) -> usize {
        self.rec.approx_bytes() + 4 * self.refs.len() + 24
    }

    /// The order rows are written in: session, trace, start, span.
    pub(crate) fn sort_key(&self) -> (&str, [u8; 16], u64, [u8; 8]) {
        (
            &self.rec.session,
            self.rec.trace_id,
            self.rec.start,
            self.rec.span_id,
        )
    }
}

/// Upper bound for counts read back, so damage cannot ask for huge allocations.
const MAX_ROWS: usize = 1 << 24;

/// Encodes rows column by column.
pub(crate) fn encode(rows: &[Row]) -> Vec<u8> {
    let n = rows.len();
    let mut out = Vec::with_capacity(n * 64);
    put_var(&mut out, n as u64);
    // Trace ids: dictionary, then codes.
    let mut tdict: HashMap<[u8; 16], u64> = HashMap::new();
    let mut tlist = Vec::new();
    let mut tcodes = Vec::with_capacity(n);
    for r in rows {
        let next = tdict.len() as u64;
        let code = *tdict.entry(r.rec.trace_id).or_insert_with(|| {
            tlist.extend_from_slice(&r.rec.trace_id);
            next
        });
        put_var(&mut tcodes, code);
    }
    put_var(&mut out, tdict.len() as u64);
    out.extend_from_slice(&tlist);
    out.extend_from_slice(&tcodes);
    // Span ids.
    for r in rows {
        out.extend_from_slice(&r.rec.span_id);
    }
    // Parents: 0 none, 1 explicit id follows, k + 2 the row k of this group.
    let row_of: HashMap<[u8; 8], usize> = rows
        .iter()
        .enumerate()
        .map(|(i, r)| (r.rec.span_id, i))
        .collect();
    for r in rows {
        if r.rec.parent_id == [0; 8] {
            put_var(&mut out, 0);
        } else if let Some(&k) = row_of.get(&r.rec.parent_id) {
            put_var(&mut out, k as u64 + 2);
        } else {
            put_var(&mut out, 1);
            out.extend_from_slice(&r.rec.parent_id);
        }
    }
    // Short strings: dictionary per column, then codes.
    for k in 0..8 {
        let mut dict: HashMap<&str, u64> = HashMap::new();
        let mut list = Vec::new();
        let mut codes = Vec::with_capacity(n);
        for r in rows {
            let s = r.rec.strings()[k];
            let next = dict.len() as u64;
            let code = *dict.entry(s).or_insert_with(|| {
                put_bytes(&mut list, s.as_bytes());
                next
            });
            put_var(&mut codes, code);
        }
        put_var(&mut out, dict.len() as u64);
        out.extend_from_slice(&list);
        out.extend_from_slice(&codes);
    }
    for r in rows {
        out.extend_from_slice(&[r.rec.span_kind, r.rec.status, r.rec.usage_role, r.rec.flags]);
    }
    let mut prev = 0u64;
    for r in rows {
        put_var(
            &mut out,
            zigzag(r.rec.start.wrapping_sub(prev).cast_signed()),
        );
        prev = r.rec.start;
    }
    for r in rows {
        put_var(
            &mut out,
            zigzag(r.rec.end.wrapping_sub(r.rec.start).cast_signed()),
        );
    }
    for t in 0..5 {
        for r in rows {
            put_var(&mut out, r.rec.tokens[t]);
        }
    }
    for r in rows {
        out.extend_from_slice(&r.rec.cost.to_le_bytes());
    }
    for r in rows {
        put_bytes(&mut out, r.rec.attrs.as_bytes());
    }
    let mut prev_refs: &[u32] = &[];
    let mut prev_ref = 0i64;
    for r in rows {
        let shared = prev_refs
            .iter()
            .zip(&r.refs)
            .take_while(|(a, b)| a == b)
            .count();
        put_var(&mut out, shared as u64);
        put_var(&mut out, (r.refs.len() - shared) as u64);
        for &x in &r.refs[shared..] {
            put_var(&mut out, zigzag(i64::from(x) - prev_ref));
            prev_ref = i64::from(x);
        }
        prev_refs = &r.refs;
    }
    out
}

fn corrupt(what: &str) -> Error {
    Error::Corrupt(format!("row group: {what}"))
}

/// The eight dictionary-coded string columns: per column, the distinct values and one
/// code per row.
fn string_columns<'a>(r: &mut Reader<'a>, n: usize) -> Result<Vec<(Vec<&'a str>, Vec<usize>)>> {
    let mut strs = Vec::with_capacity(8);
    for _ in 0..8 {
        let nd = r.len(MAX_ROWS)?;
        if nd == 0 && n > 0 {
            return Err(corrupt("string column without values"));
        }
        let mut d = Vec::with_capacity(nd);
        for _ in 0..nd {
            d.push(r.str()?);
        }
        let mut codes = Vec::with_capacity(n);
        for _ in 0..n {
            codes.push(r.len(nd.saturating_sub(1))?);
        }
        strs.push((d, codes));
    }
    Ok(strs)
}

/// The trace id of each of `n` rows: the distinct ids, then one code per row.
fn trace_ids(r: &mut Reader<'_>, n: usize) -> Result<Vec<[u8; 16]>> {
    let nt = r.len(MAX_ROWS)?;
    if nt == 0 && n > 0 {
        return Err(corrupt("rows without traces"));
    }
    let tlist = r.take(nt.checked_mul(16).ok_or_else(|| corrupt("trace count"))?)?;
    let mut tids = Vec::with_capacity(n);
    for _ in 0..n {
        let c = r.len(nt.saturating_sub(1))?;
        let mut t = [0u8; 16];
        t.copy_from_slice(&tlist[c * 16..c * 16 + 16]);
        tids.push(t);
    }
    Ok(tids)
}

/// The (trace id, span id) of every row of a group, in row order: the first columns
/// only, nothing else is decoded.
pub(crate) fn keys(raw: &[u8]) -> Result<Vec<([u8; 16], [u8; 8])>> {
    let mut r = Reader::new(raw, "row group");
    let n = r.len(MAX_ROWS)?;
    let tids = trace_ids(&mut r, n)?;
    let sids = r.take(n * 8)?;
    Ok(tids
        .into_iter()
        .zip(sids.as_chunks::<8>().0.iter().copied())
        .collect())
}

/// Read just trace IDs and item references. A shared prefix is a match if
/// it still contains the first matching ordinal of the previous row.
pub(crate) fn content_hits(
    raw: &[u8],
    wanted: &std::collections::HashSet<u32>,
    hit: &mut dyn FnMut([u8; 16]),
) -> Result<()> {
    let mut r = Reader::new(raw, "row group");
    let n = r.len(MAX_ROWS)?;
    let tids = trace_ids(&mut r, n)?;
    r.take(n * 8)?;
    for _ in 0..n {
        if r.var()? == 1 {
            r.take(8)?;
        }
    }
    for _ in 0..8 {
        let count = r.len(MAX_ROWS)?;
        for _ in 0..count {
            r.bytes()?;
        }
        r.skip_vars(n)?;
    }
    r.take(n * 4)?;
    r.skip_vars(n * 7)?;
    r.take(n * 8)?;
    for _ in 0..n {
        r.bytes()?;
    }
    let mut length = 0;
    let mut first = usize::MAX;
    let mut prev = 0i64;
    for tid in tids {
        let shared = r.len(length)?;
        let added = r.len(MAX_ROWS)?;
        length = shared
            .checked_add(added)
            .ok_or_else(|| corrupt("reference count"))?;
        if first >= shared {
            first = usize::MAX;
        }
        for pos in shared..length {
            prev = prev
                .checked_add(unzigzag(r.var()?))
                .ok_or_else(|| corrupt("item ordinal"))?;
            let ord = u32::try_from(prev).map_err(|_| corrupt("item ordinal"))?;
            if first == usize::MAX && wanted.contains(&ord) {
                first = pos;
            }
        }
        if first != usize::MAX {
            hit(tid);
        }
    }
    if !r.is_empty() {
        return Err(corrupt("trailing bytes"));
    }
    Ok(())
}

/// Decodes a row group. `keep(trace_id, session)` picks the rows to return; the others
/// are skipped without building strings.
pub(crate) fn decode(raw: &[u8], keep: &dyn Fn(&[u8; 16], &str) -> bool) -> Result<Vec<Row>> {
    let mut r = Reader::new(raw, "row group");
    let n = r.len(MAX_ROWS)?;
    let tids = trace_ids(&mut r, n)?;
    let sids = r.take(n * 8)?;
    let span_id = |i: usize| -> [u8; 8] {
        let mut x = [0u8; 8];
        x.copy_from_slice(&sids[i * 8..i * 8 + 8]);
        x
    };
    let mut parents = Vec::with_capacity(n);
    for _ in 0..n {
        parents.push(match r.var()? {
            0 => [0u8; 8],
            1 => r.array::<8>()?,
            k => {
                let k = usize::try_from(k - 2)
                    .ok()
                    .filter(|&k| k < n)
                    .ok_or_else(|| corrupt("parent row"))?;
                span_id(k)
            }
        });
    }
    let strs = string_columns(&mut r, n)?;
    let meta = r.take(n * 4)?;
    let mut starts = Vec::with_capacity(n);
    let mut prev = 0u64;
    for _ in 0..n {
        prev = prev.wrapping_add(unzigzag(r.var()?).cast_unsigned());
        starts.push(prev);
    }
    let mut ends = Vec::with_capacity(n);
    for s in &starts {
        ends.push(s.wrapping_add(unzigzag(r.var()?).cast_unsigned()));
    }
    let mut toks = vec![[0u64; 5]; n];
    for t in 0..5 {
        for row in &mut toks {
            row[t] = r.var()?;
        }
    }
    let costs = r.take(n * 8)?;
    let mut attrs = Vec::with_capacity(n);
    for _ in 0..n {
        attrs.push(r.str()?);
    }
    let mut out = Vec::new();
    let mut prev_refs: Vec<u32> = Vec::new();
    let mut prev_ref = 0i64;
    for i in 0..n {
        let shared = r.len(prev_refs.len())?;
        let added = r.len(MAX_ROWS)?;
        let mut refs: Vec<u32> = prev_refs[..shared].to_vec();
        for _ in 0..added {
            prev_ref += unzigzag(r.var()?);
            refs.push(u32::try_from(prev_ref).map_err(|_| corrupt("item ordinal"))?);
        }
        let session = strs[0].0[strs[0].1[i]];
        if keep(&tids[i], session) {
            let mut rec = SpanRecord {
                trace_id: tids[i],
                span_id: span_id(i),
                parent_id: parents[i],
                span_kind: meta[i * 4],
                status: meta[i * 4 + 1],
                usage_role: meta[i * 4 + 2],
                flags: meta[i * 4 + 3],
                start: starts[i],
                end: ends[i],
                tokens: toks[i],
                cost: f64::from_le_bytes({
                    let mut c = [0u8; 8];
                    c.copy_from_slice(&costs[i * 8..i * 8 + 8]);
                    c
                }),
                attrs: attrs[i].to_owned(),
                ..SpanRecord::default()
            };
            for (k, s) in rec.strings_mut().into_iter().enumerate() {
                strs[k].0[strs[k].1[i]].clone_into(s);
            }
            out.push(Row {
                rec,
                refs: refs.clone(),
            });
        }
        prev_refs = refs;
    }
    if !r.is_empty() {
        return Err(corrupt("trailing bytes"));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(i: u8, parent: u8, refs: Vec<u32>) -> Row {
        let mut rec = SpanRecord {
            trace_id: [i / 3; 16],
            span_id: [i; 8],
            parent_id: [parent; 8],
            session: format!("s{}", i / 5),
            name: "chat".into(),
            model: if i.is_multiple_of(2) {
                "a".into()
            } else {
                String::new()
            },
            start: 1_000 + u64::from(i) * 10,
            end: 900 + u64::from(i),
            tokens: [u64::from(i), 2, 3, 4, 5],
            cost: f64::from(i) / 7.0,
            attrs: format!("{{\"i\":{i}}}"),
            flags: i % 8,
            ..SpanRecord::default()
        };
        rec.kind = "llm".into();
        Row { rec, refs }
    }

    #[test]
    fn content_hits_follow_shared_and_shortened_prefixes() {
        let rows = [
            row(1, 0, vec![0, 2, 3]),
            row(2, 1, vec![0, 2, 3, 4]),
            row(3, 9, vec![0, 2, 1]),
            row(4, 0, vec![0, 1]),
            row(5, 0, vec![]),
            row(6, 2, vec![u32::MAX, 0]),
        ];
        let raw = encode(&rows);
        for ord in [0, 1, 2, 3, 4, 5, u32::MAX] {
            let wanted = std::collections::HashSet::from([ord]);
            let mut ids = Vec::new();
            assert!(content_hits(&raw, &wanted, &mut |id| ids.push(id)).is_ok());
            let expected: Vec<_> = rows
                .iter()
                .filter(|r| r.refs.contains(&ord))
                .map(|r| r.rec.trace_id)
                .collect();
            assert_eq!(ids, expected);
        }
        let empty = std::collections::HashSet::new();
        for cut in 0..raw.len() {
            assert!(content_hits(&raw[..cut], &empty, &mut |_| {}).is_err());
        }
    }

    #[test]
    fn rows_round_trip_and_filter() {
        let rows = vec![
            row(1, 0, vec![0, 1]),
            row(2, 1, vec![0, 1, 2]),
            row(3, 9, vec![5]),
            row(4, 2, vec![]),
            row(5, 0, vec![u32::MAX, 0]),
        ];
        let raw = encode(&rows);
        assert_eq!(decode(&raw, &|_, _| true).ok(), Some(rows.clone()));
        let some = decode(&raw, &|t, _| t == &[1u8; 16]).unwrap_or_default();
        assert_eq!(some, rows[2..5].to_vec());
        for cut in 0..raw.len() {
            assert!(decode(&raw[..cut], &|_, _| true).is_err(), "cut {cut}");
        }
    }

    #[test]
    fn rows_that_name_no_trace_are_refused() {
        // One row, no trace ids.
        let raw = [1u8, 0];
        assert!(keys(&raw).is_err());
        assert!(decode(&raw, &|_, _| true).is_err());
    }
}
