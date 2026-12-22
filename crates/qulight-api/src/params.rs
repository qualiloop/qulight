//! Query strings, times and cursors.

use qulight_store::day::{NS_PER_DAY, civil, from_civil};

/// A bad request parameter, with a message for the client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BadParam(pub String);

impl std::fmt::Display for BadParam {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Decoded `key=value` pairs of a query string, in order.
#[derive(Debug, Clone, Default)]
pub struct Query(Vec<(String, String)>);

impl Query {
    /// Parses a raw query string (`a=1&b=x%20y`). `+` means a space.
    #[must_use]
    pub fn parse(raw: &str) -> Self {
        Self(
            raw.split('&')
                .filter(|p| !p.is_empty())
                .map(|p| {
                    let (k, v) = p.split_once('=').unwrap_or((p, ""));
                    (decode(k), decode(v))
                })
                .collect(),
        )
    }

    /// The last value of `key`, when set and not empty.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&str> {
        self.0
            .iter()
            .rev()
            .find(|(k, v)| k == key && !v.is_empty())
            .map(|(_, v)| v.as_str())
    }

    /// Every value of `key` (repeated keys and comma lists both work). `\,` is a comma
    /// inside a value.
    #[must_use]
    pub fn all(&self, key: &str) -> Vec<String> {
        let mut out = Vec::new();
        for (_, list) in self.0.iter().filter(|(k, _)| k == key) {
            let mut value = String::new();
            for part in list.split_inclusive(',') {
                if let Some(head) = part.strip_suffix(r"\,") {
                    value.push_str(head);
                    value.push(',');
                    continue;
                }
                value.push_str(part.strip_suffix(',').unwrap_or(part));
                out.push(std::mem::take(&mut value));
            }
            out.push(value);
        }
        out.retain_mut(|v| {
            *v = v.trim().to_owned();
            !v.is_empty()
        });
        out
    }

    /// Names of the parameters given.
    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(|(k, _)| k.as_str())
    }

    /// An unsigned number parameter.
    ///
    /// # Errors
    ///
    /// When the value is not a whole number.
    pub fn u64(&self, key: &str) -> Result<Option<u64>, BadParam> {
        self.get(key)
            .map(|v| {
                v.parse()
                    .map_err(|_| BadParam(format!("{key} must be a whole number, not '{v}'")))
            })
            .transpose()
    }

    /// A decimal number parameter.
    ///
    /// # Errors
    ///
    /// When the value is not a finite number.
    pub fn f64(&self, key: &str) -> Result<Option<f64>, BadParam> {
        self.get(key)
            .map(|v| {
                v.parse::<f64>()
                    .ok()
                    .filter(|x| x.is_finite())
                    .ok_or_else(|| BadParam(format!("{key} must be a number, not '{v}'")))
            })
            .transpose()
    }

    /// A time parameter (see [`parse_time`]).
    ///
    /// # Errors
    ///
    /// When the value is not a time.
    pub fn time(&self, key: &str) -> Result<Option<u64>, BadParam> {
        self.get(key)
            .map(|v| {
                parse_time(v).ok_or_else(|| {
                    BadParam(format!(
                        "{key} must be an RFC 3339 time (2026-12-05T10:00:00Z), a date (2026-12-05) or Unix milliseconds, not '{v}'"
                    ))
                })
            })
            .transpose()
    }
}

fn hex_val(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

/// Percent-decodes a query string part (`+` as space); bad escapes are kept as they are.
#[must_use]
pub fn decode(s: &str) -> String {
    decode_with(s, true)
}

/// Percent-decodes a path segment (`+` stays `+`).
#[must_use]
pub fn decode_path(s: &str) -> String {
    decode_with(s, false)
}

#[allow(
    clippy::many_single_char_names,
    reason = "byte parsing reads best with short names"
)]
fn decode_with(s: &str, plus_space: bool) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' if plus_space => out.push(b' '),
            b'%' if i + 2 < b.len() => match (hex_val(b[i + 1]), hex_val(b[i + 2])) {
                (Some(h), Some(l)) => {
                    out.push((h << 4) | l);
                    i += 2;
                }
                _ => out.push(b'%'),
            },
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parses a 32-character hex trace id.
#[must_use]
pub fn trace_id(s: &str) -> Option<[u8; 16]> {
    let b = s.as_bytes();
    if b.len() != 32 {
        return None;
    }
    let mut out = [0u8; 16];
    for (i, o) in out.iter_mut().enumerate() {
        *o = (hex_val(b[2 * i])? << 4) | hex_val(b[2 * i + 1])?;
    }
    Some(out)
}

