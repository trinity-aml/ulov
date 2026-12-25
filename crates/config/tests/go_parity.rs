//! Порт тестов jacred-go `app/config_test.go` и `app/browser_slots_test.go`
//! плюс тесты на то, чем Rust-версия отличается или что в Go не проверялось.

use ulov_config::{Config, Trackers, load_config, marshal_yaml, parse, parse_into};

/// Разбор поверх нулевого конфига — как `var cfg Config` в Go-тестах.
fn parse_zero(text: &str) -> Config {
    let mut cfg = Config::default();
    parse_into(text, &mut cfg);
    cfg
}

// Каждое значение несёт комментарий. До исправления в Go комментарий попадал в
// значение: числа становились 0, флаги false, строки тянули текст комментария.
#[test]
fn strips_inline_comments() {
    let src = r#"
listenip: "127.0.0.1"     # "any" listens everywhere
listenport: 9117          # default port
logParsers: true          # parser logs
maxreadfile: 50           # per search
timeStatsUpdate: 90       # seconds
syncapi: ""               # remote instance

evercache:                # in-memory buckets
  enable: true            # on
  validHour: 1            # TTL hours
  maxOpenWriteTask: 500   # cap

tracksinterval:           # minutes
  task0: 180              # primary
  task1: 60               # secondary

flaresolverr_go:          # CF solver
  headless: true          # no window
  browser_backend: geckodriver   # Camoufox

Rutor:                    # 11 categories
  host: "https://rutor.is"     # base url
  parseDelay: 7000        # ms between categories
  reqMinute: 8            # soft cap
  login:                  # optional
    u: ""                 # your username
    p: ""                 # your password
"#;
    let (cfg, _) = parse(src);
    assert_eq!(cfg.listen_ip, "127.0.0.1");
    assert_eq!(cfg.listen_port, 9117);
    assert!(cfg.log_parsers);
    assert_eq!(cfg.max_read_file, 50);
    assert_eq!(cfg.time_stats_update, 90);
    assert_eq!(cfg.sync_api, "");
    assert!(cfg.evercache.enable);
    assert_eq!(cfg.evercache.valid_hour, 1);
    assert_eq!(cfg.evercache.max_open_write_task, 500);
    assert_eq!(
        (cfg.tracks_interval.task0, cfg.tracks_interval.task1),
        (180, 60)
    );
    assert_eq!(cfg.flaresolverr_go.headless, Some(true));
    assert_eq!(cfg.flaresolverr_go.browser_backend, "geckodriver");
    let rutor = &cfg.trackers.rutor;
    assert_eq!(rutor.host, "https://rutor.is");
    assert_eq!(rutor.parse_delay, 7000);
    // Пустой логин должен остаться пустым: иначе парсер решит, что он задан, и пойдёт логиниться.
    assert_eq!((rutor.login.u.as_str(), rutor.login.p.as_str()), ("", ""));
}

#[test]
fn preserves_hashes_in_values() {
    let src = r#"
Kinozal:
  host: "https://kinozal.tv"
  cookie: "uid=1#2; pass=a#b"
  login:
    u: user#1
    p: "p@ss # word"

globalproxy:
  - pattern: \.onion    # tor only
    username: us#er
    list:
      - "socks5://127.0.0.1:9050"   # local tor
"#;
    let (cfg, _) = parse(src);
    let k = &cfg.trackers.kinozal;
    assert_eq!(k.cookie, "uid=1#2; pass=a#b");
    assert_eq!(k.login.u, "user#1");
    assert_eq!(k.login.p, "p@ss # word");
    assert_eq!(cfg.global_proxy.len(), 1);
    let p = &cfg.global_proxy[0];
    assert_eq!(p.pattern, r"\.onion");
    assert_eq!(p.username, "us#er");
    assert_eq!(p.list, ["socks5://127.0.0.1:9050"]);
}

