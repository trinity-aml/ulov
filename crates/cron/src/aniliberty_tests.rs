use super::*;

fn t(s: &str) -> String {
    gotime::format_rfc3339_nano(parse_api_time(s, GoTime::from_unix(42, 0)))
}

const NOW: &str = "1970-01-01T00:00:42Z";

#[test]
fn api_times_like_time_parse() {
    assert_eq!(t("2024-05-01T10:00:00+03:00"), "2024-05-01T07:00:00Z");
    assert_eq!(
        t(" 2024-05-01T10:00:00.123456789Z "),
        "2024-05-01T10:00:00.123456789Z"
    );
    assert_eq!(t("2024-05-01T9:00:00Z"), "2024-05-01T09:00:00Z");
    assert_eq!(t("2024-05-01T10:00:00,5Z"), "2024-05-01T10:00:00.5Z");
    assert_eq!(t("2024-05-01 10:00:00"), "2024-05-01T10:00:00Z");
    assert_eq!(t("2024-05-01 10:00:00.25"), "2024-05-01T10:00:00.25Z");
    // Дробь со знаком — только по макетам `.000000Z` и `.000Z`.
    assert_eq!(
        t("2024-05-01T10:00:00.+12345Z"),
        "2024-05-01T10:00:00.012345Z"
    );
    assert_eq!(t("2024-05-01T10:00:00.+12Z"), "2024-05-01T10:00:00.012Z");
    assert_eq!(t("2024-05-01T10:00:00.-00000Z"), "2024-05-01T10:00:00Z");
    assert_eq!(t("2024-05-01T1:00:00.+1234Z"), NOW);
    assert_eq!(
        t(" 2024-05-01T1:00:00.+12345Z "),
        "2024-05-01T01:00:00.012345Z"
    );
    assert_eq!(t("2024-05-01T10:00:00.-00001Z"), NOW);
    assert_eq!(t("2024-05-01T10:00:00.+1234Z"), NOW);
    assert_eq!(t("2024-05-01T10:00:00.+12345"), NOW);
    assert_eq!(t("2024-05-01T10:00:00"), NOW);
    assert_eq!(t("2024-02-30T00:00:00Z"), NOW);
    assert_eq!(t("2024-05-01T24:00:00Z"), NOW);
    assert_eq!(t(""), NOW);
    assert_eq!(t("0000-01-01T00:00:00+01:00"), "-0001-12-31T23:00:00Z");
}

#[test]
fn qualities_like_go() {
    for (v, want) in [
        ("", 480),
        ("  ", 480),
        ("4K", 2160),
        ("uhd", 2160),
        ("2160P", 2160),
        ("1080p", 1080),
        ("fullhd 1080p", 1080),
        ("1440p", 1080),
        ("720", 720),
        ("576p", 480),
        ("0480p", 480),
        ("360p", 360),
        ("100", 100),
        ("12p", 480),
        ("99999p", 2160),
        ("WEB", 480),
    ] {
        assert_eq!(parse_quality(v), want, "{v:?}");
    }
}

#[test]
fn types_like_go() {
    assert_eq!(determine_types(" movie "), ["anime", "movie"]);
    assert_eq!(determine_types("OAD"), ["anime", "ova"]);
    assert_eq!(determine_types("Special"), ["anime", "special"]);
    assert_eq!(determine_types("web"), ["anime", "ona"]);
    assert_eq!(determine_types("DORAMA"), ["dorama"]);
    assert_eq!(determine_types("TV"), ["anime", "serial"]);
    assert_eq!(determine_types(""), ["anime", "serial"]);
    // `strings.ToUpper` — простое отображение: «ß» остаётся «ß».
    assert_eq!(determine_types("ßpecial"), ["anime", "serial"]);
}

#[test]
fn sizes_like_format_size() {
    assert_eq!(format_size(0), "0.00 Mb");
    assert_eq!(format_size(131_072), "0.12 Mb");
    assert_eq!(format_size(393_216), "0.38 Mb");
    assert_eq!(format_size(-5), "-0.00 Mb");
    assert_eq!(format_size(1_073_741_823), "1024.00 Mb");
    assert_eq!(format_size(1_073_741_824), "1.00 GB");
    assert_eq!(format_size(1_099_511_627_776), "1.00 TB");
}

#[test]
fn titles_and_labels() {
    assert_eq!(build_base_title("Наруто", "Naruto"), "Наруто / Naruto");
    assert_eq!(build_base_title("Naruto", "NARUTO"), "Naruto");
    assert_eq!(build_base_title("", "Naruto"), "Naruto");
    assert_eq!(build_base_title("", ""), "Unknown");
    assert_eq!(
        extract_quality_info("Naruto [1080p] [HEVC] "),
        "[1080p] [HEVC]"
    );
    assert_eq!(extract_quality_info("x [a] y [b]\n[c]"), "[b]\n[c]");
    assert_eq!(extract_quality_info("x [a] y"), "");
    assert_eq!(extract_quality_info("[]"), "");
    assert_eq!(extract_quality_info("[a]]"), "");
    assert_eq!(extract_quality_info("[a] [b"), "");
}

fn decode(s: &str) -> Result<ApiResponse, serde_json::Error> {
    gojson::unmarshal::<ApiResponse>(s.as_bytes())
}