/// Parses a time: RFC 3339 (`2026-12-05T10:00:00.5Z`, `+02:00` offsets), a plain date
/// (`2026-12-05`, midnight UTC) or Unix milliseconds. Returns ns since the Unix epoch.
#[must_use]
#[allow(
    clippy::many_single_char_names,
    reason = "date parsing reads best with short names"
)]
pub fn parse_time(s: &str) -> Option<u64> {
    let s = s.trim();
    if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) {
        return s.parse::<u64>().ok()?.checked_mul(1_000_000);
    }
    let b = s.as_bytes();
    if b.len() < 10 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let num = |r: std::ops::Range<usize>| -> Option<u32> {
        let t = s.get(r)?;
        t.bytes()
            .all(|c| c.is_ascii_digit())
            .then(|| t.parse().ok())
            .flatten()
    };
    let day = from_civil(i64::from(num(0..4)?), num(5..7)?, num(8..10)?)?;
    // Checked: dates past about 2554 do not fit in u64 nanoseconds.
    let mut ns = u64::from(day).checked_mul(NS_PER_DAY)?;
    if b.len() == 10 {
        return Some(ns);
    }
    if !matches!(b[10], b'T' | b't' | b' ') || b.len() < 19 || b[13] != b':' || b[16] != b':' {
        return None;
    }
    let (h, m, sec) = (num(11..13)?, num(14..16)?, num(17..19)?);
    if h > 23 || m > 59 || sec > 60 {
        return None;
    }
    ns =
        ns.checked_add((u64::from(h) * 3600 + u64::from(m) * 60 + u64::from(sec)) * 1_000_000_000)?;
    let mut i = 19;
    if b.get(i) == Some(&b'.') {
        i += 1;
        let start = i;
        let mut frac = 0u64;
        while i < b.len() && b[i].is_ascii_digit() {
            if i - start < 9 {
                frac = frac * 10 + u64::from(b[i] - b'0');
            }
            i += 1;
        }
        let digits = i - start;
        if digits == 0 {
            return None;
        }
        for _ in digits..9 {
            frac *= 10;
        }
        ns = ns.checked_add(frac)?;
    }
    match b.get(i) {
        Some(b'Z' | b'z') if i + 1 == b.len() => Some(ns),
        Some(&sign @ (b'+' | b'-')) if b.len() == i + 6 && b[i + 3] == b':' => {
            let oh = u64::from(num(i + 1..i + 3)?);
            let om = u64::from(num(i + 4..i + 6)?);
            let off = (oh * 3600 + om * 60) * 1_000_000_000;
            if sign == b'+' {
                ns.checked_sub(off)
            } else {
                ns.checked_add(off)
            }
        }
        _ => None,
    }
}

/// RFC 3339 UTC time with nanoseconds trimmed to milliseconds when they are zero.
#[must_use]
#[allow(
    clippy::many_single_char_names,
    reason = "date fields read best with short names"
)]
pub fn format_time(ns: u64) -> String {
    let day = u32::try_from(ns / NS_PER_DAY).unwrap_or(u32::MAX);
    let (y, mo, d) = civil(day);
    let rest = ns % NS_PER_DAY;
    let secs = rest / 1_000_000_000;
    let frac = rest % 1_000_000_000;
    let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
    if frac.is_multiple_of(1_000_000) {
        format!(
            "{y:04}-{mo:02}-{d:02}T{h:02}:{m:02}:{s:02}.{:03}Z",
            frac / 1_000_000
        )
    } else {
        format!("{y:04}-{mo:02}-{d:02}T{h:02}:{m:02}:{s:02}.{frac:09}Z")
    }
}

/// A position in a list ordered by time, newest first, then by id: the next page starts
/// after it. Opaque to clients; stable because it names a time and an id, not an offset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cursor {
    /// Time of the last item returned.
    pub time: u64,
    /// Id of the last item returned.
    pub id: String,
    /// A text search that stopped inside the rest of a day: where it goes on.
    pub scan: Option<ScanState>,
}

/// Where a text search stopped inside the older traces of a day (see
/// `query::list_traces_until`): the place in the day's files and the traces found so far
/// in the part read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanState {
    /// Where the day's files are read on from.
    pub pos: qulight_store::engine::DayScanPos,
    /// Traces found so far (not in list order); at most the page size plus one.
    pub hits: Vec<[u8; 16]>,
    /// Older traces were found too and left out of `hits` (a later page finds them again).
    pub cut: bool,
    /// [`ScanState::key`] of the text searched: a cursor used with another text does not
    /// go on with this state (its hits are of the other text).
    pub text: [u8; 8],
}

/// Most traces a cursor carries: one more than the largest page.
const MAX_CARRIED: usize = crate::query::MAX_LIMIT + 1;

