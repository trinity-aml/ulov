//! Время так, как его разбирает и пишет jacred-go: RFC 3339 по правилам
//! `time.Parse`, запись в формате `time.RFC3339Nano`, нулевое время Go и FILETIME.

use std::time::{SystemTime, UNIX_EPOCH};

/// Момент времени по UTC с точностью до наносекунды — как `time.Time` в Go без
/// часового пояса. Свой тип, а не `jiff::Timestamp`: тот кончается раньше
/// 9999-12-31, а Go принимает любую дату с четырёхзначным годом.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GoTime {
    /// Секунды от 1970-01-01T00:00:00Z.
    secs: i64,
    /// Наносекунды внутри секунды, 0..1e9.
    nanos: u32,
}

/// Нулевое время Go (`time.Time{}`), `0001-01-01T00:00:00Z`. Так в индексе
/// записывается запись без `updateTime`; её FILETIME — 0.
pub const ZERO: GoTime = GoTime {
    secs: -62_135_596_800,
    nanos: 0,
};

impl GoTime {
    /// Момент из секунд и наносекунд Unix; наносекунды переносятся в секунды.
    pub fn from_unix(secs: i64, nanos: i64) -> GoTime {
        GoTime {
            secs: secs + nanos.div_euclid(1_000_000_000),
            nanos: nanos.rem_euclid(1_000_000_000) as u32,
        }
    }

    pub fn now() -> GoTime {
        match SystemTime::now().duration_since(UNIX_EPOCH) {
            Ok(d) => GoTime {
                secs: d.as_secs() as i64,
                nanos: d.subsec_nanos(),
            },
            Err(e) => GoTime::from_unix(0, -(e.duration().as_nanos() as i64)),
        }
    }

    /// Наносекунды от 1970-01-01.
    pub fn unix_nanos(self) -> i128 {
        i128::from(self.secs) * 1_000_000_000 + i128::from(self.nanos)
    }

    pub fn is_zero(self) -> bool {
        self == ZERO
    }
}

/// Тиков по 100 нс от 1601-01-01 (эпоха Windows FILETIME) до 1970-01-01.
const TICKS_BETWEEN_EPOCHS: i128 = 116_444_736_000_000_000;

/// FILETIME (тики по 100 нс от 1601 года, UTC); для нулевого времени — 0. `ToFileTimeUTC`.
pub fn to_file_time_utc(t: GoTime) -> i64 {
    if t.is_zero() {
        return 0;
    }
    (i128::from(t.secs) * 10_000_000 + i128::from(t.nanos / 100) + TICKS_BETWEEN_EPOCHS) as i64
}

/// Переводит FILETIME, посчитанный от эпохи C# `DateTime` (0001 год), к эпохе
/// Windows. Значения не больше 5e17 считаются уже правильными. `NormalizeFileTime`.
pub fn normalize_file_time(ft: i64) -> i64 {
    const CSHARP_EPOCH_DIFF: i64 = 504_911_232_000_000_000;
    if ft > 500_000_000_000_000_000 {
        ft - CSHARP_EPOCH_DIFF
    } else {
        ft
    }
}

/// Следующее значение, отличимое от `ft` в float64. Клиенты синхронизации
/// (Torrs и подобные) сравнивают FILETIME как float64, у которого около 1.34e17
/// шаг 16 тиков. `SyncFileTime`.
pub fn sync_file_time(ft: i64) -> i64 {
    (ft as f64).next_up() as i64
}

/// `time.Time.UnmarshalJSON` (Go 1.26): то же, что `time.Parse` с RFC 3339,
/// но зона обязательна.
pub fn parse_rfc3339_strict(s: &str) -> Option<GoTime> {
    parse(s, b'T', Zone::Required).map(|(t, _)| t)
}

/// `time.Parse(time.RFC3339, s)`: момент и смещение зоны из строки в секундах.
pub fn parse_rfc3339_zoned(s: &str) -> Option<(GoTime, i32)> {
    parse(s, b'T', Zone::Required)
}

/// `time.Parse("2006-01-02 15:04:05", s)`: без зоны (UTC), с теми же
/// вольностями, что у RFC 3339 (час из одной цифры, дробь после секунд).
pub fn parse_space_datetime(s: &str) -> Option<GoTime> {
    parse(s, b' ', Zone::Forbidden).map(|(t, _)| t)
}

