//! Момент из частей даты, как Go-шный `time.Date`.

use jiff::tz::TimeZone;
use ulov_filedb::gotime::GoTime;

/// `time.Date(year, month, day, hour, min, 0, 0, loc)`. Части вне своих
/// пределов переносятся, как в Go: 32 октября — 1 ноября, 25 часов — 1 час
/// следующего дня. `None` — год вне того, что умеет jiff.
pub fn date(
    year: i64,
    month: i64,
    day: i64,
    hour: i64,
    min: i64,
    loc: &TimeZone,
) -> Option<GoTime> {
    // Месяц переносится в год до того, как прибавляются дни.
    let m0 = month - 1;
    let year = year.checked_add(m0.div_euclid(12))?;
    let month = m0.rem_euclid(12) + 1;
    let start = jiff::civil::Date::new(i16::try_from(year).ok()?, month as i8, 1)
        .ok()?
        .at(0, 0, 0, 0);
    // По шагу на часть: у промежутка jiff один знак на все части, и
    // «−1 день + 23 часа» (вчера первого числа) стал бы «−1 д −23 ч».
    let ts = start
        .checked_add(jiff::Span::new().try_days(day - 1).ok()?)
        .ok()?
        .checked_add(jiff::Span::new().try_hours(hour).ok()?)
        .ok()?
        .checked_add(jiff::Span::new().try_minutes(min).ok()?)
        .ok()?
        .to_zoned_datetime(loc.clone())
        .ok()?
        .timestamp();
    Some(GoTime::from_unix(
        ts.as_second(),
        i64::from(ts.subsec_nanosecond()),
    ))
}

/// `Duration.Round(time.Second).String()` для промежутков до часа: «59s»,
/// «1m0s».
pub fn round_seconds(d: std::time::Duration) -> String {
    let secs = (d.as_millis() + 500) / 1000;
    if secs < 60 {
        format!("{secs}s")
    } else {
        format!("{}m{}s", secs / 60, secs % 60)
    }
}

/// `time.Date` после проверок `time.Parse`: месяц 1–12, день в пределах
/// месяца, час до 23, минута до 59.
pub(crate) fn civil_in(
    year: i64,
    month: i64,
    day: i64,
    hour: i64,
    min: i64,
    local: &TimeZone,
) -> Option<GoTime> {
    if !(1..=12).contains(&month) || !(0..24).contains(&hour) || !(0..60).contains(&min) {
        return None;
    }
    let y = i16::try_from(year).ok()?;
    let days = jiff::civil::Date::new(y, month as i8, 1)
        .ok()?
        .days_in_month();
    if day < 1 || day > i64::from(days) {
        return None;
    }
    date(year, month, day, hour, min, local)
}

/// Две цифры (`getnum(value, true)`).
pub(crate) fn fixed2(s: &str) -> Option<(i64, &str)> {
    let b = s.as_bytes();
    if b.len() < 2 || !b[0].is_ascii_digit() || !b[1].is_ascii_digit() {
        return None;
    }
    Some((
        i64::from(b[0] - b'0') * 10 + i64::from(b[1] - b'0'),
        &s[2..],
    ))
}

/// `06`: два байта через `atoi` пакета time — знак допустим.
pub(crate) fn two_char_year(s: &str) -> Option<(i64, &str)> {
    let p = s.get(0..2)?;
    let (neg, digits) = match p.as_bytes()[0] {
        b'-' => (true, &p[1..]),
        b'+' => (false, &p[1..]),
        _ => (false, p),
    };
    if !digits.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let n: i64 = if digits.is_empty() {
        0
    } else {
        digits.parse().ok()?
    };
    Some((if neg { -n } else { n }, &s[2..]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ulov_filedb::gotime::format_rfc3339_nano;

    fn utc(y: i64, mo: i64, d: i64, h: i64, mi: i64) -> String {
        format_rfc3339_nano(date(y, mo, d, h, mi, &TimeZone::UTC).unwrap())
    }

    #[test]
    fn normalizes_like_time_date() {
        assert_eq!(utc(2026, 7, 19, 19, 45), "2026-07-19T19:45:00Z");
        assert_eq!(utc(2026, 10, 32, 0, 0), "2026-11-01T00:00:00Z");
        assert_eq!(utc(2026, 2, 30, 0, 0), "2026-03-02T00:00:00Z");
        assert_eq!(utc(2026, 12, 31, 24, 0), "2027-01-01T00:00:00Z");
        assert_eq!(utc(2026, 1, 1, 99, 99), "2026-01-05T04:39:00Z");
        assert_eq!(utc(2026, 13, 1, 0, 0), "2027-01-01T00:00:00Z");
        // Части с разными знаками: вчера первого числа, час и минута до нуля,
        // нулевой месяц.
        assert_eq!(utc(2026, 3, 0, 23, 30), "2026-02-28T23:30:00Z");
        assert_eq!(utc(2026, 1, 1, -1, 0), "2025-12-31T23:00:00Z");
        assert_eq!(utc(2026, 3, 1, 0, -30), "2026-02-28T23:30:00Z");
        assert_eq!(utc(2026, 0, 1, 0, 0), "2025-12-01T00:00:00Z");
        assert_eq!(utc(2026, 1, -1, 25, 0), "2025-12-31T01:00:00Z");
        let msk = TimeZone::get("Europe/Moscow").unwrap();
        assert_eq!(
            format_rfc3339_nano(date(2026, 7, 23, 8, 56, &msk).unwrap()),
            "2026-07-23T05:56:00Z"
        );
    }
}
