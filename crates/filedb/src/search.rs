//! Поиск по базе — порт `filedb/searchapi.go` из jacred-go: Jackett
//! (`JackettSearch`), `/api/v1.0/torrents` (`TorrentsSearch`) и
//! `/api/v1.0/qualitys` (`Qualitys`).
//!
//! Где Go зависит от порядка обхода своих карт (он случайный), здесь порядок
//! постоянный:
//! - раздачи с одинаковым временем создания и трекером идут по URL;
//! - при слиянии дублей результат остаётся в порядке сортировки. Go собирает
//!   его заново из карты, и порядок выдачи Jackett при включённом
//!   `mergeduplicates` (по умолчанию) у него случайный.
//!
//! Какие ключи прочитать, когда их больше `maxreadfile`, по-прежнему не
//! определено, как и в Go.
//!
//! Сиды и пиры при слиянии дублей — как в C#-оригинале (jacred-fdb, #269), а
//! не как в Go: у selezen и korsars они завышены и берутся, только если других
//! трекеров у раздачи нет (`any_reliable`).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, LazyLock};

use regex::Regex;
use serde_json::Value;

use crate::gostr::{equal_fold, to_lower, to_upper};
use crate::gotime::GoTime;
use crate::gourl;
use crate::keys::search_name;
use crate::value::{
    as_float, as_int, as_string, as_string_slice, torrent_time, torrent_time_zoned,
};
use crate::voicematch::canonical_voice;
use crate::{Db, Key, Torrent, seasonfilter};

mod by_id;
mod latest;
pub use by_id::{IdTitles, TitleKind};

/// Параметры Jackett-поиска (`SearchParams`).
#[derive(Debug, Clone, Default)]
pub struct SearchParams {
    pub api_key: String,
    pub query: String,
    pub title: String,
    pub title_original: String,
    pub year: i64,
    pub is_serial: i64,
    pub category_raw: String,
    pub user_agent: String,
    /// Поиск по идентификатору: ищутся эти названия, а не `query` и `title`.
    pub by_id: Option<IdTitles>,
}

/// Параметры `/api/v1.0/torrents` (`TorrentsParams`).
#[derive(Debug, Clone, Default)]
pub struct TorrentsParams {
    pub search: String,
    pub alt_name: String,
    pub exact: bool,
    pub kind: String,
    pub sort: String,
    pub tracker: String,
    pub voice: String,
    pub video_type: String,
    pub relased: i64,
    pub quality: i64,
    pub season: i64,
}

/// Ответ Jackett-поиска. `rqnum` — запрос пришёл от клиента NUM (особый
/// User-Agent и `is_serial` не задан): ему отдаётся урезанный ответ.
#[derive(Debug, Clone, Default)]
pub struct JackettResult {
    pub results: Vec<Torrent>,
    pub rqnum: bool,
}

/// Строка ответа `/api/v1.0/qualitys`: годы → качества, типы и языки.
#[derive(Debug, Clone)]
pub struct QualityRow {
    pub qualitys: BTreeSet<i64>,
    pub types: BTreeSet<String>,
    pub languages: BTreeSet<String>,
    /// Время и смещение зоны, с которым оно записано в раздаче.
    pub create_time: (GoTime, i32),
    pub update_time: (GoTime, i32),
}

/// `/api/v1.0/qualitys`: `имя:оригинальное_имя` → год → строка. Ключи-годы —
/// строками: так их сортирует Go при выводе.
pub type Qualitys = BTreeMap<String, BTreeMap<String, QualityRow>>;

const RQNUM_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/106.0.0.0 Safari/537.36";

/// Раздачи, собранные по URL: из двух с одним URL остаётся более новая по `updateTime`.
#[derive(Default)]
struct Collected(HashMap<String, Torrent>);

impl Collected {
    fn add(&mut self, db: &Db, t: Arc<Torrent>) {
        if !db.tracker_allowed(&as_string(t.get("trackerName"))) {
            return;
        }
        let url = as_string(t.get("url")).into_owned();
        if url.is_empty() {
            return;
        }
        match self.0.get(&url) {
            Some(prev) if torrent_time(&t, "updateTime") <= torrent_time(prev, "updateTime") => {}
            _ => {
                self.0.insert(url, Arc::unwrap_or_clone(t));
            }
        }
    }
}

fn types_of(t: &Torrent) -> Vec<String> {
    as_string_slice(t.get("types")).unwrap_or_default()
}