/// `parseDotNetTime` из jacred-go: `time.Parse` по макетам RFC3339Nano, RFC3339
/// и `2006-01-02T15:04:05` (без зоны — UTC). Пустая или негодная строка — `None`.
pub fn parse_dotnet_time(s: &str) -> Option<GoTime> {
    parse(s, b'T', Zone::Optional).map(|(t, _)| t)
}

/// [`parse_dotnet_time`] вместе со смещением зоны из строки в секундах: Go
/// хранит его в `time.Time` и пишет обратно при выводе в JSON.
pub fn parse_dotnet_time_zoned(s: &str) -> Option<(GoTime, i32)> {
    parse(s, b'T', Zone::Optional)
}

/// Зона после времени: обязательна (RFC 3339), может быть (`parseDotNetTime`
/// пробует и макет без неё) или её быть не должно (макет без зоны).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Zone {
    Required,
    Optional,
    Forbidden,
}

/// Общий разбор `ГГГГ-ММ-ДДTЧЧ:ММ:СС[.дробь][Z|±ЧЧ:ММ]` (`sep` — знак между
/// датой и временем).
///
/// Повторяет то, что `time.Parse` принимает на деле, а не только саму RFC 3339:
/// час из одной цифры, запятая перед дробью, дробь длиннее 9 цифр (лишнее
/// отбрасывается), смещение до 24:00 и минуты смещения до 60. Сверено с
/// Go 1.26 эталонами tools/fdb-golden.
fn parse(s: &str, sep: u8, zone: Zone) -> Option<(GoTime, i32)> {
    let b = s.as_bytes();
    let mut i = 0;
    let year = fixed(b, &mut i, 4)?;
    lit(b, &mut i, b'-')?;
    let month = fixed(b, &mut i, 2)?;
    lit(b, &mut i, b'-')?;
    let day = fixed(b, &mut i, 2)?;
    lit(b, &mut i, sep)?;
    let hour = if b.get(i + 1).is_some_and(u8::is_ascii_digit) {
        fixed(b, &mut i, 2)?
    } else {
        fixed(b, &mut i, 1)?
    };
    lit(b, &mut i, b':')?;
    let minute = fixed(b, &mut i, 2)?;
    lit(b, &mut i, b':')?;
    let second = fixed(b, &mut i, 2)?;

    let mut nanos = 0i64;
    if matches!(b.get(i), Some(b'.' | b',')) && b.get(i + 1).is_some_and(u8::is_ascii_digit) {
        i += 1;
        let start = i;
        while b.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        let mut scale = 100_000_000;
        for &d in &b[start..(start + 9).min(i)] {
            nanos += i64::from(d - b'0') * scale;
            scale /= 10;
        }
    }

    let offset_secs = match &b[i..] {
        [] if zone != Zone::Required => 0,
        _ if zone == Zone::Forbidden => return None,
        [b'Z'] => 0,
        [sign @ (b'+' | b'-'), h1, h2, b':', m1, m2] => {
            let digits = [*h1, *h2, *m1, *m2];
            if !digits.iter().all(u8::is_ascii_digit) {
                return None;
            }
            let hh = i64::from(h1 - b'0') * 10 + i64::from(h2 - b'0');
            let mm = i64::from(m1 - b'0') * 10 + i64::from(m2 - b'0');
            if hh > 24 || mm > 60 {
                return None;
            }
            let secs = hh * 3600 + mm * 60;
            if *sign == b'-' { -secs } else { secs }
        }
        _ => return None,
    };

    if !(1..=12).contains(&month)
        || day < 1
        || day > days_in_month(year, month)
        || hour > 23
        || minute > 59
        || second > 59
    {
        return None;
    }
    let days = days_from_civil(year, month, day);
    Some((
        GoTime::from_unix(
            days * 86_400 + hour * 3600 + minute * 60 + second - offset_secs,
            nanos,
        ),
        offset_secs as i32,
    ))
}

fn fixed(b: &[u8], i: &mut usize, n: usize) -> Option<i64> {
    let digits = b.get(*i..*i + n)?;
    if !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    *i += n;
    Some(
        digits
            .iter()
            .fold(0, |acc, d| acc * 10 + i64::from(d - b'0')),
    )
}

