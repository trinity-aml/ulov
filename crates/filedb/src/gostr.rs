//! Строковые функции Go, которые расходятся с одноимёнными в Rust.
//!
//! `strings.ToLower`/`ToUpper` в Go отображают каждую руну в одну руну (простое
//! отображение Unicode), а `str::to_lowercase` в Rust — полное: `İ` даёт две
//! руны, `Σ` в конце слова — `ς`. `strings.EqualFold` сравнивает по простой
//! свёртке регистра.

/// `strings.ToLower`.
pub fn to_lower(s: &str) -> String {
    s.chars().map(lower1).collect()
}

/// `strings.ToUpper`.
pub fn to_upper(s: &str) -> String {
    s.chars().map(upper1).collect()
}

/// `strings.EqualFold`.
pub fn equal_fold(a: &str, b: &str) -> bool {
    let mut a = a.chars();
    let mut b = b.chars();
    loop {
        match (a.next(), b.next()) {
            (None, None) => return true,
            (Some(x), Some(y)) => {
                if x != y && lower1(x) != lower1(y) && upper1(x) != upper1(y) {
                    return false;
                }
            }
            _ => return false,
        }
    }
}

/// `unicode.ToLower`: одна руна в одну. Где полное отображение даёт несколько
/// рун (`İ` → `i̇`), простое даёт первую из них.
pub fn lower1(c: char) -> char {
    if c.is_ascii() {
        return c.to_ascii_lowercase();
    }
    c.to_lowercase().next().unwrap_or(c)
}

/// `unicode.ToUpper`. Полное отображение в несколько рун (`ß` → `SS`) в
/// простом отсутствует, и руна остаётся как есть.
pub fn upper1(c: char) -> char {
    if c.is_ascii() {
        return c.to_ascii_uppercase();
    }
    let mut it = c.to_uppercase();
    match (it.next(), it.next()) {
        (Some(u), None) => u,
        _ => c,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_go() {
        assert_eq!(to_lower("İSTANBUL ΟΔΟΣ"), "istanbul οδοσ");
        assert_eq!(to_upper("straße"), "STRAßE");
        assert!(equal_fold("Kinozal", "KINOZAL"));
        assert!(equal_fold("ſelezen", "Selezen"));
        assert!(!equal_fold("rutor", "rutor2"));
    }
}