/// Имя и оригинальное имя записи для сравнения: `_sn`/`_so`, если они есть.
fn search_names(t: &Torrent) -> (String, String) {
    let sn = as_string(t.get("_sn"));
    let sn = if sn.is_empty() {
        search_name(&as_string(t.get("name")))
    } else {
        sn.into_owned()
    };
    let so = as_string(t.get("_so"));
    let so = if so.is_empty() {
        search_name(&as_string(t.get("originalname")))
    } else {
        so.into_owned()
    };
    (sn, so)
}

/// Отбор `apikey=rus`: раздачи на русском, спорт и передачи — на любом языке.
fn allowed_for_key(t: &Torrent, api_key: &str) -> bool {
    api_key != "rus"
        || as_string_slice(t.get("languages"))
            .unwrap_or_default()
            .iter()
            .any(|l| l == "rus")
        || has_any(&types_of(t), &["sport", "tvshow", "docuserial"])
}

/// Без типов и версии для КПК — не в выдачу Jackett.
fn jackett_skip(t: &Torrent) -> bool {
    types_of(t).is_empty() || as_string(t.get("title")).contains(" КПК")
}

impl Db {
    /// `trackerAllowed`: трекер в `synctrackers` (если список задан) и не в `disable_trackers`.
    pub fn tracker_allowed(&self, name: &str) -> bool {
        let cfg = self.config();
        if !cfg.sync_trackers.is_empty() && !cfg.sync_trackers.iter().any(|t| equal_fold(t, name)) {
            return false;
        }
        !cfg.disable_trackers.iter().any(|t| equal_fold(t, name))
    }

    /// `limitReads`: число читаемых бакетов ограничено `maxreadfile`, кроме
    /// случая, когда кэш бакетов включён бессрочно.
    fn limit_reads(&self) -> bool {
        let cfg = self.config();
        !cfg.evercache.enable || cfg.evercache.valid_hour > 0
    }

    fn max_read_file(&self) -> usize {
        usize::try_from(self.config().max_read_file).unwrap_or(0)
    }

    /// `limitKeysMap`: ключи списком, не больше `maxreadfile`. Go оставляет
    /// первые в порядке обхода карты, то есть случайные; здесь — первые по алфавиту.
    fn limit_keys(&self, keys: HashSet<Key>) -> Vec<Key> {
        let mut out: Vec<Key> = keys.into_iter().collect();
        if self.limit_reads() && out.len() > self.max_read_file() {
            out.sort_unstable();
            out.truncate(self.max_read_file());
        }
        out
    }

    /// Записи бакета; бакет, который не читается, пропускается.
    fn records(&self, key: &str) -> Vec<Arc<Torrent>> {
        match self.open_read(key) {
            Ok(bucket) => bucket.into_values().flatten().collect(),
            Err(_) => Vec::new(),
        }
    }

    /// `JackettSearch`.
    pub fn jackett_search(&self, p: &SearchParams) -> JackettResult {
        let rqnum = p.is_serial == -1 && p.user_agent == RQNUM_USER_AGENT;
        if let Some(titles) = &p.by_id {
            return self.jackett_result(p, self.search_by_id(p, titles), rqnum);
        }
        let (mut title, mut title_original, mut year) =
            (p.title.clone(), p.title_original.clone(), p.year);
        if rqnum && !p.query.is_empty() {
            match parse_rqnum(&p.query) {
                RqNum::Reject => {
                    return JackettResult {
                        results: Vec::new(),
                        rqnum,
                    };
                }
                RqNum::Parsed(t, o, y) => (title, title_original, year) = (t, o, y),
                RqNum::None => {}
            }
        }
        let is_serial = map_category(p.is_serial, &p.category_raw);

        let mut found = Collected::default();
        if !title.trim().is_empty() || !title_original.trim().is_empty() {
            let n = search_name(&title);
            let o = search_name(&title_original);
            let keys = self.matching_shard_keys(&[&n, &o], false, 0);
            for key in self.limit_keys(keys) {
                for t in self.records(&key) {
                    if jackett_skip(&t) {
                        continue;
                    }
                    let (name, original) = search_names(&t);
                    if ((!n.is_empty() && n == name) || (!o.is_empty() && o == original))
                        && match_jackett_exact(&t, is_serial, year)
                    {
                        found.add(self, t);
                    }
                }
            }
        } else if p.query.trim().len() > 1 {
            let s = search_name(&p.query);
            if !s.is_empty() {
                // Свободный текст — всегда поиск по части имени, даже когда
                // есть точное совпадение.
                let limit = if self.limit_reads() {
                    self.max_read_file()
                } else {
                    0
                };
                let keys = self.matching_shard_keys(&[&s], true, limit);
                for key in self.limit_keys(keys) {
                    for t in self.records(&key) {
                        if jackett_skip(&t) {
                            continue;
                        }
                        if match_jackett_search(&t, is_serial, year) {
                            found.add(self, t);
                        }
                    }
                }
            }
        }
        self.jackett_result(p, found, rqnum)
    }