#[test]
fn lists_with_comments() {
    let src = r#"
synctrackers:        # only these
  - "Rutor"          # main
  - Kinozal          # secondary

disable_trackers:
  - "Mazepa"         # too slow
"#;
    let (cfg, _) = parse(src);
    assert_eq!(cfg.sync_trackers, ["Rutor", "Kinozal"]);
    assert_eq!(cfg.disable_trackers, ["Mazepa"]);
}

// Предупреждение должно называть место: в файле 24 секции трекеров с одинаковыми ключами.
#[test]
fn warnings_name_the_section() {
    let src = "
listenport: 91l7
logParsers: yes

evercache:
  validHour: two

tracksinterval:
  task0: ninety

flaresolverr_go:
  headless: 1

Rutor:
  parseDelay: 700O

Kinozal:
  reqMinute: 6
  insecureSkipVerify: on
";
    let (cfg, warnings) = parse(src);
    let out = warnings.join("\n");
    for want in [
        r#"listenport: "91l7""#,
        r#"logParsers: "yes""#,
        r#"evercache.validHour: "two""#,
        r#"tracksinterval.task0: "ninety""#,
        r#"flaresolverr_go.headless: "1""#,
        r#"Rutor.parseDelay: "700O""#,
        r#"Kinozal.insecureSkipVerify: "on""#,
    ] {
        assert!(out.contains(want), "нет {want} в\n{out}");
    }
    assert!(
        !out.contains("reqMinute"),
        "корректный reqMinute дал предупреждение:\n{out}"
    );
    assert_eq!(cfg.trackers.rutor.parse_delay, 0);
}

// Корректный конфиг не должен давать предупреждений: они полезны, только пока редки.
#[test]
fn silent_on_valid_input() {
    let src = r#"
listenport: 9117          # port
log: true                 # on
synctrackers: []
evercache:
  enable: true
  validHour: 1
Rutor:
  host: "https://rutor.is"
  parseDelay: 7000
  login:
    u: ""
    p: ""
globalproxy:
  - pattern: \.onion
    useAuth: false
    list:
      - "socks5://127.0.0.1:9050"
"#;
    let (_, warnings) = parse(src);
    assert!(warnings.is_empty(), "{warnings:?}");
}

// `useragent` нужен, чтобы `cf_clearance` из настоящего браузера продолжал работать:
// Cloudflare привязывает куку к UA, так что пара должна пережить разбор и запись.
#[test]
fn tracker_user_agent_round_trips() {
    let ua = "Mozilla/5.0 (X11; Linux x86_64; rv:153.0) Gecko/20100101 Firefox/153.0";
    let src = format!(
        "\nRutracker:\n  host: \"https://rutracker.org\"\n  cookie: \"cf_clearance=abc; bb_session=xyz\"\n  useragent: \"{ua}\"\n  reqMinute: 8\n"
    );
    let cfg = parse_zero(&src);
    assert_eq!(cfg.trackers.rutracker.user_agent, ua);
    assert_eq!(
        cfg.trackers.rutracker.cookie,
        "cf_clearance=abc; bb_session=xyz"
    );
    let out = marshal_yaml(&cfg);
    assert!(
        out.contains("useragent: ") && out.contains(ua),
        "UA потерян при записи:\n{out}"
    );
    assert_eq!(parse_zero(&out).trackers.rutracker.user_agent, ua);
}

// Сохранение из /settings переписывает файл целиком: ключ, который запись не знает,
// пропадает. Включили встроенный планировщик, открыли /settings — и снова на cron.
#[test]
fn scheduler_keys_round_trip() {
    let cfg = parse_zero("\nscheduler: true\nschedulerfile: \"Data/crontab\"\nlistenport: 9117\n");
    assert!(cfg.scheduler);
    assert_eq!(cfg.scheduler_file, "Data/crontab");
    let out = marshal_yaml(&cfg);
    assert!(
        out.contains("scheduler: true") && out.contains("Data/crontab"),
        "{out}"
    );
    let back = parse_zero(&out);
    assert!(back.scheduler);
    assert_eq!(back.scheduler_file, "Data/crontab");
    // Без ключа планировщик выключен, а не включён по умолчанию.
    assert!(!parse_zero("listenport: 9117\n").scheduler);
}

