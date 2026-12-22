//! Time helpers. All corpus times are Unix nanoseconds.

/// 2026-12-01T00:00:00Z, the default start of generated data.
pub const BASE_NS: u64 = 1_796_083_200 * NS_PER_S;

/// Nanoseconds per millisecond.
pub const NS_PER_MS: u64 = 1_000_000;
/// Nanoseconds per second.
pub const NS_PER_S: u64 = 1_000_000_000;
/// Nanoseconds per day.
pub const NS_PER_DAY: u64 = 86_400 * NS_PER_S;

/// Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (
        y,
        u32::try_from(m).unwrap_or(1),
        u32::try_from(d).unwrap_or(1),
    )
}

fn parts(ns: u64) -> (i64, u32, u32, u64, u64, u64, u64) {
    let secs = ns / NS_PER_S;
    let frac = ns % NS_PER_S;
    let days = i64::try_from(secs / 86_400).unwrap_or(0);
    let sod = secs % 86_400;
    let (y, m, d) = civil_from_days(days);
    (y, m, d, sod / 3600, (sod / 60) % 60, sod % 60, frac)
}

/// RFC 3339 with milliseconds and `Z`, as JavaScript `toISOString()` prints it.
#[must_use]
pub fn iso_ms(ns: u64) -> String {
    let (y, mo, d, h, mi, s, frac) = parts(ns);
    format!(
        "{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}.{:03}Z",
        frac / NS_PER_MS
    )
}

/// RFC 3339 with microseconds and `+00:00`, as Python `datetime.isoformat()` prints it.
#[must_use]
pub fn iso_us_offset(ns: u64) -> String {
    let (y, mo, d, h, mi, s, frac) = parts(ns);
    format!(
        "{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}.{:06}+00:00",
        frac / 1000
    )
}

/// RFC 3339 with microseconds and `Z`.
#[must_use]
pub fn iso_us(ns: u64) -> String {
    let (y, mo, d, h, mi, s, frac) = parts(ns);
    format!(
        "{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}.{:06}Z",
        frac / 1000
    )
}

/// `YYYY-MM-DDTHH-MM-SS`, the Codex rollout file name stamp.
#[must_use]
pub fn file_stamp(ns: u64) -> String {
    let (y, mo, d, h, mi, s, _) = parts(ns);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}-{mi:02}-{s:02}")
}

/// Unix milliseconds.
#[must_use]
pub fn unix_ms(ns: u64) -> u64 {
    ns / NS_PER_MS
}

/// Unix seconds.
#[must_use]
pub fn unix_s(ns: u64) -> u64 {
    ns / NS_PER_S
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_is_first_of_december_2026() {
        assert_eq!(iso_ms(BASE_NS), "2026-12-01T00:00:00.000Z");
        assert_eq!(
            iso_us_offset(BASE_NS + 1_500_000),
            "2026-12-01T00:00:00.001500+00:00"
        );
        assert_eq!(iso_ms(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(
            iso_ms(1_709_210_096_789 * NS_PER_MS),
            "2024-02-29T12:34:56.789Z"
        );
        assert_eq!(
            file_stamp(BASE_NS + 3_723 * NS_PER_S),
            "2026-12-01T01-02-03"
        );
    }
}
