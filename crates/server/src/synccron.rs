//! Клиент синхронизации: база с другого экземпляра Ulov по адресу `syncapi`
//! (`background/synccron.go` jacred-go: `RunSyncCron`, `RunSyncSpidr`).
//!
//! Протокол v2 (`/sync/fdb/torrents`, удалённый отвечает `fbd: true`) —
//! коллекции по ключу бакета, курсор — FILETIME последней коллекции
//! (`Data/temp/lastsync.txt`), а `starsync.txt` — курсор конца прошлого
//! полного цикла: записи старше него сервер присылает усечёнными, только
//! `sid`, `pir` и `url`. Протокол v1 (`/sync/torrents`) — для старых
//! C#-серверов.
//!
//! **Усечённая запись обновляет только `sid` и `pir` сохранённой записи** —
//! осознанное отличие от Go, как в нынешнем C# (`FileDB.IsSyncStub`,
//! `UpdatePeers`). Go-шный `importCollection` кладёт её в бакет на место
//! полной, и у записи пропадают название, трекер и magnet; запись, которой у
//! нас нет, и бакет, которого нет, появляются из одних `sid`, `pir` и `url`.
//! Поэтому и `RunSyncSpidr` (ему сервер присылает только усечённые записи) в
//! Go ничего не делает: ключ записи без имени — `:`, и `importTorrent` её
//! отбрасывает.
//!
//! **У записи с дорожками (`ffprobe`) озвучки и языки считаются здесь** — ещё
//! одно осознанное отличие (`voices_from_tracks`). Остальные записи кладутся в
//! базу как есть, с вычисленными полями сервера.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use serde::Deserialize;
use serde::de::{Deserializer, Error as _, MapAccess, Visitor};
use serde_json::Value;
use serde_json::value::RawValue;
use tokio::sync::watch;
use ulov_cron::go_decode_struct;
use ulov_cron::gojson::{self, GoDecode, decode_first};
use ulov_filedb::gostr::equal_fold;
use ulov_filedb::{Db, GoTime, Torrent, as_int, as_string, gotime, name_to_hash, recompute_voices};

/// `User-Agent` запросов — тот же, что у Go: по нему удалённый сервер может
/// отличать синхронизацию в своём журнале.
const USER_AGENT: &str = "jacred-go/sync";
/// Ответ читается не дальше 100 МиБ (`io.LimitReader`): обрезанный JSON — ошибка.
const BODY_LIMIT: usize = 100 << 20;

// ------------------------------------------------------------------ JSON

/// `syncConf`.
#[derive(Default, Debug)]
pub struct SyncConf {
    pub fbd: bool,
    pub spidr: bool,
    pub version: i64,
}
go_decode_struct!(SyncConf, "a sync conf", { "fbd" => fbd, "spidr" => spidr, "version" => version });

/// `syncV2Root`.
#[derive(Default, Debug)]
pub struct V2Root {
    pub nextread: bool,
    pub countread: i64,
    pub take: i64,
    pub collections: Vec<Collection>,
}
go_decode_struct!(V2Root, "a sync v2 root", {
    "nextread" => nextread, "countread" => countread, "take" => take, "collections" => collections,
});

/// `syncCollection`.
#[derive(Default, Debug)]
pub struct Collection {
    pub key: String,
    pub value: CollectionValue,
}
go_decode_struct!(Collection, "a sync collection", { "Key" => key, "Value" => value });

/// `syncValue`. Время коллекции клиенту не нужно, но негодное — ошибка
/// всего ответа, как у Go.
#[derive(Default, Debug)]
pub struct CollectionValue {
    pub time: JsonTime,
    pub file_time: i64,
    pub torrents: Records,
}
go_decode_struct!(CollectionValue, "a sync collection value", {
    "time" => time, "fileTime" => file_time, "torrents" => torrents,
});

/// `syncV1Root`.
#[derive(Default, Debug)]
pub struct V1Root {
    pub take: i64,
    pub torrents: Vec<V1Entry>,
}
go_decode_struct!(V1Root, "a sync v1 root", { "take" => take, "torrents" => torrents });

/// `syncV1Entry`.
#[derive(Default, Debug)]
pub struct V1Entry {
    pub key: String,
    pub value: Record,
}
go_decode_struct!(V1Entry, "a sync v1 entry", { "key" => key, "value" => value });

/// `time.Time` в JSON (`Time.UnmarshalJSON`): `null` ничего не меняет, иначе
/// строка RFC 3339 с зоной, байты между кавычками без разэкранирования. Строгой
/// проверки (`parseStrictRFC3339`) в Go 1.26 нет: она отключена
/// (go.dev/issue/54580), и час из одной цифры или запятая перед дробью проходят.
#[derive(Default, Debug)]
pub struct JsonTime(pub Option<GoTime>);

