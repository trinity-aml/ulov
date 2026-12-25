use serde_json::json;

use super::*;

#[test]
fn the_window_is_cut_from_the_original_text() {
    // «K» (знак Кельвина, 3 байта) в нижнем регистре — «k» (1 байт): место
    // найдено на 2 байта левее, чем в исходном тексте.
    let text = "\u{212a}abc torrent_7_info xyz";
    let lower_idx = 1 + 4;
    assert_eq!(
        gostr::to_lower(text).find("torrent_7_info"),
        Some(lower_idx)
    );
    let around = take_around(text, "torrent_7_info", 2);
    // Исходные байты [5 − 2, 5 + 14 + 2) = «abc torrent_7_info»; по
    // индексу в исходном тексте было бы «c torrent_7_info x».
    assert_eq!(around, "abc torrent_7_info");
    // «İ» (2 байта) у Go в нижнем регистре — «i» (1 байт), а не «i̇» (3
    // байта), как у `str::to_lowercase`.
    let around = take_around("İİab torrent_7_info", "torrent_7_info", 1);
    assert_eq!(around, "ab torrent_7_inf");
    // Начало окна посреди знака: его байты — U+FFFD.
    let around = take_around("ЖЖ torrent_1_info", "TORRENT_1_INFO", 2);
    assert_eq!(around, "\u{fffd} torrent_1_info");
    // Конец окна посреди знака из 3 байт: U+FFFD на каждый байт, как у Go.
    let around = take_around("torrent_1_info ✓", "torrent_1_info", 3);
    assert_eq!(around, "torrent_1_info \u{fffd}\u{fffd}");
    assert_eq!(take_around("abc", "torrent_1_info", 5), "");
}

#[test]
fn neighbours_have_their_own_blocks() {
    let html = r#"<h1>Имя &amp; Ко / Name</h1>
<a href="index.php?do=download&amp;id=11">1</a><a href="index.php?do=download&id=12">2</a>
<div id="torrent_11_info"><div class="info_d1-le">Имя [01-02, 05 из 12] 720P.mkv</div>
<b>Раздают: </b><span class="li_distribute_m-le">7</span>
<b>Качают: </b><span class="li_swing_m-le">99999999999999999999</span>
Размер: <span class="size">1,5 Gb</span>
<a href="magnet:?xt=urn:btih:aa&amp;dn=x">m</a></div>
<div id="torrent_12_info"><div class="info_d1-le">Имя 1080p.mkv</div>
<b>Раздают: </b><span class="li_distribute_m-le">3</span>
Размер&#58; <span class="size">2 Gb</span>
<a href="magnet:?xt=urn:btih:bb&amp;dn=y">m</a></div>"#;
    let now = GoTime::from_unix(1_700_000_000, 0);
    let rows = post_records(html, "http://h/anime/1-a.html", "anime", now);
    assert_eq!(rows.len(), 2);
    for (row, id) in rows.iter().zip(["11", "12"]) {
        assert_eq!(row["name"], "Имя & Ко");
        assert_eq!(row["originalname"], "Имя & Ко");
        assert_eq!(row["_so"], search_name("Имя & Ко").as_str());
        assert_eq!(row["_tid"], id);
    }
    // У Go второй получил бы всё от первого.
    let (first, second) = (&rows[0], &rows[1]);
    assert_eq!(second["title"], "Имя & Ко [1080p]");
    assert_eq!(second["url"], "http://h/anime/1-a.html?q=1080&id=12");
    assert_eq!((&second["sid"], second.get("pir")), (&json!(3), None));
    assert_eq!(second["sizeName"], "2 Gb");
    assert_eq!(second["magnet"], "magnet:?xt=urn:btih:bb&dn=y");
    {
        let (row, id) = (first, "11");
        assert_eq!(row["title"], "Имя & Ко [01-02, 05 из 12] [720P]");
        assert_eq!(
            row["url"],
            format!("http://h/anime/1-a.html?q=720p&id={id}").as_str()
        );
        assert_eq!(row["sid"], 7);
        assert_eq!(row["pir"], i64::MAX);
        assert_eq!(row["sizeName"], "1.5 Gb");
        assert_eq!(row["size"], 1_610_612_736i64);
        assert_eq!(row["magnet"], "magnet:?xt=urn:btih:aa&dn=x");
    }
}

/// Последний блок кончается через 20 000 байт: magnet в подвале страницы — не его.
/// Край окна не режет знак.
#[test]
fn the_last_block_has_an_end() {
    let page = |gap: usize| {
        format!(
            "<div id=\"torrent_1_info\">a</div><div id=\"torrent_2_info\">{}<a href=\"magnet:?xt=b\">",
            "ж".repeat(gap)
        )
    };
    let near = page(9_000);
    assert!(own_block(&near, "2").unwrap().contains("magnet:"));
    for text in [page(10_100), page(10_100).replace(">ж", ">xж")] {
        let block = own_block(&text, "2").unwrap();
        assert!(!block.contains("magnet:"));
        assert!((AROUND - 1..=AROUND).contains(&block.len()));
    }
    assert_eq!(
        own_block(&near, "1").unwrap(),
        "id=\"torrent_1_info\">a</div><div "
    );
    assert_eq!(own_block(&near, "3"), None);
    // Один торрент (и повтор его блока) — окно Go.
    assert_eq!(
        own_block("<p id=\"torrent_1_info\"><p id=\"torrent_1_info\">", "1"),
        None
    );
}

/// Та же раздача под другим качеством — только с тем же номером и страницей.
#[test]
fn the_old_address_of_a_torrent() {
    let mut b = Bucket::new();
    for u in [
        "http://h/a.html?q=1080&id=112",
        "http://h/b.html?q=1080&id=12",
        "http://h/a.html?q=1080&id=12",
    ] {
        b.insert(u.into(), None);
    }
    assert_eq!(
        old_url(&b, "http://h/a.html?q=720&id=12").as_deref(),
        Some("http://h/a.html?q=1080&id=12")
    );
    assert_eq!(old_url(&b, "http://h/a.html?q=720&id=2"), None);
    assert_eq!(
        old_url(&b, "http://h/b.html?q=720&id=12").as_deref(),
        Some("http://h/b.html?q=1080&id=12")
    );
    assert_eq!(old_url(&b, "http://h/a.html"), None);
}

#[test]
fn sizes_in_megabytes() {
    let size = |s: &str| {
        let html = format!("<h1>Имя</h1><div id=\"torrent_1_info\">Размер: <span>{s}</span></div>");
        let rows = post_records(&html, "http://h/a.html", "anime", GoTime::now());
        (rows[0]["sizeName"].clone(), rows[0].get("size").cloned())
    };
    assert_eq!(
        size("2 Tb"),
        (json!("2 Tb"), Some(json!(2_199_023_255_552i64)))
    );
    assert_eq!(size("0,3 mb"), (json!("0.3 mb"), Some(json!(314_572))));
    assert_eq!(
        size("1.25 GB"),
        (json!("1.25 GB"), Some(json!(1_342_177_280)))
    );
}
