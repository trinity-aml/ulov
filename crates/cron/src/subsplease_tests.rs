use super::*;
use serde_json::json;
use std::path::Path;

const HOST: &str = "https://subsplease.org";

fn fixture(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/subsplease")
        .join(name);
    std::fs::read_to_string(path).unwrap()
}

#[test]
fn parses_latest_fixture_and_keeps_only_1080() {
    let items = parse_latest_json(&fixture("latest.json"), HOST, &TimeZone::UTC).unwrap();
    assert_eq!(items.len(), 5);
    let mut urls = BTreeSet::new();
    for item in items {
        let title = item["title"].as_str().unwrap();
        assert!(title.starts_with("[SubsPlease] "), "{title}");
        assert!(title.contains("(1080p)"), "{title}");
        assert!(!item.contains_key("quality"), "{title}");
        assert_eq!(item["types"], json!(["anime"]));
        assert!(item["magnet"].as_str().unwrap().starts_with("magnet:?"));
        assert!(!item["sizeName"].as_str().unwrap().is_empty());
        assert!(item["url"].as_str().unwrap().contains("/shows/"));
        assert!(item["url"].as_str().unwrap().contains("ep="));
        assert!(!item["name"].as_str().unwrap().is_empty());
        assert_eq!(item["name"], item["originalname"]);
        assert!(urls.insert(item["url"].as_str().unwrap().to_string()));
    }
}

#[test]
fn parses_show_sections_in_go_order_and_substitutes_slug() {
    let slug = "2-43-seiin-koukou-danshi-volley-bu";
    let items = parse_show_json(&fixture("show_sid96.json"), HOST, slug, &TimeZone::UTC).unwrap();
    assert_eq!(items.len(), 4);
    assert!(items[0]["title"].as_str().unwrap().contains("[Batch]"));
    assert!(
        items[1..]
            .iter()
            .all(|item| !item["title"].as_str().unwrap().contains("[Batch]"))
    );
    assert!(
        items
            .iter()
            .all(|item| item["url"].as_str().unwrap().contains(slug))
    );
    assert_eq!(count_sections(&items), (1, 3));
}

#[test]
fn empty_show_section_array_does_not_hide_other_section() {
    let body = r#"{"batch":[],"episode":{"X - 1":{"show":"X","episode":"1","page":"x","downloads":[{"res":"1080","magnet":"magnet:?xt=urn:btih:AA&xl=1048576"}]}}}"#;
    assert_eq!(
        parse_show_json(body, HOST, "x", &TimeZone::UTC)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn raw_release_fields_match_encoding_json_case_and_null_rules() {
    let body = r#"{
        "bad":{"show":7,"episode":"1","page":"bad","downloads":[]},
        "good":{"Show":"X","EPISODE":"1","Page":"x","ignored":1e400,
            "Downloads":[null,{"RES":"1080","Magnet":"magnet:?xt=urn:btih:AA&xl=1048576"}]}
    }"#;
    let items = parse_latest_json(body, HOST, &TimeZone::UTC).unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["name"], "X");
    assert_eq!(items[0]["sizeName"], "1.00 Mb");

    let show = format!(r#"{{"batch":[],"episode":{{"one":{body}}}}}"#);
    // The nested value above is an object-of-releases rather than a release;
    // it is invalid in only that row and must not make the section an error.
    assert!(
        parse_show_json(&show, HOST, "x", &TimeZone::UTC)
            .unwrap()
            .is_empty()
    );

    for field in ["time", "image_url", "xdcc"] {
        let body = format!(
            r#"{{"bad":{{"show":"X","episode":"1","page":"x","{field}":7,"downloads":[{{"res":"1080","magnet":"magnet:?xl=1"}}]}}}}"#
        );
        assert!(
            parse_latest_json(&body, HOST, &TimeZone::UTC)
                .unwrap()
                .is_empty(),
            "{field}"
        );
    }

    let folded_and_null = r#"{
        "one":{"ſhow":"Long S","episode":"1","episode":null,"page":"long-s",
            "downloads":[{"reſ":"1080","res":null,"magnet":"magnet:?xl=1048576","magnet":null}]}
    }"#;
    let items = parse_latest_json(folded_and_null, HOST, &TimeZone::UTC).unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["name"], "Long S");
    assert_eq!(items[0]["sizeName"], "1.00 Mb");
}

