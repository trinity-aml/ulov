//! JSON с семантикой Go для парсеров. Чтение (`json.Unmarshal`: [`GoDecode`],
//! [`unmarshal`], [`decode_first`], макрос `go_decode_struct!`) и
//! [`go_lossy_utf8`] — из `ulov-filedb`; здесь то, что нужно только
//! парсерам.

pub use ulov_filedb::go_decode_struct;
pub use ulov_filedb::gojson::{GoDecode, InPlace, decode_first, go_lossy_utf8, unmarshal};

/// float64, строка и экранирование готового JSON как у `json.Marshal`: общие
/// с базой и сервером.
pub use ulov_filedb::gojson::{escape_html, format_float, write_string};

/// float64 в `map[string]any`, каким его прочтёт JSON, записанный Go:
/// целое — целым числом (`512000`, а не `512000.0`), иначе дробью.
/// Бесконечность (`json.Marshal` на ней падает) — `null`.
pub fn float_value(f: f64) -> serde_json::Value {
    serde_json::from_str(&format_float(f)).unwrap_or(serde_json::Value::Null)
}

/// Байты как строка `json.Marshal`: негодный UTF-8 — `\ufffd` на каждый
/// байт (настоящий U+FFFD пишется как есть), остальное — [`write_string`].
pub fn write_bytes(out: &mut String, b: &[u8]) {
    let mut body = String::new();
    for chunk in b.utf8_chunks() {
        write_string(&mut body, chunk.valid());
        // Без кавычек `write_string`.
        out.push_str(&body[1..body.len() - 1]);
        body.clear();
        for _ in chunk.invalid() {
            out.push_str("\\ufffd");
        }
    }
}

/// `strings.TrimSpace` над байтами: негодный байт — не пробел.
pub fn trim_space_bytes(b: &[u8]) -> &[u8] {
    let Some(first) = b.utf8_chunks().next() else {
        return b;
    };
    let valid = first.valid();
    if valid.len() == b.len() {
        let s = valid.trim();
        let start = s.as_ptr() as usize - valid.as_ptr() as usize;
        return &b[start..start + s.len()];
    }
    let start = valid.len() - valid.trim_start().len();
    let last = b.utf8_chunks().last().expect("chunk");
    let end = if last.invalid().is_empty() {
        b.len() - (last.valid().len() - last.valid().trim_end().len())
    } else {
        b.len()
    };
    &b[start..end]
}