    /// Порядок, слияние дублей и отбор `apikey=rus` — общие для всех видов поиска.
    fn jackett_result(&self, p: &SearchParams, found: Collected, rqnum: bool) -> JackettResult {
        let mut items = order_torrent_values(found);
        let cfg = self.config();
        if (!rqnum && cfg.merge_duplicates) || (rqnum && cfg.merge_num_duplicates) {
            items = merge_duplicate_magnets(items);
        }
        items.retain(|item| allowed_for_key(item, &p.api_key));
        JackettResult {
            results: items,
            rqnum,
        }
    }

    /// `TorrentsSearch`.
    pub fn torrents_search(&self, p: &TorrentsParams) -> Vec<Torrent> {
        let search = p.search.trim();
        if search.len() <= 1 {
            return Vec::new();
        }
        let s = search_name(search);
        let alt = search_name(&p.alt_name);
        let mut keys = if p.exact {
            let (prefix, suffix) = (format!("{s}:"), format!(":{s}"));
            self.master_keys_where(|key| {
                key.starts_with(&prefix)
                    || key.ends_with(&suffix)
                    || (!alt.is_empty() && key.contains(&alt))
            })
        } else {
            self.master_keys_where(|key| {
                key.contains(&s) || (!alt.is_empty() && key.contains(&alt))
            })
        };
        if !p.exact && self.limit_reads() && keys.len() > self.max_read_file() {
            keys.truncate(self.max_read_file());
        }

        let mut found = Collected::default();
        for key in keys {
            for t in self.records(&key) {
                let types = types_of(&t);
                if types.is_empty() || (!p.kind.is_empty() && !types.contains(&p.kind)) {
                    continue;
                }
                if p.exact {
                    let (n, o) = search_names(&t);
                    if n != s && o != s && !(!alt.is_empty() && (n == alt || o == alt)) {
                        continue;
                    }
                }
                found.add(self, t);
            }
        }
        let mut items = filter_torrent_results(order_torrent_values(found), p);
        items.truncate(2000);
        items
    }

    /// `Qualitys`. `take == -1` — без разбивки на страницы.
    pub fn qualitys(
        &self,
        name: &str,
        originalname: &str,
        kind: &str,
        page: i64,
        take: i64,
    ) -> Qualitys {
        let s = search_name(name);
        let so = search_name(originalname);
        if s.is_empty() && so.is_empty() {
            return Qualitys::new();
        }
        let mut keys: Vec<(Key, GoTime)> = self.master_entries_where(|key| {
            (!s.is_empty() && key.contains(&s)) || (!so.is_empty() && key.contains(&so))
        });
        keys.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        if self.limit_reads() && keys.len() > self.max_read_file() {
            keys.truncate(self.max_read_file());
        }

        let mut result: HashMap<String, BTreeMap<String, QualityRow>> = HashMap::new();
        for (key, _) in keys {
            for t in self.records(&key) {
                if !self.tracker_allowed(&as_string(t.get("trackerName")))
                    || !quality_eligible(&t, kind)
                {
                    continue;
                }
                let k = format!(
                    "{}:{}",
                    search_name(&as_string(t.get("name"))),
                    search_name(&as_string(t.get("originalname")))
                );
                let ct = torrent_time_zoned(&t, "createTime");
                let ut = torrent_time_zoned(&t, "updateTime");
                let row = result
                    .entry(k)
                    .or_default()
                    .entry(as_int(t.get("relased")).to_string())
                    .or_insert_with(|| QualityRow {
                        qualitys: BTreeSet::new(),
                        types: BTreeSet::new(),
                        languages: BTreeSet::new(),
                        create_time: ct,
                        update_time: ut,
                    });
                row.types.extend(types_of(&t));
                row.languages.extend(
                    as_string_slice(t.get("languages"))
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|l| !l.is_empty()),
                );
                let q = as_int(t.get("quality"));
                if q != 0 {
                    row.qualitys.insert(q);
                }
                if row.create_time.0.is_zero() || (!ct.0.is_zero() && row.create_time.0 > ct.0) {
                    row.create_time = ct;
                }
                if ut.0 > row.update_time.0 {
                    row.update_time = ut;
                }
            }
        }

