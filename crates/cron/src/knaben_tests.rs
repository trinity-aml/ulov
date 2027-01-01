use super::*;

#[test]
fn request_bodies_like_json_marshal() {
    assert_eq!(
        request_body(0, 300, 0, b"", "date", &[1, 2]),
        r#"{"categories":[1,2],"order_by":"date","order_direction":"desc","from":0,"size":300,"hide_unsafe":true,"hide_xxx":true}"#
    );
    assert_eq!(
        request_body(-3, 2, 7200, "a<&>\u{2028}\"".as_bytes(), "PEERS", &[]),
        r#"{"query":"a\u003c\u0026\u003e\u2028\"","search_field":"title","order_by":"peers","order_direction":"desc","from":-3,"size":2,"hide_unsafe":true,"hide_xxx":true,"seconds_since_last_seen":7200}"#
    );
    // Негодный UTF-8 — `\ufffd` на каждый байт, настоящий U+FFFD — как есть.
    assert_eq!(
        request_body(0, 1, -5, b"\xf0\x9f\x98x\xef\xbf\xbd\xff", "date", &[]),
        "{\"query\":\"\\ufffd\\ufffd\\ufffdx\u{fffd}\\ufffd\",\"search_field\":\"title\",\"order_by\":\"date\",\"order_direction\":\"desc\",\"from\":0,\"size\":1,\"hide_unsafe\":true,\"hide_xxx\":true}"
    );
}

#[test]
fn trim_space_like_go() {
    let t = gojson::trim_space_bytes;
    assert_eq!(t(b" \xc2\xa0 a b \t"), b"a b");
    assert_eq!(t(b" \xff a "), b"\xff a");
    assert_eq!(t(b" a \xff"), b"a \xff");
    assert_eq!(t(b"  \xff  "), b"\xff");
    assert_eq!(t(b" \xff x \xfe "), b"\xff x \xfe");
    assert_eq!(t(b"   "), b"");
    assert_eq!(t(b""), b"");
}

#[test]
fn categories_and_order() {
    assert_eq!(parse_categories(""), DEFAULT_CATEGORIES.to_vec());
    assert_eq!(parse_categories(" x ;"), DEFAULT_CATEGORIES.to_vec());
    assert_eq!(
        parse_categories("+5,-7 9;;\t3\t,99999999999999999999"),
        vec![5, -7, 9, 3]
    );
    assert_eq!(order_by_allowed(" Seeders "), "seeders");
    assert_eq!(order_by_allowed("PEERS"), "peers");
    assert_eq!(order_by_allowed("size"), "date");
    assert_eq!(types_from_category_id(&[]), ["movie", "serial"]);
    assert_eq!(types_from_category_id(&[5000000, 2002000]), ["serial"]);
    assert_eq!(types_from_category_id(&[3999999, 2000000]), ["movie"]);
    assert_eq!(
        types_from_category_id(&[4000000, 1999999]),
        ["movie", "serial"]
    );
    assert_eq!(quality_from_category_id(&[2000000, 3002000, 2003000]), 720);
    assert_eq!(quality_from_category_id(&[3003000]), 2160);
    assert_eq!(quality_from_category_id(&[2001000]), 1080);
    assert_eq!(quality_from_category_id(&[3004000]), 480);
    assert_eq!(quality_from_title("Film.2020.1080P.WEB"), Some(1080));
    assert_eq!(
        quality_from_title("Film 2160p (from 1080p) 720p"),
        Some(2160)
    );
    assert_eq!(quality_from_title("Film 720p"), Some(720));
    assert_eq!(quality_from_title("Film 11080p, 720pp, 1080"), None);
}

#[test]
fn dates_like_time_parse() {
    let f = |s: &str| {
        let t = parse_date(s);
        if t.is_zero() {
            String::new()
        } else {
            gotime::format_rfc3339_nano(t)
        }
    };
    assert_eq!(f("2024-03-01T10:00:00+03:00"), "2024-03-01T07:00:00Z");
    assert_eq!(f(" 2024-01-02 "), "2024-01-02T00:00:00Z");
    assert_eq!(f("2024-02-29"), "2024-02-29T00:00:00Z");
    assert_eq!(f("2023-02-29"), "");
    assert_eq!(f("2024-2-01"), "");
    assert_eq!(f("2024-02-1"), "");
    assert_eq!(f("2024-00-01"), "");
    assert_eq!(f("2024-01-00"), "");
    assert_eq!(f("2024-01-01x"), "");
    assert_eq!(f("2024-01-03 04:05:06"), "2024-01-03T04:05:06Z");
    assert_eq!(f("0000-01-01"), "0000-01-01T00:00:00Z");
    assert_eq!(f(""), "");
    assert_eq!(f("вчера"), "");
}

#[test]
fn api_v2_paths() {
    assert_eq!(
        request_v2_path(0, 300, 0, b"", "date", &[3000000], ""),
        "/v2/browse?s=300&f=0&o=date&d=desc&dead&c=3000000"
    );
    assert_eq!(
        request_v2_path(
            150,
            150,
            7200,
            b"example & film",
            "seeders",
            &[3000000, 3001000],
            "yts, 1337x"
        ),
        "/v2/search?s=150&f=150&o=seeders&d=desc&dead&q=example+%26+film&sf=title&c=3000000%2C3001000&t=yts%2C1337x&seen=7200"
    );
}
