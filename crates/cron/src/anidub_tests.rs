use super::*;

fn day(y: i64, m: i64, d: i64) -> GoTime {
    gotime::utc_midnight(y, m, d)
}

#[test]
fn dates_like_time_parse() {
    let now = GoTime::from_unix(1_700_000_000, 5);
    assert_eq!(
        parse_create_time("15-03-2020, 12:00", 2, now),
        day(2020, 3, 15)
    );
    assert_eq!(parse_create_time(" 5-03-2020", 2, now), day(2020, 3, 5));
    assert_eq!(parse_create_time("29-02-2024", 2, now), day(2024, 2, 29));
    // Неверная дата — нулевое время и на первой странице.
    for bad in [
        "31-02-2020",
        "29-02-2023",
        "00-03-2020",
        "05-00-2020",
        "05-13-2020",
    ] {
        assert!(parse_create_time(bad, 1, now).is_zero(), "{bad}");
    }
    // Первое совпадение внутри числа: «23-45-6789», месяц 45.
    assert!(parse_create_time("123-45-67890", 1, now).is_zero());
    assert!(parse_create_time("01-01-0001", 1, now).is_zero());
    assert_eq!(
        gotime::format_rfc3339_nano(parse_create_time("01-01-0000", 2, now)),
        "0000-01-01T00:00:00Z"
    );
    assert_eq!(parse_create_time("", 1, now), now);
    assert!(parse_create_time("", 2, now).is_zero());
    assert_eq!(parse_create_time("недавно", 1, now), now);
    assert!(parse_create_time("недавно", 2, now).is_zero());
    assert_eq!(parse_create_time("Сегодня, 10:00", 3, now), now);
    assert_eq!(
        parse_create_time("Вчера, 10:00", 3, now),
        GoTime::from_unix(1_700_000_000 - 86_400, 5)
    );
}

#[test]
fn sizes_are_float64() {
    assert_eq!(parse_size_bytes("1,5 GB"), 1.5 * 1024.0 * 1024.0 * 1024.0);
    assert_eq!(parse_size_bytes("1.3 kb"), 1331.2);
    assert_eq!(parse_size_bytes("2 тб"), 2.0 * 1024f64.powi(4));
    assert_eq!(parse_size_bytes("700МБ"), 700.0 * 1024.0 * 1024.0);
    assert_eq!(parse_size_bytes("5 PB"), 0.0);
    assert_eq!(parse_size_bytes("неизвестно"), 0.0);
    assert_eq!(float_value(512_000.0), serde_json::json!(512_000));
    assert_eq!(float_value(1331.2), serde_json::json!(1331.2));
}

#[test]
fn names_and_types() {
    assert_eq!(
        parse_names("Наруто / Naruto [01-220 из 220]"),
        ("Наруто".into(), "Naruto".into())
    );
    assert_eq!(parse_names("Имя /  [x]"), ("Имя".into(), String::new()));
    assert_eq!(
        parse_names("Только имя [TV]"),
        ("Только имя".into(), String::new())
    );
    assert_eq!(
        parse_names("[TV] Без имени"),
        (String::new(), String::new())
    );
    assert_eq!(fallback_name("[TV] Без имени"), "");
    assert_eq!(determine_types("/Anime-OVA/1-a.html"), ["anime", "ova"]);
    assert_eq!(determine_types("/dorama/anime_tv/1-a.html"), ["dorama"]);
    assert_eq!(determine_types("/other/1-a.html"), ["anime"]);
}

#[test]
fn the_quality_comes_from_the_tab_of_the_torrent() {
    let link = |id: u32| format!("<a href=\"/engine/download.php?id={id}\">Скачать</a>");
    let page = format!(
        "<ul><li><a href=\"#tv720\">TV (720p)</a></li><li><a href=\"#tv1080\">TV (1080p)</a></li></ul>\
         <div id=\"tv720\">пусто</div><div id=\"tv1080\">{}</div><div id=\"bd2160\">{}</div>",
        link(1),
        link(2)
    );
    let old = |title: &str| Torrent::from_iter([("title".to_string(), Value::from(title))]);
    let tagged = Some("Имя / Name [1080p]".to_string());
    assert_eq!(with_quality("Имя / Name", &page, None), tagged);
    assert_eq!(
        with_quality("Имя / Name", &page, Some(&old("Имя / Name [720p]"))),
        tagged
    );
    // Качество уже в названии.
    for title in ["Имя [720p]", "Имя 1080p", "Имя 2160p"] {
        assert_eq!(with_quality(title, &page, None), None);
    }
    // Вкладки не видно: остаётся прежняя метка, но не хвост другого названия.
    for detail in ["", "<div id=\"tv1080\">", &link(1)] {
        assert_eq!(
            with_quality("Имя / Name", detail, Some(&old("Имя / Name [1080p]"))),
            tagged
        );
        for other in ["Имя / Name", "Имя / Name [x]", "Другое [1080p]"] {
            assert_eq!(with_quality("Имя / Name", detail, Some(&old(other))), None);
        }
        assert_eq!(with_quality("Имя / Name", detail, None), None);
    }
}