fn lit(b: &[u8], i: &mut usize, c: u8) -> Option<()> {
    (b.get(*i) == Some(&c)).then(|| *i += 1)
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        4 | 6 | 9 | 11 => 30,
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        _ => 31,
    }
}

/// Дни от 1970-01-01 до даты григорианского календаря (алгоритм Хиннанта).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Обратное к [`days_from_civil`]: (год, месяц, день).
fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

/// Дата момента по UTC: (год, месяц, день).
pub fn utc_date(t: GoTime) -> (i64, i64, i64) {
    civil_from_days(t.secs.div_euclid(86_400))
}

/// `time.Date(y, m, d, 0, 0, 0, 0, time.UTC)` для верной даты.
pub fn utc_midnight(y: i64, m: i64, d: i64) -> GoTime {
    GoTime::from_unix(days_from_civil(y, m, d) * 86_400, 0)
}

/// `t.UTC().AddDate(0, months, days)`: то же время суток; число, которого в
/// новом месяце нет, переносится, как у `time.Date` (31 марта минус месяц —
/// 31 февраля, то есть 3 марта).
pub fn add_date(t: GoTime, months: i64, days: i64) -> GoTime {
    let (y, m, d) = utc_date(t);
    let m0 = y * 12 + (m - 1) + months;
    let first = days_from_civil(m0.div_euclid(12), m0.rem_euclid(12) + 1, 1);
    GoTime {
        secs: (first + d - 1 + days) * 86_400 + t.secs.rem_euclid(86_400),
        nanos: t.nanos,
    }
}

/// Дней в месяце григорианского календаря (`daysIn`).
pub fn month_days(year: i64, month: i64) -> i64 {
    days_in_month(year, month)
}

/// Разложение момента по UTC: (год, месяц, день, час, минута, секунда, наносекунды).
fn utc_parts(t: GoTime) -> (i64, i64, i64, i64, i64, i64, u32) {
    let (y, mo, d) = civil_from_days(t.secs.div_euclid(86_400));
    let sod = t.secs.rem_euclid(86_400);
    (y, mo, d, sod / 3600, sod % 3600 / 60, sod % 60, t.nanos)
}

/// `t.UTC().Format(time.RFC3339Nano)`: дробь без хвостовых нулей, без дроби — без точки.
pub fn format_rfc3339_nano(t: GoTime) -> String {
    format_rfc3339_nano_at(t, 0)
}

/// `Format(time.RFC3339Nano)` для времени в зоне со смещением `offset` секунд —
/// так Go пишет `time.Time` в JSON: `Z` при нулевом смещении, иначе `±ЧЧ:ММ`.
pub fn format_rfc3339_nano_at(t: GoTime, offset: i32) -> String {
    let (y, mo, d, h, mi, s, ns) = utc_parts(GoTime::from_unix(
        t.secs + i64::from(offset),
        i64::from(t.nanos),
    ));
    let mut out = format!("{}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}", year4(y));
    if ns != 0 {
        let frac = format!("{ns:09}");
        out.push('.');
        out.push_str(frac.trim_end_matches('0'));
    }
    if offset == 0 {
        out.push('Z');
    } else {
        let sign = if offset < 0 { '-' } else { '+' };
        let abs = offset.unsigned_abs();
        out.push_str(&format!("{sign}{:02}:{:02}", abs / 3600, abs % 3600 / 60));
    }
    out
}

/// `t.UTC().Format(time.RFC3339)`: без дробной части.
pub fn format_rfc3339_utc(t: GoTime) -> String {
    let (y, mo, d, h, mi, s, _) = utc_parts(t);
    format!("{}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z", year4(y))
}

/// Год, как его пишет Go (`appendInt(b, year, 4)`): знак, затем не меньше
/// четырёх цифр — `-0001`, а не `-001`, как у `{:04}`.
fn year4(y: i64) -> String {
    if y < 0 {
        format!("-{:04}", y.unsigned_abs())
    } else {
        format!("{y:04}")
    }
}

