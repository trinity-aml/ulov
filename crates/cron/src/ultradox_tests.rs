//! Перенос `cron/ultradox/ultradox_test.go` и крайние случаи разбора, которые
//! в эталон не кладутся.

use std::path::Path;
use std::sync::atomic::Ordering;

use ulov_fetch::flare::{BoxFuture, V1Request, V1Response};
use ulov_fetch::{Fetcher, FlareBackend};
use ulov_filedb::Db;

use super::*;

fn fixture(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/ultradox")
        .join(name);
    std::fs::read_to_string(path).unwrap()
}

fn msk() -> TimeZone {
    TimeZone::get("Europe/Moscow").unwrap()
}

/// 2026-12-19 12:00 по Москве.
fn noon() -> jiff::Timestamp {
    "2026-12-19T09:00:00Z".parse().unwrap()
}

fn utc(t: GoTime) -> String {
    gotime::format_rfc3339_nano(t)
}

fn item(title: &str, detail_url: &str) -> ListingItem {
    ListingItem {
        create_time: GoTime::from_unix(1_700_000_000, 0),
        detail_url: detail_url.into(),
        title: title.into(),
        imdb: String::new(),
    }
}

fn variant(hash: &str, dn: &str, quality: &str) -> MagnetVariant {
    MagnetVariant {
        hash: hash.into(),
        bytes: 21_648_023_723,
        dn: dn.into(),
        magnet: format!("magnet:?xt=urn:btih:{hash}"),
        quality: quality.into(),
    }
}

fn s(t: &Torrent, k: &str) -> String {
    t.get(k)
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string()
}

const SERIAL: Section = SECTIONS[0];

#[test]
fn parse_listing_html_reads_the_capture() {
    let items = parse_listing_html(&fixture("listing_serial-hd.html"), &msk(), noon());
    assert_eq!(items.len(), 18);
    let first = &items[0];
    assert_eq!(first.detail_url, "/serial-hd/54741-jejforija-3-sezon.html");
    assert_eq!(first.title, "Эйфория (3 сезон) [+9 серия] [Ultradox]");
    assert_eq!(first.imdb, "tt8772296");
    // «Сегодня, 10:06» по Москве.
    assert_eq!(utc(first.create_time), "2026-12-19T07:06:00Z");
    for (i, it) in items.iter().enumerate() {
        assert!(!it.title.trim().is_empty(), "row {i}");
        assert!(it.detail_url.starts_with('/'), "row {i}: {}", it.detail_url);
        assert!(!it.title.contains("magnet:"), "row {i}: {}", it.title);
    }
}

#[test]
fn detail_magnet_extraction() {
    let (variants, info) = parse_detail_html(&fixture("detail_serial.html"));
    assert_eq!(info.year, 2026);
    assert_eq!(info.original, "Euphoria");
    let qualities: Vec<&str> = variants.iter().map(|v| v.quality.as_str()).collect();
    assert_eq!(qualities, ["1080p", "720p", "400p"]);
    for v in &variants {
        assert_eq!(v.hash.len(), 40);
        assert_eq!(v.hash, v.hash.to_ascii_lowercase());
        // magnet целиком, с трекерами после `dn=`.
        assert!(v.magnet.contains("&tr="), "{}", v.magnet);
        assert!(!v.magnet.contains("&amp;"));
    }
    assert_eq!(variants[0].bytes, 21_648_023_723);
}

#[test]
fn listing_magnets_are_still_placeholders() {
    assert!(fixture("listing_serial-hd.html").contains("magnet:?xt=urn:btih:&"));
}

