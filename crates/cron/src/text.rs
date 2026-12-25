//! Обработка текста страниц: `core.StripTagsAndCollapseSpaces` и
//! `html.UnescapeString` из jacred-go.

/// `StripTagsAndCollapseSpaces`: убирает `<…>`, схлопывает пробелы (с NBSP)
/// в один ASCII-пробел и обрезает края.
pub fn strip_tags_and_collapse_spaces(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_tag = false;
    let mut prev_space = true;
    for c in s.chars() {
        if in_tag {
            if c == '>' {
                in_tag = false;
            }
            continue;
        }
        if c == '<' {
            in_tag = true;
            continue;
        }
        if matches!(c, ' ' | '\t' | '\n' | '\r' | '\u{a0}') {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
            continue;
        }
        prev_space = false;
        out.push(c);
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

/// `html.UnescapeString`: именованные и числовые ссылки HTML5.
pub fn html_unescape(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    htmlize::unescape(s).into_owned()
}

/// `strings.TrimSpace` и проверка на пустоту — `firstNonEmpty` парсеров.
pub fn first_non_empty<'a>(values: &[&'a str]) -> &'a str {
    values
        .iter()
        .map(|v| v.trim())
        .find(|v| !v.is_empty())
        .unwrap_or("")
}

/// `strings.NewReplacer(pairs...).Replace(s)`: за один проход слева
/// направо, в каждой позиции — первая подходящая пара в порядке перечисления.
pub fn go_replace(s: &str, pairs: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    'scan: while i < s.len() {
        for (old, new) in pairs {
            if s[i..].starts_with(old) {
                out.push_str(new);
                i += old.len();
                continue 'scan;
            }
        }
        let ch = s[i..].chars().next().expect("char at boundary");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_and_collapse() {
        assert_eq!(
            strip_tags_and_collapse_spaces("  <b>a</b>\u{a0}\n b <i x=\"1\">c</i>  "),
            "a b c"
        );
        assert_eq!(strip_tags_and_collapse_spaces("x\u{2003}y"), "x\u{2003}y");
        assert_eq!(strip_tags_and_collapse_spaces(""), "");
    }

    #[test]
    fn unescape_like_go() {
        assert_eq!(
            html_unescape("a &amp; b &quot;c&quot; &#039;d&#39;"),
            "a & b \"c\" 'd'"
        );
        assert_eq!(html_unescape("&lt;&gt;&nbsp;&hellip;"), "<>\u{a0}…");
        assert_eq!(html_unescape("&#x41;&#65;&#128;&#0;"), "AA€\u{fffd}");
        assert_eq!(html_unescape("&amp x &unknown; &"), "& x &unknown; &");
    }
}
