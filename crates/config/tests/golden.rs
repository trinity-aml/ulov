//! Сверка с настоящим Go-кодом jacred-go.
//!
//! Эталоны в `tests/golden/` сгенерированы из `app.LoadConfig`, `app.MarshalYAML` и
//! `json.Unmarshal` jacred-go программой `tools/config-golden`. Для каждого
//! `<имя>.in.yaml` проверяется:
//! - `<имя>.out.yaml` — запись совпадает побайтово;
//! - `<имя>.json` — JSON для `/admin/config` совпадает по значениям (`null` и `[]`
//!   для списков считаются равными: Go отдаёт пустой срез как `null`);
//! - `<имя>.warnings` — предупреждения совпадают дословно;
//! - `<имя>.patch.json`, если есть — наложение JSON из `/settings` даёт
//!   `<имя>.patched.json` и `<имя>.patched.yaml`.
//!
//! Настройки, которых здесь нет, из эталонов убирает `support/removed.rs`.

#[path = "support/removed.rs"]
mod removed;

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;
use ulov_config::{Config, FlareSolverrGoConfig, marshal_yaml, parse_into};

fn golden_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden")
}

fn inputs() -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = fs::read_dir(golden_dir())
        .expect("каталог golden")
        .map(|e| e.unwrap().path())
        .filter(|p| p.to_string_lossy().ends_with(".in.yaml"))
        .collect();
    v.sort();
    assert!(v.len() >= 5, "входных файлов меньше ожидаемого: {v:?}");
    v
}

fn sibling(input: &Path, ext: &str) -> PathBuf {
    let s = input.to_string_lossy();
    PathBuf::from(format!("{}{ext}", s.strip_suffix(".in.yaml").unwrap()))
}

/// Разбор поверх умолчаний Go: браузер у него — `auto` без окна, а здесь —
/// CloakBrowser (`the_default_browser_is_cloakbrowser_with_a_window`).
fn load_like_go(input: &Path) -> (Config, Vec<String>) {
    let mut cfg = Config::defaults();
    cfg.flaresolverr_go = FlareSolverrGoConfig::default();
    let warnings = parse_into(&fs::read_to_string(input).unwrap(), &mut cfg);
    (cfg, warnings)
}

/// `null` в списковых полях Go — пустой срез; у Rust-списка такого различия нет.
fn normalize(v: Value) -> Value {
    match v {
        Value::Null => Value::Array(vec![]),
        Value::Array(a) => Value::Array(a.into_iter().map(normalize).collect()),
        Value::Object(m) => Value::Object(m.into_iter().map(|(k, v)| (k, normalize(v))).collect()),
        other => other,
    }
}

fn assert_json_matches(got: &Config, want_path: &Path) {
    let text = fs::read_to_string(want_path).unwrap();
    let kept = removed::json(&text);
    assert_ne!(kept, text, "{}: нечего убирать", want_path.display());
    let want: Value = serde_json::from_str(&kept).unwrap();
    let got = serde_json::to_value(got).unwrap();
    let (got, want) = (normalize(got), normalize(want));
    if got != want {
        let (g, w) = (got.as_object().unwrap(), want.as_object().unwrap());
        let mut diff = Vec::new();
        for k in g.keys().chain(w.keys()) {
            if g.get(k) != w.get(k) && !diff.contains(k) {
                diff.push(k.clone());
            }
        }
        let details: Vec<String> = diff
            .iter()
            .map(|k| format!("  {k}:\n    rust: {:?}\n    go:   {:?}", g.get(k), w.get(k)))
            .collect();
        panic!(
            "{}: JSON расходится по ключам\n{}",
            want_path.display(),
            details.join("\n")
        );
    }
}

fn assert_text_matches(got: &str, want_path: &Path, kept: fn(&str) -> String) {
    let want = kept(&fs::read_to_string(want_path).unwrap());
    if got != want {
        let first = got
            .lines()
            .zip(want.lines())
            .position(|(a, b)| a != b)
            .unwrap_or_else(|| got.lines().count().min(want.lines().count()));
        panic!(
            "{}: расхождение в строке {}\n  rust: {:?}\n  go:   {:?}",
            want_path.display(),
            first + 1,
            got.lines().nth(first),
            want.lines().nth(first)
        );
    }
}

#[test]
fn matches_go_on_every_input() {
    for input in inputs() {
        let (config, warnings) = load_like_go(&input);

        let yaml = marshal_yaml(&config);
        assert_text_matches(&yaml, &sibling(&input, ".out.yaml"), removed::yaml);
        assert_json_matches(&config, &sibling(&input, ".json"));

        let warnings: String = warnings.iter().map(|w| format!("{w}\n")).collect();
        assert_text_matches(&warnings, &sibling(&input, ".warnings"), removed::warnings);

        let patch = sibling(&input, ".patch.json");
        if patch.exists() {
            let mut cfg = config.clone();
            cfg.overlay_json(&fs::read(&patch).unwrap()).unwrap();
            assert_json_matches(&cfg, &sibling(&input, ".patched.json"));
            let mut yaml = marshal_yaml(&cfg);
            // Не заданный `headless` Go пишет как «без окна» при любом браузере, а
            // здесь у CloakBrowser окно есть.
            if cfg.flaresolverr_go.headless.is_none() {
                let pair =
                    |on: bool| format!("  headless: {on}\n  browser_backend: cloakbrowser\n");
                assert!(yaml.contains(&pair(false)), "{yaml}");
                yaml = yaml.replace(&pair(false), &pair(true));
            }
            assert_text_matches(&yaml, &sibling(&input, ".patched.yaml"), removed::yaml);
        }
    }
}

/// Записанный файл читается обратно в тот же конфиг — на всех входах.
#[test]
fn write_then_read_is_identity() {
    for input in inputs() {
        let cfg = ulov_config::load_config(&input).unwrap().config;
        let (back, warnings) = ulov_config::parse(&marshal_yaml(&cfg));
        assert!(warnings.is_empty(), "{}: {warnings:?}", input.display());
        let mut expected = cfg.clone();
        // Незаданный headless пишется явно — так же в Go.
        let headless = cfg.flaresolverr_go.headless();
        expected.flaresolverr_go.headless = Some(headless);
        let (b, e) = (
            serde_json::to_value(&back).unwrap(),
            serde_json::to_value(&expected).unwrap(),
        );
        let (b, e) = (b.as_object().unwrap(), e.as_object().unwrap());
        let diff: Vec<String> = e
            .keys()
            .chain(b.keys())
            .filter(|k| b.get(*k) != e.get(*k))
            .map(|k| {
                format!(
                    "  {k}: после записи {:?}, ожидалось {:?}",
                    b.get(k),
                    e.get(k)
                )
            })
            .collect();
        assert!(diff.is_empty(), "{}:\n{}", input.display(), diff.join("\n"));
    }
}
