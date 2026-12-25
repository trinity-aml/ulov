//! `gourl::Url` против `net/url` Go: таблица `tests/golden/urls.json` построена
//! `tools/fdb-golden` (`go run . urls`): разбор, поля, `String()`,
//! `EscapedPath()`, `EscapedFragment()` и адрес после замены схемы и хоста
//! (так его строит `/dev/fixselezenurls`). У негодного IPv6 в скобках текст
//! ошибки сверяется до причины, которую добавляет `netip.ParseAddr`.

use serde::Deserialize;
use ulov_filedb::gourl::Url;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Case {
    #[serde(rename = "in")]
    input: String,
    #[serde(default)]
    err: String,
    scheme: String,
    opaque: String,
    has_user: bool,
    host: String,
    path: String,
    raw_path: String,
    raw_query: String,
    fragment: String,
    raw_fragment: String,
    force_query: bool,
    omit_host: bool,
    string: String,
    escaped_path: String,
    escaped_fragment: String,
    rewritten: String,
}

/// Байты как строка `json.Marshal`: каждый негодный байт — U+FFFD.
fn go_lossy(mut b: &[u8]) -> String {
    let mut out = String::new();
    loop {
        match std::str::from_utf8(b) {
            Ok(s) => {
                out.push_str(s);
                return out;
            }
            Err(e) => {
                let (ok, rest) = b.split_at(e.valid_up_to());
                out.push_str(std::str::from_utf8(ok).unwrap());
                out.push('\u{fffd}');
                b = &rest[1..];
            }
        }
    }
}

#[test]
fn parses_and_prints_like_go() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/golden/urls.json");
    let cases: Vec<Case> = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert!(cases.len() > 90);
    let mut failures = Vec::new();
    for c in &cases {
        let got = match Url::parse(&c.input) {
            Err(e) => {
                // Причину ошибки `netip.ParseAddr` порт не повторяет.
                let same = e == c.err
                    || e.starts_with("invalid host: ParseAddr(")
                        && c.err.starts_with(&format!("{e}: "));
                if !same {
                    failures.push(format!("{:?}: ошибка {e:?}, у Go {:?}", c.input, c.err));
                }
                continue;
            }
            Ok(u) => u,
        };
        if !c.err.is_empty() {
            failures.push(format!("{:?}: разобрано, у Go ошибка {:?}", c.input, c.err));
            continue;
        }
        let mut fields = vec![
            ("scheme", got.scheme.clone(), c.scheme.clone()),
            ("opaque", got.opaque.clone(), c.opaque.clone()),
            (
                "hasUser",
                got.user.is_some().to_string(),
                c.has_user.to_string(),
            ),
            ("host", go_lossy(&got.host), c.host.clone()),
            ("path", go_lossy(&got.path), c.path.clone()),
            ("rawPath", got.raw_path.clone(), c.raw_path.clone()),
            ("rawQuery", got.raw_query.clone(), c.raw_query.clone()),
            ("fragment", go_lossy(&got.fragment), c.fragment.clone()),
            (
                "rawFragment",
                got.raw_fragment.clone(),
                c.raw_fragment.clone(),
            ),
            (
                "forceQuery",
                got.force_query.to_string(),
                c.force_query.to_string(),
            ),
            (
                "omitHost",
                got.omit_host.to_string(),
                c.omit_host.to_string(),
            ),
            ("string", got.to_string(), c.string.clone()),
            ("escapedPath", got.escaped_path(), c.escaped_path.clone()),
            (
                "escapedFragment",
                got.escaped_fragment(),
                c.escaped_fragment.clone(),
            ),
        ];
        let mut u = got;
        u.scheme = "https".into();
        u.host = b"use.selezen.club".to_vec();
        fields.push(("rewritten", u.to_string(), c.rewritten.clone()));
        for (name, rust, go) in fields {
            if rust != go {
                failures.push(format!("{:?}: {name} {rust:?}, у Go {go:?}", c.input));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