// /settings присылает JSON, и сервер накладывает его на загруженный конфиг: поле,
// которого форма не прислала, должно сохранить значение. Поэтому форма может
// показывать меньше ключей, чем есть в файле.
#[test]
fn keys_the_form_omits_survive_a_config_save() {
    let mut cur = parse_zero(
        "Rutor:\n  host: \"https://rutor.is\"\n  cookie: \"sid=abc\"\n  parseDelay: 7000\n",
    );
    assert_eq!(cur.trackers.rutor.cookie, "sid=abc");
    cur.overlay_json(br#"{"Rutor":{"parseDelay":5000}}"#)
        .unwrap();
    assert_eq!(cur.trackers.rutor.parse_delay, 5000);
    assert_eq!(
        cur.trackers.rutor.cookie, "sid=abc",
        "сохранение стёрло поле, которого не было в POST"
    );
    assert_eq!(cur.trackers.rutor.host, "https://rutor.is");
    assert!(marshal_yaml(&cur).contains("sid=abc"));
}

// Шаблон не должен снова показывать reqMinute в секциях трекеров
// и должен давать рабочий конфиг.
#[test]
fn example_config_does_not_show_legacy_req_minute() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/golden/example.in.yaml");
    let raw = std::fs::read_to_string(path).unwrap();
    for (i, line) in raw.lines().enumerate() {
        let t = line.trim();
        if !t.starts_with('#') && t.contains("reqMinute") {
            panic!(
                "строка {} задаёт reqMinute, а темп задаёт parseDelay: {t}",
                i + 1
            );
        }
    }
    let cfg = parse_zero(&raw);
    assert!(cfg.trackers.rutor.parse_delay > 0);
}

// Старый файл с настройками, которых больше нет, читается без предупреждений, а при
// сохранении они пропадают. Элементы их списков не попадают в соседний список.
#[test]
fn settings_that_do_nothing_are_dropped() {
    let src = "\
web: off
log: maybe
memlimit: many
gcpercent: 50
flaresolverr: \"http://127.0.0.1:8191\"
disable_trackers:
  - Mazepa
tsuri:
  - \"http://127.0.0.1:8090\"
tracksdelay: soon
trackscategory: \"jacred\"
Rutor:
  host: \"https://rutor.is\"
  reqMinute: eight
  parseDelay: 5000
Viruseproject:
  host: \"https://viruseproject.tv\"
  parseDelay: slow
  login:
    u: \"vu\"
globalproxy:
  - pattern: x
    BypassOnLocal: maybe
    list:
      - \"http://p\"
";
    let (cfg, warnings) = parse(src);
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(cfg.disable_trackers, ["Mazepa"]);
    assert_eq!(cfg.trackers.rutor.parse_delay, 5000);
    assert_eq!(cfg.global_proxy[0].list, ["http://p"]);
    let mut same = Config::defaults();
    same.disable_trackers = vec!["Mazepa".into()];
    same.trackers.rutor.parse_delay = 5000;
    same.global_proxy = cfg.global_proxy.clone();
    assert_eq!(cfg, same);
    let out = marshal_yaml(&cfg);
    for gone in [
        "web:",
        "\nlog:",
        "memlimit",
        "gcpercent",
        "flaresolverr:",
        "tsuri",
        "tracksdelay",
        "trackscategory",
        "reqMinute",
        "BypassOnLocal",
        "Viruseproject",
    ] {
        assert!(!out.contains(gone), "{gone} записан обратно");
    }
}

// Секция трекера, которую запись не знает, удаляется из файла при первом сохранении.
// В Rust список трекеров один (макрос в types.rs), но проверка остаётся.
#[test]
fn every_tracker_section_is_written_back() {
    let out = marshal_yaml(&Config::defaults());
    assert_eq!(Trackers::NAMES.len(), 23);
    for name in Trackers::NAMES {
        assert!(out.contains(&format!("\n{name}:\n")), "{name} не записан");
    }
    let back = parse_zero(&out);
    for (name, t) in back.trackers.iter() {
        assert!(!t.host.is_empty(), "{name}: host потерян при записи");
    }
}

