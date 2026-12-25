//! Сверка `/dev/*` с jacred-go: `tests/golden/dev.json` построен
//! `tools/server-golden` (`devgen`). Каталог `tests/golden/dev/seed` с метками
//! `DAYn` в именах снимков копируется с настоящими датами, затем те же запросы
//! по тому же порядку; после каждого сверяются код, тело и состояние `Data`:
//! список файлов `fdb/`, `backup/` и `masterDb*`, содержимое бакетов и индекс.
//! Маски — как у генератора (описаны в `tools/server-golden/dev.go`).
//!
//! Осознанные отличия, которые видны в эталоне:
//! - `fixknabennames` у Go дописывает « | трекер» к названию, где он уже есть.
//!   Ожидание строится из эталона, в названиях knaben повтор хвоста убирается.
//! - Раздача aniliberty озвучена AniLiberty, и язык её — русский (`VOICE_TRACKERS`
//!   в `ulov-filedb`); Go студию этого трекера не знает. В бакеты, которые
//!   шаг записал заново, эта озвучка добавляется.

use std::collections::BTreeMap;
use std::io::Read;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use axum::http::{HeaderMap, Method, StatusCode};
use regex::Regex;
use serde::Deserialize;
use serde_json::{Map, Value};
use ulov_filedb::gotime;
use ulov_filedb::tracks::TracksDb;
use ulov_filedb::{Db, GoTime};
use ulov_server::{Request, Server, VersionInfo};

#[derive(Deserialize)]
struct Golden {
    config: String,
    #[serde(rename = "fakeBody")]
    fake_body: String,
    #[serde(rename = "cleanTitles")]
    clean_titles: Vec<[String; 2]>,
    initial: State,
    steps: Vec<Step>,
}

#[derive(Deserialize, Clone, PartialEq, Debug)]
struct State {
    files: Vec<String>,
    buckets: BTreeMap<String, Value>,
    master: BTreeMap<String, [String; 2]>,
}

#[derive(Deserialize, Default)]
struct Delta {
    files: Option<Vec<String>>,
    #[serde(default)]
    buckets: BTreeMap<String, Value>,
    master: Option<BTreeMap<String, [String; 2]>>,
}

#[derive(Deserialize)]
struct Step {
    name: String,
    url: String,
    #[serde(default)]
    remote: String,
    status: u16,
    body: String,
    #[serde(default)]
    unordered: bool,
    #[serde(default)]
    unstable: bool,
    delta: Option<Delta>,
}

fn golden() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden")
}

/// `time.Now().AddDate(0, 0, -n).Format("02-01-2006")`.
fn date(n: i64) -> String {
    let today = jiff::Timestamp::now()
        .to_zoned_datetime(jiff::tz::TimeZone::system())
        .date();
    let d = today.checked_sub(jiff::Span::new().days(n)).unwrap();
    format!("{:02}-{:02}-{:04}", d.day(), d.month(), d.year())
}

fn tokens(s: &str) -> String {
    (0..=9)
        .rev()
        .fold(s.to_owned(), |s, n| s.replace(&format!("DAY{n}"), &date(n)))
}

fn untokens(s: &str) -> String {
    (0..=9).fold(s.to_owned(), |s, n| s.replace(&date(n), &format!("DAY{n}")))
}

fn copy_seed(src: &Path, dst: &Path) {
    std::fs::create_dir_all(dst).unwrap();
    for e in std::fs::read_dir(src).unwrap() {
        let e = e.unwrap();
        let to = dst.join(tokens(&e.file_name().to_string_lossy()));
        if e.file_type().unwrap().is_dir() {
            copy_seed(&e.path(), &to);
        } else {
            std::fs::copy(e.path(), to).unwrap();
        }
    }
}

static CORRUPT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"filedb: (DATA\S*) (?:is not readable as gzip|holds invalid JSON): (?:[^"\\]|\\.)*"#,
    )
    .unwrap()
});
static CONN_ERR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#""stdClient":\{"error":"(?:[^"\\]|\\.)+"\}"#).unwrap());
static PREVIEW: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#""cookiePreview":"(?:[^"\\]|\\.)*""#).unwrap());