#[test]
fn responses_decode_like_encoding_json() {
    // Повтор объекта дописывает поля, повтор массива — в прежние элементы.
    let r = decode(
        r#"{"DATA":[{"magnet":"a","release":{"alias":"x"}},{"magnet":"b"}],
            "data":[{"release":{"year":2001}},null],"Meta":{"last_page":3},"meta":null}"#,
    )
    .unwrap();
    assert_eq!(r.data.len(), 2);
    assert_eq!(r.data[0].magnet, "a");
    let rel = r.data[0].release.as_ref().unwrap();
    assert_eq!((rel.alias.as_str(), rel.year), ("x", Some(2001)));
    assert_eq!(r.data[1].magnet, "b");
    assert!(r.meta.is_none());
    // Лишние элементы отрезаются; `null` у строки и числа ничего не меняет,
    // у указателя — обнуляет.
    let r = decode(
        r#"{"data":[{"magnet":"a","seeders":5,"quality":{"value":"720"}},{"magnet":"b"}],
            "data":[{"magnet":null,"seeders":null,"quality":null}]}"#,
    )
    .unwrap();
    assert_eq!(r.data.len(), 1);
    assert_eq!((r.data[0].magnet.as_str(), r.data[0].seeders), ("a", 5));
    assert!(r.data[0].quality.is_none());
    // `-0` — 0; дробь, экспонента, строка и переполнение — ошибка.
    assert_eq!(
        decode(r#"{"data":[{"seeders":-0}]}"#).unwrap().data[0].seeders,
        0
    );
    for bad in [
        r#"1.0"#,
        r#"1e2"#,
        r#""5""#,
        r#"true"#,
        r#"9223372036854775808"#,
    ] {
        assert!(
            decode(&format!(r#"{{"data":[{{"size":{bad}}}]}}"#)).is_err(),
            "{bad}"
        );
    }
    assert!(decode(r#"{"data":[{"release":{"year":"2020"}}]}"#).is_err());
    assert!(decode(r#"{"data":{}}"#).is_err());
    assert!(decode(r#"{"data":[{"release":"x"}]}"#).is_err());
    assert!(decode(r#"{"data":[]} x"#).is_err());
    assert!(decode("").is_err());
    // `null` целиком — пустой ответ.
    assert!(decode("null").unwrap().data.is_empty());
    // Неизвестные поля пропускаются любой формы.
    let r = decode(r#"{"x":[1,{"y":null}],"data":[{"magnet":"m","extra":1e400}]}"#).unwrap();
    assert_eq!(r.data[0].magnet, "m");
}

#[test]
fn bad_utf8_is_replaced_byte_by_byte() {
    let body = b"{\"data\":[{\"label\":\"a\xF0\x9F\x98b\xFFc\"}]}";
    let r = gojson::unmarshal::<ApiResponse>(body).unwrap();
    assert_eq!(r.data[0].label, "a\u{FFFD}\u{FFFD}\u{FFFD}b\u{FFFD}c");
}

/// Отличия от Go: одиночный суррогат у прочитанной строки — ошибка (у
/// пропускаемой — нет, как у Go), вложенность глубже 10 000 в пропускаемом
/// поле — не ошибка.
#[test]
fn known_deviations_from_go() {
    assert!(decode(r#"{"data":[{"label":"\ud800"}]}"#).is_err());
    assert!(decode(r#"{"x":"\ud800","data":[]}"#).is_ok());
    for depth in [200, 10_001] {
        let deep = format!(
            r#"{{"x":{}{},"data":[{{"magnet":"m"}}]}}"#,
            "[".repeat(depth),
            "]".repeat(depth)
        );
        assert_eq!(decode(&deep).unwrap().data[0].magnet, "m", "{depth}");
    }
}

#[test]
fn torrents_convert_like_go() {
    let r = decode(
        r#"{"data":[{"hash":" h1 ","magnet":" magnet:?xt=urn:btih:h1 ","label":"Наруто [1080p]",
            "size":1073741824,"seeders":3,"leechers":0,"created_at":"2024-05-01T10:00:00Z",
            "updated_at":"0001-01-01T00:00:00Z","quality":{"value":"1080p"},"type":{"value":" TV "},
            "release":{"alias":"/naruto/","year":-5,"type":{"value":"movie"},
            "name":{"main":" ","english":" Naruto "}}}]}"#,
    )
    .unwrap();
    let got = convert_torrent("http://h", &r.data[0], GoTime::from_unix(42, 0)).unwrap();
    let want = serde_json::json!({
        "trackerName": "aniliberty",
        "types": ["anime", "movie"],
        "url": "http://h/anime/releases/release/naruto/?hash=h1",
        "title": "Naruto / [1080p]",
        "sid": 3,
        "createTime": "2024-05-01T10:00:00Z",
        "updateTime": "2024-05-01T10:00:00Z",
        "name": "Naruto",
        "originalname": "Naruto",
        "relased": -5,
        "magnet": "magnet:?xt=urn:btih:h1",
        "sizeName": "1.00 GB",
        "quality": 1080,
        "videotype": "tv",
        "_sn": "naruto",
        "_so": "naruto",
    });
    assert_eq!(serde_json::Value::Object(got), want);
    // Нет magnet, релиза или обоих имён — `None`.
    for bad in [
        r#"{"magnet":" ","release":{"name":{"main":"a"}}}"#,
        r#"{"magnet":"m"}"#,
        r#"{"magnet":"m","release":{"name":{"main":" ","english":""}}}"#,
        r#"{"magnet":"m","release":{}}"#,
    ] {
        let r = decode(&format!(r#"{{"data":[{bad}]}}"#)).unwrap();
        assert!(
            convert_torrent("h", &r.data[0], GoTime::from_unix(42, 0)).is_none(),
            "{bad}"
        );
    }
}
