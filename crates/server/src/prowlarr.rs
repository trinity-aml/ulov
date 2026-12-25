//! REST-API Prowlarr (`/api/v1/indexer`, `/api/v1/search`) — `server/prowlarr.go`
//! из jacred-go. Один сводный индексатор с id 1: фильтр по трекеру — в пути
//! Torznab, а 25 индексаторов умножили бы каждый поиск клиента на 25.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value, json};
use ulov_filedb::gotime::{self, GoTime};
use ulov_filedb::{Torrent, gostr::to_lower};

use crate::api::{filter_by_season, info, search_params, search_with_fallbacks};
use crate::fields::{
    categories, enrich_with_tracks, normalize_detail_url, nullable_field, parse_size, s_int, s_str,
};
use crate::torznab::{display_title, guid, indexer_from_path, info_hash_from_magnet, published};
use crate::{Request, Response, Server, cache, first_category_value, first_query};

const INDEXER_ID: i64 = 1;
const INDEXER_NAME: &str = "Ulov (all trackers)";
const INDEXER_DESC: &str = "Aggregated Ulov search across all configured trackers";

static INDEXER_ID_PATH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^/api/v1/indexer/([0-9]+)/?$").unwrap());

fn category_name(id: i64) -> Option<&'static str> {
    Some(match id {
        2000 => "Movies",
        2010 => "Movies/Foreign",
        5000 => "TV",
        5020 => "TV/Foreign",
        5070 => "TV/Anime",
        5080 => "TV/Documentary",
        _ => return None,
    })
}

fn summary() -> Map<String, Value> {
    let Value::Object(m) = json!({
        "id": INDEXER_ID,
        "name": INDEXER_NAME,
        "description": INDEXER_DESC,
        "implementation": "Torznab",
        "implementationName": "Torznab",
        "enable": true,
        "protocol": "torrent",
    }) else {
        unreachable!()
    };
    m
}

/// `/api/v1/indexer` и `/api/v1/indexer/<id>`; `.../<id>/newznab` — Torznab.
pub fn indexer(s: &Server, req: &Request) -> Response {
    if indexer_from_path(&req.path).is_some() {
        return crate::torznab::handle(s, req);
    }
    if !s.config().torznab.enable {
        return Response::not_found();
    }
    if req.method.as_str() != "GET" {
        return Response::json_line(405, &json!({"error": "GET only"})).with_header("Allow", "GET");
    }
    if req.path.trim_end_matches('/') == "/api/v1/indexer" {
        return Response::json(200, &json!([summary()]));
    }
    let Some(m) = INDEXER_ID_PATH.captures(&req.path) else {
        return Response::not_found();
    };
    // Другой id — 404, а не тот же индексатор: иначе клиент заведёт «второй»
    // с теми же строками.
    if m[1].parse::<i64>().ok() != Some(INDEXER_ID) {
        return Response::not_found();
    }
    let mut detail = summary();
    detail.insert("fields".into(), json!([]));
    Response::json(200, &Value::Object(detail))
}

/// `/api/v1/search`.
pub fn search(s: &Server, req: &Request) -> Response {
    let cfg = s.config();
    if !cfg.torznab.enable {
        return Response::not_found();
    }
    if req.method.as_str() != "GET" {
        return Response::json_line(405, &json!({"error": "GET only"})).with_header("Allow", "GET");
    }
    let q = req.query();
    let ids = q.all("indexerIds");
    if !ids.is_empty() {
        let wanted = ids.iter().any(|raw| {
            String::from_utf8_lossy(raw)
                .split(',')
                .any(|part| matches!(part.trim(), "1" | "-2" | ""))
        });
        if !wanted {
            return Response::json(200, &json!([]));
        }
    }
    let query = first_query(&q, &["query", "Query", "q"]);
    let titles = [q.get("title"), q.get("title_original")];
    if req.id.nothing_to_search([&query, &titles[0], &titles[1]]) {
        return Response::json(200, &json!([]));
    }
    let key = cache::key_for("prowlarr", &req.raw_query);
    if let Some(cached) = s.cache.get(&key) {
        return Response::json_bytes(200, cached).with_header("X-Cache", "HIT");
    }
    let params = search_params(req, &q, query.clone(), is_serial(&q));
    let mut res = search_with_fallbacks(s, params);
    filter_by_season(&mut res.results, &q, &query);
    let out: Vec<Value> = res
        .results
        .into_iter()
        .map(|t| release(s, t, res.rqnum, cfg.torznab.enrich_titles))
        .collect();
    let data = crate::gojson::canonical(&Value::Array(out)).into_bytes();
    s.cache.set(key, data.clone());
    Response::json_bytes(200, data)
}

