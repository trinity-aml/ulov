use super::*;
use std::time::Duration;

use ulov_fetch::FlareBackend;
use ulov_fetch::flare::{BoxFuture, V1Request, V1Response};

struct NoFlare;

impl FlareBackend for NoFlare {
    fn request(&self, _req: V1Request, _timeout: Duration) -> BoxFuture<'_, V1Response> {
        panic!("lostfilm unit tests must not start the browser")
    }

    fn recycle<'a>(&'a self, _reason: &'a str) -> BoxFuture<'a, bool> {
        Box::pin(async { false })
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

const GUEST_USER_PANE: &str = r#"<div id="main-rightt-side">
<div class="user-pane">
	<a href="/login" class="link">Вход</a>
	<div class="divider">|</div>
	<a href="/reg" class="link gray-color">Регистрация</a>
	<div class="tail"></div>
</div>"#;

#[test]
fn auth_cookie_requires_a_real_pair() {
    let cases = [
        ("lf_session=abc; lf_udv=1; PHPSESSID=xyz", true),
        ("PHPSESSID=abc", true),
        ("  lf_session=abc  ", true),
        ("", false),
        ("   ", false),
        ("надо обновить", false),
        ("lf_session=", false),
        ("=abc", false),
        (" ; ; ", false),
    ];
    for (cookie, want) in cases {
        assert_eq!(has_auth_cookie(cookie), want, "{cookie:?}");
    }
}

#[test]
fn unusable_cookie_is_a_named_authorization_error() {
    for cookie in ["", "   ", "надо обновить"] {
        assert!(!has_auth_cookie(cookie));
        let error = CronError::not_authorized(
            "lostfilm: no session cookie configured (lf_session/lf_udv/PHPSESSID — see the tracker docs)",
        );
        assert!(error.not_authorized);
        assert!(error.message.contains("lostfilm"));
        assert!(error.message.ends_with(": not authorized"));
    }
}

#[test]
fn guest_pane_is_one_sided_and_bounded() {
    assert!(looks_logged_out(GUEST_USER_PANE));
    let authorized = GUEST_USER_PANE
        .replace(
            r#"<a href="/login" class="link">Вход</a>"#,
            r#"<a href="/my" class="link">tester</a>"#,
        )
        .replace(
            r#"<a href="/reg" class="link gray-color">Регистрация</a>"#,
            r#"<a href="/logout" class="link">Выход</a>"#,
        );
    assert!(!looks_logged_out(&authorized));
    assert!(!looks_logged_out("<html><body>что-то другое</body></html>"));
    let far = format!(
        "{authorized}{}<a href=\"/login\">Вход</a><a href=\"/reg\">Регистрация</a>",
        "x".repeat(2000)
    );
    assert!(!looks_logged_out(&far));
}

#[test]
fn v_page_rejection_is_reported_once_per_run() {
    let temp = tempfile::tempdir().unwrap();
    let cfg = ulov_config::Config::defaults();
    let db = Arc::new(ulov_filedb::Db::new(cfg.clone(), temp.path()));
    let fetcher = ulov_fetch::Fetcher::new(cfg.clone(), temp.path(), Arc::new(NoFlare));
    let parser = Parser {
        ctx: Arc::new(Ctx::new(cfg, db, fetcher, temp.path())),
        busy: AtomicBool::new(false),
        v_page_reported: AtomicBool::new(false),
    };

    parser.note_v_page_without_magnets("https://example/v1");
    assert!(parser.v_page_reported.load(Ordering::SeqCst));
    parser.note_v_page_without_magnets("https://example/v2");
    assert!(parser.v_page_reported.load(Ordering::SeqCst));

    parser.v_page_reported.store(false, Ordering::SeqCst);
    parser.note_v_page_without_magnets("https://example/v3");
    assert!(parser.v_page_reported.load(Ordering::SeqCst));
}

#[test]
fn qualities_keep_go_oddities() {
    assert_eq!(normalize_quality("1080"), "1080p");
    assert_eq!(normalize_quality(" 720 "), "720p");
    assert_eq!(normalize_quality("sd"), "SD");
    assert_eq!(normalize_quality("MP4"), "720p");
    assert_eq!(normalize_quality("2060P"), "2060p");
    assert_eq!(normalize_quality(" HDTV "), " HDTV ");
}

#[test]
fn dates_are_go_layout_and_calendar_strict() {
    let t = parse_date("29.02.2024").unwrap();
    assert_eq!(gotime::format_rfc3339_nano(t), "2024-02-29T00:00:00Z");
    assert!(parse_date("29.02.2023").is_none());
    assert!(parse_date("1.02.2024").is_none());
    assert!(parse_date("24.02.2024 tail").is_none());
    assert!(parse_date("24.02.２０２４").is_none());
}

#[test]
fn names_unescape_once_and_truncate_like_go_bytes() {
    assert_eq!(shorten_series_name("Имя (2020)"), "Имя");
    assert_eq!(shorten_series_name("Имя (2020). Сериал"), "Имя");
    assert_eq!(html_unescape("A &amp;amp; B"), "A &amp; B");
    let long = format!("{}Яx", "a".repeat(199));
    let got = shorten_series_name(&long);
    assert_eq!(got.len(), 202);
    assert!(got.ends_with('\u{fffd}'));
}

#[test]
fn torrent_sizes_cover_single_and_multi_file() {
    let single = b"d4:infod6:lengthi1024e4:name1:xee";
    assert_eq!(torrent_total_size(single), 1024);
    assert_eq!(torrent_bytes_to_size_name(single), "1.00 KB");
    let multi = b"d4:infod5:filesld6:lengthi1024eed6:lengthi3072eeee";
    assert_eq!(torrent_total_size(multi), 4096);
    assert_eq!(torrent_bytes_to_size_name(multi), "4.00 KB");
    assert_eq!(torrent_total_size(b"not torrent"), 0);
    assert_eq!(torrent_bytes_to_size_name(b"not torrent"), "");
}

#[test]
fn listing_fallbacks_and_dedupe_are_deterministic() {
    let host = "http://tracker.test";
    let body = concat!(
        "LostFilm.TV",
        r#"<a href="/series/same/season_1/episode_2/"><b>1 сезон 2 серия</b> 01.02.2020</a>"#,
        r#"<div class="hor-breaker dashed"><a href="/series/same/season_1/episode_2/"></a>"#,
        r#"<div class="left-part">1 сезон 2 серия</div><div class="name-ru">Имя &amp;amp;</div>"#,
        r#"<div class="name-en">Name &amp;</div><div class="right-part">01.02.2020</div>"#,
    );
    let names = build_hor_breaker_name_map(body);
    let rows = collect_from_episode_links(body, host, &names);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["name"], "Имя &amp;");
    assert_eq!(rows[0]["originalname"], "Name &");
    assert_eq!(
        rows[0]["url"],
        "http://tracker.test/series/same/season_1/episode_2/"
    );
    let deduped = dedupe_list_by_url(vec![rows[0].clone(), rows[0].clone()]);
    assert_eq!(deduped.len(), 1);
}