/// `t.UTC().Format(http.TimeFormat)`: `Mon, 02 Jan 2006 15:04:05 GMT`.
pub fn format_http_date(t: GoTime) -> String {
    const DAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let (y, mo, d, h, mi, s, _) = utc_parts(t);
    let weekday = DAYS[t.secs.div_euclid(86_400).rem_euclid(7) as usize];
    format!(
        "{weekday}, {d:02} {} {} {h:02}:{mi:02}:{s:02} GMT",
        MONTHS[(mo - 1) as usize],
        year4(y)
    )
}

/// Год по календарю зоны со смещением `offset` секунд (`t.Year()` в Go).
pub fn year_at(t: GoTime, offset: i32) -> i64 {
    utc_parts(GoTime::from_unix(
        t.secs + i64::from(offset),
        i64::from(t.nanos),
    ))
    .0
}

/// `t.UTC().Format("02.01.2006 15:04")` — формат `LastUpdateDB`.
pub(crate) fn format_dd_mm_yyyy_hh_mm(t: GoTime) -> String {
    let (y, mo, d, h, mi, ..) = utc_parts(t);
    format!("{d:02}.{mo:02}.{y:04} {h:02}:{mi:02}")
}

/// Полночь UTC даты `ДД-ММ-ГГГГ` — как `time.Parse("02-01-2006", s)`; так Go
/// читает дату в имени резервной копии.
pub(crate) fn parse_dd_mm_yyyy(s: &str) -> Option<GoTime> {
    let b = s.as_bytes();
    let mut i = 0;
    let day = fixed(b, &mut i, 2)?;
    lit(b, &mut i, b'-')?;
    let month = fixed(b, &mut i, 2)?;
    lit(b, &mut i, b'-')?;
    let year = fixed(b, &mut i, 4)?;
    if i != b.len() || !(1..=12).contains(&month) || day < 1 || day > days_in_month(year, month) {
        return None;
    }
    Some(GoTime::from_unix(
        days_from_civil(year, month, day) * 86_400,
        0,
    ))
}

/// Сегодняшняя дата в местном часовом поясе как `ДД-ММ-ГГГГ`
/// (`time.Now().Format("02-01-2006")`): так называются резервные копии.
pub fn local_date_today() -> String {
    let date = jiff::Timestamp::now()
        .to_zoned_datetime(jiff::tz::TimeZone::system())
        .date();
    format!("{:02}-{:02}-{:04}", date.day(), date.month(), date.year())
}

/// Сегодняшняя дата в местном часовом поясе как `ГГГГ-ММ-ДД`
/// (`time.Now().Format("2006-01-02")`): так называются файлы журнала базы.
pub fn local_date_iso_today() -> String {
    let date = jiff::Timestamp::now()
        .to_zoned_datetime(jiff::tz::TimeZone::system())
        .date();
    format!("{:04}-{:02}-{:02}", date.year(), date.month(), date.day())
}

/// Местное время сейчас как `ЧЧ:ММ:СС` (`time.Now().Format("15:04:05")`): так
/// помечаются строки журнала дорожек.
pub fn local_clock_now() -> String {
    let time = jiff::Timestamp::now()
        .to_zoned_datetime(jiff::tz::TimeZone::system())
        .time();
    format!(
        "{:02}:{:02}:{:02}",
        time.hour(),
        time.minute(),
        time.second()
    )
}

/// Местная полночь сегодняшнего дня (`todayLocalMidnightUTC` jacred-go:
/// `time.Date(год, месяц, день, 0, 0, 0, 0, time.Local)`).
pub fn local_midnight_today() -> GoTime {
    let tz = jiff::tz::TimeZone::system();
    let today = jiff::Timestamp::now().to_zoned_datetime(tz.clone()).date();
    match today.at(0, 0, 0, 0).to_zoned_datetime(tz) {
        Ok(z) => {
            let ts = z.timestamp();
            GoTime::from_unix(ts.as_second(), i64::from(ts.subsec_nanosecond()))
        }
        Err(_) => GoTime::now(),
    }
}

