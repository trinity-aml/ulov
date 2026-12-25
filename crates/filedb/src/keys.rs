//! Ключ бакета и путь к его файлу — `core.SearchName`, `core.NameToHash`,
//! `core.MD5` и `DB.PathDb` из jacred-go.

use std::path::{Path, PathBuf};

use md5::{Digest, Md5};

/// Нормализованное имя для поиска: нижний регистр, только латиница, кириллица
/// `а-я` и цифры, `ё` → `е`, `щ` → `ш`. Порт `core.SearchName`
/// (`[^a-zA-Zа-яА-Я0-9Ёё]+` после `strings.ToLower`).
///
/// Посимвольное `to_lowercase` в Rust отличается от `unicode.ToLower` в Go только
/// для `İ` (U+0130): Rust даёт `i` + U+0307, Go — `i`. После фильтра результат тот же.
pub fn search_name(val: &str) -> String {
    let mut out = String::with_capacity(val.len());
    for c in val.chars().flat_map(char::to_lowercase) {
        match c {
            'a'..='z' | '0'..='9' | 'а'..='я' => out.push(match c {
                'щ' => 'ш',
                c => c,
            }),
            'ё' => out.push('е'),
            _ => {}
        }
    }
    out
}

/// Ключ бакета `имя:оригинальное_имя` из нормализованных имён; пустая половина
/// берётся из другой. Порт `core.NameToHash` (он же `DB.KeyDb`).
pub fn name_to_hash(name: &str, original: &str) -> String {
    let mut sn = search_name(name);
    let mut so = search_name(original);
    if sn.is_empty() {
        sn.clone_from(&so);
    }
    if so.is_empty() {
        so.clone_from(&sn);
    }
    format!("{sn}:{so}")
}

/// MD5 строки в нижнем шестнадцатеричном виде (`core.MD5`).
pub fn md5_hex(text: &str) -> String {
    Md5::digest(text.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// md5 ключа числом: так сверяются сотни тысяч имён файлов сразу.
pub(crate) fn md5_number(text: &str) -> u128 {
    u128::from_be_bytes(Md5::digest(text.as_bytes()).into())
}

/// md5 из пути бакета при любом `fdbPathLevels`; `None` — это не бакет.
pub(crate) fn md5_from_path(path: &Path) -> Option<u128> {
    let name = path.file_name()?.to_str()?;
    let hex = match name.len() {
        30 => format!("{}{name}", path.parent()?.file_name()?.to_str()?),
        _ => name.to_owned(),
    };
    u128::from_str_radix(&hex, 16).ok()
}

/// Путь к файлу бакета (`DB.PathDb`). При `fdbPathLevels` 2 или 0 —
/// `fdb/<2 символа md5>/<остальные 30>`, при любом другом значении —
/// `fdb/<1 символ>/<весь md5>`.
pub fn bucket_path(data_dir: &Path, path_levels: i64, key: &str) -> PathBuf {
    let h = md5_hex(key);
    let fdb = data_dir.join("fdb");
    if path_levels == 2 || path_levels == 0 {
        fdb.join(&h[..2]).join(&h[2..])
    } else {
        fdb.join(&h[..1]).join(&h)
    }
}
