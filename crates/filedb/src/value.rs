//! Записи бакета и чтение их полей так, как это делает jacred-go
//! (`asString`, `asInt`, `asStringSlice`, `torrentTime`, `torrentKey`).
//!
//! Go хранит запись как `map[string]any` после `json.Unmarshal`, поэтому все
//! числа в ней — float64. Функции ниже приводят значения к тем же результатам,
//! хотя `serde_json` хранит целые числа точно.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::Value;

use crate::gotime::{self, GoTime};
use crate::keys;

/// Одна раздача: JSON-объект с полями `url`, `title`, `name`, `originalname`,
/// `trackerName`, `updateTime` и др. Неизвестные поля сохраняются как есть.
pub type Torrent = serde_json::Map<String, Value>;

/// Содержимое файла бакета: URL раздачи → запись. `None` — запись `null`,
/// которую Go читает как nil-карту и пишет обратно как `null`.
/// `BTreeMap`, чтобы ключи писались по порядку, как у `encoding/json`.
///
/// Записи за `Arc`: копии бакета (кэш, несохранённая версия, черновики парсеров,
/// поиск) делят их между собой. Запись в памяти — около 3 КБ, а в бакете «NHL» на
/// проде 20 тысяч раздач. Менять запись — через `Arc::make_mut`.
pub type Bucket = BTreeMap<String, Option<Arc<Torrent>>>;

/// Значение как строка (`asString`): строка — как есть, `null` и отсутствие — "",
/// остальное — как `fmt.Sprint` в Go (числа — как float64 в формате `%v`).
pub fn as_string(v: Option<&Value>) -> Cow<'_, str> {
    match v {
        None | Some(Value::Null) => Cow::Borrowed(""),
        Some(Value::String(s)) => Cow::Borrowed(s),
        Some(v) => Cow::Owned(go_sprint(v)),
    }
}

/// `fmt.Sprint` значения, полученного из `json.Unmarshal` в `any`.
pub(crate) fn go_sprint(v: &Value) -> String {
    match v {
        Value::Null => "<nil>".into(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => go_format_float(n.as_f64().unwrap_or(0.0)),
        Value::String(s) => s.clone(),
        Value::Array(a) => {
            let items: Vec<String> = a.iter().map(go_sprint).collect();
            format!("[{}]", items.join(" "))
        }
        Value::Object(m) => {
            let items: Vec<String> = m
                .iter()
                .map(|(k, v)| format!("{k}:{}", go_sprint(v)))
                .collect();
            format!("map[{}]", items.join(" "))
        }
    }
}

/// float64 в формате `%v` Go (`strconv.FormatFloat(f, 'g', -1, 64)` с порогом
/// экспоненты 6 для кратчайшей записи): `100`, `123456.7`, `1e+06`, `7.934952079e+09`, `1e-05`.
fn go_format_float(f: f64) -> String {
    if f.is_nan() {
        return "NaN".into();
    }
    if f.is_infinite() {
        return if f > 0.0 { "+Inf" } else { "-Inf" }.into();
    }
    if f == 0.0 {
        return if f.is_sign_negative() { "-0" } else { "0" }.into();
    }
    // `{:e}` в Rust — кратчайшие цифры в виде `d.ddde<exp>`.
    let sci = format!("{f:e}");
    let (mantissa, exp) = sci.split_once('e').unwrap_or((&sci, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    if !(-4..6).contains(&exp) {
        let sign = if exp < 0 { '-' } else { '+' };
        format!("{mantissa}e{sign}{:02}", exp.abs())
    } else {
        format!("{f}")
    }
}

/// Значение как целое (`asInt`): число отбрасывает дробь, строка разбирается
/// `strconv.Atoi` после обрезки пробелов (при переполнении — предел, при ошибке — 0),
/// остальное — 0.
pub fn as_int(v: Option<&Value>) -> i64 {
    match v {
        Some(Value::Number(n)) => go_float_to_int(n.as_f64().unwrap_or(0.0)),
        Some(Value::String(s)) => go_atoi(s.trim()),
        _ => 0,
    }
}

/// Значение как float64 (`asFloat`): число — как есть, строка — `strconv.ParseFloat`
/// (ошибка — 0), остальное — 0.
pub fn as_float(v: Option<&Value>) -> f64 {
    match v {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => s.parse().unwrap_or(0.0),
        _ => 0.0,
    }
}

/// `int(f)` в Go на amd64: дробь отбрасывается, вне диапазона int64 и NaN —
/// `math.MinInt64`.
pub fn go_float_to_int(f: f64) -> i64 {
    if f.is_nan() || f >= 9_223_372_036_854_775_808.0 || f < -9_223_372_036_854_775_808.0 {
        i64::MIN
    } else {
        f as i64
    }
}

/// `strconv.Atoi` с отброшенной ошибкой: знак `+`/`-`, только цифры; переполнение
/// даёт предел со знаком, синтаксическая ошибка — 0.
fn go_atoi(s: &str) -> i64 {
    let (neg, digits) = match s.as_bytes().first() {
        Some(b'-') => (true, &s[1..]),
        Some(b'+') => (false, &s[1..]),
        _ => (false, s),
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return 0;
    }
    let mut acc: i128 = 0;
    for b in digits.bytes() {
        acc = acc * 10 + i128::from(b - b'0');
        if acc > i128::from(i64::MAX) + 1 {
            break;
        }
    }
    let v = if neg { -acc } else { acc };
    v.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}

/// Массив как список строк (`asStringSlice`); не массив — `None`.
pub fn as_string_slice(v: Option<&Value>) -> Option<Vec<String>> {
    match v {
        Some(Value::Array(a)) => Some(a.iter().map(|x| as_string(Some(x)).into_owned()).collect()),
        _ => None,
    }
}

/// Время из поля записи (`torrentTime`): строка в одном из форматов
/// `parseDotNetTime`, иначе нулевое время Go.
pub fn torrent_time(t: &Torrent, field: &str) -> GoTime {
    match t.get(field) {
        Some(Value::String(s)) => gotime::parse_dotnet_time(s).unwrap_or(gotime::ZERO),
        _ => gotime::ZERO,
    }
}

/// [`torrent_time`] вместе со смещением зоны, записанным в строке.
pub fn torrent_time_zoned(t: &Torrent, field: &str) -> (GoTime, i32) {
    match t.get(field) {
        Some(Value::String(s)) => gotime::parse_dotnet_time_zoned(s).unwrap_or((gotime::ZERO, 0)),
        _ => (gotime::ZERO, 0),
    }
}

/// Ключ бакета, в который должна попасть запись (`DB.torrentKey`): из `name` и
/// `originalname`, пустое берётся из другого. Для записи без имён — `":"`.
pub fn torrent_key(t: &Torrent) -> String {
    let name = as_string(t.get("name"));
    let original = as_string(t.get("originalname"));
    let original = if original.is_empty() {
        name.clone()
    } else {
        original
    };
    let name = if name.is_empty() {
        original.clone()
    } else {
        name
    };
    keys::name_to_hash(&name, &original)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atoi_matches_go() {
        assert_eq!(go_atoi("42"), 42);
        assert_eq!(go_atoi("+7"), 7);
        assert_eq!(go_atoi("-3"), -3);
        assert_eq!(go_atoi("1e3"), 0);
        assert_eq!(go_atoi(""), 0);
        assert_eq!(go_atoi("-"), 0);
        assert_eq!(go_atoi("99999999999999999999"), i64::MAX);
        assert_eq!(go_atoi("-99999999999999999999"), i64::MIN);
        assert_eq!(go_atoi("-9223372036854775808"), i64::MIN);
    }
}
