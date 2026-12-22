//! Small helpers: RFC 3339 timestamps, calendar days, and deterministic ids for records
//! that arrive without trace or span ids (coding-agent log events, hook payloads).

/// Days since 1970-01-01 for a proleptic Gregorian date (Howard Hinnant's algorithm).
#[must_use]
pub(crate) fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = i64::from(m);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Parses `YYYY-MM-DD` into days since the Unix epoch.
#[must_use]
pub(crate) fn parse_date(text: &str) -> Option<i64> {
    let bytes = text.as_bytes();
    if bytes.len() < 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    let year: i64 = text.get(0..4)?.parse().ok()?;
    let month: u32 = text.get(5..7)?.parse().ok()?;
    let day: u32 = text.get(8..10)?.parse().ok()?;
    ((1..=12).contains(&month) && (1..=31).contains(&day))
        .then(|| days_from_civil(year, month, day))
}

const NANOS_PER_SEC: i64 = 1_000_000_000;
const SECS_PER_DAY: i64 = 86_400;

/// Days since the Unix epoch for a nanosecond timestamp.
#[must_use]
pub(crate) fn unix_nanos_to_days(ns: u64) -> i64 {
    i64::try_from(ns / 1_000_000_000).unwrap_or(i64::MAX) / SECS_PER_DAY
}

/// Parses an RFC 3339 / ISO 8601 timestamp (`2026-12-04T10:00:01.120Z`,
/// `2026-12-04T10:00:00.120000+00:00`, also with a space instead of `T`) into Unix
/// nanoseconds. A surrounding pair of JSON quotes is ignored (Langfuse sends the time
/// JSON-encoded). `None` for anything else or for times before 1970.
#[must_use]
pub(crate) fn parse_rfc3339(s: &str) -> Option<u64> {
    let s = s.trim().trim_matches('"');
    let days = parse_date(s)?;
    let rest = s.get(10..)?;
    let (h, mi, sec, mut tail) = if rest.is_empty() {
        (0, 0, 0, "")
    } else {
        let t = rest.strip_prefix(['T', 't', ' '])?;
        let h: i64 = t.get(0..2)?.parse().ok()?;
        let mi: i64 = t.get(3..5)?.parse().ok()?;
        let sec: i64 = t.get(6..8)?.parse().ok()?;
        if t.as_bytes().get(2) != Some(&b':') || t.as_bytes().get(5) != Some(&b':') {
            return None;
        }
        (h, mi, sec, t.get(8..)?)
    };
    let mut frac_ns: i64 = 0;
    if let Some(f) = tail.strip_prefix('.') {
        let digits: String = f.chars().take_while(char::is_ascii_digit).collect();
        tail = &f[digits.len()..];
        let mut scaled = digits.clone();
        scaled.truncate(9);
        while scaled.len() < 9 {
            scaled.push('0');
        }
        frac_ns = scaled.parse().ok()?;
    }
    let offset_secs = match tail {
        "" | "Z" | "z" => 0,
        t if t.starts_with('+') || t.starts_with('-') => {
            let sign = if t.starts_with('-') { -1 } else { 1 };
            let oh: i64 = t.get(1..3)?.parse().ok()?;
            // At most two minute digits: a longer run would overflow `om * 60`.
            let om: i64 = t
                .get(3..)
                .map(|r| r.strip_prefix(':').unwrap_or(r))
                .filter(|r| !r.is_empty())
                .map_or(Some(0), |r| {
                    (r.len() <= 2).then(|| r.parse().ok()).flatten()
                })?;
            sign * (oh * 3600 + om * 60)
        }
        _ => return None,
    };
    let secs = days * SECS_PER_DAY + h * 3600 + mi * 60 + sec - offset_secs;
    let ns = secs.checked_mul(NANOS_PER_SEC)?.checked_add(frac_ns)?;
    u64::try_from(ns).ok()
}

/// 64-bit FNV-1a. Used only to derive stable ids, never for security.
fn fnv1a64(parts: &[&str], seed: u64) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325 ^ seed;
    for p in parts {
        for b in p.bytes() {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        // Separator so ["ab","c"] and ["a","bc"] differ.
        h ^= 0xff;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// A 32-hex-digit trace id derived from `parts`.
#[must_use]
pub(crate) fn synth_trace_id(parts: &[&str]) -> String {
    format!(
        "{:016x}{:016x}",
        fnv1a64(parts, 0x7472_6163_6500_0001),
        fnv1a64(parts, 0x7472_6163_6500_0002)
    )
}

/// A 16-hex-digit span id derived from `parts`.
#[must_use]
pub(crate) fn synth_span_id(parts: &[&str]) -> String {
    format!("{:016x}", fnv1a64(parts, 0x7370_616e_0000_0001))
}

/// Lowercase hex of bytes (for ids that arrive as raw bytes).
#[must_use]
pub(crate) fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(s, "{b:02x}");
    }
    s
}

/// Milliseconds as a float to whole nanoseconds, clamped at zero.
#[must_use]
pub(crate) fn ms_to_ns(ms: f64) -> u64 {
    if !ms.is_finite() || ms <= 0.0 {
        return 0;
    }
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "positive and finite, durations fit in u64 nanoseconds"
    )]
    let ns = (ms * 1_000_000.0) as u64;
    ns
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_days() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2000, 3, 1), 11_017);
        assert_eq!(parse_date("2026-12-04"), Some(days_from_civil(2026, 12, 4)));
        assert_eq!(parse_date("2026-13-04"), None);
    }

    #[test]
    fn rfc3339() {
        let base = parse_rfc3339("2026-12-04T10:00:00Z").unwrap();
        assert_eq!(base % 1_000_000_000, 0);
        assert_eq!(
            parse_rfc3339("2026-12-04T10:00:01.120Z").unwrap(),
            base + 1_120_000_000
        );
        assert_eq!(
            parse_rfc3339("2026-12-04T12:00:00.000000+02:00").unwrap(),
            base
        );
        assert_eq!(
            parse_rfc3339("\"2026-12-04T10:00:00.412000Z\"").unwrap(),
            base + 412_000_000
        );
        assert_eq!(parse_rfc3339("2026-12-04 10:00:00").unwrap(), base);
        assert!(parse_rfc3339("yesterday").is_none());
        assert!(parse_rfc3339("2026-12-04T10:00:00Q").is_none());
    }

    #[test]
    fn synthetic_ids_are_stable_and_sized() {
        let a = synth_trace_id(&["s1", "p1"]);
        assert_eq!(a.len(), 32);
        assert_eq!(a, synth_trace_id(&["s1", "p1"]));
        assert_ne!(synth_trace_id(&["s1p", "1"]), a);
        assert_eq!(synth_span_id(&["x"]).len(), 16);
    }
}