#[test]
fn torznab_keys_round_trip() {
    let cfg = parse_zero("\ntorznab:\n  enable: false\n  enrichTitles: false\nlistenport: 9117\n");
    assert!(!cfg.torznab.enable && !cfg.torznab.enrich_titles);

    let on = Config::defaults();
    assert!(on.torznab.enable && on.torznab.enrich_titles);
    let out = marshal_yaml(&on);
    assert!(
        out.contains("torznab:") && out.contains("enrichTitles: true"),
        "{out}"
    );
    let back = parse_zero(&out);
    assert!(back.torznab.enable && back.torznab.enrich_titles);

    let mut off = Config::defaults();
    off.torznab.enable = false;
    assert!(!parse_zero(&marshal_yaml(&off)).torznab.enable);
}

#[test]
fn browser_solve_limit_round_trip() {
    let mut cfg = Config::defaults();
    cfg.flaresolverr_go.max_concurrent_solves = 1;
    assert_eq!(
        parse_zero(&marshal_yaml(&cfg))
            .flaresolverr_go
            .max_concurrent_solves,
        1
    );
}

#[test]
fn anilibria_is_read_as_aniliberty() {
    let (cfg, _) = parse("Anilibria:\n  host: \"https://old.example\"\n");
    assert_eq!(cfg.trackers.aniliberty.host, "https://old.example");
    assert!(marshal_yaml(&cfg).contains("\nAniliberty:\n  host: \"https://old.example\"\n"));
}

// ---- Отличия от Go и то, что в Go не проверялось ----

/// Намеренное отличие: в Go пароль с `"` или `\` портится при каждом сохранении
/// (экранирования копятся). Здесь значение переживает сколько угодно сохранений.
#[test]
fn quoted_values_survive_repeated_saves() {
    let mut cfg = Config::defaults();
    let password = r#"pa"ss\w:rd #1"#;
    cfg.trackers.kinozal.login.p = password.into();
    cfg.trackers.kinozal.cookie = r"uid=1; key=a\b".into();
    for _ in 0..3 {
        let (back, warnings) = parse(&marshal_yaml(&cfg));
        assert!(warnings.is_empty());
        cfg = back;
    }
    assert_eq!(cfg.trackers.kinozal.login.p, password);
    assert_eq!(cfg.trackers.kinozal.cookie, r"uid=1; key=a\b");
}

#[test]
fn overlay_null_semantics_match_go() {
    let mut cfg = Config::defaults();
    cfg.sync_trackers = vec!["Rutor".into()];
    cfg.flaresolverr_go.headless = Some(false);
    cfg.overlay_json(
        br#"{"listenport": null, "synctrackers": null, "flaresolverr_go": {"headless": null}, "evercache": null}"#,
    )
    .unwrap();
    assert_eq!(cfg.listen_port, 9117, "null для числа ничего не меняет");
    assert!(cfg.sync_trackers.is_empty(), "null для списка очищает его");
    assert_eq!(
        cfg.flaresolverr_go.headless, None,
        "null для headless — «по умолчанию»"
    );
    assert!(
        cfg.evercache.enable,
        "null для вложенного объекта ничего не меняет"
    );
}

