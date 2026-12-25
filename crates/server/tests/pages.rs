//! Страницы `wwwroot` против остального кода: страница настроек показывает ровно те
//! ключи, которые есть в конфиге, а у трекера — только те, что читает его парсер.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use regex::Regex;
use serde_json::Value;
use ulov_config::{Config, Trackers};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("wwwroot")
}

fn page(name: &str) -> String {
    std::fs::read_to_string(root().join(name)).unwrap()
}

/// Все значения группы 1 на странице.
fn all(text: &str, re: &str) -> BTreeSet<String> {
    let re = Regex::new(re).unwrap();
    re.captures_iter(text).map(|c| c[1].to_string()).collect()
}

/// Пути всех простых значений JSON: `evercache.enable`. Массив — одно значение.
fn paths(v: &Value, prefix: &str, out: &mut BTreeSet<String>) {
    for (k, v) in v.as_object().unwrap() {
        if v.is_object() {
            paths(v, &format!("{prefix}{k}."), out);
        } else {
            out.insert(format!("{prefix}{k}"));
        }
    }
}

/// Конфиг, у которого в JSON видны и поля `omitempty`.
fn full_config() -> Value {
    let mut c = Config::defaults();
    c.api_key = "k".into();
    c.dev_key = "k".into();
    c.sync_api = "u".into();
    c.sync_trackers = vec!["a".into()];
    c.disable_trackers = vec!["a".into()];
    let f = &mut c.flaresolverr_go;
    f.headless = Some(true);
    f.max_concurrent_solves = 1;
    for s in [
        &mut f.browser_backend,
        &mut f.browser_path,
        &mut f.driver_path,
        &mut f.chrome_version,
    ] {
        *s = "x".into();
    }
    let t = c.trackers.get_mut("Rutor").unwrap();
    for s in [
        &mut t.alias,
        &mut t.cookie,
        &mut t.user_agent,
        &mut t.fetch_mode,
    ] {
        *s = "x".into();
    }
    t.insecure_skip_verify = true;
    serde_json::to_value(&c).unwrap()
}

#[test]
fn settings_page_has_every_key() {
    let html = page("settings.html");
    let mut cfg = full_config();
    let map = cfg.as_object_mut().unwrap();
    let mut tracker = BTreeSet::new();
    paths(&map["Rutor"], "", &mut tracker);
    for name in Trackers::NAMES {
        map.remove(*name).unwrap();
    }
    // Прокси — отдельный список карточек.
    map.remove("globalproxy").unwrap();
    let mut keys = BTreeSet::new();
    paths(&cfg, "", &mut keys);
    assert_eq!(all(&html, r#"data-path="([^"]+)""#), keys);
    // `data-k` — и у карточки трекера, и у карточки прокси (`data-px`).
    assert_eq!(all(&html, r#"data-tr="[^"]+" data-k="([^"]+)""#), tracker);
}

/// Списки `WITH_*` и `WITHOUT_*` страницы — по коду парсеров.
#[test]
fn settings_page_shows_what_parsers_read() {
    let html = page("settings.html");
    let list = |name: &str| -> BTreeSet<String> {
        let re = Regex::new(&format!(r"const {name} = \[([^\]]*)\]")).unwrap();
        all(&re.captures(&html).unwrap()[1], "'([^']+)'")
    };
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("../cron/src");
    let reads = |re: &str| -> BTreeSet<String> {
        let re = Regex::new(re).unwrap();
        Trackers::NAMES
            .iter()
            .filter(|n| {
                let file = src.join(format!("{}.rs", n.to_lowercase()));
                re.is_match(&std::fs::read_to_string(file).unwrap())
            })
            .map(|n| n.to_string())
            .collect()
    };
    let without = |set: BTreeSet<String>| -> BTreeSet<String> {
        let all = Trackers::NAMES.iter().map(|n| n.to_string());
        all.filter(|n| !set.contains(n)).collect()
    };
    assert_eq!(list("WITH_LOGIN"), reads(r"\.login\.[up]\b"));
    assert_eq!(list("WITH_ALIAS"), reads(r"\bts\.alias\b"));
    assert_eq!(list("WITH_USERAGENT"), reads(r"\bts\.user_agent\b"));
    assert_eq!(list("WITHOUT_DELAY"), without(reads(r"\bparse_delay\b")));
    // Парсер сам ставит `standard` всем своим запросам.
    assert_eq!(
        list("WITHOUT_FETCHMODE"),
        reads(r#"\bts\.fetch_mode = "standard""#)
    );
}

/// Имя программы на страницах — своё, ссылок на jacred-go нет.
#[test]
fn pages_do_not_name_jacred() {
    for f in [
        "index.html",
        "search.html",
        "settings.html",
        "stats.html",
        "trackers.html",
        "schedule.html",
        "manifest.json",
        "assets/app.js",
    ] {
        if root().join(f).exists() {
            // Ключи в браузере остались прежними: в них настройки пользователя.
            let text = page(f).replace("jacredFiltersOpen", "");
            let text = text.replace("jacredTorServer", "").to_lowercase();
            assert!(!text.contains("jacred"), "{f}");
        }
    }
}