#[test]
fn parse_row_date_shapes() {
    let loc = msk();
    let at = |v: &str| parse_row_date(v, &loc, noon()).map(utc);
    assert_eq!(
        at("02-04-2025, 14:32").as_deref(),
        Some("2025-04-02T11:32:00Z")
    );
    assert_eq!(
        at("02-04-2025, 9:05").as_deref(),
        Some("2025-04-02T06:05:00Z")
    );
    assert_eq!(
        at("02-04-2025,   09:05").as_deref(),
        Some("2025-04-02T06:05:00Z")
    );
    assert_eq!(
        at("Сегодня, 10:06").as_deref(),
        Some("2026-12-19T07:06:00Z")
    );
    assert_eq!(at("Сегодня 23:59").as_deref(), Some("2026-12-19T20:59:00Z"));
    assert_eq!(at("Вчера, 22:05").as_deref(), Some("2026-12-18T19:05:00Z"));
    // Час больше 23 у «Сегодня» переносится, как в `time.Date`.
    assert_eq!(
        at("Сегодня, 25:00").as_deref(),
        Some("2026-12-19T22:00:00Z")
    );
    for bad in [
        "позавчера",
        "Вчера, 9:05",
        "31-02-2026, 10:00",
        "29-02-2025, 10:00",
        "02-04-2025, 24:00",
        "02-04-2025, 12:60",
        "02-13-2025, 12:00",
        "02-04-2025,09:05",
        "02-04-2025, 09:05 MSK",
        "2-04-2025, 09:05",
        "02-04-25, 09:05",
        "02-04-2025, 009:05",
        "",
    ] {
        assert_eq!(at(bad), None, "{bad:?}");
    }
    assert!(at("29-02-2024, 10:00").is_some());
}

#[test]
fn yesterday_crosses_the_month() {
    let first: jiff::Timestamp = "2026-03-01T09:00:00Z".parse().unwrap();
    let t = parse_row_date("Вчера, 23:30", &msk(), first).unwrap();
    assert_eq!(utc(t), "2026-02-28T20:30:00Z");
}

#[test]
fn browser_headers_carry_a_search_engine_referer() {
    let get = |name: &str| {
        BROWSER_HEADERS
            .iter()
            .find(|(k, _)| *k == name)
            .map(|(_, v)| *v)
    };
    let referer = get("Referer").unwrap();
    assert!(referer.contains("google.") || referer.contains("yandex."));
    assert_eq!(get("Accept-Encoding"), None);
    assert_eq!(get("Sec-Fetch-Site"), Some("cross-site"));
}

#[test]
fn parse_title_cases() {
    let cases = [
        (
            "Ип Ман: Битва кланов (2026) (ПМ) [BDRip]",
            "Ип Ман: Битва кланов",
            "",
            2026,
        ),
        (
            "30 ночей с бывшим (2025) (Дубляж [Чистый звук]) [BDRip]",
            "30 ночей с бывшим",
            "",
            2025,
        ),
        (
            "Мотор Сити (Автомобильный город) (2025) (Дубляж) [Telecine]",
            "Мотор Сити (Автомобильный город)",
            "",
            2025,
        ),
        (
            "Трасса «Море - море» (2026) (Оригинал) [Telecine]",
            "Трасса «Море - море»",
            "",
            2026,
        ),
        ("Эйфория (3 сезон) [+9 серия] [Ultradox]", "Эйфория", "", 0),
        (
            "Боевой петух (1 сезон) [+12 серия] (ПМ) [WEB-DL]",
            "Боевой петух",
            "",
            0,
        ),
        (
            "Триган: Наблюдая за звёздами (2 сезон) [+12 серия] [Ultradox]",
            "Триган: Наблюдая за звёздами",
            "",
            0,
        ),
        (
            "Проект Пуля/Пуля (1 сезон) [+12 серия] [Ultradox]",
            "Проект Пуля/Пуля",
            "",
            0,
        ),
        (
            "Губка Боб квадратные штаны (17 сезон) [+6 серия] [Ultradox]",
            "Губка Боб квадратные штаны",
            "",
            0,
        ),
        ("Некий сериал [+5 серия] [Ultradox]", "Некий сериал", "", 0),
        (
            "Астрид и Рафаэлла / Astrid et Raphaëlle (2025) [WEB-DL]",
            "Астрид и Рафаэлла",
            "Astrid et Raphaëlle",
            2025,
        ),
        ("Два сезона (1-2 сезон) [+24 серия]", "Два сезона", "", 0),
        ("Сериал ( 3 сезон )", "Сериал", "", 0),
        ("[WEB-DL]", "", "", 0),
    ];
    for (title, name, original, year) in cases {
        assert_eq!(
            parse_title(title),
            (name.to_string(), original.to_string(), year),
            "{title}"
        );
    }
}