#[test]
fn ascii_regex_does_not_treat_nbsp_as_space_or_cyrillic_as_a_word() {
    assert!(!re(r"A\sB").is_match("A\u{a0}B"));
    assert!(!re(r"ГБ\b").is_match("1 ГБ"));
}

#[test]
fn abs_url_matches_net_url_without_whatwg_rewrites() {
    let host = "http://Tracker.Example:80/base///";

    assert_eq!(
        abs_url(host, " /series/one/../two/%2f "),
        "http://Tracker.Example:80/series/two/%2f"
    );
    assert_eq!(
        abs_url(host, r"relative/./one/../two\file"),
        "http://Tracker.Example:80/base/relative/two%5Cfile"
    );
    assert_eq!(
        abs_url(host, "//CDN.Example:80/files/%41%2f"),
        "http://CDN.Example:80/files/%41%2f"
    );
    assert_eq!(
        abs_url(host, "//BÜCHER.Example:80/путь"),
        "http://B%C3%9CCHER.Example:80/%D0%BF%D1%83%D1%82%D1%8C"
    );
    assert_eq!(
        abs_url(host, "?token=a+b%2f"),
        "http://Tracker.Example:80/base/?token=a+b%2f"
    );

    let absolute = r"https://BÜCHER.Example:443/a\b/%41%2f";
    assert_eq!(abs_url(host, &format!("  {absolute}  ")), absolute);

    assert_eq!(
        abs_url(host, "сериал/эпизод"),
        "http://Tracker.Example:80/base/%D1%81%D0%B5%D1%80%D0%B8%D0%B0%D0%BB/%D1%8D%D0%BF%D0%B8%D0%B7%D0%BE%D0%B4"
    );
    assert_eq!(
        abs_url(host, "one/%2e%2e/two"),
        "http://Tracker.Example:80/base/one/%2e%2e/two"
    );
    assert_eq!(
        abs_url(host, "///empty-authority"),
        "http://Tracker.Example:80///empty-authority"
    );
    assert_eq!(
        abs_url(host, "//?empty=authority"),
        "http://Tracker.Example:80/base/?empty=authority"
    );
    assert_eq!(abs_url(host, "   "), "");
}