/// Момент «три дня назад» по местному календарю (`time.Now().AddDate(0, 0, -days)`).
pub(crate) fn local_days_ago(days: i64) -> GoTime {
    use jiff::ToSpan;
    let now = jiff::Timestamp::now().to_zoned_datetime(jiff::tz::TimeZone::system());
    let then = now
        .checked_sub(days.days())
        .map_or_else(|_| now.timestamp(), |t| t.timestamp());
    GoTime::from_unix(then.as_second(), i64::from(then.subsec_nanosecond()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `t.UTC().AddDate(0, months, days)`: число, которого в месяце нет,
    /// переносится в следующий. Границы возраста раздач сверены ещё и эталоном
    /// `ulov-tracks`.
    #[test]
    fn add_date_carries_like_go() {
        for (from, months, days, want) in [
            ("2026-03-31T12:00:00.5Z", -1, 0, "2026-03-03T12:00:00.5Z"),
            ("2024-03-31T00:00:00Z", -1, 0, "2024-03-02T00:00:00Z"),
            ("2024-02-29T23:59:59Z", -12, 0, "2023-03-01T23:59:59Z"),
            ("2024-02-29T23:59:59Z", -48, 0, "2020-02-29T23:59:59Z"),
            ("2026-01-15T00:00:00Z", -1, 0, "2025-12-15T00:00:00Z"),
            ("2026-12-31T00:00:00Z", 2, 0, "2027-03-03T00:00:00Z"),
            ("2026-01-01T01:30:00+03:00", 0, -1, "2025-12-30T22:30:00Z"),
            ("1969-12-31T23:00:00Z", -1, 1, "1969-12-02T23:00:00Z"),
            ("0000-01-15T00:00:00Z", -1, 0, "-0001-12-15T00:00:00Z"),
        ] {
            let t = parse_rfc3339_strict(from).unwrap();
            assert_eq!(
                format_rfc3339_nano(add_date(t, months, days)),
                want,
                "{from}"
            );
        }
    }

    #[test]
    fn civil_round_trip() {
        for days in [-719_528, -1, 0, 1, 19_000, 20_500, 2_932_896] {
            let (y, m, d) = civil_from_days(days);
            assert_eq!(days_from_civil(y, m, d), days, "{y}-{m}-{d}");
        }
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(format_rfc3339_nano(ZERO), "0001-01-01T00:00:00Z");
    }

    /// Год до нулевого Go пишет знаком и четырьмя цифрами.
    #[test]
    fn negative_years_like_go() {
        let t = parse_rfc3339_strict("0000-01-01T00:00:00+01:00").unwrap();
        assert_eq!(format_rfc3339_nano(t), "-0001-12-31T23:00:00Z");
        assert_eq!(format_rfc3339_utc(t), "-0001-12-31T23:00:00Z");
        assert_eq!(format_http_date(t), "Fri, 31 Dec -0001 23:00:00 GMT");
        let far = GoTime::from_unix(-62_167_219_200 - 400 * 31_556_952, 0);
        assert_eq!(format_rfc3339_nano(far), "-0400-01-01T00:00:00Z");
        assert!(parse_rfc3339_strict("-0001-12-31T23:00:00Z").is_none());
    }

    #[test]
    fn space_layout() {
        let t = |s| parse_space_datetime(s).map(format_rfc3339_nano);
        assert_eq!(
            t("2024-05-01 10:00:00").as_deref(),
            Some("2024-05-01T10:00:00Z")
        );
        assert_eq!(
            t("2024-05-01 9:00:00.5").as_deref(),
            Some("2024-05-01T09:00:00.5Z")
        );
        assert_eq!(t("2024-05-01 10:00:00Z"), None);
        assert_eq!(t("2024-05-01 10:00:00+03:00"), None);
        assert_eq!(t("2024-05-01T10:00:00"), None);
        assert_eq!(t("2024-02-30 10:00:00"), None);
    }

    #[test]
    fn backup_dates() {
        assert_eq!(
            parse_dd_mm_yyyy("14-11-2026")
                .map(format_rfc3339_nano)
                .as_deref(),
            Some("2026-11-14T00:00:00Z")
        );
        for bad in ["14-11-26", "31-02-2026", "14-11-2026x", "1-11-2026", ""] {
            assert_eq!(parse_dd_mm_yyyy(bad), None, "{bad}");
        }
        assert_eq!(local_date_today().len(), 10);
        assert!(local_days_ago(3) < GoTime::now());
    }
}