        let mut ordered: Vec<(String, BTreeMap<String, QualityRow>)> = result.into_iter().collect();
        let max_update = |m: &BTreeMap<String, QualityRow>| {
            m.values()
                .map(|r| r.update_time.0)
                .fold(crate::gotime::ZERO, GoTime::max)
        };
        ordered.sort_by(|a, b| {
            max_update(&b.1)
                .cmp(&max_update(&a.1))
                .then_with(|| a.0.cmp(&b.0))
        });
        if take != -1 {
            let page = if page <= 0 { 1 } else { page };
            let take = if take <= 0 { 1000 } else { take };
            let skip = usize::try_from(page.saturating_sub(1).saturating_mul(take))
                .unwrap_or(usize::MAX)
                .min(ordered.len());
            let end = skip
                .saturating_add(usize::try_from(take).unwrap_or(usize::MAX))
                .min(ordered.len());
            ordered = ordered.drain(skip..end).collect();
        }
        ordered.into_iter().collect()
    }
}

fn quality_eligible(t: &Torrent, kind: &str) -> bool {
    let types = types_of(t);
    if types.is_empty() || types.iter().any(|x| x == "sport") || as_int(t.get("relased")) == 0 {
        return false;
    }
    kind.is_empty() || types.iter().any(|x| x == kind)
}

/// `mapCategory`: категория Torznab, если `is_serial` не задан.
fn map_category(is_serial: i64, cat: &str) -> i64 {
    if is_serial != 0 || cat.is_empty() {
        return is_serial;
    }
    if cat.contains("5020") || cat.contains("2010") {
        3
    } else if cat.contains("5080") {
        4
    } else if cat.contains("5070") {
        5
    } else if cat.starts_with("20") {
        1
    } else if cat.starts_with("50") {
        2
    } else {
        is_serial
    }
}

enum RqNum {
    None,
    Reject,
    Parsed(String, String, i64),
}

static RQNUM3: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([^a-zA-Z]+) ([^а-яА-Я]+) ([0-9]{4})$").unwrap());
static RQNUM2_YEAR_ONLY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([^a-zA-Z]+) ((19|20)[0-9]{2})$").unwrap());
static RQNUM2: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([^a-zA-Z]+) ([^а-яА-Я]+)$").unwrap());
static RQNUM_TOKEN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[a-zA-Z0-9]{2}").unwrap());
static SEASON_LIKE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i) (сезон|сери(и|я|й))").unwrap());

/// `parseRqNum`: «Название Title 2020» от клиента NUM — русское и
/// оригинальное название и год.
fn parse_rqnum(query: &str) -> RqNum {
    if let Some(m) = RQNUM3.captures(query)
        && RQNUM_TOKEN.is_match(&m[2])
    {
        return RqNum::Parsed(m[1].into(), m[2].into(), m[3].parse().unwrap_or(0));
    }
    if RQNUM2_YEAR_ONLY.is_match(query) {
        return RqNum::Reject;
    }
    if let Some(m) = RQNUM2.captures(query)
        && RQNUM_TOKEN.is_match(&m[2])
    {
        return RqNum::Parsed(m[1].into(), m[2].into(), 0);
    }
    RqNum::None
}

fn has_any(types: &[String], want: &[&str]) -> bool {
    types.iter().any(|t| want.contains(&t.as_str()))
}

/// Год выпуска в пределах ±1 (`int` в Go переполняется по кругу).
fn year_near(released: i64, year: i64) -> bool {
    released == year || released == year.wrapping_sub(1) || released == year.wrapping_add(1)
}

/// Фильтр по типу и году для точного поиска по названию (`matchJackettExact`).
fn match_jackett_exact(t: &Torrent, is_serial: i64, year: i64) -> bool {
    let types = types_of(t);
    let released = as_int(t.get("relased"));
    let floor = |ok: bool| ok && (year <= 0 || released >= year.wrapping_sub(1));
    match is_serial {
        1 => {
            if !has_any(&types, &["movie", "multfilm", "anime", "documovie"])
                || SEASON_LIKE.is_match(&as_string(t.get("title")))
            {
                return false;
            }
            year <= 0 || year_near(released, year)
        }
        2 => floor(has_any(
            &types,
            &["serial", "multserial", "anime", "docuserial", "tvshow"],
        )),
        3 => floor(has_any(&types, &["tvshow"])),
        4 => floor(has_any(&types, &["docuserial", "documovie"])),
        5 => floor(has_any(&types, &["anime"])),
        _ => {
            if year <= 0 {
                true
            } else if has_any(&types, &["movie", "multfilm", "documovie"]) {
                year_near(released, year)
            } else {
                released >= year.wrapping_sub(1)
            }
        }
    }
}

