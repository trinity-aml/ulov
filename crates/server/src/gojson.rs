//! JSON так, как его пишет jacred-go (`writeCanonicalJSON` и `encoding/json`):
//! ключи объектов по порядку байтов, `<`, `>` и `&` в строках — `\u003c` и т. д.,
//! числа — по правилам Go для float64 (`1500000000`, а не `1500000000.0`;
//! экспонента — от 1e21 и ниже 1e-6).
//!
//! Все числа, и целые тоже, пишутся как float64: `writeCanonicalJSON` не знает
//! типа `[]map[string]any` (строки ответа) и прогоняет его через `json.Marshal`
//! и `json.Unmarshal`. Поэтому переполненный `int` выходит как
//! `-9223372036854776000`, а не `-9223372036854775808`.

use serde_json::Value;

/// `canonicalJSONString`.
pub fn canonical(v: &Value) -> String {
    let mut out = String::new();
    write_value(&mut out, v);
    out
}

/// `json.NewEncoder(w).Encode(v)`: то же и перевод строки в конце.
pub fn encoder_line(v: &Value) -> String {
    let mut out = canonical(v);
    out.push('\n');
    out
}

use ulov_filedb::gojson::write_value;
/// Строка и float64 как у `json.Marshal`: общие с парсерами.
pub use ulov_filedb::gojson::{format_float, write_string};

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
        assert_eq!(format_float(123456789.125), "123456789.125");
        assert_eq!(format_float(i64::MIN as f64), "-9223372036854776000");
        assert_eq!(
            canonical(&json!({"b": "<a&b>\u{1}\u{2028}é", "a": [1, 2.5, null, true]})),
            r#"{"a":[1,2.5,null,true],"b":"\u003ca\u0026b\u003e\u0001\u2028é"}"#
        );
    }
}
