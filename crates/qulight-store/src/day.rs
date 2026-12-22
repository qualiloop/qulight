//! Day numbers (days since 1970-01-01, UTC) and their folder names (`YYYYMMDD`).

/// Nanoseconds per day.
pub const NS_PER_DAY: u64 = 86_400 * 1_000_000_000;

/// The day a span is stored under: the UTC day it started, or the day it was received
/// when its start time is missing or more than a day after it was received (a wrong
/// clock must not create far-future day files).
#[must_use]
pub fn day_of(start: u64, received: u64) -> u32 {
    let t = if start == 0 || (received > 0 && start > received.saturating_add(NS_PER_DAY)) {
        received
    } else {
        start
    };
    u32::try_from(t / NS_PER_DAY).unwrap_or(u32::MAX)
}

/// `(year, month, day)` of a day number (Howard Hinnant's civil-from-days).
#[must_use]
pub fn civil(day: u32) -> (i64, u32, u32) {
    let z = i64::from(day) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = u32::try_from(doy - (153 * mp + 2) / 5 + 1).unwrap_or(1);
    let m = u32::try_from(if mp < 10 { mp + 3 } else { mp - 9 }).unwrap_or(1);
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Day number of a civil date.
#[must_use]
pub fn from_civil(y: i64, m: u32, d: u32) -> Option<u32> {
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = i64::from(if m > 2 { m - 3 } else { m + 9 });
    let doy = (153 * mp + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let day = u32::try_from(days).ok()?;
    (civil(day) == (if m <= 2 { y + 1 } else { y }, m, d)).then_some(day)
}

/// Folder name of a day: `YYYYMMDD`.
#[must_use]
pub fn folder(day: u32) -> String {
    let (y, m, d) = civil(day);
    format!("{y:04}{m:02}{d:02}")
}

/// Day number of a folder name.
#[must_use]
pub fn parse_folder(name: &str) -> Option<u32> {
    if name.len() != 8 || !name.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    from_civil(
        name[..4].parse().ok()?,
        name[4..6].parse().ok()?,
        name[6..].parse().ok()?,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folders_round_trip() {
        assert_eq!(folder(0), "19700101");
        assert_eq!(folder(20_791), "20261204");
        assert_eq!(parse_folder("20240229"), Some(19_782));
        assert_eq!(parse_folder("20230229"), None);
        for d in (0..60_000).step_by(7) {
            assert_eq!(parse_folder(&folder(d)), Some(d));
        }
    }

    #[test]
    fn day_of_falls_back_to_received() {
        let r = 20_000 * NS_PER_DAY + 5;
        assert_eq!(day_of(0, r), 20_000);
        assert_eq!(day_of(r - NS_PER_DAY, r), 19_999);
        assert_eq!(day_of(r + 3 * NS_PER_DAY, r), 20_000);
    }
}