#[test]
fn overlay_rejects_bad_json_without_changes() {
    let mut cfg = Config::defaults();
    let before = cfg.clone();
    assert!(cfg.overlay_json(br#"{"listenport": "9117"}"#).is_err());
    assert!(cfg.overlay_json(br#"{"listenport": 9117.5}"#).is_err());
    assert!(cfg.overlay_json(b"[1, 2]").is_err());
    assert!(cfg.overlay_json(b"{not json").is_err());
    assert_eq!(cfg, before, "неудачное наложение изменило конфиг");
    cfg.overlay_json(b"null").unwrap();
    cfg.overlay_json(br#"{"unknownKey": 1, "Rutor": {"unknown": true}}"#)
        .unwrap();
    assert_eq!(
        cfg, before,
        "null и неизвестные ключи не должны ничего менять"
    );
}

#[test]
fn json_shape_matches_admin_config() {
    let v = serde_json::to_value(Config::defaults()).unwrap();
    let m = v.as_object().unwrap();
    for key in [
        "listenip",
        "Rutor",
        "SubsPlease",
        "globalproxy",
        "flaresolverr_go",
        "tracksatempt",
    ] {
        assert!(m.contains_key(key), "нет ключа {key}");
    }
    // omitempty: пустые строки и нулевой предел не выводятся.
    for key in [
        "apikey",
        "devkey",
        "syncapi",
        "flaresolverr",
        "synctrackers",
        "disable_trackers",
    ] {
        assert!(!m.contains_key(key), "пустой {key} не должен выводиться");
    }
    // Не заданный `headless` не выводится: его правило повторяет страница настроек.
    assert_eq!(
        m["flaresolverr_go"],
        serde_json::json!({"browser_backend": "cloakbrowser"})
    );
    assert!(m["TorrentBy"].get("insecureSkipVerify").is_some());
    assert!(m["Rutor"].get("insecureSkipVerify").is_none());
}

#[test]
fn load_config_writes_default_when_missing() {
    let dir = std::env::temp_dir().join(format!("ulov-config-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("init.yaml");
    let _ = std::fs::remove_file(&path);

    let first = load_config(&path).unwrap();
    assert!(first.wrote_default);
    assert_eq!(first.config, Config::defaults());
    assert!(path.exists());

    let second = load_config(&path).unwrap();
    assert!(!second.wrote_default);
    assert!(second.warnings.is_empty());
    let mut expected = Config::defaults();
    expected.flaresolverr_go.headless = Some(false);
    assert_eq!(second.config, expected);

    std::fs::remove_dir_all(&dir).unwrap();
}

/// Отличие от Go, у которого браузер по умолчанию — `auto` без окна: управляемый
/// челлендж Cloudflare проходит только CloakBrowser с окном.
#[test]
fn the_default_browser_is_cloakbrowser_with_a_window() {
    let browser = |text: &str| {
        let f = parse(text).0.flaresolverr_go;
        (f.browser_backend.clone(), f.headless())
    };
    let section = |lines: &str| browser(&format!("flaresolverr_go:\n{lines}"));
    assert_eq!(browser(""), ("cloakbrowser".into(), false));
    assert_eq!(section("  headless: true\n"), ("cloakbrowser".into(), true));
    // Без окна — все остальные, если не сказано иначе. Пустая строка — `auto`: так
    // пишет jacred-go.
    for name in ["geckodriver", "chromedriver", "auto", "\"\""] {
        let (backend, headless) = section(&format!("  browser_backend: {name}\n"));
        assert_eq!((backend.as_str(), headless), (name.trim_matches('"'), true));
    }
    assert!(!section("  browser_backend: \" CloakBrowser \"\n").1);
    assert!(!section("  browser_backend: geckodriver\n  headless: false\n").1);
}

/// `init.yaml.example` в корне репозитория — пример jacred-go с другими
/// пояснениями: настройки те же.
#[test]
fn the_repo_example_sets_the_same_as_go() {
    let read = |path: &str| -> ulov_config::Config {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let (cfg, warnings) =
            ulov_config::parse(&std::fs::read_to_string(root.join(path)).unwrap());
        assert!(warnings.is_empty(), "{path}: {warnings:?}");
        cfg
    };
    // bitru берётся из API: ни браузер, ни пауза между страницами ему не нужны.
    let mut go = read("tests/golden/example.in.yaml");
    let bitru = &mut go.trackers.bitru;
    assert_eq!(
        (&*bitru.fetch_mode, bitru.parse_delay),
        ("flaresolverr", 3000)
    );
    let defaults = ulov_config::Config::defaults().trackers.bitru;
    (bitru.fetch_mode, bitru.parse_delay) = (defaults.fetch_mode, defaults.parse_delay);
    assert_eq!(
        marshal_yaml(&read("../../init.yaml.example")),
        marshal_yaml(&go)
    );
}