fn mask_body(body: &str, data: &Path, fake: &str) -> String {
    let body = body.replace(&data.display().to_string(), "DATA");
    let body = untokens(&body.replace(fake, "FAKE"));
    let body = CORRUPT.replace_all(&body, "filedb: $1 CORRUPT");
    let body = CONN_ERR.replace_all(&body, r#""stdClient":{"error":"ERR"}"#);
    PREVIEW
        .replace_all(&body, r#""cookiePreview":"PREVIEW""#)
        .into_owned()
}

/// `devMaskTime` генератора: время прогона — `NOW`, сутки назад
/// (`resetchecktime`) — `DAYAGO`; время данных (до 2026 года) — как есть.
fn mask_time(t: GoTime, offset: i32) -> Option<&'static str> {
    if gotime::year_at(t, offset) < 2026 {
        return None;
    }
    let age = GoTime::now().unix_nanos() - t.unix_nanos();
    const HOUR: i128 = 3_600_000_000_000;
    Some(if age < 12 * HOUR {
        "NOW"
    } else if age < 36 * HOUR {
        "DAYAGO"
    } else {
        "OLD"
    })
}

fn mask_value(v: &mut Value) {
    match v {
        Value::Object(m) => m.values_mut().for_each(mask_value),
        Value::Array(a) => a.iter_mut().for_each(mask_value),
        Value::String(s) => {
            if let Some((t, off)) = gotime::parse_rfc3339_zoned(s)
                && let Some(m) = mask_time(t, off)
            {
                *s = m.into();
            }
        }
        _ => {}
    }
}

fn gunzip(b: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    flate2::read::GzDecoder::new(b).read_to_end(&mut out).ok()?;
    Some(out)
}

fn dump(data: &Path) -> State {
    fn walk(dir: &Path, rel: &str, st: &mut State) {
        let mut ents: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap())
            .collect();
        ents.sort_by_key(|e| e.file_name());
        if ents.is_empty() && !rel.is_empty() {
            st.files.push(untokens(&format!("{rel}/")));
        }
        for e in ents {
            let name = e.file_name().to_string_lossy().into_owned();
            let r = if rel.is_empty() {
                name.clone()
            } else {
                format!("{rel}/{name}")
            };
            let top = r.split('/').next().unwrap();
            if !(top == "fdb" || top == "backup" || top.starts_with("masterDb")) {
                continue;
            }
            if e.file_type().unwrap().is_dir() {
                walk(&e.path(), &r, st);
                continue;
            }
            st.files.push(untokens(&r));
            if r.starts_with("fdb/") && !r.ends_with(".corrupt") {
                let raw = std::fs::read(e.path()).unwrap();
                let v = gunzip(&raw)
                    .and_then(|b| {
                        serde_json::Deserializer::from_slice(&b)
                            .into_iter()
                            .next()?
                            .ok()
                    })
                    .map(|mut v: Value| {
                        mask_value(&mut v);
                        v
                    })
                    .unwrap_or_else(|| Value::String("UNREADABLE".into()));
                st.buckets.insert(r, v);
            }
        }
    }
    let mut st = State {
        files: Vec::new(),
        buckets: BTreeMap::new(),
        master: BTreeMap::new(),
    };
    walk(data, "", &mut st);
    st.files.sort();
    let raw = gunzip(&std::fs::read(data.join("masterDb.bz")).unwrap()).unwrap();
    let master: Map<String, Value> = serde_json::from_slice(&raw).unwrap();
    for (k, v) in master {
        let ut = v["updateTime"].as_str().unwrap();
        let (t, off) = gotime::parse_rfc3339_zoned(ut).unwrap();
        let entry = if let Some(m) = mask_time(t, off) {
            [m.to_owned(), m.to_owned()]
        } else {
            [gotime::format_rfc3339_nano(t), v["fileTime"].to_string()]
        };
        st.master.insert(k, entry);
    }
    st
}

/// Название knaben с повтором хвоста « | трекер» (так его пишет Go) — без повтора.
fn knaben_title_as_rust(v: &mut Value) {
    let Value::Object(bucket) = v else { return };
    for rec in bucket.values_mut() {
        let Value::Object(t) = rec else { continue };
        if t.get("trackerName").and_then(Value::as_str) != Some("knaben") {
            continue;
        }
        let Some(Value::String(title)) = t.get_mut("title") else {
            continue;
        };
        if let Some(i) = title.rfind(" | ")
            && title[..i].ends_with(&title[i..])
        {
            title.truncate(i);
        }
    }
}

/// Раздачи aniliberty без озвучек (так их пишет Go) — с озвучкой трекера.
fn aniliberty_voice_as_rust(v: &mut Value) -> usize {
    let Value::Object(bucket) = v else { return 0 };
    let mut n = 0;
    for t in bucket.values_mut().filter_map(Value::as_object_mut) {
        if t["trackerName"] == "aniliberty" {
            assert!(!t.contains_key("voices") && !t.contains_key("languages"));
            t.insert("voices".into(), serde_json::json!(["AniLiberty"]));
            t.insert("languages".into(), serde_json::json!(["rus"]));
            n += 1;
        }
    }
    n
}

/// Отличие от Go: `updatedetails` не трогает запись, в которой ничего не поменялось,
/// а у Go «сейчас» получает каждая. Прежнее время таких записей (бакет и адрес).
#[derive(Default)]
struct Kept(BTreeMap<(String, String), Value>);