#[test]
fn empty_and_malformed_roots_match_encoding_json() {
    for body in ["", "[]", "   ", "null", "{}"] {
        assert!(
            parse_latest_json(body, HOST, &TimeZone::UTC)
                .unwrap()
                .is_empty(),
            "{body:?}"
        );
    }
    // Only exactly TrimSpace(body)=="[]" has the Go special case. An array
    // with internal whitespace reaches json.Unmarshal(map) and is an error.
    assert!(parse_latest_json("[ ]", HOST, &TimeZone::UTC).is_err());
    assert!(parse_latest_json(r#"{"broken":"#, HOST, &TimeZone::UTC).is_err());
}

#[test]
fn limit_reached_is_not_an_empty_catalogue() {
    for body in [
        r#"{"limit_reached":true}"#,
        r#"{"x":"LIMIT_REACHED later"}"#,
    ] {
        let latest = parse_latest_json(body, HOST, &TimeZone::UTC).unwrap_err();
        assert!(latest.rate_limited);
        assert_eq!(latest.message, LIMIT_ERROR);
        let show = parse_show_json(body, HOST, "x", &TimeZone::UTC).unwrap_err();
        assert!(show.rate_limited);
    }
}

#[test]
fn first_matching_resolution_is_final() {
    let release = |downloads| Release {
        show: "X".into(),
        episode: "1".into(),
        page: "x".into(),
        release_date: String::new(),
        downloads,
    };
    assert!(
        build_torrent(
            release(vec![
                Download {
                    res: " 1080 ".into(),
                    magnet: "  ".into(),
                },
                Download {
                    res: "1080".into(),
                    magnet: "magnet:?xt=urn:btih:AA&xl=1".into(),
                },
            ]),
            HOST,
            "",
            &TimeZone::UTC,
        )
        .is_none()
    );
    assert!(
        build_torrent(
            release(vec![Download {
                res: "720".into(),
                magnet: "magnet:?xt=urn:btih:AA".into(),
            }]),
            HOST,
            "",
            &TimeZone::UTC,
        )
        .is_none()
    );
}

#[test]
fn required_release_fields_are_trimmed() {
    let valid = Download {
        res: "1080".into(),
        magnet: "magnet:?xt=urn:btih:AA&xl=1".into(),
    };
    for (show, episode, page) in [("", "1", "x"), ("X", " ", "x"), ("X", "1", "\t")] {
        assert!(
            build_torrent(
                Release {
                    show: show.into(),
                    episode: episode.into(),
                    page: page.into(),
                    release_date: String::new(),
                    downloads: vec![Download {
                        res: valid.res.clone(),
                        magnet: valid.magnet.clone(),
                    }],
                },
                HOST,
                "",
                &TimeZone::UTC,
            )
            .is_none()
        );
    }
}

#[test]
fn batch_detection_uses_go_ascii_classes() {
    for episode in ["01-12", "13-24", "1 ~ 12"] {
        assert!(is_batch_episode(episode), "{episode}");
    }
    for episode in ["12", "07", "", "1\u{a0}~\u{a0}12", "١ ~ ٢"] {
        assert!(!is_batch_episode(episode), "{episode}");
    }
}

#[test]
fn sid_parser_accepts_both_attribute_orders() {
    assert_eq!(extract_show_sid(&fixture("show_page_sid96.html")), "96");
    assert_eq!(
        extract_show_sid(r#"<TABLE sid='7' class=x ID='show-release-table'>"#),
        "7"
    );
    assert_eq!(
        extract_show_sid(r#"<table id="show-release-table" sid="٣">"#),
        ""
    );
    assert_eq!(extract_show_sid("<html>no table</html>"), "");
}

#[test]
fn show_index_preserves_first_case_variant() {
    let mut html = fixture("shows_index.html");
    html.push_str(
        r#"<a href='/shows/Foo'><a href="/shows/foo/"><a href="/shows/shows"><a href="/shows/nested/x">"#,
    );
    let slugs = parse_show_slugs_from_index_html(&html);
    assert_eq!(
        slugs.iter().filter(|s| gostr::equal_fold(s, "foo")).count(),
        1
    );
    assert!(slugs.iter().any(|s| s == "Foo"));
    assert!(!slugs.iter().any(|s| gostr::equal_fold(s, "shows")));
    assert!(!slugs.iter().any(|s| s.contains('/')));
}

#[test]
fn schedule_days_are_alphabetical_and_duplicates_fold_case() {
    let slugs = parse_schedule_page_slugs(&fixture("schedule.json"));
    assert_eq!(
        &slugs[..5],
        [
            "link-click-s3",
            "tensei-shitara-slime-datta-ken-s4",
            "kore-kaite-shine",
            "nige-jouzu-no-wakagimi-s2",
            "hell-mode-s2",
        ]
    );
    let custom =
        r#"{"schedule":{"B":[{"page":"Foo"}],"A":[{"page":"foo"},{"page":" Bar "},{"page":""}]}}"#;
    assert_eq!(parse_schedule_page_slugs(custom), ["foo", "Bar"]);

    let nulls = r#"{"Schedule":{"B":null,"A":[null,{"Page":" Foo "}]}}"#;
    assert_eq!(parse_schedule_page_slugs(nulls), ["Foo"]);

    let duplicate_null = r#"{"ſchedule":{"A":[{"page":"Foo","page":null},{"page":null}]}}"#;
    assert_eq!(parse_schedule_page_slugs(duplicate_null), ["Foo"]);
}

#[test]
fn merge_unique_keeps_priority_and_first_spelling() {
    let first = vec![" Foo ".into(), "bar".into()];
    let second = vec!["foo".into(), " BAZ ".into(), "".into()];
    assert_eq!(merge_unique(&first, &second), ["Foo", "bar", "BAZ"]);
}

#[test]
fn size_from_magnet_and_integer_overflow() {
    assert_eq!(
        magnet_size_bytes("magnet:?xt=urn:btih:AA&xl=394037490&dn=x"),
        394_037_490
    );
    assert_eq!(magnet_size_bytes("magnet:?xl=123abc"), 123);
    assert_eq!(magnet_size_bytes("magnet:?xt=urn:btih:AA"), 0);
    assert_eq!(magnet_size_bytes("magnet:?xl=0"), 0);
    // Отдельно от golden: Go dump через any потерял бы точность float64.
    assert_eq!(magnet_size_bytes("magnet:?xl=9223372036854775808"), 0);
    assert_eq!(
        magnet_size_bytes("magnet:?xl=9223372036854775807"),
        i64::MAX
    );
    assert_eq!(format_size(1 << 20), "1.00 Mb");
    assert_eq!(format_size(1 << 30), "1.00 GB");
    assert_eq!(format_size(1 << 40), "1.00 TB");
    assert_eq!(format_size(0), "");
    assert_eq!(format_size(-1), "");
}

#[test]
fn release_date_formats_are_strict_and_utc() {
    let formatted = |value| {
        parse_release_date(value, &TimeZone::UTC)
            .map(gotime::format_rfc3339_nano)
            .unwrap_or_default()
    };
    assert_eq!(
        formatted("Thu, 10 Sep 2026 17:32:07 +0000"),
        "2026-09-10T17:32:07Z"
    );
    assert_eq!(
        formatted("Thu, 10 Sep 2026 19:32:07 +0200"),
        "2026-09-10T17:32:07Z"
    );
    assert_eq!(
        formatted("Thu, 10 Sep 2026 17:32:07 UTC"),
        "2026-09-10T17:32:07Z"
    );
    assert_eq!(
        formatted("2026-09-10T17:32:07+02:00"),
        "2026-09-10T15:32:07Z"
    );
    assert_eq!(formatted("2026-09-10 17:32:07"), "2026-09-10T17:32:07Z");
    assert_eq!(formatted("2026-09-10 1:02:03"), "2026-09-10T01:02:03Z");
    assert_eq!(formatted("2026-09-10"), "2026-09-10T00:00:00Z");
    assert_eq!(formatted(" 2026-09-10 "), "2026-09-10T00:00:00Z");
    assert_eq!(
        formatted("Thu, 10 Sep 2026 17:32:07.1234567899 +0000"),
        "2026-09-10T17:32:07.123456789Z"
    );
    assert_eq!(
        formatted("2026-09-10 17:32:07,25"),
        "2026-09-10T17:32:07.25Z"
    );
    assert_eq!(
        formatted("Thu, 10 Sep 2026 17:32:07 GMT+3"),
        "2026-09-10T17:32:07Z"
    );
    assert_eq!(
        formatted("thu, 10 sep 2026 1:32:07 +0000"),
        "2026-09-10T01:32:07Z"
    );
    assert_eq!(
        formatted("Thu, 10 Sep 2026 17:32:07 +03"),
        "2026-09-10T17:32:07Z"
    );
    assert_eq!(
        formatted("Thu, 10 Sep 2026 17:32:07 WITA"),
        "2026-09-10T17:32:07Z"
    );
    assert_eq!(
        formatted("Thu, 10 Sep 2026 17:32:07 +2460"),
        "2026-09-09T16:32:07Z"
    );
    for bad in [
        "2026-02-30",
        "2026-9-10",
        "Thu, 10 September 2026 17:32:07 +0000",
        "Thu, 10 Sep 2026 17:32:07 +2500",
        "Thu, 10 Sep 2026 17:32:07 +0161",
        "Thu, 10 Sep 2026 17:32:07 ABCDE",
        "nonsense",
    ] {
        assert!(parse_release_date(bad, &TimeZone::UTC).is_none(), "{bad}");
    }
}

#[test]
fn named_rfc1123_zone_uses_go_local_lookup() {
    let jerusalem = TimeZone::get("Asia/Jerusalem").unwrap();
    assert_eq!(
        gotime::format_rfc3339_utc(
            parse_release_date("Thu, 10 Sep 2026 17:32:07 IDT", &jerusalem).unwrap()
        ),
        "2026-09-10T14:32:07Z"
    );
    assert_eq!(
        gotime::format_rfc3339_utc(
            parse_release_date("Thu, 10 Sep 2026 17:32:07 JMT", &jerusalem).unwrap()
        ),
        "2026-09-10T15:11:27Z"
    );

    // Go falls back to a known local abbreviation even when it is not in
    // effect on that date (EST while New York observes EDT).
    let new_york = TimeZone::get("America/New_York").unwrap();
    assert_eq!(
        gotime::format_rfc3339_utc(
            parse_release_date("Thu, 10 Jul 2026 17:32:07 EST", &new_york).unwrap()
        ),
        "2026-07-10T22:32:07Z"
    );
}

#[test]
fn url_uses_go_query_escape() {
    assert_eq!(
        build_url("https://host///", "/show/", " 1 + &/"),
        "https://host/shows/show/?ep=+1+%2B+%26%2F&res=1080"
    );
}

#[test]
fn computed_fields_are_left_to_filedb() {
    let release = Release {
        show: "Link Click S3".into(),
        episode: "08".into(),
        page: "link-click-s3".into(),
        release_date: "Thu, 25 Sep 2026 03:02:55 +0000".into(),
        downloads: vec![Download {
            res: "1080".into(),
            magnet: "magnet:?xt=urn:btih:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA&xl=1424579162"
                .into(),
        }],
    };
    let record = build_torrent(release, HOST, "", &TimeZone::UTC).unwrap();
    assert!(!record.contains_key("quality"));
    let merged = ulov_filedb::merge_torrent(None, &record, 0);
    assert!(merged.needs_full);
    let mut record = Arc::unwrap_or_clone(merged.torrent.unwrap());
    ulov_filedb::update_full_details(&mut record, None);
    assert_eq!(record["quality"], 1080);
    assert!(!record["videotype"].as_str().unwrap().is_empty());
    assert_eq!(record["seasons"], json!([3]));
    assert!(record.get("size").is_some());
}

#[test]
fn bucket_time_comes_from_the_merged_record() {
    let dir = tempfile::tempdir().unwrap();
    let db = ulov_filedb::Db::new(ulov_config::Config::defaults(), dir.path());
    let update = "2020-02-03T04:05:06Z";
    let row = json!({
        "trackerName": TRACKER,
        "types": ["anime"],
        "url": "https://subsplease.org/shows/x/?ep=1&res=1080",
        "title": "[SubsPlease] X - 1 (1080p)",
        "name": "X",
        "originalname": "X",
        "magnet": "magnet:?xt=urn:btih:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
        "updateTime": update,
    })
    .as_object()
    .unwrap()
    .clone();
    let plog = crate::ParserLog::new(TRACKER, &dir.path().join("log"), false);
    crate::save::save_torrents_at_record_time(&db, TRACKER, vec![row], 0, &plog).unwrap();
    assert_eq!(
        db.master_entries()["x:x"].update_time,
        gotime::parse_rfc3339_strict(update).unwrap()
    );
}

#[test]
fn defaults_and_caps_are_pinned() {
    assert_eq!(DEFAULT_PAGES, 2);
    assert_eq!(MAX_PAGES, 50);
    assert_eq!(DEFAULT_SHOW_LIMIT, 50);
    assert_eq!(MAX_SHOW_LIMIT, 200);
    assert_eq!(normalized_pages(0), 2);
    assert_eq!(normalized_pages(-1), 2);
    assert_eq!(normalized_pages(1), 1);
    assert_eq!(normalized_pages(51), 50);
    assert_eq!(normalized_show_limit(0), 50);
    assert_eq!(normalized_show_limit(-1), 50);
    assert_eq!(normalized_show_limit(1), 1);
    assert_eq!(normalized_show_limit(201), 200);
}

#[test]
fn checkpoint_nulls_and_negative_counts_match_encoding_json() {
    let state: Checkpoint = serde_json::from_str(
        r#"{"cursor":null,"updatedAt":null,"shows":{"x":{"sid":null,"title":null,"lastFetched":null,"batchCount":null,"episodeCount":-2}},"schedulePrioritySlugs":null}"#,
    )
    .unwrap();
    assert_eq!(state.cursor, 0);
    assert!(state.updated_at.is_empty());
    assert!(state.schedule_priority.is_empty());
    let entry = &state.shows["x"];
    assert!(entry.sid.is_empty());
    assert!(entry.title.is_empty());
    assert!(entry.last_fetched.is_empty());
    assert_eq!(entry.batch_count, 0);
    assert_eq!(entry.episode_count, -2);
}

#[test]
fn checkpoint_duplicate_and_folded_fields_match_encoding_json() {
    let state: Checkpoint = serde_json::from_str(
        r#"{
            "CURSOR":7,"cursor":null,
            "UPDATEDAT":"old","updatedAt":null,
            "ſhows":{"old":{"sid":"1"},"a":{"sid":"96"}},
            "SHOWS":{"a":{"title":"new"},"b":{"ſid":"7","SID":null},"nil":null},
            "schedulePrioritySlugs":["a"],
            "SCHEDULEPRIORITYSLUGS":[null,"b"]
        }"#,
    )
    .unwrap();
    assert_eq!(state.cursor, 7);
    assert_eq!(state.updated_at, "old");
    assert_eq!(state.schedule_priority, ["a", "b"]);
    assert_eq!(state.shows["old"].sid, "1");
    assert!(state.shows["a"].sid.is_empty());
    assert_eq!(state.shows["a"].title, "new");
    assert_eq!(state.shows["b"].sid, "7");
    assert_eq!(state.shows["nil"].sid, "");

    let cleared: Checkpoint = serde_json::from_str(
        r#"{"shows":{"x":{"sid":"1"}},"SHOWS":null,"schedulePrioritySlugs":[null,"b"]}"#,
    )
    .unwrap();
    assert!(cleared.shows.is_empty());
    assert_eq!(cleared.schedule_priority, ["", "b"]);

    assert!(serde_json::from_str::<Checkpoint>(r#"{"cursor":"1"}"#).is_err());
    assert_eq!(
        serde_json::from_str::<Checkpoint>("null").unwrap().cursor,
        0
    );
}

#[test]
fn checkpoint_json_matches_go_field_order_and_escaping() {
    let mut state = Checkpoint {
        cursor: 1,
        updated_at: "2026-09-25T12:34:56Z".into(),
        schedule_priority: vec!["a&b".into()],
        ..Checkpoint::default()
    };
    state.shows.insert(
        "a&b".into(),
        ShowEntry {
            sid: "96".into(),
            title: "A < B".into(),
            ..ShowEntry::default()
        },
    );
    let raw = encode_checkpoint(&state).unwrap();
    assert!(raw.starts_with("{\n  \"cursor\": 1,\n  \"updatedAt\":"));
    assert!(raw.contains("a\\u0026b"));
    assert!(raw.contains("A \\u003c B"));
    assert!(!raw.contains('&') && !raw.contains('<'));
    assert!(!raw.ends_with('\n'));
}

const DOWNLOADS: &str =
    r#""downloads":[{"res":"1080","magnet":"magnet:?xt=urn:btih:AA&xl=1048576"}]"#;

/// Раздел `batch` — всегда пакет, даже с одной серией; в `episode` та же
/// серия — нет. Как `strings.EqualFold(section, "batch")` в Go.
#[test]
fn batch_section_marks_a_single_episode_as_batch() {
    for (section, batch) in [("batch", true), ("episode", false)] {
        let body = format!(
            r#"{{"{section}":{{"X - 05":{{"show":"X","episode":"05","page":"x",{DOWNLOADS}}}}}}}"#
        );
        let items = parse_show_json(&body, HOST, "x", &TimeZone::UTC).unwrap();
        let title = items[0]["title"].as_str().unwrap();
        assert_eq!(title.ends_with(" [Batch]"), batch, "{section}: {title}");
    }
}

/// `page` из одних пробелов — пустой (`strings.TrimSpace`), и подставляется
/// шоу, о котором спрашивали.
#[test]
fn blank_page_takes_the_requested_slug() {
    let body =
        format!(r#"{{"episode":{{"k":{{"show":"X","episode":"1","page":"  ",{DOWNLOADS}}}}}}}"#);
    let items = parse_show_json(&body, HOST, "asked-for", &TimeZone::UTC).unwrap();
    assert_eq!(items.len(), 1);
    assert!(
        items[0]["url"]
            .as_str()
            .unwrap()
            .contains("/shows/asked-for/?ep=1"),
        "{}",
        items[0]["url"]
    );
}

/// Пакеты в файле курсора считаются по метке `[Batch]`, а не по слову в
/// имени шоу.
#[test]
fn batch_count_needs_the_bracketed_mark() {
    let body = format!(
        r#"{{"episode":{{"k":{{"show":"Batch Hero","episode":"1","page":"x",{DOWNLOADS}}}}}}}"#
    );
    let items = parse_show_json(&body, HOST, "x", &TimeZone::UTC).unwrap();
    assert_eq!(count_sections(&items), (0, 1));
}