impl ScanState {
    /// The key of a search text kept in the state: the first 8 bytes of its BLAKE3 hash.
    #[must_use]
    pub fn key(text: &[u8]) -> [u8; 8] {
        let h = blake3::hash(text);
        let mut k = [0; 8];
        k.copy_from_slice(&h.as_bytes()[..8]);
        k
    }

    fn to_bytes(&self) -> Vec<u8> {
        let mut b = self.pos.to_bytes();
        b.push(u8::from(self.cut));
        b.extend_from_slice(&self.text);
        for h in &self.hits {
            b.extend_from_slice(h);
        }
        b
    }

    fn from_bytes(b: &[u8]) -> Option<Self> {
        let pos = qulight_store::engine::DayScanPos::from_bytes(b.get(..29)?)?;
        let cut = match b.get(29)? {
            0 => false,
            1 => true,
            _ => return None,
        };
        let text = b.get(30..38)?.try_into().ok()?;
        let rest = b.get(38..)?;
        // No page makes a cursor with more than `MAX_CARRIED` traces.
        if rest.len() % 16 != 0 || rest.len() / 16 > MAX_CARRIED {
            return None;
        }
        let hits = rest.as_chunks::<16>().0.to_vec();
        Some(Self {
            pos,
            hits,
            cut,
            text,
        })
    }
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/// URL-safe base64 without padding (shorter than hex for the found traces of a cursor).
fn b64_encode(b: &[u8]) -> String {
    let mut out = String::with_capacity(b.len().div_ceil(3) * 4);
    for c in b.chunks(3) {
        let n = c
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, &x)| n | u32::from(x) << (16 - 8 * i));
        for i in 0..=c.len() {
            out.push(char::from(B64[(n >> (18 - 6 * i) & 63) as usize]));
        }
    }
    out
}

fn b64_decode(s: &str) -> Option<Vec<u8>> {
    let val = |c: u8| {
        B64.iter()
            .position(|&x| x == c)
            .and_then(|p| u32::try_from(p).ok())
    };
    let mut out = Vec::with_capacity(s.len() / 4 * 3 + 2);
    for c in s.as_bytes().chunks(4) {
        if c.len() == 1 {
            return None;
        }
        let mut n = 0u32;
        for (i, &x) in c.iter().enumerate() {
            n |= val(x)? << (18 - 6 * i);
        }
        for i in 0..c.len() - 1 {
            out.push(u8::try_from(n >> (16 - 8 * i) & 0xff).ok()?);
        }
    }
    Some(out)
}

impl Cursor {
    /// A cursor at a time and an id.
    #[must_use]
    pub fn at(time: u64, id: String) -> Self {
        Self {
            time,
            id,
            scan: None,
        }
    }

    /// The text form: `<time>.<hex of id>`, then `.<base64 of the scan state>` when there
    /// is one.
    #[must_use]
    pub fn encode(&self) -> String {
        let mut s = format!(
            "{}.{}",
            self.time,
            qulight_store::record::to_hex(self.id.as_bytes())
        );
        if let Some(scan) = &self.scan {
            s.push('.');
            s.push_str(&b64_encode(&scan.to_bytes()));
        }
        s
    }

    /// Parses [`Cursor::encode`].
    ///
    /// # Errors
    ///
    /// When the text is not a cursor.
    pub fn decode(s: &str) -> Result<Self, BadParam> {
        let bad = || BadParam("cursor is not valid: pass next_cursor from a previous page".into());
        let (t, rest) = s.split_once('.').ok_or_else(bad)?;
        let (id, scan) = match rest.split_once('.') {
            Some((id, scan)) => (id, Some(scan)),
            None => (rest, None),
        };
        let time = t.parse().map_err(|_| bad())?;
        let b = id.as_bytes();
        if b.len() % 2 != 0 {
            return Err(bad());
        }
        let bytes: Option<Vec<u8>> = b
            .chunks(2)
            .map(|c| Some((hex_val(c[0])? << 4) | hex_val(c[1])?))
            .collect();
        let id = String::from_utf8(bytes.ok_or_else(bad)?).map_err(|_| bad())?;
        let scan = scan
            .map(|x| {
                b64_decode(x)
                    .and_then(|b| ScanState::from_bytes(&b))
                    .ok_or_else(bad)
            })
            .transpose()?;
        Ok(Self { time, id, scan })
    }

    /// The cursor for a page of `limit` rows: a search state that carries more than
    /// `limit + 1` traces (made for a larger page) drops them and is marked cut, so the
    /// page reads the rest of that day again from its start instead of holding them.
    #[must_use]
    pub fn for_limit(mut self, limit: usize) -> Self {
        if let Some(s) = &mut self.scan
            && s.hits.len() > limit.saturating_add(1)
        {
            s.hits = Vec::new();
            s.cut = true;
        }
        self
    }

