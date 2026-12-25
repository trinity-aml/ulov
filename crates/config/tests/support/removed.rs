//! Настройки jacred-go, которых здесь нет: рантайм Go, TorrServer, ключи, которые
//! не читал и сам jacred-go, и секция неперенесённого Viruseproject. Старый файл с
//! ними загружается, но обратно они не пишутся. Функции убирают их из эталонов Go.

/// Ключи верхнего уровня.
const TOP: [&str; 9] = [
    "web",
    "log",
    "memlimit",
    "gcpercent",
    "tracksdelay",
    "trackscategory",
    "tsuri",
    "flaresolverr",
    "Viruseproject",
];
/// Ключи внутри секции трекера и записи `globalproxy`.
const NESTED: [&str; 2] = ["reqMinute", "BypassOnLocal"];

/// `(отступ, ключ)` строки YAML или JSON с отступами.
fn key(line: &str) -> (usize, &str) {
    let t = line.trim_start_matches(' ');
    let k = t.split(':').next().unwrap_or("").trim_matches('"');
    (line.len() - t.len(), k)
}

/// init.yaml, записанный Go, — без этих ключей. Другой текст не меняется.
pub fn yaml(text: &str) -> String {
    if !text.starts_with("---\nlistenip: ") {
        return text.to_string();
    }
    let mut out = String::new();
    let mut lines = text.split_inclusive('\n').peekable();
    while let Some(line) = lines.next() {
        let (indent, k) = key(line);
        if indent == 0 && TOP.contains(&k) {
            while lines.next_if(|l| l.starts_with(' ')).is_some() {}
            // Пустая строка после секции трекера.
            if k == "Viruseproject" {
                lines.next_if(|l| *l == "\n");
            }
        } else if indent == 0 || !NESTED.contains(&k) {
            out.push_str(line);
        }
    }
    out
}

/// JSON `/admin/config` с отступами, как его пишет Go, — без этих ключей.
/// Другой текст не меняется.
pub fn json(text: &str) -> String {
    if !text.starts_with("{\n  \"listenip\": ") {
        return text.to_string();
    }
    let mut out = String::new();
    let mut lines = text.split_inclusive('\n');
    while let Some(line) = lines.next() {
        let (indent, k) = key(line);
        if indent == 2 && TOP.contains(&k) {
            // Вложенное значение — до его закрывающей скобки.
            if line.ends_with("{\n") || line.ends_with("[\n") {
                for l in lines.by_ref() {
                    if key(l).0 == 2 {
                        break;
                    }
                }
            }
        } else if indent <= 2 || !NESTED.contains(&k) {
            out.push_str(line);
        }
    }
    out
}

/// Предупреждения Go о значениях, которые здесь не читаются. Нужна только тестам
/// конфига.
#[allow(dead_code)]
pub fn warnings(text: &str) -> String {
    text.split_inclusive('\n')
        .filter(|l| {
            let path = l.trim_start_matches("config: ").split(':').next();
            let path = path.unwrap_or("");
            let (section, k) = path.split_once('.').unwrap_or((path, ""));
            !TOP.contains(&section) && !NESTED.contains(&k)
        })
        .collect()
}