#[test]
fn quality_variants_share_a_bucket_key() {
    let it = item(
        "Эйфория (3 сезон) [+9 серия] [Ultradox]",
        "/serial-hd/54741-jejforija-3-sezon.html",
    );
    let info = DetailInfo {
        year: 2026,
        original: "Euphoria".into(),
    };
    let mut keys = HashSet::new();
    let mut urls = HashSet::new();
    for v in [
        variant(
            "0474f44b58fbec31ec145d610a74488a8231f214",
            "x.1080p.torrent",
            "1080p",
        ),
        variant(
            "e89466561abc2312894f75d39e6783d4712fa0e4",
            "x.720p.torrent",
            "720p",
        ),
        variant(
            "19ca78e954b198c8c86d5b7f76cf1aa625514e3e",
            "x.400p.torrent",
            "400p",
        ),
    ] {
        let rec = build_torrent(RECORD_HOST, &SERIAL, &it, &v, &info, "").unwrap();
        assert_eq!(s(&rec, "name"), "Эйфория");
        assert_eq!(s(&rec, "originalname"), "Euphoria");
        assert_eq!(rec["relased"], 2026);
        assert!(s(&rec, "title").contains(&v.quality));
        keys.insert(ulov_filedb::name_to_hash(
            &s(&rec, "name"),
            &s(&rec, "originalname"),
        ));
        urls.insert(s(&rec, "url"));
    }
    assert_eq!(keys.len(), 1);
    assert_eq!(urls.len(), 3);
}

#[test]
fn episode_counter_does_not_change_identity() {
    let before = parse_title("Эйфория (3 сезон) [+9 серия] [Ultradox]").0;
    let after = parse_title("Эйфория (3 сезон) [+10 серия] [Ultradox]").0;
    assert_eq!(before, after);
}

#[test]
fn original_from_filename_cases() {
    let cases = [
        ("Euphoria.US.S03.1080p.Ru.Ultradox.torrent", "Euphoria"),
        ("Taakstraf.S01.1080p.Ru.Ultradox.torrent", "Taakstraf"),
        (
            "SpongeBob.SquarePants.S17.720p.Ru.Ultradox.torrent",
            "SpongeBob SquarePants",
        ),
        (
            "Trigun.Stargaze.S02.720p.Ru.Ultradox.torrent",
            "Trigun Stargaze",
        ),
        (
            "Shumatsu.no.Valkyrie.S03.1080p.Ultradox.torrent",
            "Shumatsu no Valkyrie",
        ),
        (
            "Life.Larry.and.the.Pursuit.of.Unhappiness.An.Almost.History.of.America.S01.1080p.Ru.Ultradox.torrent",
            "Life Larry and the Pursuit of Unhappiness An Almost History of America",
        ),
        (
            "The.Death.Of.Robin.Hood.2026.D.BDRip.avi.torrent",
            "The Death Of Robin Hood",
        ),
        (
            "Yellow.Letters.2026.Pm.BDRip.1O8Op.mkv.torrent",
            "Yellow Letters",
        ),
        (
            "30.Notti.con.il.mio.ex.2025.D.BDRip.avi.torrent",
            "30 Notti con il mio ex",
        ),
        (
            "Game.of.Shark.2024.Pk.WEB-DL.1O8Op.mkv.torrent",
            "Game of Shark",
        ),
        (
            "State.of.Ramadhani.Dharyu.Dhani.Nu.Thay.2026.Pk.TELECINE.avi.torrent",
            "State of Ramadhani Dharyu Dhani Nu Thay",
        ),
        (
            "Trassa.more.more.2026O.TELECINE.1O8Op.mkv.torrent",
            "Trassa more more",
        ),
        ("Tiny.UK.S01E02.400p.torrent", "Tiny"),
        ("Body.PARTS.2024.avi.torrent", "Body PARTS"),
        ("Film.uk.x264.torrent", "Film"),
        ("US.S01.torrent", "US"),
        ("Фильм.2024.torrent", ""),
        ("S01.1080p.Ru.Ultradox.torrent", ""),
        ("2026.D.BDRip.torrent", ""),
        ("Name.Without.Stop.torrent", ""),
        ("", ""),
    ];
    for (dn, want) in cases {
        assert_eq!(original_from_filename(dn), want, "{dn}");
    }
}

#[test]
fn original_is_stable_across_variants() {
    for group in [
        &[
            "30.Notti.con.il.mio.ex.2025.D.BDRip.avi.torrent",
            "30.Notti.con.il.mio.ex.2025.D.BDRip.1O8Op.mkv.torrent",
        ][..],
        &[
            "Svoya.v.dosku.2026.O.WEB-DLRip.avi.torrent",
            "Svoya.v.dosku.2026.O.WEB-DL.1O8Op.mkv.torrent",
        ][..],
        &[
            "Euphoria.US.S03.1080p.Ru.Ultradox.torrent",
            "Euphoria.US.S03.720p.Ru.Ultradox.torrent",
            "Euphoria.US.S03.400p.Ru.Ultradox.torrent",
        ][..],
    ] {
        let first = original_from_filename(group[0]);
        for dn in &group[1..] {
            assert_eq!(original_from_filename(dn), first, "{dn}");
        }
    }
}

