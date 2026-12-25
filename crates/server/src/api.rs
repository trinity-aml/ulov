//! Jackett JSON (`/api/v2.0/indexers/<x>/results`), `/api/v1.0/*`,
//! `/lastupdatedb`, `/jsondb/save` — из `server/server.go` и `server/admin.go`
//! jacred-go.

use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::atomic::Ordering;

use regex::Regex;
use serde_json::{Map, Value, json};
use ulov_filedb::gotime;
use ulov_filedb::seasonfilter;
use ulov_filedb::{JackettResult, SearchParams, Torrent, TorrentsParams};

use crate::fields::{
    categories, empty_to_nil, enrich_with_tracks, normalize_detail_url, nullable_field, parse_size,
    raw, s_int, s_str,
};
use crate::idsearch::IdQuery;
use crate::searchquery::search_fallbacks;
use crate::{
    Request, Response, Server, atoi, cache, first_category_value, first_query, parse_bool,
    parse_optional_int, torznab,
};

/// Путь Jackett JSON; сегмент — фильтр по трекеру.
static JACKETT_PATH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^/api/v2\.0/indexers/([^/]+)/results$").unwrap());

/// Значения сегмента, означающие «все трекеры».
pub fn is_aggregate_indexer(name: &str) -> bool {
    matches!(
        ulov_filedb::gostr::to_lower(name).as_str(),
        "" | "all" | "ulov" | "jacred" | "status"
    )
}

/// Есть ли у раздачи трекер `want`: после слияния дублей имя трекера может быть
/// списком через запятую (`kinozal, rutracker`), поэтому сравниваются его части.
pub fn from_tracker(it: &Torrent, want: &str) -> bool {
    s_str(it.get("trackerName"))
        .split(',')
        .any(|n| ulov_filedb::gostr::equal_fold(n.trim(), want))
}

/// `filterByTracker`.
pub fn filter_by_tracker(items: Vec<Torrent>, indexer: &str) -> Vec<Torrent> {
    let want = indexer.trim();
    if want.is_empty() {
        return items;
    }
    items
        .into_iter()
        .filter(|it| from_tracker(it, want))
        .collect()
}

/// Фильтр готовой выдачи по сезону и серии — отличие от Go, как в C#
/// (`ApplyPostFilters`): Go объявляет `season` и `ep` в caps, но не смотрит на
/// них. `season` отбирает строго, вместе с `ep` (или `episode`); от 1900 это год
/// ежедневной передачи, и выдача остаётся как есть. Без `season` сезон в конце
/// текста `query` (`q=Название S02`) убирает только раздачи, принятые за первый
/// сезон по одним сериям. Поиск и запасные запросы об этом не знают, поэтому
/// фильтр — после них, но до `total` и окна `offset`/`limit`.
pub fn filter_by_season(items: &mut Vec<Torrent>, q: &ulov_filedb::gourl::Values, query: &str) {
    let positive = |key: &str| Some(atoi(&q.get(key))).filter(|n| *n > 0);
    if let Some(season) = positive("season") {
        let episode = positive("ep").or_else(|| positive("episode"));
        seasonfilter::filter(items, season, episode);
    } else if let Some(season) = seasonfilter::season_from_text(query) {
        seasonfilter::drop_first_season_guess(items, season);
    }
}

/// Jackett-поиск и, если он пуст, запасные запросы (`searchFallbacks`).
pub fn search_with_fallbacks(s: &Server, params: SearchParams) -> JackettResult {
    let res = s.db.jackett_search(&params);
    // У поиска по идентификатору названия уже точные, упрощать нечего.
    if !res.results.is_empty() || params.by_id.is_some() {
        return res;
    }
    for fb in search_fallbacks(&params.query) {
        let mut retry = params.clone();
        retry.query = fb.query;
        if retry.year == 0 {
            retry.year = fb.year;
        }
        let r = s.db.jackett_search(&retry);
        if !r.results.is_empty() {
            return r;
        }
    }
    res
}

/// Параметры Jackett-поиска из запроса; `is_serial` задаёт вызывающий.
pub fn search_params(
    req: &Request,
    q: &ulov_filedb::gourl::Values,
    query: String,
    is_serial: i64,
) -> SearchParams {
    SearchParams {
        api_key: first_query(q, &["apikey", "apiKey"]),
        query,
        title: q.get("title"),
        title_original: q.get("title_original"),
        year: atoi(&q.get("year")),
        is_serial,
        category_raw: first_category_value(q),
        user_agent: req.header("User-Agent"),
        by_id: req.id.titles(),
    }
}