impl GoDecode for JsonTime {
    fn go_decode<'de, D: Deserializer<'de>>(&mut self, d: D) -> Result<(), D::Error> {
        let raw = Box::<RawValue>::deserialize(d)?;
        let text = raw.get();
        if text == "null" {
            return Ok(());
        }
        let inner = text
            .strip_prefix('"')
            .and_then(|t| t.strip_suffix('"'))
            .ok_or_else(|| D::Error::custom("Time.UnmarshalJSON: input is not a JSON string"))?;
        let t = gotime::parse_rfc3339_strict(inner)
            .ok_or_else(|| D::Error::custom(format!("parsing time {text} as RFC 3339")))?;
        self.0 = Some(t);
        Ok(())
    }
}

/// `filedb.TorrentDetails` (`map[string]any`): `null` — nil, объект — поля
/// в карту (новую, если её не было), числа — float64.
#[derive(Default, Debug, Clone)]
pub struct Record(pub Option<Torrent>);

impl GoDecode for Record {
    fn go_decode<'de, D: Deserializer<'de>>(&mut self, d: D) -> Result<(), D::Error> {
        match Value::deserialize(d)? {
            Value::Null => self.0 = None,
            // Повтор ключа дописывает поля в прежнюю карту, как `encoding/json`.
            Value::Object(m) => {
                let into = self.0.get_or_insert_with(Torrent::new);
                for (k, v) in m {
                    into.insert(k, go_any(v));
                }
            }
            other => {
                return Err(D::Error::custom(format!(
                    "json: cannot unmarshal {} into Go value of type filedb.TorrentDetails",
                    kind(&other)
                )));
            }
        }
        Ok(())
    }
}

fn kind(v: &Value) -> &'static str {
    match v {
        Value::Bool(_) => "bool",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        _ => "object",
    }
}

/// Значение `any`: числа — float64, как у `encoding/json`.
fn go_any(v: Value) -> Value {
    match v {
        Value::Number(n) => gojson::float_value(n.as_f64().unwrap_or(0.0)),
        Value::Array(a) => Value::Array(a.into_iter().map(go_any).collect()),
        Value::Object(m) => Value::Object(m.into_iter().map(|(k, v)| (k, go_any(v))).collect()),
        other => other,
    }
}

/// `map[string]filedb.TorrentDetails`: `null` — nil, объект — записи в карту
/// (повтор ключа `torrents` дописывает их в прежнюю), повтор адреса заменяет
/// запись: каждая читается с нуля.
#[derive(Default, Debug)]
pub struct Records(pub BTreeMap<String, Option<Torrent>>);

impl GoDecode for Records {
    fn go_decode<'de, D: Deserializer<'de>>(&mut self, d: D) -> Result<(), D::Error> {
        struct V<'a>(&'a mut Records);
        impl<'de> Visitor<'de> for V<'_> {
            type Value = ();
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a map of torrents")
            }
            fn visit_unit<E>(self) -> Result<(), E> {
                self.0.0.clear();
                Ok(())
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
                while let Some(key) = map.next_key::<String>()? {
                    let mut rec = Record::default();
                    map.next_value_seed(gojson::InPlace(&mut rec))?;
                    self.0.0.insert(key, rec.0);
                }
                Ok(())
            }
        }
        d.deserialize_any(V(self))
    }
}

// ------------------------------------------------------------------ HTTP

/// Ошибка запроса: транспорт, код не 200 или JSON.
#[derive(Debug)]
pub struct FetchError(pub String);

impl std::fmt::Display for FetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// `httpGetJSON`: GET, `User-Agent: jacred-go/sync`, ответ только 200, тело
/// до 100 МиБ, первое значение JSON.
async fn get_json<T: GoDecode>(client: &wreq::Client, url: &str) -> Result<T, FetchError> {
    let resp = client
        .get(url)
        .header("User-Agent", USER_AGENT)
        .send()
        .await
        .map_err(|e| FetchError(e.to_string()))?;
    let status = resp.status().as_u16();
    if status != 200 {
        return Err(FetchError(format!("HTTP {status}")));
    }
    let mut stream = resp.bytes_stream();
    let mut body = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| FetchError(e.to_string()))?;
        let room = BODY_LIMIT - body.len();
        body.extend_from_slice(&chunk[..chunk.len().min(room)]);
        if body.len() >= BODY_LIMIT {
            break;
        }
    }
    decode_first(&body).map_err(|e| FetchError(format!("json: {e}")))
}