#[test]
fn rufilm_keeps_the_original_empty() {
    let it = item(
        "Своя в доску (2026) (Оригинал) [WEB-DL]",
        "/rufilm/1-x.html",
    );
    let v = variant(
        "abc123",
        "Svoya.v.dosku.2026.O.WEB-DL.1O8Op.mkv.torrent",
        "1080p",
    );
    let info = DetailInfo {
        year: 2026,
        original: "Svoya v dosku".into(),
    };
    let ru = build_torrent(RECORD_HOST, &SECTIONS[2], &it, &v, &info, "").unwrap();
    assert_eq!(s(&ru, "originalname"), "");
    assert_eq!(s(&ru, "_so"), search_name("Своя в доску"));
    let hd = build_torrent(RECORD_HOST, &SECTIONS[1], &it, &v, &info, "").unwrap();
    assert_eq!(s(&hd, "originalname"), "Svoya v dosku");
}

#[test]
fn listing_carries_the_prune_guard_marker() {
    assert!(page_is_a_listing(&fixture("listing_serial-hd.html")));
    for not_a_listing in [
        "",
        "<html><body>503 Service Temporarily Unavailable</body></html>",
        "<!DOCTYPE html><html><head><title>Just a moment",
    ] {
        assert!(!page_is_a_listing(not_a_listing), "{not_a_listing}");
    }
}

#[test]
fn record_url_does_not_follow_the_configured_host() {
    assert_eq!(RECORD_HOST, "https://ultradox.onl");
    let it = item(
        "Эйфория (3 сезон) [Ultradox]",
        "/serial-hd/54741-jejforija-3-sezon.html",
    );
    let v = variant(
        "0474f44b58fbec31ec145d610a74488a8231f214",
        "x.1080p.torrent",
        "1080p",
    );
    let rec = build_torrent(RECORD_HOST, &SERIAL, &it, &v, &DetailInfo::default(), "").unwrap();
    assert_eq!(
        s(&rec, "url"),
        "https://ultradox.onl/serial-hd/54741-jejforija-3-sezon.html#h=0474f44b"
    );
    // Абсолютная ссылка из списка остаётся как есть.
    let abs = item("Фильм (2024)", "https://021.ultadox.space/hd/1-x.html");
    let rec = build_torrent(
        RECORD_HOST,
        &SECTIONS[1],
        &abs,
        &v,
        &DetailInfo::default(),
        "",
    )
    .unwrap();
    assert_eq!(
        s(&rec, "url"),
        "https://021.ultadox.space/hd/1-x.html#h=0474f44b"
    );
}

#[test]
fn build_torrent_fields() {
    let mut it = item("Фильм / Film (2024) [1080P]", "/hd/1-x.html");
    it.create_time = GoTime::from_unix(1_743_593_520, 0);
    let mut v = variant("abc", "Film.2024.BDRip.1O8Op.mkv.torrent", "1080p");
    v.bytes = 1536;
    let rec = build_torrent(
        RECORD_HOST,
        &SECTIONS[1],
        &it,
        &v,
        &DetailInfo::default(),
        "NOW",
    )
    .unwrap();
    // Качество уже есть в названии (регистр не важен) — не дописывается.
    assert_eq!(s(&rec, "title"), "Фильм / Film (2024) [1080P]");
    assert_eq!(s(&rec, "url"), "https://ultradox.onl/hd/1-x.html#h=abc");
    assert_eq!(s(&rec, "sizeName"), "1.50 KB");
    assert_eq!(s(&rec, "createTime"), "2025-04-02T11:32:00Z");
    assert_eq!(s(&rec, "updateTime"), "NOW");
    assert_eq!(
        (rec["sid"].clone(), rec["pir"].clone()),
        (1.into(), 1.into())
    );
    assert_eq!(s(&rec, "_so"), search_name("Film"));
    // Без варианта качества и без имени — нет записи.
    let empty = MagnetVariant {
        magnet: String::new(),
        ..v.clone()
    };
    assert!(
        build_torrent(
            RECORD_HOST,
            &SECTIONS[1],
            &it,
            &empty,
            &DetailInfo::default(),
            ""
        )
        .is_none()
    );
    let nameless = item("[WEB-DL]", "/hd/2-x.html");
    assert!(
        build_torrent(
            RECORD_HOST,
            &SECTIONS[1],
            &nameless,
            &v,
            &DetailInfo::default(),
            ""
        )
        .is_none()
    );
    // Название с года: имени нет и у запасного шаблона (он не берёт `(`).
    let only_year = item("(2024) Фильм", "/hd/3-x.html");
    assert!(
        build_torrent(
            RECORD_HOST,
            &SECTIONS[1],
            &only_year,
            &v,
            &DetailInfo::default(),
            ""
        )
        .is_none()
    );
}

