//! Timestamps as the agents write them, to nanoseconds since the Unix epoch.

use serde_json::Value;

const NS_PER_SEC: u64 = 1_000_000_000;
const NS_PER_MS: u64 = 1_000_000;

/// Days from 1970-01-01 to the civil date (proleptic Gregorian), for years from 1970.
fn days_from_civil(year: i64, month: u32, day: u32) -> Option<u64> {
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = i64::from(month);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    u64::try_from(era * 146_097 + doe - 719_468).ok()
}

fn digits(s: &str, from: usize, len: usize) -> Option<u32> {
    let part = s.get(from..from + len)?;
    if !part.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    part.parse().ok()
}

/// Parses an RFC 3339 / ISO 8601 date-time: `2026-12-04T12:00:00.123Z`, with any number of
/// fraction digits, a `±HH:MM` offset, or no zone (read as UTC). A space may stand for `T`.
pub(crate) fn parse_iso(text: &str) -> Option<u64> {
    let s = text.trim();
    let year = i64::from(digits(s, 0, 4)?);
    if s.get(4..5)? != "-" || s.get(7..8)? != "-" {
        return None;
    }
    let (month, day) = (digits(s, 5, 2)?, digits(s, 8, 2)?);
    if !matches!(s.get(10..11)?, "T" | "t" | " ") || s.get(13..14)? != ":" {
        return None;
    }
    let (hour, minute) = (digits(s, 11, 2)?, digits(s, 14, 2)?);
    let second = if s.get(16..17) == Some(":") {
        digits(s, 17, 2)?
    } else {
        return None;
    };
    if hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    let mut rest = &s[19..];
    let mut nanos: u64 = 0;
    if let Some(frac) = rest.strip_prefix('.').or_else(|| rest.strip_prefix(',')) {
        let len = frac.bytes().take_while(u8::is_ascii_digit).count();
        if len == 0 {
            return None;
        }
        let kept = &frac[..len.min(9)];
        nanos = kept.parse::<u64>().ok()? * 10u64.pow(9 - u32::try_from(kept.len()).ok()?);
        rest = &frac[len..];
    }
    let offset_secs: i64 = match rest {
        "" | "Z" | "z" => 0,
        zone => {
            let sign = match zone.as_bytes().first()? {
                b'+' => 1,
                b'-' => -1,
                _ => return None,
            };
            let zone = zone[1..].replace(':', "");
            if zone.len() != 4 {
                return None;
            }
            let h = i64::from(digits(&zone, 0, 2)?);
            let m = i64::from(digits(&zone, 2, 2)?);
            sign * (h * 3600 + m * 60)
        }
    };
    let days = days_from_civil(year, month, day)?;
    let local = days * 86_400 + u64::from(hour) * 3600 + u64::from(minute) * 60 + u64::from(second);
    let utc = i64::try_from(local).ok()? - offset_secs;
    // Checked: years past 2554 do not fit in u64 nanoseconds.
    u64::try_from(utc)
        .ok()?
        .checked_mul(NS_PER_SEC)?
        .checked_add(nanos)
}

/// Reads a time from JSON: an ISO string, or a number in seconds, milliseconds or
/// nanoseconds (told apart by size, as the agents use all three).
pub(crate) fn from_json(v: &Value) -> Option<u64> {
    match v {
        Value::String(s) => {
            parse_iso(s).or_else(|| s.trim().parse::<f64>().ok().and_then(from_number))
        }
        Value::Number(n) => n.as_f64().and_then(from_number),
        _ => None,
    }
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "checked to be a positive time below 2^63 ns first"
)]
fn from_number(n: f64) -> Option<u64> {
    if !n.is_finite() || n <= 0.0 {
        return None;
    }
    let ns = if n < 1e11 {
        n * 1e9 // seconds
    } else if n < 1e14 {
        n * 1e6 // milliseconds
    } else if n < 1e17 {
        n * 1e3 // microseconds
    } else {
        n
    };
    (ns < 9.2e18).then_some(ns as u64)
}

/// Milliseconds to nanoseconds.
pub(crate) fn ms(n: u64) -> u64 {
    n.saturating_mul(NS_PER_MS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn iso_forms() {
        let base = 1_764_849_600 * NS_PER_SEC; // 2025-12-04T12:00:00Z
        assert_eq!(parse_iso("2025-12-04T12:00:00Z"), Some(base));
        assert_eq!(
            parse_iso("2025-12-04T12:00:00.123Z"),
            Some(base + 123 * NS_PER_MS)
        );
        assert_eq!(
            parse_iso("2025-12-04T12:00:00.123456789Z"),
            Some(base + 123_456_789)
        );
        assert_eq!(parse_iso("2025-12-04 12:00:00"), Some(base));
        assert_eq!(parse_iso("2025-12-04T14:00:00+02:00"), Some(base));
        assert_eq!(parse_iso("2025-12-04T11:30:00-00:30"), Some(base));
        assert_eq!(
            parse_iso("2000-03-01T00:00:00Z"),
            Some(951_868_800 * NS_PER_SEC)
        );
        for bad in [
            "",
            "yesterday",
            "2025-13-01T00:00:00Z",
            "2025-12-04T12:00",
            "2025-12-04T12:00:00Q",
        ] {
            assert_eq!(parse_iso(bad), None, "{bad}");
        }
    }

    #[test]
    fn json_numbers_by_size() {
        let base = 1_764_849_600 * NS_PER_SEC;
        assert_eq!(from_json(&json!(1_764_849_600)), Some(base));
        assert_eq!(from_json(&json!(1_764_849_600_000_u64)), Some(base));
        assert_eq!(from_json(&json!(1_764_849_600_000_000_000_u64)), Some(base));
        assert_eq!(from_json(&json!("1764849600000")), Some(base));
        assert_eq!(
            from_json(&json!(1_764_849_600.5)),
            Some(base + 500 * NS_PER_MS)
        );
        assert_eq!(from_json(&json!(null)), None);
        assert_eq!(from_json(&json!(-5)), None);
    }
}

#[cfg(test)]
mod overflow_tests {
    use super::parse_iso;

    #[test]
    fn far_future_times_are_refused() {
        assert_eq!(parse_iso("2600-01-01T00:00:00Z"), None);
        assert!(parse_iso("2500-01-01T00:00:00Z").is_some());
    }
}