impl Kept {
    fn find(&mut self, path: &str, old: Option<&Value>, new: &Value) {
        let without_time = |t: &Value| {
            let mut t = t.clone();
            t.as_object_mut().map(|m| m.remove("updateTime"));
            t
        };
        for (url, t) in new.as_object().unwrap() {
            if let Some(was) = old.and_then(|b| b.get(url))
                && without_time(was) == without_time(t)
            {
                self.0
                    .insert((path.into(), url.clone()), was["updateTime"].clone());
            }
        }
    }

    fn apply(&self, path: &str, bucket: &mut Value) {
        for (url, t) in bucket.as_object_mut().unwrap() {
            if let Some(time) = self.0.get(&(path.into(), url.clone())) {
                t["updateTime"] = time.clone();
            }
        }
    }

    /// Ни одна запись бакета не поменялась: его файл и время в индексе прежние.
    fn whole(&self, path: &str, bucket: &Value) -> bool {
        let mut urls = bucket.as_object().unwrap().keys();
        urls.all(|u| self.0.contains_key(&(path.into(), u.clone())))
    }
}

fn sort_arrays(v: &mut Value) {
    match v {
        Value::Array(a) => {
            a.iter_mut().for_each(sort_arrays);
            a.sort_by_key(|x| x.to_string());
        }
        Value::Object(m) => m.values_mut().for_each(sort_arrays),
        _ => {}
    }
}

/// Выборки (`sample`) при числе находок больше размера выборки у Go случайны:
/// от них остаётся длина.
fn sample_lengths(v: &mut Value) {
    match v {
        Value::Object(m) => {
            for (k, x) in m.iter_mut() {
                match x {
                    Value::Array(a) if k == "sample" => *x = Value::from(a.len()),
                    _ => sample_lengths(x),
                }
            }
        }
        Value::Array(a) => a.iter_mut().for_each(sample_lengths),
        _ => {}
    }
}

fn load() -> Golden {
    serde_json::from_slice(&std::fs::read(golden().join("dev.json")).unwrap()).unwrap()
}