/// Клиент запросов синхронизации: обычный HTTP, таймаут 300 с.
pub fn http_client() -> wreq::Client {
    wreq::Client::builder()
        .timeout(Duration::from_secs(300))
        .build()
        .expect("HTTP-клиент синхронизации")
}

// ------------------------------------------------------------------ состояние

fn read_int64_file(path: &Path, def: i64) -> i64 {
    match std::fs::read_to_string(path) {
        Ok(s) => go_parse_int(s.trim()).unwrap_or(def),
        Err(_) => def,
    }
}

/// `strconv.ParseInt(s, 10, 64)` без ошибки диапазона: та — тоже ошибка.
fn go_parse_int(s: &str) -> Option<i64> {
    let digits = s.strip_prefix(['+', '-']).unwrap_or(s);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

fn write_int64_file(path: &Path, v: i64) {
    if let Err(e) = std::fs::write(path, v.to_string()) {
        tracing::warn!("sync: {}: {e}", path.display());
    }
}

/// `formatFileTime`: FILETIME как время (в журнале — UTC), `-` у отрицательного.
fn format_file_time(ft: i64) -> String {
    if ft < 0 {
        return "-".into();
    }
    let ticks = ft - 116_444_736_000_000_000;
    let t = GoTime::from_unix(
        ticks.div_euclid(10_000_000),
        ticks.rem_euclid(10_000_000) * 100,
    );
    gotime::format_rfc3339_utc(t)
}

// ------------------------------------------------------------------ запись

fn has_value(t: &Torrent, key: &str) -> bool {
    match t.get(key) {
        None | Some(Value::Null) => false,
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

/// `FileDB.IsSyncStub` C#: ни трекера, ни названия, ни имён, ни magnet, ни типов.
fn is_sync_stub(t: &Torrent) -> bool {
    let no_types = match t.get("types") {
        None | Some(Value::Null) => true,
        Some(Value::Array(a)) => a.is_empty(),
        Some(_) => false,
    };
    no_types
        && ["trackerName", "title", "name", "originalname", "magnet"]
            .iter()
            .all(|k| !has_value(t, k))
}

fn contains_ignore_case(list: &[String], val: &str) -> bool {
    list.iter().any(|s| equal_fold(s, val))
}

/// `isSportType`: «sport» в массиве типов без учёта регистра.
fn is_sport_type(v: Option<&Value>) -> bool {
    match v {
        Some(Value::Array(a)) => a
            .iter()
            .any(|x| x.as_str().is_some_and(|s| equal_fold(s, "sport"))),
        _ => false,
    }
}

/// `asTime`: строка по макетам RFC 3339 (с дробью), без зоны, с пробелом и
/// только дата; не строка — нулевое время.
fn as_time(v: Option<&Value>) -> GoTime {
    let Some(Value::String(s)) = v else {
        return gotime::ZERO;
    };
    gotime::parse_dotnet_time(s)
        .or_else(|| gotime::parse_space_datetime(s))
        .or_else(|| parse_date_only(s))
        .unwrap_or(gotime::ZERO)
}

/// `time.Parse("2006-01-02", s)`: полночь UTC, день в пределах месяца.
fn parse_date_only(s: &str) -> Option<GoTime> {
    let b = s.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let num = |r: std::ops::Range<usize>| -> Option<i64> {
        b[r].iter().try_fold(0i64, |n, c| {
            c.is_ascii_digit().then(|| n * 10 + i64::from(c - b'0'))
        })
    };
    let (y, m, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    if !(1..=12).contains(&m) || d < 1 || d > gotime::month_days(y, m) {
        return None;
    }
    Some(gotime::utc_midnight(y, m, d))
}

/// Фильтры `synctrackers` и `syncsport`.
struct Filters<'a> {
    trackers: &'a [String],
    sport: bool,
}

impl Filters<'_> {
    fn tracker_excluded(&self, t: &Torrent) -> bool {
        let tn = as_string(t.get("trackerName"));
        !self.trackers.is_empty() && !tn.is_empty() && !contains_ignore_case(self.trackers, &tn)
    }

    fn sport_excluded(&self, t: &Torrent) -> bool {
        !self.sport && is_sport_type(t.get("types"))
    }

    /// `SyncAllowed` C#: у усечённой записи фильтры смотрятся по сохранённой.
    fn allowed(&self, t: &Torrent) -> bool {
        !self.tracker_excluded(t) && !self.sport_excluded(t)
    }
}

/// Итог усечённых записей одной пачки (как в журнале C#).
#[derive(Default, Debug, PartialEq)]
pub struct StubReport {
    pub stubs: usize,
    pub changed: usize,
    pub not_found: usize,
}

impl StubReport {
    fn add(&mut self, other: StubReport) {
        self.stubs += other.stubs;
        self.changed += other.changed;
        self.not_found += other.not_found;
    }
}

/// Клиент синхронизации над базой.
pub struct SyncClient {
    pub db: Arc<Db>,
    pub http: wreq::Client,
    /// `syncapi` без пробелов и `/` в конце.
    pub api: String,
    pub temp_dir: PathBuf,
}

impl SyncClient {
    /// Клиент, если `syncapi` задан (Go смотрит его один раз, при запуске).
    pub fn from_config(db: Arc<Db>) -> Option<SyncClient> {
        let api = db
            .config()
            .sync_api
            .trim()
            .trim_end_matches('/')
            .to_string();
        if api.is_empty() {
            return None;
        }
        let temp_dir = db.data_dir().join("temp");
        Some(SyncClient {
            db,
            http: http_client(),
            api,
            temp_dir,
        })
    }

    /// Один цикл `RunSyncCron` (без пауз между циклами). `stop` прерывает
    /// паузу между пачками; тогда состояние не пишется, как у Go при отмене.
    pub async fn sync_cycle(&self, stop: &mut watch::Receiver<bool>) -> CycleReport {
        let mut cycle = CycleReport::default();
        let last_path = self.temp_dir.join("lastsync.txt");
        let star_path = self.temp_dir.join("starsync.txt");
        let _ = std::fs::create_dir_all(&self.temp_dir);
        let started = Instant::now();
        tracing::info!(
            "sync: start / {}",
            gotime::format_rfc3339_utc(GoTime::now())
        );
        let mut lastsync = read_int64_file(&last_path, -1);
        let conf = match get_json::<SyncConf>(&self.http, &format!("{}/sync/conf", self.api)).await
        {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!("sync: conf error: {e}");
                cycle.conf_error = true;
                return cycle;
            }
        };
        if conf.fbd {
            let mut starsync = read_int64_file(&star_path, -1);
            tracing::info!(
                "sync: loaded state lastsync={lastsync} ({}) starsync={starsync} ({})",
                format_file_time(lastsync),
                format_file_time(starsync)
            );
            let mut last_save = Instant::now();
            let mut batch = 0;
            loop {
                batch += 1;
                let batch_start = Instant::now();
                let url = format!(
                    "{}/sync/fdb/torrents?time={lastsync}&start={starsync}",
                    self.api
                );
                let root = match get_json::<V2Root>(&self.http, &url).await {
                    Ok(r) => r,
                    Err(e) => {
                        tracing::warn!("sync: fetch error batch={batch}: {e}");
                        break;
                    }
                };
                if root.collections.is_empty() {
                    starsync = lastsync;
                    write_int64_file(&star_path, starsync);
                    tracing::info!("sync: saved state (starsync.txt)");
                    break;
                }
                let last_file_time = root.collections[root.collections.len() - 1].value.file_time;
                let db = self.db.clone();
                let collections = root.collections;
                let Ok(report) =
                    tokio::task::spawn_blocking(move || apply_page(&db, collections)).await
                else {
                    break;
                };
                if report.filtered_tracker > 0 || report.filtered_sport > 0 {
                    tracing::info!(
                        "sync:   incoming {}; filtered out {} by tracker, {} by sport",
                        root.countread,
                        report.filtered_tracker,
                        report.filtered_sport
                    );
                }
                if report.stubs.stubs > 0 {
                    tracing::info!(
                        "sync:   {} sid/pir stubs, {} changed, {} not found",
                        report.stubs.stubs,
                        report.stubs.changed,
                        report.stubs.not_found
                    );
                }
                cycle.imported += report.imported;
                cycle.stubs.add(report.stubs);
                tracing::info!(
                    "sync: [{batch}] time={lastsync} ({}) | {} torrents, nextread={}, {:?}",
                    format_file_time(lastsync),
                    report.imported,
                    root.nextread,
                    batch_start.elapsed()
                );
                lastsync = gotime::normalize_file_time(last_file_time);
                if root.nextread {
                    if last_save.elapsed() > Duration::from_secs(5 * 60) {
                        last_save = Instant::now();
                        let db = self.db.clone();
                        let _ =
                            tokio::task::spawn_blocking(move || db.save_changes_to_file()).await;
                        write_int64_file(&last_path, lastsync);
                        tracing::info!("sync: saved state (lastsync.txt)");
                    }
                    if sleep_or_stop(Duration::from_millis(100), stop).await {
                        cycle.stopped = true;
                        return cycle;
                    }
                    continue;
                }
                starsync = lastsync;
                write_int64_file(&star_path, starsync);
                tracing::info!("sync: saved state (starsync.txt)");
                break;
            }
        } else {
            loop {
                let url = format!("{}/sync/torrents?time={lastsync}", self.api);
                let root = match get_json::<V1Root>(&self.http, &url).await {
                    Ok(r) => r,
                    Err(e) => {
                        tracing::warn!("sync: v1 fetch error: {e}");
                        break;
                    }
                };
                if root.torrents.is_empty() {
                    break;
                }
                let count = root.torrents.len();
                let last_update = root.torrents[count - 1]
                    .value
                    .0
                    .as_ref()
                    .map(|t| as_time(t.get("updateTime")))
                    .unwrap_or(gotime::ZERO);
                let db = self.db.clone();
                let entries = root.torrents;
                let Ok(added) =
                    tokio::task::spawn_blocking(move || apply_v1_page(&db, entries)).await
                else {
                    break;
                };
                cycle.imported += added;
                lastsync = gotime::to_file_time_utc(last_update);
                if root.take != count as i64 {
                    break;
                }
            }
        }
        let db = self.db.clone();
        if let Ok(Err(e)) = tokio::task::spawn_blocking(move || db.save_changes_to_file_now()).await
        {
            tracing::warn!("sync: save: {e}");
        }
        write_int64_file(&last_path, lastsync);
        tracing::info!(
            "sync: end / {} (cycle added {} torrents in {:?})",
            gotime::format_rfc3339_utc(GoTime::now()),
            cycle.imported,
            started.elapsed()
        );
        cycle
    }

    /// Один цикл `RunSyncSpidr`: все коллекции с начала (`time=-1`,
    /// `spidr=true`), усечённые записи — `UpdatePeers`, полные — `importTorrent`.
    pub async fn spidr_cycle(&self, stop: &watch::Receiver<bool>) -> CycleReport {
        let mut cycle = CycleReport::default();
        match get_json::<SyncConf>(&self.http, &format!("{}/sync/conf", self.api)).await {
            Ok(c) if c.spidr => {}
            _ => {
                cycle.conf_error = true;
                return cycle;
            }
        }
        let started = Instant::now();
        tracing::info!(
            "sync_spidr: start / {}",
            gotime::format_rfc3339_utc(GoTime::now())
        );
        let mut lastsync: i64 = -1;
        let mut batch = 0;
        loop {
            batch += 1;
            let url = format!("{}/sync/fdb/torrents?time={lastsync}&spidr=true", self.api);
            let root = match get_json::<V2Root>(&self.http, &url).await {
                Ok(r) => r,
                Err(e) => {
                    tracing::warn!("sync_spidr: fetch error: {e}");
                    break;
                }
            };
            if root.collections.is_empty() || *stop.borrow() {
                break;
            }
            let last_file_time = root.collections[root.collections.len() - 1].value.file_time;
            let collections = root.collections.len();
            let db = self.db.clone();
            let page = root.collections;
            let Ok((stubs_total, added)) =
                tokio::task::spawn_blocking(move || apply_spidr_page(&db, page)).await
            else {
                break;
            };
            if stubs_total.stubs > 0 {
                tracing::info!(
                    "sync_spidr:   {} sid/pir stubs, {} changed, {} not found",
                    stubs_total.stubs,
                    stubs_total.changed,
                    stubs_total.not_found
                );
            }
            tracing::info!(
                "sync_spidr: [{batch}] time={lastsync} ({}) | {collections} collections, {added} torrents, nextread={}",
                format_file_time(lastsync),
                root.nextread
            );
            cycle.imported += added;
            cycle.stubs.add(stubs_total);
            lastsync = last_file_time;
            if !root.nextread {
                break;
            }
        }
        tracing::info!(
            "sync_spidr: end / {} (cycle added {} torrents in {:?})",
            gotime::format_rfc3339_utc(GoTime::now()),
            cycle.imported,
            started.elapsed()
        );
        cycle
    }
}

/// Озвучки записи, которую сервер прислал с дорожками. Своих `Data/tracks` у
/// клиента нет, а сервер мог посчитать озвучки до того, как узнал дорожки, и
/// тогда названий аудиодорожек в них нет: и Go, и C# добавляют `ffprobe` к уже
/// посчитанной записи. C# при загрузке считает заново всякую новую запись.
/// Полная запись каждый раз приходит со старыми озвучками и заменяет
/// сохранённую, поэтому пересчёт — при каждой загрузке, а не только при первой.
fn voices_from_tracks(t: &mut Torrent) {
    let tracks = t.get("ffprobe").and_then(Value::as_array);
    if tracks.is_some_and(|a| !a.is_empty()) {
        recompute_voices(t, None);
    }
}

/// `importCollection`: записи кладутся в бакет ключа коллекции как есть,
/// время индекса — сейчас (курсор у следующего клиента должен двигаться).
fn import_collection(db: &Db, key: &str, mut records: BTreeMap<String, Option<Torrent>>) {
    records.values_mut().flatten().for_each(voices_from_tracks);
    let Ok((mut bucket, guard)) = db.open_read_or_empty_locked(key) else {
        return;
    };
    bucket.extend(records.into_iter().map(|(url, t)| (url, t.map(Arc::new))));
    db.save_bucket_locked(&guard, key, bucket, GoTime::now());
}

/// `importTorrent`: ключ — из имени (или названия) и оригинала записи,
/// время индекса — `updateTime` записи, иначе сейчас.
fn import_torrent(db: &Db, mut t: Option<Torrent>, url: &str) {
    t.iter_mut().for_each(voices_from_tracks);
    let empty = Torrent::new();
    let r = t.as_ref().unwrap_or(&empty);
    let mut name = as_string(r.get("name"));
    if name.is_empty() {
        name = as_string(r.get("title"));
    }
    // Пустой оригинал `name_to_hash` и так берёт из имени.
    let key = name_to_hash(&name, &as_string(r.get("originalname")));
    if key.trim().is_empty() || key == ":" {
        return;
    }
    let url = if url.is_empty() {
        as_string(r.get("url")).into_owned()
    } else {
        url.to_string()
    };
    if url.is_empty() {
        return;
    }
    let mut ut = as_time(r.get("updateTime"));
    if ut.is_zero() {
        ut = GoTime::now();
    }
    let Ok((mut bucket, guard)) = db.open_read_or_empty_locked(&key) else {
        return;
    };
    bucket.insert(url, t.map(Arc::new));
    db.save_bucket_locked(&guard, &key, bucket, ut);
}

/// `UpdatePeers` C#: `sid` и `pir` усечённых записей — сохранённым записям
/// бакета `key`. Бакета нет — ни одна не найдена.
fn update_peers(db: &Db, key: &str, stubs: &[Torrent], filters: &Filters) -> StubReport {
    let mut report = StubReport {
        stubs: stubs.len(),
        ..StubReport::default()
    };
    if key.is_empty() || !db.has_key(key) {
        report.not_found = stubs.len();
        return report;
    }
    let Ok((mut bucket, guard)) = db.open_read_or_empty_locked(key) else {
        report.not_found = stubs.len();
        return report;
    };
    let attempt = db.config().tracks_attempt;
    for stub in stubs {
        let url = as_string(stub.get("url"));
        let Some(Some(t)) = (!url.is_empty())
            .then(|| bucket.get_mut(url.as_ref()))
            .flatten()
        else {
            report.not_found += 1;
            continue;
        };
        if filters.allowed(t) && set_peers(Arc::make_mut(t), stub, attempt) {
            report.changed += 1;
        }
    }
    if report.changed > 0 {
        db.save_bucket_locked(&guard, key, bucket, GoTime::now());
    }
    report
}

/// Одна коллекция v2: фильтры, усечённые записи, запись остальных.
fn apply_collection(db: &Db, col: Collection, report: &mut BatchReport) {
    let cfg = db.config();
    let filters = Filters {
        trackers: &cfg.sync_trackers,
        sport: cfg.sync_sport,
    };
    let mut to_import = BTreeMap::new();
    let mut stubs = Vec::new();
    for (url, t) in col.value.torrents.0 {
        if let Some(r) = &t {
            if is_sync_stub(r) {
                stubs.push(r.clone());
                continue;
            }
            if filters.tracker_excluded(r) {
                report.filtered_tracker += 1;
                continue;
            }
            if filters.sport_excluded(r) {
                report.filtered_sport += 1;
                continue;
            }
        }
        let url = if url.is_empty() {
            t.as_ref()
                .map(|r| as_string(r.get("url")).into_owned())
                .unwrap_or_default()
        } else {
            url
        };
        if url.is_empty() {
            continue;
        }
        to_import.insert(url, t);
    }
    if !stubs.is_empty() {
        report
            .stubs
            .add(update_peers(db, &col.key, &stubs, &filters));
    }
    if to_import.is_empty() {
        return;
    }
    report.imported += to_import.len();
    if col.key.is_empty() || col.key == ":" {
        for (url, t) in to_import {
            import_torrent(db, t, &url);
        }
    } else {
        import_collection(db, &col.key, to_import);
    }
}

/// Пачка v2 целиком (в потоке для блокирующих задач: бакеты читаются с диска).
fn apply_page(db: &Db, collections: Vec<Collection>) -> BatchReport {
    let mut report = BatchReport::default();
    for col in collections {
        apply_collection(db, col, &mut report);
    }
    report
}

/// Пачка spidr: усечённые записи — `UpdatePeers`, полные — `importTorrent`.
fn apply_spidr_page(db: &Db, collections: Vec<Collection>) -> (StubReport, usize) {
    let cfg = db.config();
    let filters = Filters {
        trackers: &cfg.sync_trackers,
        sport: cfg.sync_sport,
    };
    let mut total = StubReport::default();
    let mut added = 0;
    for col in collections {
        let mut stubs = Vec::new();
        let mut full = Vec::new();
        for (url, t) in col.value.torrents.0 {
            match t {
                Some(r) if is_sync_stub(&r) => stubs.push(r),
                t => full.push((url, t)),
            }
        }
        if !stubs.is_empty() {
            total.add(update_peers(db, &col.key, &stubs, &filters));
        }
        for (url, t) in full {
            import_torrent(db, t, &url);
            added += 1;
        }
    }
    (total, added)
}

/// Пачка v1: фильтры, затем `importTorrent`. Возвращает число записанных.
fn apply_v1_page(db: &Db, entries: Vec<V1Entry>) -> usize {
    let cfg = db.config();
    let filters = Filters {
        trackers: &cfg.sync_trackers,
        sport: cfg.sync_sport,
    };
    let mut added = 0;
    for entry in entries {
        if let Some(t) = &entry.value.0
            && (filters.tracker_excluded(t) || filters.sport_excluded(t))
        {
            continue;
        }
        import_torrent(db, entry.value.0, &entry.key);
        added += 1;
    }
    added
}

/// `SetPeers` (правило `sid`/`pir` из `MergeTorrent`): `ffprobe_tryingdata`
/// сбрасывается, когда сидов было 0, а стало 2 и больше.
fn set_peers(t: &mut Torrent, stub: &Torrent, tracks_attempt: i64) -> bool {
    let mut changed = false;
    let sid = as_int(stub.get("sid"));
    let pir = as_int(stub.get("pir"));
    if sid != as_int(t.get("sid")) {
        if as_int(t.get("sid")) == 0
            && sid >= 2
            && as_int(t.get("ffprobe_tryingdata")) >= tracks_attempt
            && tracks_attempt > 0
        {
            t.insert("ffprobe_tryingdata".into(), 0.into());
        }
        t.insert("sid".into(), sid.into());
        changed = true;
    }
    if pir != as_int(t.get("pir")) {
        t.insert("pir".into(), pir.into());
        changed = true;
    }
    changed
}

/// Итог пачки v2.
#[derive(Default, Debug)]
struct BatchReport {
    imported: usize,
    filtered_tracker: usize,
    filtered_sport: usize,
    stubs: StubReport,
}

/// Итог цикла.
#[derive(Default, Debug)]
pub struct CycleReport {
    pub imported: usize,
    pub stubs: StubReport,
    /// `/sync/conf` не ответил: цикл ничего не делал и ничего не записал.
    pub conf_error: bool,
    /// Остановка посреди цикла: состояние не записано.
    pub stopped: bool,
}

/// Пауза, которую прерывает остановка. `true` — остановка.
async fn sleep_or_stop(d: Duration, stop: &mut watch::Receiver<bool>) -> bool {
    if *stop.borrow() {
        return true;
    }
    tokio::select! {
        () = tokio::time::sleep(d) => *stop.borrow(),
        _ = stop.changed() => true,
    }
}

/// `RunSyncCron`: 20 с после запуска, затем цикл, затем пауза 60–300 с и
/// `timeSync` минут (не меньше 20).
pub async fn run_sync_cron(db: Arc<Db>, mut stop: watch::Receiver<bool>) {
    let Some(client) = SyncClient::from_config(db.clone()) else {
        return;
    };
    if sleep_or_stop(Duration::from_secs(20), &mut stop).await {
        return;
    }
    loop {
        let cycle = client.sync_cycle(&mut stop).await;
        if cycle.stopped {
            return;
        }
        let minutes = db.config().time_sync.max(20) as u64;
        let delay = Duration::from_secs(60 + random_below(240) + minutes * 60);
        if sleep_or_stop(delay, &mut stop).await {
            return;
        }
    }
}

/// `RunSyncSpidr`: если задан `syncapi` и включён `syncspidr` — цикл каждые
/// `timeSyncSpidr` минут (не меньше 20), первый тоже после паузы.
pub async fn run_sync_spidr(db: Arc<Db>, mut stop: watch::Receiver<bool>) {
    if !db.config().sync_spidr {
        return;
    }
    let Some(client) = SyncClient::from_config(db.clone()) else {
        return;
    };
    loop {
        let minutes = db.config().time_sync_spidr.max(20) as u64;
        if sleep_or_stop(Duration::from_secs(minutes * 60), &mut stop).await {
            return;
        }
        client.spidr_cycle(&stop).await;
    }
}

/// Случайное число секунд в `0..n` без отдельной зависимости.
fn random_below(n: u64) -> u64 {
    use std::hash::{BuildHasher, RandomState};
    RandomState::new().hash_one(Instant::now()) % n
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stubs_like_csharp() {
        let t = |v: Value| v.as_object().unwrap().clone();
        assert!(is_sync_stub(&t(
            serde_json::json!({"sid": 1, "pir": 2, "url": "u"})
        )));
        assert!(is_sync_stub(&t(
            serde_json::json!({"title": "", "types": [], "magnet": null})
        )));
        assert!(!is_sync_stub(&t(serde_json::json!({"types": ["movie"]}))));
        assert!(!is_sync_stub(&t(serde_json::json!({"types": "sport"}))));
        assert!(!is_sync_stub(&t(serde_json::json!({"trackerName": 7}))));
        assert!(!is_sync_stub(&t(serde_json::json!({"magnet": "m"}))));
    }

    #[test]
    fn peers_like_merge_torrent() {
        let t = |v: Value| v.as_object().unwrap().clone();
        let mut rec = t(serde_json::json!({"sid": 0, "pir": 1, "ffprobe_tryingdata": 3}));
        assert!(set_peers(
            &mut rec,
            &t(serde_json::json!({"sid": 2, "pir": 1})),
            3
        ));
        assert_eq!(rec["ffprobe_tryingdata"], 0);
        let mut rec = t(serde_json::json!({"sid": 0, "pir": 1, "ffprobe_tryingdata": 2}));
        assert!(set_peers(
            &mut rec,
            &t(serde_json::json!({"sid": 5, "pir": "1"})),
            3
        ));
        assert_eq!(rec["ffprobe_tryingdata"], 2);
        let mut rec = t(serde_json::json!({"sid": "5", "pir": 1.0}));
        assert!(!set_peers(
            &mut rec,
            &t(serde_json::json!({"sid": 5.9, "pir": 1})),
            3
        ));
        let mut rec = t(serde_json::json!({"sid": 1, "pir": 1, "ffprobe_tryingdata": 3}));
        assert!(set_peers(
            &mut rec,
            &t(serde_json::json!({"sid": 5, "pir": 1})),
            3
        ));
        assert_eq!(rec["ffprobe_tryingdata"], 3);
        let mut rec = t(serde_json::json!({"sid": 0, "pir": 1, "ffprobe_tryingdata": 5}));
        assert!(set_peers(
            &mut rec,
            &t(serde_json::json!({"sid": 3, "pir": 1})),
            0
        ));
        assert_eq!(rec["ffprobe_tryingdata"], 5);
        let mut rec = t(serde_json::json!({"sid": 4, "pir": 1}));
        assert!(set_peers(&mut rec, &t(serde_json::json!({})), 3));
        assert_eq!(
            (rec["sid"].clone(), rec["pir"].clone()),
            (0.into(), 0.into())
        );
    }

    /// `json.Unmarshal` в `time.Time` Go 1.26: строгая проверка отключена, и
    /// проходит всё, что принимает `time.Parse` с RFC 3339 (сверено с Go).
    #[test]
    fn json_time_like_go() {
        for (s, ok) in [
            ("2025-06-01T12:00:00Z", true),
            ("2025-06-01T12:00:00.5+03:00", true),
            ("2025-06-01T1:00:00Z", true),
            ("2025-06-01T12:00:00,5Z", true),
            ("2025-06-01T12:00:00+24:00", true),
            ("2025-06-01T12:00:00+23:60", true),
            ("2025-06-01T12:00:00+25:00", false),
            ("2025-06-01T12:00:00+23:61", false),
            ("2025-06-01 12:00:00Z", false),
            ("2025-06-01T12:00:00", false),
        ] {
            let mut t = JsonTime::default();
            let r = t.go_decode(&mut serde_json::Deserializer::from_str(&format!("\"{s}\"")));
            assert_eq!(r.is_ok(), ok, "{s}");
        }
    }

    #[test]
    fn parse_int_files_like_go() {
        assert_eq!(go_parse_int("777"), Some(777));
        assert_eq!(go_parse_int("+5"), Some(5));
        assert_eq!(go_parse_int("abc"), None);
        assert_eq!(go_parse_int("99999999999999999999"), None);
        assert_eq!(go_parse_int(""), None);
    }
}