#[test]
fn abs_url_matches_go_net_url() {
    // Таблица Go-шного absURL (url.Parse + ResolveReference) из
    // tools/cron-golden/lostfilm.go. «<panic>» — Go падает на nil из
    // url.Parse (неразборчивая ссылка или хост); здесь адрес строится всё равно.
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/lostfilm.json");
    let golden: serde_json::Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let mut checked = 0;
    let mut wrong = Vec::new();
    for row in golden["absurl"].as_array().unwrap() {
        let (host, reference, want) = (
            row[0].as_str().unwrap(),
            row[1].as_str().unwrap(),
            row[2].as_str().unwrap(),
        );
        if want == "<panic>" {
            continue;
        }
        checked += 1;
        let got = abs_url(host, reference);
        if got != want {
            wrong.push(format!(
                "{host:?} + {reference:?}: go {want:?}, rust {got:?}"
            ));
        }
    }
    assert!(checked > 500, "{checked}");
    assert!(
        wrong.is_empty(),
        "{} of {checked}:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}

#[test]
fn the_zero_date_is_no_date_like_go_is_zero() {
    assert_eq!(parse_date("01.01.0001"), None);
    assert_eq!(
        parse_date("01.01.0000")
            .map(gotime::format_rfc3339_nano)
            .as_deref(),
        Some("0000-01-01T00:00:00Z")
    );
    assert_eq!(parse_date("31.02.2020"), None);
}

#[test]
fn file_time_needs_a_zone_like_go() {
    let torrent = |update: &str, create: &str| {
        let mut t = Torrent::new();
        t.insert("updateTime".into(), update.into());
        t.insert("createTime".into(), create.into());
        t
    };
    let at = |t: &Torrent| gotime::format_rfc3339_nano(file_time(t));
    // Время без зоны у Go не разбирается ни одним макетом: берётся createTime.
    assert_eq!(
        at(&torrent("2020-01-01T00:00:00", "2021-02-03T04:05:06+03:00")),
        "2021-02-03T01:05:06Z"
    );
    assert_eq!(
        at(&torrent(" 2020-01-01T00:00:00,5Z ", "2021-02-03T04:05:06Z")),
        "2020-01-01T00:00:00.5Z"
    );
    let before = GoTime::now();
    assert!(file_time(&torrent("2020-01-01T00:00:00", "2021-02-03 04:05:06Z")) >= before);
}

/// Бенкод: `d4:infod…ee` с данным словарём `info`.
fn with_info(info: &str) -> Vec<u8> {
    format!("d8:announce3:url4:info{info}e").into_bytes()
}

#[test]
fn torrent_size_follows_go_arithmetic() {
    // Сумма с переполнением, как int64 в Go: ушла в минус — размера нет.
    let max = i64::MAX;
    assert_eq!(
        torrent_total_size(&with_info(&format!("d6:lengthi{max}e6:lengthi1ee"))),
        i64::MIN
    );
    assert_eq!(
        torrent_bytes_to_size_name(&with_info(&format!("d6:lengthi{max}e6:lengthi1ee"))),
        ""
    );
    // ParseInt за пределами int64 — граница, негодное число — 0.
    assert_eq!(
        torrent_total_size(&with_info("d6:lengthi99999999999999999999ee")),
        i64::MAX
    );
    assert_eq!(
        torrent_total_size(&with_info("d6:lengthi-99999999999999999999e6:lengthi5ee")),
        i64::MIN + 5
    );
    assert_eq!(
        torrent_total_size(&with_info("d6:lengthi1.5e6:lengthi+7ee")),
        7
    );
    // Строка без цифр длины — пустая строка, не ошибка.
    assert_eq!(torrent_total_size(&with_info("d:i1e6:lengthi9ee")), 9);
    // files: и вложенные files, оборванный конец — не ошибка, не словарь — 0.
    assert_eq!(
        torrent_total_size(&with_info(
            "d5:filesld6:lengthi2eed6:lengthi3e5:filesld6:lengthi4eeeee"
        )),
        9
    );
    assert_eq!(
        torrent_total_size(b"d4:infod5:filesld6:lengthi2eed6:lengthi3"),
        0
    );
    assert_eq!(
        torrent_total_size(b"d4:infod5:filesld6:lengthi2eed6:lengthi3e"),
        5
    );
    assert_eq!(torrent_total_size(&with_info("d5:filesli1eee")), 0);
    // Элемент files — список, а не словарь: у Go это ошибка, хотя внутри — length.
    assert_eq!(
        torrent_total_size(&with_info("d5:filesll6:lengthi5eeee")),
        0
    );
    // length вне info и вне files не считается.
    assert_eq!(
        torrent_total_size(&with_info("d1:xd6:lengthi5ee6:lengthi1ee")),
        1
    );
    assert_eq!(torrent_total_size(b"d6:lengthi5e4:infod6:lengthi1eee"), 1);
    // Оборванное значение внутри info — не ошибка, а ключ-не-строка в
    // пропускаемом словаре — ошибка.
    assert_eq!(torrent_total_size(b"d4:infod6:lengthi5e1:xl"), 5);
    assert_eq!(torrent_total_size(b"d4:infod6:lengthi5e1:xd1:a"), 0);
    assert_eq!(
        torrent_total_size(&with_info("d6:lengthi5e1:xdi1ei2eee")),
        0
    );
    assert_eq!(
        torrent_total_size(&with_info("d6:lengthi5e1:xd1:ai2eee")),
        5
    );
}

#[test]
fn deep_nesting_in_a_torrent_does_not_overflow_the_stack() {
    let depth = 1_000_000;
    let mut skipped = b"d1:x".to_vec();
    skipped.extend(std::iter::repeat_n(b'l', depth));
    skipped.extend(std::iter::repeat_n(b'e', depth));
    skipped.extend(b"4:infod6:lengthi7eee");
    assert_eq!(torrent_total_size(&skipped), 7);

    let mut files = b"d4:infod".to_vec();
    for _ in 0..depth {
        files.extend(b"5:filesld6:lengthi1e");
    }
    files.extend(std::iter::repeat_n(b"ee".as_slice(), depth).flatten());
    files.extend(b"ee");
    assert_eq!(torrent_total_size(&files), depth as i64);
}

#[test]
fn play_season_pack_names_fall_back_like_go() {
    let page = |head: &str| format!("<html><head>{head}</head><body></body></html>");
    // Имени нет — из `<title>`, как у Go-шного `parseRelasedAndNameFromHTML`.
    assert_eq!(
        play_series_names(
            &page("<title>Страйк (Strike). Гид по сериям. – LostFilm.TV.</title>"),
            "/Strike_Two/"
        ),
        ("Страйк".to_string(), "Strike Two".to_string())
    );
    // Ни имени, ни `<title>`; имя из пробелов и закомментированное — не в счёт.
    assert_eq!(
        play_series_names(
            &page(
                r#"<h1 itemprop="name">  </h1><!-- <h2 itemprop="alternativeHeadline">Old</h2> -->"#
            ),
            "Frisco_King"
        ),
        ("Frisco King".to_string(), "Frisco King".to_string())
    );
    assert_eq!(
        play_series_names(
            &page(
                r#"<h1 class="title-ru" itemprop="name"> Дом &amp; сад </h1><h2 itemprop="alternativeHeadline">Home &amp; Garden</h2>"#
            ),
            "x"
        ),
        ("Дом & сад".to_string(), "Home & Garden".to_string())
    );
}

#[test]
fn play_season_packs_need_a_season_heading_and_its_own_pack() {
    let packs = play_season_packs(concat!(
        r#"<div class="serie-block"><h2>Спецвыпуск</h2><div onClick="PlayEpisode('777000999')"></div></div>"#,
        r#"<div class="serie-block"><h2> 12 сезон </h2><div onClick="PlayEpisode('777012001')"></div>"#,
        r#"<div onClick="PlayEpisode('777012999')"></div><span data-released="09.12.2026">x</span></div>"#,
        r#"<div class="serie-block"><h2>7 сезон</h2><div onClick="PlayEpisode('777','7','999')"></div></div>"#,
    ));
    assert_eq!(packs.len(), 1);
    assert_eq!(packs[0].season, 12);
    assert_eq!(packs[0].id, "777012999");
    assert_eq!(packs[0].year, 2026);
    assert_eq!(
        packs[0].released.map(gotime::format_rfc3339_nano),
        Some("2026-12-09T00:00:00Z".to_string())
    );
}