#[test]
fn flatten_title_cases() {
    let cases = [
        (
            "Эйфория (3 сезон)  [+9 серия] \n\t\t\t<span style=\"font-weight: bold;\">[Ultradox]</span>",
            "Эйфория (3 сезон) [+9 серия] [Ultradox]",
        ),
        (
            "<span style=\"font-weight:bold\">[WEB-DL]</span> Фильм [WEB-DL] (2024)",
            "Фильм (2024) [WEB-DL]",
        ),
        (
            "&quot;Цитата&quot; &amp;amp; <b>жирный</b>",
            "\"Цитата\" &amp; жирный",
        ),
        ("Фильм&nbsp;с&nbsp;NBSP", "Фильм с NBSP"),
        (" <span style=\"font-weight: bold;\"></span>", ""),
    ];
    for (raw, want) in cases {
        assert_eq!(flatten_title(raw), want, "{raw:?}");
    }
}

#[test]
fn extract_quality_cases() {
    let cases = [
        ("Euphoria.US.S03.1080p.Ru.Ultradox.torrent", "1080p"),
        ("Yellow.Letters.2026.Pm.BDRip.1O8Op.mkv.torrent", "1080p"),
        ("Film.2160P.torrent", "2160p"),
        ("Film.2024.BDRip.avi.torrent", "BDRip"),
        ("Film.2024.WEB-DLRip.avi.torrent", "WEB-DL"),
        ("Body.PARTS.2024.avi.torrent", "TS"),
        ("Trassa.more.more.2026O.TELECINE.avi.torrent", ""),
        ("", ""),
    ];
    for (dn, want) in cases {
        assert_eq!(extract_quality(dn), want, "{dn}");
    }
}

#[test]
fn detail_page_edges() {
    let body = concat!(
        r#"<a href="magnet:?xt=urn:btih:ABCDEF&xl=99999999999999999999&dn=Big.2024.avi.torrent&amp;tr=x">"#,
        r#"<p>magnet:?xt=urn:btih:abcdef&xl=1&dn=Dup.torrent</p>"#,
        r#"<a href="magnet:?xt=urn:btih:abc&amp;xl=1&amp;dn=Escaped.torrent">"#,
        r#"<p>magnet:?xt=urn:btih:fff&xl=0&dn=Cut.2024.avi.torrent<br><a href="x">"#,
        "magnet:?xt=urn:btih:eee&xl=2&dn=Open.2024.avi.torrent",
    );
    let (v, info) = parse_detail_html(body);
    assert_eq!(
        info,
        DetailInfo {
            year: 0,
            original: "Big".into()
        }
    );
    let hashes: Vec<&str> = v.iter().map(|v| v.hash.as_str()).collect();
    assert_eq!(hashes, ["abcdef", "fff", "eee"]);
    // Переполнение xl — MaxInt64, как `strconv.ParseInt` с ошибкой.
    assert_eq!(v[0].bytes, i64::MAX);
    assert_eq!(human_size(v[0].bytes), "8388608.00 TB");
    assert_eq!(
        v[0].magnet,
        "magnet:?xt=urn:btih:ABCDEF&xl=99999999999999999999&dn=Big.2024.avi.torrent&tr=x"
    );
    assert_eq!(
        v[1].magnet,
        "magnet:?xt=urn:btih:fff&xl=0&dn=Cut.2024.avi.torrent"
    );
    // Без кавычки и `<` до конца страницы — то, что нашёл шаблон.
    assert_eq!(
        v[2].magnet,
        "magnet:?xt=urn:btih:eee&xl=2&dn=Open.2024.avi.torrent"
    );
}