pub fn jackett(s: &Server, req: &Request) -> Response {
    // Torznab XML живёт на сегмент глубже, в том же префиксе.
    if torznab::is_torznab_path(&req.path) {
        return torznab::handle(s, req);
    }
    let Some(m) = JACKETT_PATH.captures(&req.path) else {
        return Response::not_found();
    };
    if matches!(req.id, IdQuery::Unknown) {
        return Response::json(200, &json!({"Results": [], "jacred": true}));
    }
    let indexer = m[1].to_string();
    let key = cache::key_for(
        "jackett",
        &format!(
            "{}|{}",
            ulov_filedb::gostr::to_lower(&indexer),
            req.raw_query
        ),
    );
    if let Some(cached) = s.cache.get(&key) {
        return Response::json_bytes(200, cached).with_header("X-Cache", "HIT");
    }
    let q = req.query();
    let query = first_query(&q, &["query", "Query", "q"]);
    let is_serial = parse_optional_int(&q, "is_serial", -1);
    let params = search_params(req, &q, query.clone(), is_serial);
    let mut res = search_with_fallbacks(s, params);
    filter_by_season(&mut res.results, &q, &query);
    let items = if is_aggregate_indexer(&indexer) {
        res.results
    } else {
        filter_by_tracker(res.results, &indexer)
    };
    let body = json!({"Results": build_results(s, items, res.rqnum), "jacred": true});
    let data = crate::gojson::canonical(&body).into_bytes();
    s.cache.set(key, data.clone());
    Response::json_bytes(200, data)
}

/// `buildResults`: строки ответа Jackett.
fn build_results(s: &Server, items: Vec<Torrent>, rqnum: bool) -> Vec<Value> {
    items
        .into_iter()
        .map(|mut t| {
            enrich_with_tracks(&mut t, &s.tracks);
            let (category, desc) = categories(&t);
            let mut r = Map::new();
            r.insert("Tracker".into(), raw(&t, "trackerName"));
            r.insert("Details".into(), normalize_detail_url(t.get("url")));
            r.insert("Title".into(), raw(&t, "title"));
            r.insert("Size".into(), json!(parse_size(&t)));
            r.insert("PublishDate".into(), raw(&t, "createTime"));
            r.insert("Category".into(), json!(category));
            r.insert("CategoryDesc".into(), json!(desc));
            r.insert("Seeders".into(), json!(s_int(t.get("sid"))));
            r.insert("Peers".into(), json!(s_int(t.get("pir"))));
            r.insert("MagnetUri".into(), raw(&t, "magnet"));
            r.insert(
                "languages".into(),
                nullable_field(rqnum, t.get("languages")),
            );
            r.insert("ffprobe".into(), nullable_field(rqnum, t.get("ffprobe")));
            r.insert("info".into(), if rqnum { Value::Null } else { info(&t) });
            Value::Object(r)
        })
        .collect()
}

/// Поле `info` строки Jackett и Prowlarr.
pub fn info(t: &Torrent) -> Value {
    json!({
        "name": raw(t, "name"),
        "originalname": raw(t, "originalname"),
        "sizeName": raw(t, "sizeName"),
        "relased": s_int(t.get("relased")),
        "videotype": s_str(t.get("videotype")),
        "quality": s_int(t.get("quality")),
        "voices": empty_to_nil(t.get("voices")),
        "seasons": empty_to_nil(t.get("seasons")),
        "types": raw(t, "types"),
    })
}