    /// Whether an item at `(time, id)` comes after this cursor in the list order (newer
    /// first, then id ascending).
    #[must_use]
    pub fn before(&self, time: u64, id: &str) -> bool {
        time < self.time || (time == self.time && id > self.id.as_str())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "test code fails loudly")]
    use super::*;

    #[test]
    fn times_parse_and_format() {
        let t = parse_time("2026-12-05T10:00:00Z").unwrap();
        assert_eq!(format_time(t), "2026-12-05T10:00:00.000Z");
        assert_eq!(parse_time("2026-12-05T12:00:00+02:00"), Some(t));
        assert_eq!(parse_time("2026-12-05T09:30:00-00:30"), Some(t));
        assert_eq!(
            parse_time("2026-12-05T10:00:00.123456789Z").unwrap() - t,
            123_456_789
        );
        assert_eq!(
            parse_time("2026-12-05T10:00:00.5Z").unwrap() - t,
            500_000_000
        );
        assert_eq!(
            parse_time("2026-12-05").unwrap(),
            t - 10 * 3_600_000_000_000
        );
        assert_eq!(parse_time("1000"), Some(1_000_000_000));
        for bad in [
            "",
            "yesterday",
            "2026-13-01",
            "2026-12-05T25:00:00Z",
            "2026-12-05T10:00:00",
            "2026-12-05T10:00:00.Z",
        ] {
            assert_eq!(parse_time(bad), None, "{bad}");
        }
        assert_eq!(format_time(t + 1), "2026-12-05T10:00:00.000000001Z");
    }

    #[test]
    fn queries_decode() {
        let q = Query::parse("a=1&b=x%20y+z&m=a,b&m=c&e=&bad=%zz%4");
        assert_eq!(q.get("a"), Some("1"));
        assert_eq!(q.get("b"), Some("x y z"));
        assert_eq!(q.all("m"), ["a", "b", "c"]);
        let escaped = Query::parse(r"m=a\,+b,c&m=\,&m=d\&m=,+,");
        assert_eq!(escaped.all("m"), ["a, b", "c", ",", r"d\"]);
        assert_eq!(q.get("e"), None);
        assert_eq!(q.get("bad"), Some("%zz%4"));
        assert!(q.u64("b").is_err());
        assert_eq!(q.u64("a").unwrap(), Some(1));
    }

    #[test]
    fn cursors_round_trip_and_order() {
        let c = Cursor::at(5, "sess/ä".into());
        assert_eq!(Cursor::decode(&c.encode()).unwrap(), c);
        for n in 0..4 {
            let pos = qulight_store::engine::DayScanPos::from_bytes(&[7; 29]).unwrap();
            let scan = Cursor {
                scan: Some(ScanState {
                    pos,
                    hits: (0..n).map(|i| [i; 16]).collect(),
                    cut: n == 2,
                    text: ScanState::key(b"failed"),
                }),
                ..c.clone()
            };
            assert_eq!(Cursor::decode(&scan.encode()).unwrap(), scan);
        }
        for i in 0..70u8 {
            let b: Vec<u8> = (0..i).map(|x| x.wrapping_mul(37)).collect();
            assert_eq!(b64_decode(&b64_encode(&b)).unwrap(), b);
        }
        assert!(Cursor::decode("1.00.x").is_err());
        assert!(Cursor::decode("x").is_err());
        assert!(Cursor::decode("1.zz").is_err());
        assert!(c.before(4, "a"));
        assert!(c.before(5, "zzz"));
        assert!(!c.before(5, "sess/ä"));
        assert!(!c.before(6, "a"));
    }

    #[test]
    fn trace_ids() {
        assert_eq!(trace_id(&"0a".repeat(16)), Some([10; 16]));
        assert_eq!(trace_id("0a"), None);
        assert_eq!(trace_id(&"zz".repeat(16)), None);
    }
}

#[cfg(test)]
mod overflow_tests {
    use super::parse_time;

    #[test]
    fn times_past_u64_nanoseconds_are_refused() {
        assert_eq!(parse_time("2600-01-01"), None);
        assert_eq!(parse_time("2555-01-01T00:00:00Z"), None);
        assert_eq!(parse_time("2554-07-21T23:34:33.709551616Z"), None);
        assert_eq!(parse_time("9999-12-31T23:59:59.999Z"), None);
        assert_eq!(parse_time("2554-07-21"), Some(18_446_659_200_000_000_000));
    }
}