/// `bitruapi.CleanTitleForSearch`, которую берёт `/dev/fixbitrunames`.
#[test]
fn clean_title_for_search_like_go() {
    let bad: Vec<String> = load()
        .clean_titles
        .iter()
        .filter_map(|[input, go]| {
            let rust = ulov_cron::bitru::clean_title_for_search(input);
            (&rust != go).then(|| format!("{input:?}: {rust:?}, у Go {go:?}"))
        })
        .collect();
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

async fn fake_site(body: String) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = axum::Router::new().fallback(move || {
        let body = body.clone();
        async move { (StatusCode::FORBIDDEN, body) }
    });
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

#[tokio::test(flavor = "multi_thread")]
async fn dev_answers_like_go() {
    let g = load();
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("Data");
    copy_seed(&golden().join("dev/seed"), &data);
    // Пустых каталогов (каталог на месте бакета, каталог без файла) git не
    // хранит: они есть только в списке файлов эталона.
    for dir in g.initial.files.iter().filter_map(|f| f.strip_suffix('/')) {
        std::fs::create_dir_all(data.join(tokens(dir))).unwrap();
    }
    let fake = fake_site(g.fake_body.clone()).await;
    let (cfg, warnings) = ulov_config::parse(&g.config.replace("FAKE", &fake));
    assert!(warnings.is_empty(), "{warnings:?}");
    let db = Arc::new(Db::new(cfg.clone(), &data));
    db.rebuild_indexes().unwrap();
    let tracks = Arc::new(TracksDb::new(&data));
    tracks.load().unwrap();
    // Как main: дорожки нужны и `save_bucket`.
    db.set_tracks(tracks.clone());
    let version = VersionInfo {
        version: "dev".into(),
        git_sha: "unknown".into(),
        git_branch: "unknown".into(),
        build_date: String::new(),
    };
    let s = Server::new(cfg, db.clone(), tracks, version);
    s.set_work_dir(tmp.path());
    let bucket_path = |key: &str| {
        let path = db.path_db(key);
        let path = path.strip_prefix(&data).unwrap();
        path.to_str().unwrap().to_owned()
    };

    let mut kept = Kept::default();
    let mut kept_keys = Vec::new();
    let mut expected = g.initial.clone();
    assert_eq!(dump(&data), expected, "начальное состояние");
    let mut failures = Vec::new();
    let mut aniliberty = 0;
    for step in &g.steps {
        let remote: IpAddr = match step.remote.as_str() {
            "" => "127.0.0.1".parse().unwrap(),
            r => r.rsplit_once(':').unwrap().0.parse().unwrap(),
        };
        let req = Request::from_target(
            Method::GET,
            &tokens(&step.url),
            HeaderMap::new(),
            Some(remote),
        )
        .unwrap();
        let resp = s.handle(req).await;
        let body = mask_body(&String::from_utf8_lossy(&resp.body), &data, &fake);
        let mut want_body = step.body.clone();
        if resp.status != step.status {
            failures.push(format!(
                "{}: код {} вместо {}\n  {body}",
                step.name, resp.status, step.status
            ));
        }
        if step.unordered || step.unstable {
            let parse = |b: &str| -> Value { serde_json::from_str(b).unwrap_or(Value::Null) };
            let (mut got, mut want) = (parse(&body), parse(&step.body));
            if step.unstable {
                sample_lengths(&mut got);
                sample_lengths(&mut want);
            }
            sort_arrays(&mut got);
            sort_arrays(&mut want);
            if got != want {
                failures.push(format!(
                    "{}: тело (без учёта порядка)\n  rust: {body}\n  go:   {}",
                    step.name, step.body
                ));
            }
        }
        if let Some(d) = &step.delta {
            if let Some(f) = &d.files {
                expected.files.clone_from(f);
            }
            for (p, v) in &d.buckets {
                if v == "REMOVED" {
                    expected.buckets.remove(p);
                } else {
                    let mut v = v.clone();
                    knaben_title_as_rust(&mut v);
                    aniliberty += aniliberty_voice_as_rust(&mut v);
                    if step.name == "updatedetails" {
                        kept.find(p, expected.buckets.get(p), &v);
                    }
                    kept.apply(p, &mut v);
                    expected.buckets.insert(p.clone(), v);
                }
            }
        }
        if step.name == "updatedetails" {
            let buckets = &step.delta.as_ref().unwrap().buckets;
            let rows: usize = buckets.values().map(|b| b.as_object().unwrap().len()).sum();
            let updated = rows - kept.0.len();
            want_body = format!("{{\"ok\":true,\"updated\":{updated}}}\n");
            assert!(updated > 0 && !kept.0.is_empty());
        }
        if !(step.unordered || step.unstable) && body != want_body {
            failures.push(format!(
                "{}: тело\n  rust: {body}\n  go:   {want_body}",
                step.name
            ));
        }
        if let Some(m) = step.delta.as_ref().and_then(|d| d.master.as_ref()) {
            let before = std::mem::replace(&mut expected.master, m.clone());
            if step.name == "updatedetails" {
                for (key, time) in &mut expected.master {
                    let path = bucket_path(key);
                    if let Some(b) = expected.buckets.get(&path)
                        && kept.whole(&path, b)
                    {
                        *time = before[key].clone();
                        kept_keys.push(key.clone());
                    }
                }
            }
        }
        if step.name == "resetchecktime" {
            // Здесь бакет меняется всегда; у Go «сейчас» в индексе уже стояло.
            for key in &kept_keys {
                expected
                    .master
                    .insert(key.clone(), ["NOW".into(), "NOW".into()]);
            }
        }
        let got = dump(&data);
        if got != expected {
            let mut diff = Vec::new();
            if got.files != expected.files {
                diff.push(format!(
                    "  файлы: лишние {:?}, нет {:?}",
                    got.files
                        .iter()
                        .filter(|f| !expected.files.contains(f))
                        .collect::<Vec<_>>(),
                    expected
                        .files
                        .iter()
                        .filter(|f| !got.files.contains(f))
                        .collect::<Vec<_>>()
                ));
            }
            for (k, v) in &expected.master {
                if got.master.get(k) != Some(v) {
                    diff.push(format!(
                        "  индекс {k}: rust {:?}, go {v:?}",
                        got.master.get(k)
                    ));
                }
            }
            for k in got
                .master
                .keys()
                .filter(|k| !expected.master.contains_key(*k))
            {
                diff.push(format!("  индекс {k}: лишний"));
            }
            for (p, v) in &expected.buckets {
                if got.buckets.get(p) != Some(v) {
                    diff.push(format!(
                        "  бакет {p}:\n    rust {}\n    go   {v}",
                        got.buckets.get(p).map_or("нет".into(), Value::to_string)
                    ));
                }
            }
            for p in got
                .buckets
                .keys()
                .filter(|p| !expected.buckets.contains_key(*p))
            {
                diff.push(format!("  бакет {p}: лишний"));
            }
            failures.push(format!("{}: состояние\n{}", step.name, diff.join("\n")));
            // Дальше сверяется с тем, что есть: одна ошибка не тянет за собой все.
            expected = got;
        }
    }
    assert!(aniliberty > 0, "в эталоне нет раздач aniliberty");
    assert!(
        failures.is_empty(),
        "{} расхождений:\n{}",
        failures.len(),
        failures.join("\n")
    );
}
