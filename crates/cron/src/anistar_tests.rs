use super::*;

#[test]
fn counters_overflow_like_atoi() {
    assert_eq!(atoi("0042"), 42);
    assert_eq!(atoi("9223372036854775807"), i64::MAX);
    assert_eq!(atoi("9223372036854775808"), i64::MAX);
    assert_eq!(atoi("99999999999999999999999"), i64::MAX);
}

#[test]
fn dates_roll_over_like_time_date() {
    let f = |y, m, d| gotime::format_rfc3339_nano(utc_date(y, m, d));
    assert_eq!(f(2024, 2, 31), "2024-03-02T00:00:00Z");
    assert_eq!(f(2023, 2, 31), "2023-03-03T00:00:00Z");
    assert_eq!(f(2023, 13, 1), "2024-01-01T00:00:00Z");
    assert_eq!(f(2023, 99, 99), "2031-06-07T00:00:00Z");
    assert_eq!(f(9999, 99, 99), "10007-06-07T00:00:00Z");
    assert_eq!(f(1, 1, 1), "0001-01-01T00:00:00Z");
}

#[test]
fn the_window_ends_on_a_char_boundary() {
    // Окно в 4000 байт кончается посреди «Ж»; дата вплотную к нему
    // находится, как у Go (обрезанный знак для `\b` — не буква).
    let mut html = String::from("<h1>Имя</h1><div id=\"torrent_7_info\" class=\"torrent\">");
    let start = html.find("<div").unwrap();
    while html.len() < start + 3988 {
        html.push('x');
    }
    html.push_str(" 01-02-2020");
    assert_eq!(html.len(), start + 4000 - 1);
    html.push_str("ЖЖ<div class=\"li_swing\">5</div>");
    assert!(!html.is_char_boundary(start + 4000));
    let rows = detail_records(&html, "http://h/12-a.html", "anime", GoTime::now());
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["createTime"], "2020-02-01T00:00:00Z");
    assert_eq!(rows[0]["relased"], 2020);
    assert!(rows[0].get("pir").is_none());
}

/// Разметка живого сайта: у каждого блока свой размер (Go его не читает).
#[test]
fn the_size_of_every_block() {
    let block = |id: u32, size: &str| {
        format!(
            "<div id=\"torrent_{id}_info\" class=\"torrent\"><div class=\"info_d1\">Серия {id} (1.5 Mb)</div>\
             <div class=\"bord_a1\"> <b>Размер: </b> {size} </div></div>"
        )
    };
    let html = format!(
        "<h1>Имя</h1>{}{}{}{}",
        block(1, "820.62 Mb"),
        block(2, "1,5 gb"),
        block(3, "2 Tb"),
        block(4, "7 Mbit")
    );
    let rows = detail_records(&html, "http://h/12-a.html", "anime", GoTime::now());
    let sizes: Vec<_> = rows.iter().map(|r| r.get("sizeName").cloned()).collect();
    let want = [Some("820.62 Mb"), Some("1.5 gb"), Some("2 Tb"), None];
    assert_eq!(sizes, want.map(|w| w.map(serde_json::Value::from)));
}