/// То же для поиска по свободному тексту (`matchJackettSearch`): для фильмов
/// не отсекаются раздачи с «сезон»/«серии» в заголовке.
fn match_jackett_search(t: &Torrent, is_serial: i64, year: i64) -> bool {
    if is_serial == 1 {
        let types = types_of(t);
        if !has_any(&types, &["movie", "multfilm", "anime", "documovie"]) {
            return false;
        }
        return year <= 0 || year_near(as_int(t.get("relased")), year);
    }
    match_jackett_exact(t, is_serial, year)
}

/// `orderTorrentValues`: новые по `createTime` первыми, при равенстве selezen
/// последним, затем по имени трекера (и по URL — этого в Go нет).
fn order_torrent_values(found: Collected) -> Vec<Torrent> {
    let mut out: Vec<(GoTime, bool, String, String, Torrent)> = found
        .0
        .into_iter()
        .map(|(url, t)| {
            let tracker = as_string(t.get("trackerName")).into_owned();
            (
                torrent_time(&t, "createTime"),
                equal_fold(&tracker, "selezen"),
                tracker,
                url,
                t,
            )
        })
        .collect();
    out.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then(a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(&b.2))
            .then_with(|| a.3.cmp(&b.3))
    });
    out.into_iter().map(|e| e.4).collect()
}

/// Части magnet-ссылки (`parseMagnet`): infohash заглавными, `dn` и трекеры
/// без повторов. Ссылка, которую `url.Parse` не принимает, — пустой infohash.
fn parse_magnet(raw: &str) -> (String, Vec<u8>, Vec<Vec<u8>>) {
    let Some(q) = gourl::parse_url_query(raw) else {
        return (String::new(), Vec::new(), Vec::new());
    };
    let mut hex = String::new();
    for xt in q.all("xt") {
        if xt.len() >= 9 && xt[..9].eq_ignore_ascii_case(b"urn:btih:") {
            hex = to_upper(String::from_utf8_lossy(&xt[9..]).trim());
            break;
        }
    }
    let name = q.first("dn").map(<[u8]>::to_vec).unwrap_or_default();
    (hex, name, unique_bytes(q.all("tr")))
}

fn unique_bytes(vals: &[Vec<u8>]) -> Vec<Vec<u8>> {
    let mut seen = HashSet::new();
    vals.iter()
        .filter(|v| !v.is_empty() && seen.insert(v.as_slice()))
        .cloned()
        .collect()
}

/// `buildMagnet`.
fn build_magnet(hex: &str, name: &[u8], announces: &[Vec<u8>]) -> String {
    if hex.is_empty() {
        return String::new();
    }
    let mut magnet = format!("magnet:?xt=urn:btih:{}", to_lower(hex));
    if !name.is_empty() {
        magnet.push_str("&dn=");
        magnet.push_str(&gourl::query_escape(name));
    }
    for tr in unique_bytes(announces) {
        magnet.push_str("&tr=");
        magnet.push_str(&gourl::query_escape(&tr));
    }
    magnet
}

/// `uniqueStrings`: без пустых и повторов, в порядке появления.
fn unique_strings(vals: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen = HashSet::new();
    vals.into_iter()
        .filter(|v| !v.is_empty() && seen.insert(v.clone()))
        .collect()
}

fn string_array(v: Vec<String>) -> Value {
    Value::Array(v.into_iter().map(Value::String).collect())
}

/// Трекеры, у которых сиды и пиры на странице завышены (на одной раздаче
/// korsars — 1700 сидов, rutor — 5, публичный трекер — 0–1).
const UNRELIABLE_SEEDERS: [&str; 2] = ["selezen", "korsars"];

/// `UnreliableSeeders.AnyReliable` из C#: есть ли в списке трекеров через
/// запятую (`trackerName` слитой раздачи) хоть один с честными сидами.
/// Пустое имя — честное, имена — без учёта регистра.
fn any_reliable(tracker_names: &str) -> bool {
    if tracker_names.trim().is_empty() {
        return true;
    }
    tracker_names
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .any(|name| !UNRELIABLE_SEEDERS.iter().any(|u| equal_fold(name, u)))
}