/// `prowlarrIsSerial`: режим поиска из `type` или категорий.
fn is_serial(q: &ulov_filedb::gourl::Values) -> i64 {
    let t = q
        .first("type")
        .map(|v| to_lower(String::from_utf8_lossy(v).trim()))
        .unwrap_or_default();
    match t.as_str() {
        "movie" | "moviesearch" => return 1,
        "tv" | "tvsearch" => return 2,
        _ => {}
    }
    let cats = first_category_value(q);
    if ["5000", "5070", "5080"].iter().any(|c| cats.contains(c)) {
        2
    } else if ["2000", "2010"].iter().any(|c| cats.contains(c)) {
        1
    } else {
        -1
    }
}

fn release(s: &Server, mut t: Torrent, rqnum: bool, enrich: bool) -> Value {
    enrich_with_tracks(&mut t, &s.tracks);
    let (_, display) = display_title(&t, enrich);
    let magnet = s_str(t.get("magnet")).to_string();
    let details = normalize_detail_url(t.get("url"));
    let details = details.as_str().unwrap_or("").to_string();
    let info_hash = info_hash_from_magnet(&magnet);
    let guid = guid(&info_hash, &display);
    let published = published(&t);
    let age_nanos = (GoTime::now().unix_nanos() - published.unix_nanos()).max(0);
    let age_hours = age_nanos as f64 / 3.6e12;
    let age_minutes = age_nanos as f64 / 6e10;
    let magnet_url = if to_lower(&magnet).starts_with("magnet:") {
        Value::String(magnet.clone())
    } else {
        Value::Null
    };
    let info_url = if to_lower(&details).starts_with("http") {
        Value::String(details.clone())
    } else {
        Value::Null
    };
    let download = if magnet.is_empty() { details } else { magnet };
    let indexer = match s_str(t.get("trackerName")) {
        "" => INDEXER_NAME,
        x => x,
    };
    json!({
        "guid": guid,
        "age": (age_hours / 24.0) as i64,
        "ageHours": age_hours,
        "ageMinutes": age_minutes,
        "size": ulov_filedb::go_float_to_int(parse_size(&t)),
        "indexerId": INDEXER_ID,
        "indexer": indexer,
        "title": display,
        "sortTitle": display,
        "publishDate": gotime::format_rfc3339_utc(published),
        "downloadUrl": download,
        "magnetUrl": magnet_url,
        "infoUrl": info_url,
        "commentUrl": info_url,
        "categories": release_categories(&t),
        "protocol": "torrent",
        "infoHash": info_hash,
        "seeders": s_int(t.get("sid")),
        "leechers": s_int(t.get("pir")),
        "ffprobe": nullable_field(rqnum, t.get("ffprobe")),
        "languages": nullable_field(rqnum, t.get("languages")),
        "info": if rqnum { Value::Null } else { info(&t) },
    })
}

/// `prowlarrCategories`: у единственной категории — описание по типам раздачи.
fn release_categories(t: &Torrent) -> Vec<Value> {
    let (ids, desc) = categories(t);
    let mut out: Vec<Value> = ids
        .iter()
        .map(|&id| {
            let name = if ids.len() == 1 && !desc.is_empty() {
                desc.to_string()
            } else {
                category_name(id).map_or_else(|| id.to_string(), str::to_string)
            };
            json!({"id": id, "name": name, "subCategories": []})
        })
        .collect();
    if out.is_empty() {
        let name = if desc.is_empty() { "Movies" } else { desc };
        out.push(json!({"id": 2000, "name": name, "subCategories": []}));
    }
    out
}