/// `/api/v1.0/torrents`.
pub async fn torrents(s: &Arc<Server>, req: Request) -> Response {
    let key = cache::key_for("torrents", &req.raw_query);
    if let Some(cached) = s.cache.get(&key) {
        return Response::json_bytes(200, cached).with_header("X-Cache", "HIT");
    }
    let q = req.query();
    let mut search = first_query(&q, &["search", "q"]);
    let mut altname = first_query(&q, &["altname", "altName"]);
    let mut unknown_id = false;
    if let Some((resolved, alt)) = s.kp.resolve(&search).await {
        unknown_id = resolved.is_empty();
        search = resolved;
        if !alt.is_empty() {
            altname = alt;
        }
    }
    let params = TorrentsParams {
        search,
        alt_name: altname,
        exact: parse_bool(&first_query(&q, &["exact"])),
        kind: first_query(&q, &["type"]),
        sort: first_query(&q, &["sort"]),
        tracker: first_query(&q, &["tracker", "trackerName"]),
        voice: first_query(&q, &["voice", "voices"]),
        video_type: first_query(&q, &["videotype", "videoType"]),
        relased: atoi(&first_query(&q, &["relased", "released"])),
        quality: atoi(&first_query(&q, &["quality"])),
        season: atoi(&first_query(&q, &["season"])),
    };
    let s2 = s.clone();
    let out = tokio::task::spawn_blocking(move || {
        let mut items = s2.db.torrents_search(&params);
        if items.is_empty() {
            // Сезон и год из запроса идут в фильтры; явные season=/relased= главнее.
            for fb in search_fallbacks(&params.search) {
                let mut retry = params.clone();
                retry.search = fb.query;
                if retry.season == 0 {
                    retry.season = fb.season;
                }
                if retry.relased == 0 {
                    retry.relased = fb.year;
                }
                let r = s2.db.torrents_search(&retry);
                if !r.is_empty() {
                    items = r;
                    break;
                }
            }
        }
        let rows: Vec<Value> = items
            .iter()
            .map(|i| {
                json!({
                    "tracker": raw(i, "trackerName"),
                    "url": normalize_detail_url(i.get("url")),
                    "title": raw(i, "title"),
                    "size": raw(i, "size"),
                    "sizeName": raw(i, "sizeName"),
                    "createTime": raw(i, "createTime"),
                    "updateTime": raw(i, "updateTime"),
                    "sid": raw(i, "sid"),
                    "pir": raw(i, "pir"),
                    "magnet": raw(i, "magnet"),
                    "name": raw(i, "name"),
                    "originalname": raw(i, "originalname"),
                    "relased": raw(i, "relased"),
                    "videotype": raw(i, "videotype"),
                    "quality": raw(i, "quality"),
                    "voices": raw(i, "voices"),
                    "seasons": raw(i, "seasons"),
                    "types": raw(i, "types"),
                })
            })
            .collect();
        crate::gojson::canonical(&Value::Array(rows)).into_bytes()
    })
    .await;
    match out {
        Ok(data) => {
            // Сервис не ответил: пустая выдача не должна держаться пять минут,
            // как у Go.
            if !unknown_id {
                s.cache.set(key, data.clone());
            }
            Response::json_bytes(200, data)
        }
        Err(e) => {
            tracing::error!("panic in /api/v1.0/torrents: {e}");
            Response::error(500, r#"{"error":"internal server error"}"#)
        }
    }
}

/// `/api/v1.0/qualitys`.
pub fn qualitys(s: &Server, req: &Request) -> Response {
    let q = req.query();
    let page = parse_optional_int(&q, "page", 1);
    let take = parse_optional_int(&q, "take", 1000);
    let items = s.db.qualitys(
        &first_query(&q, &["name"]),
        &first_query(&q, &["originalname", "originalName"]),
        &first_query(&q, &["type"]),
        page,
        take,
    );
    let mut out = Map::new();
    for (key, years) in items {
        let mut inner = Map::new();
        for (year, row) in years {
            inner.insert(
                year,
                json!({
                    "qualitys": row.qualitys.into_iter().collect::<Vec<_>>(),
                    "types": row.types.into_iter().collect::<Vec<_>>(),
                    "languages": row.languages.into_iter().collect::<Vec<_>>(),
                    "createTime": gotime::format_rfc3339_nano_at(row.create_time.0, row.create_time.1),
                    "updateTime": gotime::format_rfc3339_nano_at(row.update_time.0, row.update_time.1),
                }),
            );
        }
        out.insert(key, Value::Object(inner));
    }
    Response::json(200, &Value::Object(out))
}

/// `/api/v1.0/conf`: подходит ли ключ.
pub fn conf(s: &Server, req: &Request) -> Response {
    let q = req.query();
    let mut key = q.get("apikey");
    if key.is_empty() {
        key = q.get("apiKey");
    }
    let cfg = s.config();
    let valid =
        cfg.api_key.is_empty() || (!key.is_empty() && crate::constant_time_eq(&key, &cfg.api_key));
    Response::json(200, &json!({"apikey": valid}))
}

pub fn last_update_db(s: &Server) -> Response {
    Response::json(200, &json!({"lastupdatedb": s.db.last_update_db()}))
}

/// `/jsondb/save`: записать индекс сейчас. Пока идёт запись — `work`; при
/// синхронизации с другим сервером (`syncapi`) — не пишем.
pub fn jsondb_save(s: &Server) -> Response {
    if s.jsondb_save_work.load(Ordering::SeqCst) {
        return Response::plain(200, "work");
    }
    if !s.config().sync_api.trim().is_empty() {
        return Response::plain(200, "syncapi");
    }
    s.jsondb_save_work.store(true, Ordering::SeqCst);
    let r = s.db.save_changes_to_file_now();
    s.jsondb_save_work.store(false, Ordering::SeqCst);
    match r {
        Ok(()) => Response::plain(200, "ok"),
        Err(e) => {
            tracing::error!("/jsondb/save: {e}");
            Response::plain(500, "error")
        }
    }
}
