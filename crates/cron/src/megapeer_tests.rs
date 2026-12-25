use jiff::tz::TimeZone;

use super::*;

fn jerusalem() -> TimeZone {
    TimeZone::get("Asia/Jerusalem").unwrap()
}

#[test]
fn dates_like_parse_in_location() {
    let tz = jerusalem();
    let at = |s: &str| parse_create_time(s, &tz).map(gotime::format_rfc3339_nano);
    // Лето — +03:00, зима — +02:00; день из одной цифры дополняется нулём.
    assert_eq!(at("8 Мая 26").as_deref(), Some("2026-05-07T21:00:00Z"));
    assert_eq!(at("08 Янв 26").as_deref(), Some("2026-01-07T22:00:00Z"));
    assert_eq!(at("8 МАЙ 26").as_deref(), Some("2026-05-07T21:00:00Z"));
    assert_eq!(at("8 Сент 25").as_deref(), Some("2025-09-07T21:00:00Z"));
    assert_eq!(at("29 Фев 24").as_deref(), Some("2024-02-28T22:00:00Z"));
    assert_eq!(at("1 Янв 69").as_deref(), Some("1968-12-31T22:00:00Z"));
    assert_eq!(at("1 Янв 68").as_deref(), Some("2067-12-31T22:00:00Z"));
    // «Сент.» и «Июня»: месяц без пробела после него заменяется частью, и
    // остаётся хвост.
    assert_eq!(at("8 Сент. 25"), None);
    assert_eq!(at("8 Июня 25"), None);
    assert_eq!(at("29 Фев 25"), None);
    assert_eq!(at("8 Мая 2026"), None);
    assert_eq!(at("08 Мая 2026"), None);
    assert_eq!(at("8 13 26"), None);
    assert_eq!(at(""), None);
}

#[test]
fn titles_by_category() {
    let t = |cat: &str, s: &str| parse_title(cat, s);
    let own = |a: &str, b: &str, y: i64| (a.to_string(), b.to_string(), y);
    assert_eq!(t("80", "А / Б / В (2020) x"), own("А", "В", 2020));
    assert_eq!(t("80", "А / В (2021)"), own("А", "В", 2021));
    assert_eq!(t("80", "А (2021)"), own("", "", 0));
    assert_eq!(t("79", "А (2019) x"), own("А", "", 2019));
    assert_eq!(t("6", "А / Б / В / Г [x] (2020)"), own("А", "Г", 2020));
    assert_eq!(t("6", "А / Б / Г [x]  (2020-"), own("А", "Г", 2020));
    assert_eq!(t("6", "А / Г [x] (2020)"), own("А", "Г", 2020));
    assert_eq!(t("5", "А [x] (2020-2021)"), own("А", "", 2020));
    assert_eq!(t("5", "А [x]  (2020)"), own("", "", 0));
    assert_eq!(t("55", "А / Б / В [x] (2020)"), own("А", "В", 2020));
    assert_eq!(t("57", "А / В [x] (2020)"), own("А", "В", 2020));
    assert_eq!(t("76", "А / Б / В (2020)"), own("А", "В", 2020));
    assert_eq!(t("55", "А / В (2020)"), own("А", "В", 2020));
    assert_eq!(t("57", "А [x] (2020)"), own("А", "", 2020));
    assert_eq!(t("76", "А (2020)"), own("А", "", 2020));
    // Скобка без пары: ветка «без скобок», и «[» остаётся в имени.
    assert_eq!(t("76", "А [x (2020)"), own("А [x", "", 2020));
    assert_eq!(t("1", "А (2020)"), own("", "", 0));
    assert_eq!(fallback_name("А | B (2020)"), "А");
    assert_eq!(fallback_name(" [x] А"), "");
    assert_eq!(fallback_name("А"), "А");
}

#[test]
fn counters_overflow_to_max_int() {
    let html = r#"x<tr class="table_fon"><td>8 Мая 26</td><td><a href="/torrent/1/x" class="url">А (2020)</a></td>
<td><img alt="S"> <font color="g">99999999999999999999</font></td></tr>"#;
    let rows = parse_page_html("http://h/", "79", html, GoTime::now(), &jerusalem());
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["sid"], i64::MAX);
    assert_eq!(rows[0]["url"], "http://h/torrent/1");
    assert_eq!(rows[0]["types"], serde_json::json!(["movie"]));
}