#[test]
fn human_size_units() {
    let cases = [
        (0, ""),
        (-5, ""),
        (512, "512 B"),
        (1023, "1023 B"),
        (1 << 10, "1.00 KB"),
        (1 << 20, "1.00 MB"),
        (1 << 30, "1.00 GB"),
        (1 << 40, "1.00 TB"),
        (1536, "1.50 KB"),
        (5 << 19, "2.50 MB"),
        (1_207_959_552, "1.12 GB"),
        (1_181_116_006, "1.10 GB"),
        (1_649_267_441_664, "1.50 TB"),
    ];
    for (bytes, want) in cases {
        assert_eq!(human_size(bytes), want, "{bytes}");
    }
}

#[test]
fn max_page_reads_any_host_and_skips_overflow() {
    let body = r#"<a href="/x/page/2/"><a href="https://021.ultadox.space/x/page/418/"><a href="/x/page/99999999999999999999/">"#;
    assert_eq!(max_page(body), 418);
    assert_eq!(max_page("nothing"), 1);
    assert_eq!(max_page(r#"<a href="/x/page/0/">"#), 1);
}

struct NoFlare;

impl FlareBackend for NoFlare {
    fn request(&self, _req: V1Request, _timeout: std::time::Duration) -> BoxFuture<'_, V1Response> {
        panic!("ultradox must not need the browser");
    }

    fn recycle<'a>(&'a self, _reason: &'a str) -> BoxFuture<'a, bool> {
        Box::pin(async { false })
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

fn parser(host: &str) -> (tempfile::TempDir, Parser) {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = ulov_config::Config::defaults();
    cfg.trackers.ultradox.host = host.into();
    cfg.trackers.ultradox.parse_delay = 0;
    let db = Arc::new(Db::new(cfg.clone(), dir.path()));
    let fetcher = Fetcher::new(cfg.clone(), dir.path(), Arc::new(NoFlare));
    let ctx = Arc::new(Ctx::new(cfg, db, fetcher, dir.path()));
    (dir, Parser::new(ctx))
}

#[tokio::test]
async fn parse_and_parse_all_task_share_one_flag() {
    let (_dir, p) = parser("http://127.0.0.1:9");
    p.busy.store(true, Ordering::SeqCst);
    assert_eq!(p.parse(0).await.unwrap().status, "work");
    assert_eq!(p.parse_all_task(false).await.unwrap(), "work");
    p.busy.store(false, Ordering::SeqCst);
    p.latest.store(true, Ordering::SeqCst);
    assert_eq!(p.parse_latest(0).await.unwrap(), "work");
}

#[tokio::test]
async fn a_blank_host_is_config_missing() {
    let (_dir, p) = parser("   ");
    let res = p.parse(0).await.unwrap();
    assert_eq!(res.status, "config missing");
    assert!(res.by_category.is_none());
}

#[tokio::test]
async fn an_unreachable_site_is_an_empty_ok_parse() {
    // Ошибка раздела — не ошибка операции: раздел пропускается.
    let (_dir, p) = parser("http://127.0.0.1:9");
    let res = p.parse(0).await.unwrap();
    assert_eq!(res.status, "ok");
    assert_eq!(res.fetched, 0);
    assert_eq!(res.by_category.as_deref(), Some(&BTreeMap::new()));
}

/// `settle`: страница, исчерпавшая бюджет неудач, закрывается в цикле, но
/// сегодняшней не становится (`NoteParseAllAttempt(...) && ok`).
#[tokio::test]
async fn an_exhausted_failure_budget_does_not_mark_the_page_today() {
    let (_dir, p) = parser("http://127.0.0.1:9");
    let task = |fail_count| Task {
        update_time: NEVER.into(),
        page: 1,
        cycle_id: String::new(),
        fail_count,
    };
    p.lock_tasks()
        .insert("hd".into(), vec![task(cycle::FAIL_BUDGET - 1)]);
    p.lock_tasks().insert("anime".into(), vec![task(0)]);
    let state: Cycle = serde_json::from_str(r#"{"cycleId":"c1"}"#).unwrap();
    p.settle(&state, "hd", 1, false);
    p.settle(&state, "anime", 1, true);
    let tasks = p.lock_tasks();
    let hd = &tasks["hd"][0];
    assert_eq!(
        (hd.update_time.as_str(), hd.cycle_id.as_str(), hd.fail_count),
        (NEVER, "c1", 0)
    );
    let anime = &tasks["anime"][0];
    assert_ne!(anime.update_time, NEVER);
    assert_eq!(anime.cycle_id, "c1");
}