struct MergeEntry {
    torrent: Torrent,
    title: String,
    name: Vec<u8>,
    announces: Vec<Vec<u8>>,
    /// Сиды и пиры записи — от трекера с честными сидами.
    reliable_seeders: bool,
}

/// `mergeDuplicateMagnets`: раздачи с одним infohash сливаются в первую
/// (трекеры через запятую, трекеры и голоса объединяются). Сиды и пиры — как
/// в C#: честный дубль заменяет завышенные сиды первой записи, среди честных —
/// наибольшие, завышенные дубли их не поднимают. У Go — наибольшие, кроме
/// selezen, и завышенные сиды первой записи остаются. Раздача без infohash
/// выпадает.
fn merge_duplicate_magnets(items: Vec<Torrent>) -> Vec<Torrent> {
    let mut entries: Vec<MergeEntry> = Vec::new();
    let mut by_hex: HashMap<String, usize> = HashMap::new();
    for torrent in items {
        let (hex, name, announces) = parse_magnet(&as_string(torrent.get("magnet")));
        if hex.is_empty() {
            continue;
        }
        let cur_tracker = as_string(torrent.get("trackerName")).into_owned();
        let Some(&i) = by_hex.get(&hex) else {
            let title = if equal_fold(&cur_tracker, "kinozal") {
                as_string(torrent.get("title")).into_owned()
            } else {
                String::new()
            };
            by_hex.insert(hex, entries.len());
            entries.push(MergeEntry {
                torrent,
                title,
                name,
                announces,
                reliable_seeders: any_reliable(&cur_tracker),
            });
            continue;
        };
        let entry = &mut entries[i];
        seasonfilter::remember_merged(&mut entry.torrent, &torrent);
        let tracker_name = as_string(entry.torrent.get("trackerName")).into_owned();
        if !tracker_name.contains(&cur_tracker) {
            entry.torrent.insert(
                "trackerName".into(),
                format!("{tracker_name}, {cur_tracker}").into(),
            );
        }
        if entry.name.is_empty() && !name.is_empty() {
            entry.name = name;
            let magnet = build_magnet(&hex, &entry.name, &entry.announces);
            entry.torrent.insert("magnet".into(), magnet.into());
        }
        if !announces.is_empty() {
            entry.announces.extend(announces);
            let magnet = build_magnet(&hex, &entry.name, &entry.announces);
            entry.torrent.insert("magnet".into(), magnet.into());
        }
        if equal_fold(&cur_tracker, "kinozal") {
            entry.title = as_string(torrent.get("title")).into_owned();
        }
        for key in ["voices", "languages"] {
            let incoming = as_string_slice(torrent.get(key)).unwrap_or_default();
            if incoming.is_empty() {
                continue;
            }
            let existing = as_string_slice(entry.torrent.get(key)).unwrap_or_default();
            let merged = unique_strings(existing.into_iter().chain(incoming));
            entry.torrent.insert(key.into(), string_array(merged));
        }
        if any_reliable(&cur_tracker) {
            for key in ["sid", "pir"] {
                let v = as_int(torrent.get(key));
                if !entry.reliable_seeders || v > as_int(entry.torrent.get(key)) {
                    entry.torrent.insert(key.into(), v.into());
                }
            }
            entry.reliable_seeders = true;
        }
        if torrent_time(&torrent, "createTime") > torrent_time(&entry.torrent, "createTime") {
            let ct = torrent.get("createTime").cloned().unwrap_or(Value::Null);
            entry.torrent.insert("createTime".into(), ct);
        }
        update_merged_title(&mut entry.torrent, &entry.title);
    }
    entries.into_iter().map(|e| e.torrent).collect()
}

/// `updateMergedTitle`: заголовок kinozal и голоса через ` | `.
fn update_merged_title(t: &mut Torrent, title: &str) {
    if title.trim().is_empty() {
        return;
    }
    let mut result = title.to_string();
    if let Some(voices) = as_string_slice(t.get("voices"))
        && !voices.is_empty()
    {
        result.push_str(" | ");
        result.push_str(&unique_strings(voices).join(" | "));
    }
    t.insert("title".into(), result.into());
}

