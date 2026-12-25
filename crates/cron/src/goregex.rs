//! Регулярные выражения с классами Go-шного `regexp`.
//!
//! В Go `\d`, `\s`, `\w` и `\b` — только ASCII: `\s` — это `[\t\n\f\r ]`, и
//! неразрывный пробел им не считается, а кириллица — не буква для `\w` и `\b`.
//! В крейте `regex` они по умолчанию Unicode. Шаблоны парсеров переписаны с
//! Go дословно, поэтому классы переводятся здесь, а не в каждом шаблоне.

use regex::Regex;

const DIGIT: &str = "0-9";
const SPACE: &str = r"\t\n\f\r ";
const WORD: &str = "0-9A-Za-z_";

/// Шаблон Go, собранный с классами Go. Ошибка в шаблоне — ошибка программы.
pub fn re(pattern: &str) -> Regex {
    Regex::new(&translate(pattern)).unwrap_or_else(|e| panic!("regex {pattern:?}: {e}"))
}

/// Переводит `\d \D \s \S \w \W \b \B` в ASCII-формы; остальное не меняет.
pub fn translate(p: &str) -> String {
    let mut out = String::with_capacity(p.len() + 16);
    let mut chars = p.chars().peekable();
    // Внутри класса `[...]`: `]` сразу после `[` или `[^` — обычный символ.
    let mut in_class = false;
    let mut class_start = false;
    while let Some(c) = chars.next() {
        if c == '\\' {
            let Some(n) = chars.next() else {
                out.push(c);
                break;
            };
            let class = |set: &str, neg: bool| match (in_class, neg) {
                (false, false) => format!("[{set}]"),
                (false, true) => format!("[^{set}]"),
                (true, false) => set.to_string(),
                (true, true) => format!("[^{set}]"),
            };
            match n {
                'd' | 'D' => out.push_str(&class(DIGIT, n == 'D')),
                's' | 'S' => out.push_str(&class(SPACE, n == 'S')),
                'w' | 'W' => out.push_str(&class(WORD, n == 'W')),
                'b' | 'B' if !in_class => {
                    out.push_str("(?-u:\\");
                    out.push(n);
                    out.push(')');
                }
                _ => {
                    out.push('\\');
                    out.push(n);
                }
            }
            class_start = false;
            continue;
        }
        if in_class {
            if c == ']' && !class_start {
                in_class = false;
            }
            class_start = class_start && c == '^';
        } else if c == '[' {
            in_class = true;
            class_start = true;
            out.push(c);
            if chars.peek() == Some(&'^') {
                out.push('^');
                chars.next();
            }
            continue;
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classes_are_ascii_like_go() {
        // NBSP — не пробел, кириллица — не буква, как в Go.
        assert!(!re(r"a\sb").is_match("a\u{a0}b"));
        assert!(re(r"a\Sb").is_match("a\u{a0}b"));
        assert!(!re(r"^\w+$").is_match("Сезон"));
        assert!(!re(r"^\d$").is_match("٣"));
        // `\b` после кириллицы: в Go границы нет (оба соседа — не ASCII-буквы).
        assert!(!re(r"ГБ\b").is_match("1 ГБ"));
        assert!(re(r"ГБ\b").is_match("1 ГБx"));
        assert!(re(r"(?i)\bhdr\b").is_match("x HDR10+ y hdr"));
        assert!(re(r"\bS\d{1,2}\b").is_match("Сезон S01"));
    }

    #[test]
    fn classes_inside_brackets() {
        assert_eq!(translate(r"[\d.,]+"), "[0-9.,]+");
        assert_eq!(translate(r"[^\s]"), r"[^\t\n\f\r ]");
        assert_eq!(translate(r"[\[\]|]"), r"[\[\]|]");
        assert_eq!(translate(r"[]\d]"), "[]0-9]");
        assert_eq!(translate(r"[^]\s]x\s"), r"[^]\t\n\f\r ]x[\t\n\f\r ]");
        assert!(re(r"^[\S]+$").is_match("a\u{a0}b"));
        assert!(re(r"[\[\]|]").is_match("]"));
    }
}
