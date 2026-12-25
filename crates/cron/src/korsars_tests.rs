use super::*;

fn msk() -> TimeZone {
    TimeZone::get("Europe/Moscow").unwrap()
}

#[test]
fn titles() {
    let own = |n: &str, o: &str, y: i64| (n.to_string(), o.to_string(), y);
    assert_eq!(
        parse_title("Имя / Alt / Orig [S01-02] (2020-2021) WEB"),
        own("Имя", "Orig", 2020)
    );
    assert_eq!(
        parse_title("Имя / Orig [S01] (2020)"),
        own("Имя", "Orig", 2020)
    );
    assert_eq!(parse_title("Имя [S1] (2020)"), own("Имя", "", 2020));
    assert_eq!(
        parse_title("Имя / Alt / Orig (1999) BDRip"),
        own("Имя", "Orig", 1999)
    );
    assert_eq!(parse_title("Имя / Orig (2001)"), own("Имя", "Orig", 2001));
    assert_eq!(parse_title("Имя (2002)"), own("Имя", "", 2002));
    // Сериал без пробела перед [S — мимо всех шаблонов сериала; фильм — нет «(».
    assert_eq!(parse_title("Имя [Сборник]"), own("", "", 0));
    // У фильма «[» в имени допустим.
    assert_eq!(parse_title("Имя [x] (2003)"), own("Имя [x]", "", 2003));
    assert_eq!(first_token_title("Имя | x (2003)"), "Имя");
    assert_eq!(first_token_title("[x] Имя"), "");
}

#[test]
fn list_dates_in_moscow() {
    let f = |s: &str| parse_list_date(s, &msk()).map(gotime::format_rfc3339_nano);
    assert_eq!(
        f("2026-12-20 10:31").as_deref(),
        Some("2026-12-20T07:31:00Z")
    );
    assert_eq!(f("2026-02-30 10:31"), None);
    assert_eq!(f("2026-12-20 24:00"), None);
    assert_eq!(f("2026-13-01 00:00"), None);
    assert_eq!(f("2026-12-20 10:60"), None);
    assert_eq!(f("2026-12-2010:31"), None);
}

#[test]
fn task_dates() {
    let zone = msk();
    let today = jiff::Timestamp::now()
        .to_zoned_datetime(zone.clone())
        .date();
    let task = |s: String| Task {
        update_time: s,
        ..Task::new(0)
    };
    let d = today.strftime("%Y-%m-%d").to_string();
    assert!(updated_today(&task(format!("{d}T00:00:00+03:00")), &zone));
    assert!(updated_today(&task(format!("{d}T23:59:59-11:00")), &zone));
    assert!(updated_today(&task(format!("{d}T10:00:00")), &zone));
    assert!(updated_today(&task(format!("{d} 10:00:00.5")), &zone));
    assert!(updated_today(&task(d.clone()), &zone));
    assert!(!updated_today(&task(format!(" {d}")), &zone));
    assert!(!updated_today(&task(format!("{d}T24:00:00")), &zone));
    assert!(!updated_today(&task(NEVER.into()), &zone));
    assert!(!updated_today(&task("0001-01-01T00:00:00Z".into()), &zone));
    assert!(!updated_today(&task(String::new()), &zone));
}

#[test]
fn counters_overflow_to_max_int() {
    let row = r#"<a id="tt-1" class="t"><b>Имя (2020)</b></a><p>2026-12-20 10:31</p>
<a href="./dl.php?id=1">1 GB</a><a href="magnet:?xt=urn:btih:1">m</a>
<span class="seedmed"><b>99999999999999999999</b></span>"#;
    let rows = parse_page_html(
        "http://h",
        "282",
        &format!("x id=\"tt-{}", &row[10..]),
        &msk(),
        jiff::civil::date(2026, 12, 21),
    );
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].torrent["sid"], i64::MAX);
    assert!(rows[0].torrent.get("pir").is_none());
}

#[test]
fn pager_skips_overflow() {
    let body = concat!(
        r#"<a href="viewforum.php?f=282&amp;start=100">3</a>"#,
        r#"<a href="viewforum.php?f=282&start=149">3</a>"#,
        r#"<a href="viewforum.php?f=282&amp;start=99999999999999999999">x</a>"#,
        r#"<a href="viewforum.php?f=282&amp;amp;start=5000">x</a>"#,
    );
    assert_eq!(max_page(body), 2);
    assert_eq!(max_page("нет пейджера"), 0);
}