/// `filterTorrentResults`: фильтры и сортировка `/api/v1.0/torrents`.
fn filter_torrent_results(items: Vec<Torrent>, p: &TorrentsParams) -> Vec<Torrent> {
    // «FoxLife» находит и «Fox Life»; у записей, посчитанных до словаря озвучек,
    // осталось прежнее написание.
    let voice = canonical_voice(&p.voice);
    let mut out: Vec<Torrent> = items
        .into_iter()
        .filter(|item| {
            (p.tracker.is_empty() || as_string(item.get("trackerName")) == p.tracker)
                && (p.relased <= 0 || as_int(item.get("relased")) == p.relased)
                && (p.quality <= 0 || as_int(item.get("quality")) == p.quality)
                && (p.video_type.is_empty() || as_string(item.get("videotype")) == p.video_type)
                && (p.voice.is_empty()
                    || as_string_slice(item.get("voices"))
                        .unwrap_or_default()
                        .iter()
                        .any(|v| *v == p.voice || v == voice))
                // Отличие от Go: у записи без `seasons` сезон — из названия.
                && (p.season <= 0 || seasonfilter::has_season(item, p.season))
        })
        .collect();
    match p.sort.as_str() {
        "sid" => out.sort_by_key(|t| std::cmp::Reverse(as_int(t.get("sid")))),
        "pir" => out.sort_by_key(|t| std::cmp::Reverse(as_int(t.get("pir")))),
        "size" => out.sort_by(|a, b| {
            as_float(b.get("size"))
                .partial_cmp(&as_float(a.get("size")))
                .unwrap_or(std::cmp::Ordering::Equal)
        }),
        "create" => out.sort_by_key(|t| std::cmp::Reverse(torrent_time(t, "createTime"))),
        "update" => out.sort_by_key(|t| std::cmp::Reverse(torrent_time(t, "updateTime"))),
        _ => {}
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn magnets_round_trip_like_go() {
        let (hex, name, tr) =
            parse_magnet("magnet:?xt=urn:btih:abcDEF&dn=%FF+x&tr=a&tr=a&tr=&tr=b%2Fc");
        assert_eq!(hex, "ABCDEF");
        assert_eq!(name, b"\xff x");
        assert_eq!(tr, [b"a".to_vec(), b"b/c".to_vec()]);
        assert_eq!(
            build_magnet(&hex, &name, &tr),
            "magnet:?xt=urn:btih:abcdef&dn=%FF+x&tr=a&tr=b%2Fc"
        );
        assert_eq!(parse_magnet("magnet:?xt=urn:btih:ab#%zz").0, "");
        assert_eq!(parse_magnet("magnet:?xt=URN:BTIH:ab;c").0, "");
    }

    #[test]
    fn rqnum_queries() {
        assert!(
            matches!(parse_rqnum("Матрица The Matrix 1999"), RqNum::Parsed(t, o, 1999) if t == "Матрица" && o == "The Matrix")
        );
        assert!(matches!(parse_rqnum("Матрица 1999"), RqNum::Reject));
        assert!(matches!(
            parse_rqnum("Матрица The Matrix"),
            RqNum::Parsed(_, _, 0)
        ));
        assert!(matches!(parse_rqnum("Матрица"), RqNum::None));
    }

    fn seeded(tracker: &str, sid: i64, pir: i64) -> Torrent {
        let Value::Object(t) = serde_json::json!({
            "trackerName": tracker,
            "magnet": "magnet:?xt=urn:btih:abcdef",
            "sid": sid,
            "pir": pir,
        }) else {
            unreachable!()
        };
        t
    }

    /// Сиды, пиры и трекеры единственной слитой раздачи; записи — в порядке
    /// выдачи, первая — новейшая.
    fn merged(rows: &[(&str, i64, i64)]) -> (String, i64, i64) {
        let items = rows.iter().map(|&(t, s, p)| seeded(t, s, p)).collect();
        let out = merge_duplicate_magnets(items);
        assert_eq!(out.len(), 1);
        let t = &out[0];
        (
            as_string(t.get("trackerName")).into_owned(),
            as_int(t.get("sid")),
            as_int(t.get("pir")),
        )
    }

    #[test]
    fn unreliable_tracker_lists() {
        assert!(!any_reliable("selezen"));
        assert!(!any_reliable("KORSARS"));
        assert!(!any_reliable("selezen, korsars"));
        assert!(!any_reliable(" Selezen ,korsars "));
        assert!(any_reliable("rutor, selezen"));
        assert!(any_reliable("korsars, kinozal"));
        assert!(any_reliable("rutor"));
        // Пустое имя — честное; список из одних запятых — нет, как в C#.
        assert!(any_reliable(""));
        assert!(any_reliable(" \t"));
        assert!(!any_reliable(", "));
    }

    #[test]
    fn a_reliable_duplicate_replaces_inflated_base_seeders() {
        for base in ["selezen", "korsars", "Korsars"] {
            let (trackers, sid, pir) =
                merged(&[(base, 231, 50), ("kinozal", 4, 2), ("rutor", 1, 3)]);
            assert_eq!(trackers, format!("{base}, kinozal, rutor"));
            assert_eq!((sid, pir), (4, 3), "{base}");
        }
        // Сначала честный дубль заменяет оба числа, даже меньшие.
        assert_eq!(
            merged(&[("selezen", 100, 1), ("rutor", 5, 9)]),
            ("selezen, rutor".into(), 5, 9)
        );
        // Первая запись уже слита из ненадёжных трекеров.
        assert_eq!(
            merged(&[("selezen, korsars", 100, 50), ("rutor", 5, 1)]),
            ("selezen, korsars, rutor".into(), 5, 1)
        );
    }

    #[test]
    fn unreliable_duplicates_never_raise_reliable_seeders() {
        assert_eq!(
            merged(&[("rutor", 5, 1), ("kinozal", 7, 0), ("korsars", 1700, 90)]),
            ("rutor, kinozal, korsars".into(), 7, 1)
        );
        assert_eq!(
            merged(&[
                ("rutor", 5, 1),
                ("korsars", 1700, 90),
                ("megapeer", 1, 1),
                ("bitru", 1, 1)
            ]),
            ("rutor, korsars, megapeer, bitru".into(), 5, 1)
        );
        // Первая запись — слитая, и в ней есть честный трекер.
        assert_eq!(
            merged(&[("rutor, selezen", 5, 1), ("korsars", 1700, 90)]),
            ("rutor, selezen, korsars".into(), 5, 1)
        );
    }

    #[test]
    fn only_unreliable_trackers_keep_the_first_counts() {
        assert_eq!(merged(&[("korsars", 231, 50)]), ("korsars".into(), 231, 50));
        // Как `JackettResultBuilder.MergeDuplicates` в C#: ненадёжный дубль
        // пропускается, остаются сиды первой (новейшей) записи.
        assert_eq!(
            merged(&[("selezen", 104, 10), ("korsars", 231, 50)]),
            ("selezen, korsars".into(), 104, 10)
        );
    }

    #[test]
    fn a_blank_tracker_counts_as_reliable() {
        // Дубль без трекера: имя к списку не дописывается, сиды заменяют завышенные.
        assert_eq!(
            merged(&[("selezen", 100, 50), ("", 3, 1)]),
            ("selezen".into(), 3, 1)
        );
        assert_eq!(
            merged(&[("selezen", 100, 50), ("", 3, 1), ("rutor", 2, 4)]),
            ("selezen, rutor".into(), 3, 4)
        );
        // Первая запись без трекера — честная.
        assert_eq!(
            merged(&[("", 3, 1), ("korsars", 1700, 90), ("rutor", 5, 0)]),
            (", korsars, rutor".into(), 5, 1)
        );
    }

    /// `voice=` — имя, под которым озвучка показывается, другое её написание или
    /// то, что записано в раздаче (посчитанной до словаря).
    #[test]
    fn the_voice_filter_knows_other_spellings() {
        let found = |voice: &str| -> Vec<String> {
            let items = [&["Fox Life", "LostFilm"][..], &["FoxLife"], &["Kerob"], &[]]
                .iter()
                .enumerate()
                .map(|(i, voices)| {
                    let v = serde_json::json!({"title": i.to_string(), "voices": voices});
                    v.as_object().unwrap().clone()
                })
                .collect();
            let p = TorrentsParams {
                voice: voice.into(),
                ..TorrentsParams::default()
            };
            filter_torrent_results(items, &p)
                .iter()
                .map(|t| as_string(t.get("title")).into_owned())
                .collect()
        };
        assert_eq!(found("Fox Life"), ["0"]);
        assert_eq!(found("FoxLife"), ["0", "1"]);
        assert_eq!(found("lostfilm"), ["0"]);
        assert_eq!(found("Kerob"), ["2"]);
        assert_eq!(found("Нет такой"), [""; 0]);
        assert_eq!(found("").len(), 4);
    }
}
