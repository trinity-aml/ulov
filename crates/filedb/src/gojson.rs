//! JSON так, как его пишет `encoding/json` Go для значений, прочитанных
//! `json.Unmarshal` в `any`: ключи объектов по порядку байтов, `<`, `>`, `&`,
//! U+2028 и U+2029 в строках — через `\u`, все числа — float64 (`1500000000`,
//! а не `1500000000.0`; экспонента — от 1e21 и ниже 1e-6).
//!
//! Общее для журнала изменений базы (`fdblog.rs`), парсеров и сервера.
//!
//! Здесь же чтение JSON с семантикой `json.Unmarshal` ([`GoDecode`],
//! [`unmarshal`], [`decode_first`], макрос `go_decode_struct!`): им пользуются
//! парсеры и загрузка Camoufox (ответ GitHub API).

use serde_json::Value;

/// `json.Marshal(v)`.
pub fn marshal(v: &Value) -> String {
    let mut out = String::new();
    write_value(&mut out, v);
    out
}

/// Значение как у `json.Marshal`; целые числа тоже как float64, поэтому
/// переполненный `int` выходит как `-9223372036854776000`.
pub fn write_value(out: &mut String, v: &Value) {
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&format_float(n.as_f64().unwrap_or(0.0))),
        Value::String(s) => write_string(out, s),
        Value::Array(a) => {
            out.push('[');
            for (i, it) in a.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_value(out, it);
            }
            out.push(']');
        }
        Value::Object(m) => write_object(out, m.iter()),
    }
}

/// Объект из пар; ключи пишутся по порядку байтов, как у `map[string]any`.
pub fn write_object<'a>(out: &mut String, pairs: impl Iterator<Item = (&'a String, &'a Value)>) {
    let mut pairs: Vec<_> = pairs.collect();
    pairs.sort_unstable_by(|a, b| a.0.cmp(b.0));
    out.push('{');
    for (i, (k, v)) in pairs.into_iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        write_string(out, k);
        out.push(':');
        write_value(out, v);
    }
    out.push('}');
}

/// float64 как в `encoding/json`: `strconv.AppendFloat(f, 'f', -1, 64)`, а для
/// |f| < 1e-6 и |f| ≥ 1e21 — `'e'` с экспонентой без ведущего нуля (`1e-7`, `1e+21`).
pub fn format_float(f: f64) -> String {
    let abs = f.abs();
    if abs == 0.0 || (1e-6..1e21).contains(&abs) {
        return format!("{f}");
    }
    let sci = format!("{f:e}");
    let (mantissa, exp) = sci.split_once('e').unwrap_or((&sci, "0"));
    match exp.strip_prefix('-') {
        Some(neg) => format!("{mantissa}e-{neg}"),
        None => format!("{mantissa}e+{exp:0>2}"),
    }
}

/// Строка как у `json.Marshal` (с `SetEscapeHTML(true)`, по умолчанию).
pub fn write_string(out: &mut String, s: &str) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '<' | '>' | '&' | '\0'..='\u{1f}' => {
                let b = c as u8;
                out.push_str("\\u00");
                out.push(HEX[usize::from(b >> 4)] as char);
                out.push(HEX[usize::from(b & 15)] as char);
            }
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Готовый JSON от `serde_json` — в экранирование `json.Encoder`
/// (`SetEscapeHTML(true)`): `<`, `>`, `&`, U+2028 и U+2029 — через `\u`.
/// Вне строк в JSON этих знаков не бывает, поэтому замена безопасна.
pub fn escape_html(json: &str) -> String {
    let mut out = String::with_capacity(json.len());
    for c in json.chars() {
        match c {
            '<' => out.push_str("\\u003c"),
            '>' => out.push_str("\\u003e"),
            '&' => out.push_str("\\u0026"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            c => out.push(c),
        }
    }
    out
}

#[path = "gojson_decode.rs"]
mod decode;
pub use decode::{GoDecode, InPlace, decode_first, go_lossy_utf8, unmarshal};

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn matches_go() {
        assert_eq!(format_float(1_500_000_000.0), "1500000000");
        assert_eq!(format_float(1.5), "1.5");
        assert_eq!(format_float(1e21), "1e+21");
        assert_eq!(format_float(1.5e-7), "1.5e-7");
        assert_eq!(format_float(1e-10), "1e-10");
        assert_eq!(format_float(0.000001), "0.000001");
        assert_eq!(format_float(-0.0), "-0");
        assert_eq!(format_float(i64::MIN as f64), "-9223372036854776000");
        assert_eq!(
            marshal(&json!({"b": "<a&b>\u{1}\u{8}\u{2028}é", "a": [1, 2.5, null, true], "": {}})),
            r#"{"":{},"a":[1,2.5,null,true],"b":"\u003ca\u0026b\u003e\u0001\b\u2028é"}"#
        );
    }
}