#[test]
fn guest_page() {
    assert!(is_login_form(r#"<input name="login_username">"#));
    assert!(!is_login_form(
        r#"<input name="login_username"><a id="tt-1">"#
    ));
    assert!(!is_login_form("<html></html>"));
}

struct NoFlare;

impl ulov_fetch::FlareBackend for NoFlare {
    fn request(
        &self,
        _req: ulov_fetch::flare::V1Request,
        _timeout: Duration,
    ) -> ulov_fetch::flare::BoxFuture<'_, ulov_fetch::flare::V1Response> {
        panic!("korsars must not need the browser");
    }

    fn recycle<'a>(&'a self, _reason: &'a str) -> ulov_fetch::flare::BoxFuture<'a, bool> {
        Box::pin(async { false })
    }

    fn close(&self) -> ulov_fetch::flare::BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

fn parser_in(dir: &std::path::Path) -> Parser {
    let mut cfg = ulov_config::Config::defaults();
    cfg.trackers.korsars.host = "http://127.0.0.1:1".into();
    let db = Arc::new(ulov_filedb::Db::new(cfg.clone(), dir));
    let fetcher = ulov_fetch::Fetcher::new(cfg.clone(), dir, Arc::new(NoFlare));
    Parser::new(Arc::new(Ctx::new(cfg, db, fetcher, dir)))
}

/// Сессия живёт сутки: сохранённая старше не загружается, а загруженная
/// перестаёт годиться, когда ей исполняются сутки.
#[tokio::test]
async fn session_lives_a_day() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("cookie")).unwrap();
    let write = |age: u64| {
        let at = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            - age;
        std::fs::write(
            dir.path().join("cookie/127.0.0.1.json"),
            format!(r#"{{"domain":"127.0.0.1","auth_cookie":"bb_data=1","auth_saved_at":{at}}}"#),
        )
        .unwrap();
    };
    write(25 * 3600);
    assert!(parser_in(dir.path()).lock_session().is_none());
    write(23 * 3600);
    let p = parser_in(dir.path());
    assert_eq!(p.session_cookie().as_deref(), Some("bb_data=1"));
    *p.lock_session() = Some((
        "bb_data=1".into(),
        SystemTime::now() - Duration::from_secs(24 * 3600 + 1),
    ));
    assert_eq!(p.session_cookie(), None);
}

/// Строка в разметке живого сайта (2026-12-21): `<wbr>` в названии, дата
/// «Сегодня» или «Вчера». Go обе теряет, здесь они читаются.
#[test]
fn wbr_titles_and_relative_dates() {
    let row = |id: u32, title: &str, date: &str| {
        format!(
            r#"<a href="./viewtopic.php?t={id}&amp;view=newest#newest"><img src="./i.gif" /></a>					<a id="tt-{id}" href="./viewtopic.php?t={id}" class="torTopic tt-text"><b>{title}</b></a>
	</div>
	<td class="tCenter nowrap">
			<div><span class="seedmed" title="Seeders"><b>13</b></span><span class="med"> | </span><span class="leechmed" title="Leechers"><b>4</b></span></div>
			<div class="small"><a href="./dl.php?id={id}" class="small" style="text-decoration: none">5.06&nbsp;GB</a> <a href="magnet:?xt=urn:btih:{id:040}">m</a></div>
	<td class="tCenter small nowrap">
		<p>{date}</p>
</tr>
<tr id="tr-{id}">"#
        )
    };
    let body = [
        row(
            1,
            "Плетёный муж / Wicker (2026) WEB-DLRip-AV<wbr>C | D | CPI Films",
            "Сегодня, в 04:02",
        ),
        row(
            2,
            "Фильм / Film (2008) WEB-DLRip-AV<wbr>C от Ex<wbr>KinoRay",
            "Вчера, в 20:01",
        ),
        row(3, "Полный / Full (2020)", "2026-12-19 16:02"),
        row(4, "Вчера первого / First (2020)", "Вчера, в 0:02"),
        row(5, "Полночь / Midnight (2020)", "Сегодня, в 24:00"),
        row(6, "Завтра / Tomorrow (2020)", "Завтра, в 10:00"),
        // Закрывающий тег в названии обрывает его, как в Go.
        row(7, "Курсив / <i>Italic</i> (2020)", "Сегодня, в 10:00"),
        // «Сегодня» в названии — не дата: она только в `<p>`.
        row(8, "Сегодня, в 12:00 / Today (2020)", ""),
    ]
    .concat();
    let got = |today| {
        parse_page_html(
            "https://korsars.pro",
            "31",
            &format!("<html>{body}"),
            &msk(),
            today,
        )
        .iter()
        .map(|r| &r.torrent)
        .map(|r| {
            (
                as_string(r.get("title")).into_owned(),
                as_string(r.get("createTime")).into_owned(),
            )
        })
        .collect::<Vec<_>>()
    };
    let own = |t: &str, c: &str| (t.to_string(), c.to_string());
    assert_eq!(
        got(jiff::civil::date(2026, 12, 21)),
        [
            own(
                "Плетёный муж / Wicker (2026) WEB-DLRip-AVC | D | CPI Films",
                "2026-12-21T01:02:00Z"
            ),
            own(
                "Фильм / Film (2008) WEB-DLRip-AVC от ExKinoRay",
                "2026-12-20T17:01:00Z"
            ),
            own("Полный / Full (2020)", "2026-12-19T13:02:00Z"),
            own("Вчера первого / First (2020)", "2026-12-19T21:02:00Z"),
        ]
    );
    // Размер из одних пробелов — строки нет.
    let blank = body.replace("5.06&nbsp;GB", "&amp;nbsp;");
    let day = jiff::civil::date(2026, 12, 21);
    assert!(parse_page_html("https://korsars.pro", "31", &blank, &msk(), day).is_empty());
    // «Вчера» первого числа — последний день прошлого месяца.
    assert_eq!(
        got(jiff::civil::date(2027, 1, 1))[3].1,
        "2026-12-30T21:02:00Z"
    );
    let r = &parse_page_html(
        "https://korsars.pro",
        "31",
        &format!("<html>{body}"),
        &msk(),
        jiff::civil::date(2026, 12, 21),
    )[0]
    .torrent;
    assert_eq!(as_string(r.get("name")), "Плетёный муж");
    assert_eq!(as_string(r.get("originalname")), "Wicker");
    assert_eq!(r["sid"], 13);
    assert_eq!(r["pir"], 4);
    assert_eq!(as_string(r.get("sizeName")), "5.06\u{a0}GB");
    assert_eq!(
        as_string(r.get("url")),
        "https://korsars.pro/viewtopic.php?t=1"
    );
}
