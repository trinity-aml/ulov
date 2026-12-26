//! Очередь анализа дорожек против эталона Go (`tests/golden/manager.json`,
//! генератор — `tools/server-golden`, `tracksgen`) и её отличия от Go — с
//! поддельным анализатором и остановленными часами tokio.

use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::future::BoxFuture;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::watch;
use tokio::time::Instant;
use ulov_config::Config;
use ulov_filedb::gotime::{self, GoTime};
use ulov_filedb::tracks::{self, FfStream, TracksDb};
use ulov_filedb::{Bucket, Db, as_int};
use ulov_tracks::Analyzer;
use ulov_tracks::manager::{Candidate, Manager, Record};

// ------------------------------------------------------------ эталон

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Golden {
    tracksatempt: i64,
    collect_seed: Seed,
    collect: Vec<Collect>,
    candidates: HashMap<String, GoCandidate>,
    process_now: String,
    process_seed: Seed,
    process: Vec<Process>,
    same_bucket_seed: Seed,
    same_bucket_results: Vec<String>,
    save_blocked: String,
    save: Vec<Save>,
    save_count: usize,
}

type Rows = BTreeMap<String, Value>;

#[derive(Deserialize)]
struct Seed {
    buckets: BTreeMap<String, Rows>,
    broken: Option<BTreeMap<String, String>>,
    master: Value,
    tracks: Option<BTreeMap<String, String>>,
}

#[derive(Deserialize)]
struct Collect {
    now: String,
    task: u8,
    urls: Vec<String>,
}

#[derive(Deserialize)]
struct GoCandidate {
    key: String,
    magnet: String,
    #[serde(default)]
    infohash: String,
    #[serde(default)]
    error: String,
    attempt: i64,
}

#[derive(Deserialize)]
struct Process {
    name: String,
    task: u8,
    tracks: bool,
    trackslog: bool,
    evercache: bool,
    cancel: bool,
    dirty: String,
    passes: Vec<Pass>,
}

#[derive(Clone, Deserialize)]
struct Pass {
    processed: usize,
    log: Vec<String>,
    buckets: BTreeMap<String, Rows>,
    touched: Vec<String>,
}

#[derive(Deserialize)]
struct Save {
    name: String,
    infohash: String,
    body: String,
    #[serde(rename = "parseError")]
    parse_error: bool,
    error: String,
    log: Vec<String>,
    file: String,
    content: String,
}

fn golden() -> Golden {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/golden/manager.json");
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

fn write_file(path: &Path, body: &[u8]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, body).unwrap();
}

fn gzip(v: &impl serde::Serialize) -> Vec<u8> {
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gz.write_all(&serde_json::to_vec(v).unwrap()).unwrap();
    gz.finish().unwrap()
}

impl Seed {
    fn write(&self, data: &Path) {
        for (key, rows) in &self.buckets {
            write_file(&ulov_filedb::bucket_path(data, 2, key), &gzip(rows));
        }
        for (key, body) in self.broken.iter().flatten() {
            write_file(&ulov_filedb::bucket_path(data, 2, key), body.as_bytes());
        }
        write_file(&data.join("masterDb.bz"), &gzip(&self.master));
        for (path, body) in self.tracks.iter().flatten() {
            write_file(&data.join("tracks").join(path), body.as_bytes());
        }
    }
}

// ------------------------------------------------------------ стенд

type Answer = Result<Vec<FfStream>, String>;

/// Анализатор, который отвечает тем, что скажет тест, и помнит вызовы: время,
/// infohash и magnet записей.
struct Fake {
    answer: Box<dyn Fn(String) -> BoxFuture<'static, Answer> + Send + Sync>,
    calls: Mutex<Vec<(Instant, String, Vec<String>)>>,
}

impl Fake {
    fn new<F>(answer: impl Fn(String) -> F + Send + Sync + 'static) -> Arc<Fake>
    where
        F: Future<Output = Answer> + Send + 'static,
    {
        Arc::new(Fake {
            answer: Box::new(move |hash| Box::pin(answer(hash))),
            calls: Mutex::default(),
        })
    }

    fn failing() -> Arc<Fake> {
        Fake::new(async |_| Err("native analyzer is not initialised".to_string()))
    }

    fn hashes(&self) -> Vec<String> {
        let calls = self.calls.lock().unwrap();
        calls.iter().map(|(_, hash, _)| hash.clone()).collect()
    }

    fn times(&self) -> Vec<Instant> {
        self.calls.lock().unwrap().iter().map(|c| c.0).collect()
    }
}

impl Analyzer for Fake {
    fn analyze<'a>(&'a self, infohash: &'a str, magnets: &'a [String]) -> BoxFuture<'a, Answer> {
        let call = (Instant::now(), infohash.to_owned(), magnets.to_vec());
        self.calls.lock().unwrap().push(call);
        (self.answer)(infohash.to_owned())
    }
}

struct Stand {
    data: PathBuf,
    db: Arc<Db>,
    tracks: Arc<TracksDb>,
    manager: Arc<Manager>,
    stop_tx: watch::Sender<bool>,
    stop: watch::Receiver<bool>,
    _dir: tempfile::TempDir,
}

fn config() -> Config {
    let mut cfg = Config::defaults();
    cfg.tracks = true;
    cfg.tracks_log = true;
    cfg.evercache.enable = false;
    cfg
}

fn stand(cfg: Config, analyzer: Arc<Fake>, seed: impl FnOnce(&Path)) -> Stand {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("Data");
    std::fs::create_dir_all(data.join("fdb")).unwrap();
    seed(&data);
    let db = Arc::new(Db::new(cfg, &data));
    db.rebuild_indexes().unwrap();
    let tracks = Arc::new(TracksDb::new(&data));
    tracks.load().unwrap();
    let manager = Manager::new(db.clone(), tracks.clone(), &data, analyzer);
    let (stop_tx, stop) = watch::channel(false);
    Stand {
        data,
        db,
        tracks,
        manager,
        stop_tx,
        stop,
        _dir: dir,
    }
}

impl Stand {
    async fn pass(&self, typetask: u8, now: GoTime) -> usize {
        let mut stop = self.stop.clone();
        self.manager.process_once(typetask, now, &mut stop).await
    }

    fn set(&self, change: impl FnOnce(&mut Config)) {
        let mut cfg = (*self.db.config()).clone();
        change(&mut cfg);
        self.db.set_config(cfg);
    }

    /// Строки `tracks.log`, время — под маской.
    fn log(&self) -> Vec<String> {
        let Ok(body) = std::fs::read_to_string(self.data.join("log/tracks.log")) else {
            return vec![];
        };
        assert!(body.ends_with('\n'), "{body}");
        body.split_inclusive('\n')
            .map(|l| {
                let (head, rest) = l.split_at("tracks: [00:00:00]".len());
                let digits: String = head
                    .chars()
                    .map(|c| if c.is_ascii_digit() { '0' } else { c })
                    .collect();
                assert_eq!(digits, "tracks: [00:00:00]", "{l}");
                format!("tracks: [TIME]{rest}")
            })
            .collect()
    }

    /// Журнал с `skip`-й строки, без общего начала и длительности прохода.
    fn messages(&self, skip: usize) -> Vec<String> {
        let log = self.log();
        log[skip..]
            .iter()
            .map(|l| l.trim_end().splitn(4, ' ').nth(3).unwrap())
            .map(|l| l.split(" (elapsed ").next().unwrap().to_owned())
            .collect()
    }

    /// Бакет с диска, после записи несохранённых.
    fn on_disk(&self, key: &str) -> Rows {
        self.db.flush_dirty_buckets();
        rows(Db::new(config(), &self.data).open_read(key).unwrap())
    }

    fn attempt(&self, key: &str, url: &str) -> i64 {
        as_int(
            self.db.open_read(key).unwrap()[url]
                .as_ref()
                .unwrap()
                .get("ffprobe_tryingdata"),
        )
    }
}

fn rows(b: Bucket) -> Rows {
    b.into_iter()
        .map(|(url, t)| {
            (
                url,
                t.map_or(Value::Null, |t| Value::Object(Arc::unwrap_or_clone(t))),
            )
        })
        .collect()
}

fn time(s: &str) -> GoTime {
    gotime::parse_rfc3339_strict(s).unwrap()
}

// ------------------------------------------------------------ отбор

/// Кандидаты Go с одним infohash — одна раздача: место — первого, попытки —
/// наибольшие.
fn grouped(g: &Golden, urls: &[String]) -> Vec<(Result<String, String>, i64, Vec<Record>)> {
    let mut out: Vec<(Result<String, String>, i64, Vec<Record>)> = Vec::new();
    for url in urls {
        let c = &g.candidates[url];
        let record = Record {
            key: c.key.clone(),
            url: url.clone(),
            magnet: c.magnet.clone(),
        };
        if c.infohash.is_empty() {
            out.push((Err(c.error.clone()), c.attempt, vec![record]));
        } else if let Some(same) = out.iter_mut().find(|o| o.0.as_ref() == Ok(&c.infohash)) {
            same.1 = same.1.max(c.attempt);
            same.2.push(record);
        } else {
            out.push((Ok(c.infohash.clone()), c.attempt, vec![record]));
        }
    }
    out
}

#[test]
fn candidates_like_go() {
    let g = golden();
    let s = stand(config(), Fake::failing(), |data| g.collect_seed.write(data));
    let mut shared = 0;
    for c in &g.collect {
        let queue = s.manager.collect_candidates(c.task, time(&c.now), &s.stop);
        let found: Vec<_> = queue
            .torrents()
            .map(|t| s.manager.candidate(t).unwrap())
            .map(|c: Candidate| (c.infohash.map_err(str::to_owned), c.attempt, c.records))
            .collect();
        let want = grouped(&g, &c.urls);
        assert_eq!(
            (queue.len(), queue.is_empty()),
            (want.len(), want.is_empty())
        );
        shared += want.iter().filter(|w| w.2.len() > 1).count();
        assert_eq!(found, want, "now={} task={}", c.now, c.task);
    }
    assert!(g.collect.len() == 42 && shared > 5, "{shared}");
}

// ------------------------------------------------------------ проходы

/// Сколько в проходе эталона лишних записей одной раздачи: shared1–shared3.
const REPEATS: usize = 2;

/// Журнал прохода Go в форме этого порта: из блоков одной раздачи остаётся
/// первый, с наименьшим остатком попыток; число собранных — без повторов.
/// Второе значение — сколько блоков убрано.
fn merge_log(log: &[String]) -> (Vec<String>, usize) {
    fn hash(line: &str) -> Option<&str> {
        let (_, rest) = line.split_once("нализ")?;
        rest.split([' ', '.']).find(|w| w.len() == 40)
    }
    let left = |line: &str| -> Option<i64> {
        let (_, rest) = line.split_once("Осталось ")?;
        rest.split(' ').next()?.parse().ok()
    };
    let mut fewest: HashMap<&str, i64> = HashMap::new();
    for l in log {
        if let (Some(h), Some(n)) = (hash(l), left(l)) {
            fewest.entry(h).and_modify(|m| *m = n.min(*m)).or_insert(n);
        }
    }
    let mut out: Vec<String> = Vec::new();
    let mut seen: Vec<&str> = Vec::new();
    let (mut dropped, mut skipping) = (0, false);
    for l in log {
        if l.contains("Начало анализа") {
            let h = hash(l).unwrap();
            skipping = seen.contains(&h);
            seen.push(h);
            dropped += usize::from(skipping);
        }
        if !skipping {
            out.push(match (hash(l), left(l)) {
                (Some(h), Some(n)) => l.replace(
                    &format!("Осталось {n} "),
                    &format!("Осталось {} ", fewest[h]),
                ),
                _ => l.clone(),
            });
        }
        skipping = skipping && !l.contains("Осталось");
    }
    for l in &mut out {
        if let Some((head, rest)) = l.clone().split_once(" collected ") {
            let (n, tail) = rest.split_once(' ').unwrap();
            let n = n.parse::<usize>().unwrap() - REPEATS;
            *l = format!("{head} collected {n} {tail}");
        }
    }
    (out, dropped)
}

/// Второй проход Go идёт от раздач, неудачных последними: неудача ставит им
/// `updateTime` «сейчас». Здесь порядок прежний — как в первом проходе.
fn in_order_of(first: &[String], log: Vec<String>) -> Vec<String> {
    // Раздача в журнале — строка об ошибке magnet или начало анализа и всё до
    // следующей.
    let starts = |l: &String| l.contains("Начало анализа") || l.contains("Ошибка парсинга");
    let end = log.len() - 1;
    let head = log.iter().position(starts).unwrap();
    let mut blocks: Vec<&[String]> = log[head..end].chunk_by(|_, b| !starts(b)).collect();
    blocks.sort_by_key(|b| first.iter().position(|l| *l == b[0]).unwrap());
    [&log[..head], &blocks.concat(), &log[end..]].concat()
}

/// Проход цикла `from` как проход цикла `to`: раздачи у них одинаковые, а
/// отличаются номером цикла в именах, хешах и времени.
fn as_task(pass: &Pass, seeds: &BTreeMap<String, Rows>, from: u8, to: u8) -> Pass {
    let (from, to) = (from.to_string(), to.to_string());
    let mut text = serde_json::to_string(&(&pass.log, &pass.buckets, &pass.touched)).unwrap();
    for t in seeds.values().flat_map(BTreeMap::values) {
        let (title, magnet) = (t["title"].as_str().unwrap(), t["magnet"].as_str().unwrap());
        let Some(twin) = title.strip_prefix(&format!("task{from}/")) else {
            continue;
        };
        let twin = seeds
            .values()
            .flat_map(BTreeMap::values)
            .find(|t| t["title"] == format!("task{to}/{twin}"))
            .unwrap();
        let twin = tracks::info_hash_from_magnet(twin["magnet"].as_str().unwrap());
        if let (Some(a), Some(b)) = (tracks::info_hash_from_magnet(magnet), twin) {
            text = text
                .replace(&a, &b)
                .replace(&a.to_uppercase(), &b.to_uppercase());
        }
    }
    for name in ["task", "[task:", "typetask="] {
        text = text.replace(&format!("{name}{from}"), &format!("{name}{to}"));
    }
    let (log, buckets, touched) = serde_json::from_str(&text).unwrap();
    Pass {
        processed: pass.processed,
        log,
        buckets,
        touched,
    }
}

/// Бакеты после прохода Go в форме этого порта: `updateTime` прежний, а у
/// записей одной раздачи, которым Go записал попытку, она наибольшая.
fn merge_buckets(seed: &Seed, after: &BTreeMap<String, Rows>) -> BTreeMap<String, Rows> {
    let hash = |t: &Value| tracks::info_hash_from_magnet(t["magnet"].as_str().unwrap());
    let changed = |key: &str, url: &str, t: &Value| {
        t["ffprobe_tryingdata"] != seed.buckets[key][url]["ffprobe_tryingdata"]
    };
    let mut most: HashMap<String, i64> = HashMap::new();
    for (key, rows) in after {
        for (url, t) in rows.iter().filter(|(url, t)| changed(key, url, t)) {
            assert_eq!(t["updateTime"], "NOW", "{url}");
            let n = t["ffprobe_tryingdata"].as_i64().unwrap();
            let e = most.entry(hash(t).unwrap()).or_insert(n);
            *e = n.max(*e);
        }
    }
    let mut out = seed.buckets.clone();
    for (key, rows) in after {
        for (url, t) in rows {
            let mut t = t.clone();
            if changed(key, url, &t) {
                t["ffprobe_tryingdata"] = most[&hash(&t).unwrap()].into();
            }
            t["updateTime"] = seed.buckets[key][url]["updateTime"].clone();
            out.get_mut(key).unwrap().insert(url.clone(), t);
        }
    }
    out
}

#[tokio::test(start_paused = true)]
async fn passes_like_go() {
    let g = golden();
    let now = time(&g.process_now);
    let by_name = |name: &str| g.process.iter().find(|p| p.name == name).unwrap();
    for p in &g.process {
        let mut cfg = config();
        assert_eq!(cfg.tracks_attempt, g.tracksatempt);
        (cfg.tracks, cfg.tracks_log, cfg.evercache.enable) = (p.tracks, p.trackslog, p.evercache);
        let fake = Fake::failing();
        let s = stand(cfg, fake.clone(), |data| g.process_seed.write(data));
        if !p.dirty.is_empty() {
            let mut bucket = s.db.open_read(&p.dirty).unwrap();
            for t in bucket.values_mut().flatten() {
                Arc::make_mut(t).insert("sid".into(), 77.into());
            }
            s.db.save_bucket(&p.dirty, bucket, time("2026-03-01T00:00:00Z"));
        }
        let index = s.db.master_entries();
        let index_file = std::fs::read(s.data.join("masterDb.bz")).unwrap();
        // С кэшем бакетов попытка Go остаётся на диске, а следующий проход
        // берёт бакет из кэша, и число не растёт. Здесь — как без кэша.
        let mut passes = if p.evercache {
            assert_eq!(p.passes[0].log, p.passes[1].log, "у Go попытки выросли");
            vec![
                by_name("task2").passes[0].clone(),
                by_name("task2").passes[1].clone(),
            ]
        } else {
            p.passes.clone()
        };
        // У старых раздач (typetask 4) Go после неудачи меняет updateTime, и они
        // уходят в typetask 5: второй проход пуст. Здесь время прежнее, и второй
        // проход — такой же, как у typetask 5.
        if p.name == "task4" {
            assert_eq!(passes[1].processed, 2);
            passes[1] = as_task(&by_name("task5").passes[1], &g.process_seed.buckets, 5, 4);
        }
        let mut logged = 0;
        for (i, want) in passes.iter().enumerate() {
            let what = format!("{} проход {i}", p.name);
            let called = fake.hashes().len();
            if p.cancel {
                let stop = s.stop_tx.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    stop.send(true).unwrap();
                });
            }
            let processed = s.pass(p.task, now).await;

            let (mut log, dropped) = merge_log(&want.log);
            if i == 1 {
                log = in_order_of(&merge_log(&passes[0].log).0, log);
            }
            let repeats = if want.processed == 0 { 0 } else { REPEATS };
            assert_eq!(processed, want.processed - repeats, "{what}");
            let ours = s.log();
            if p.trackslog {
                assert_eq!(dropped, repeats, "{what}");
                // У Go пауз нет, а здесь между раздачами 2–5 с.
                let mut lines = ours[logged..].to_vec();
                let last = lines.last_mut().unwrap();
                if let Some((head, minutes)) = last.clone().split_once(" (elapsed ") {
                    let seconds = minutes.trim_end_matches("m)\n").parse::<f64>().unwrap() * 60.0;
                    let n = processed as f64;
                    assert!(
                        (n * 2.0 - 3.0..=n * 5.0 + 3.0).contains(&seconds),
                        "{what}: {last}"
                    );
                    *last = format!("{head} (elapsed 0.0m)\n");
                }
                assert_eq!(lines, log, "{what}");
            } else {
                assert!(want.log.is_empty() && ours.is_empty(), "{what}");
            }
            logged = ours.len();

            let hashes = fake.hashes().split_off(called);
            let mut unique = hashes.clone();
            unique.sort();
            unique.dedup();
            assert_eq!(
                hashes.len(),
                unique.len(),
                "{what}: раздача анализировалась дважды"
            );

            // Индекс не меняется ни в памяти, ни на диске, хотя Go поднимает
            // время каждого бакета с неудачей.
            assert_eq!(s.db.master_entries(), index, "{what}");
            assert_eq!(
                std::fs::read(s.data.join("masterDb.bz")).unwrap(),
                index_file,
                "{what}"
            );
            assert_eq!(want.touched.is_empty(), want.buckets.is_empty(), "{what}");

            let expected = merge_buckets(&g.process_seed, &want.buckets);
            for (key, rows) in &expected {
                let got = s.on_disk(key);
                if *key != p.dirty {
                    assert_eq!(got, *rows, "{what}: {key}");
                    continue;
                }
                // Go следом за файлом с первой попыткой пишет несохранённую
                // версию бакета, где её ещё нет: попытка раздачи new пропала.
                let plain = &by_name("task2").passes[0].buckets;
                let kept = &merge_buckets(&g.process_seed, plain)[key];
                assert_eq!(got.len(), kept.len());
                for (url, t) in &got {
                    let mut want_row = kept[url].clone();
                    want_row["sid"] = 77.into();
                    // Качество, сезоны и прочее дописывает SaveBucket.
                    for (field, v) in want_row.as_object().unwrap() {
                        assert_eq!(t[field], *v, "{url}: {field}");
                    }
                    let lost = want.buckets[key][url]["ffprobe_tryingdata"]
                        != plain[key][url]["ffprobe_tryingdata"];
                    assert_eq!(lost, url == "http://task2/new", "{url}");
                }
            }
        }
    }
}

/// Дубли одной раздачи в одном бакете: у Go неудача каждого дубля прибавляет
/// попытку случайному из них, здесь попытка одна и записана обоим.
#[tokio::test(start_paused = true)]
async fn an_attempt_goes_to_every_record() {
    let g = golden();
    assert_eq!(g.same_bucket_results, ["1 2", "2 1", "2 2"]);
    let fake = Fake::failing();
    let s = stand(config(), fake.clone(), |data| {
        g.same_bucket_seed.write(data)
    });
    assert_eq!(s.pass(2, time(&g.process_now)).await, 1);
    let calls = fake.calls.lock().unwrap();
    let magnet = |url: &str| {
        let t = &g.same_bucket_seed.buckets["same:bucket"][url];
        t["magnet"].as_str().unwrap().to_owned()
    };
    // Анализатор знает трекеры обеих записей, новая — первой.
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].2, [magnet("http://a"), magnet("http://b")]);
    assert_eq!(s.attempt("same:bucket", "http://a"), 2);
    assert_eq!(s.attempt("same:bucket", "http://b"), 2);
}

// ------------------------------------------------------------ запись дорожек

#[test]
fn saved_tracks_like_go() {
    let g = golden();
    let s = stand(config(), Fake::failing(), |data| {
        write_file(
            &data.join("tracks").join(&g.save_blocked),
            b"a file, not a directory",
        );
    });
    let mut logged = 0;
    for (i, want) in g.save.iter().enumerate() {
        let name = &want.name;
        let mut body = want.body.clone().into_bytes();
        while let Some(at) = body.windows(9).position(|w| w == b"%BADUTF8%") {
            body.splice(at..at + 9, *b"\xf0\x9f\x98");
        }
        let parsed = tracks::parse_model(&body);
        assert_eq!(parsed.is_err(), want.parse_error, "{name}: {parsed:?}");
        let Ok(streams) = parsed else { continue };
        let task = (i % 5 + 1) as u8;
        let saved = s.manager.save_track_results(&streams, &want.infohash, task);
        // У Go ошибка каталога — с путём (`mkdir Data/tracks/bb: …`).
        let reason = want.error.rsplit(": ").next().unwrap();
        match saved {
            Ok(()) => assert_eq!(want.error, "", "{name}"),
            Err(e) if want.error.starts_with("mkdir ") => {
                assert_eq!(ulov_filedb::go_errno_text(&e), reason, "{name}");
            }
            Err(e) => assert_eq!(e.to_string(), want.error, "{name}"),
        }
        let log = s.log();
        let expected: Vec<String> = want
            .log
            .iter()
            .map(|l| match l.split_once("mkdir ") {
                Some((head, _)) => format!("{head}{reason}\n"),
                None => l.clone(),
            })
            .collect();
        assert_eq!(log[logged..], expected, "{name}");
        logged = log.len();
        if !want.file.is_empty() {
            let file = std::fs::read(s.data.join("tracks").join(&want.file)).unwrap();
            assert_eq!(String::from_utf8(file).unwrap(), want.content, "{name}");
            // Записанное читается обратно тем же.
            assert_eq!(
                s.tracks.get_by_info_hash(want.infohash.trim()),
                Some(streams),
                "{name}"
            );
        }
    }
    assert_eq!(s.tracks.count(), g.save_count);
    let fresh = TracksDb::new(&s.data);
    assert_eq!(fresh.load().unwrap(), g.save_count, "остались лишние файлы");
}

// ------------------------------------------------------------ отличия от Go

const NOW: &str = "2026-03-31T12:00:00Z";

fn hash(n: u8) -> String {
    format!("{n:02x}").repeat(20)
}

fn magnet(n: u8) -> String {
    format!(
        "magnet:?xt=urn:btih:{}&tr=http://bt/announce?passkey=SECRET{n}",
        hash(n)
    )
}

/// Раздача возраста typetask 2; чем больше `n`, тем раньше она в очереди.
fn torrent(n: u8) -> Value {
    json!({
        "title": format!("t{n}"), "sid": 1, "types": ["movie"], "magnet": magnet(n),
        "createTime": "2026-03-20T00:00:00Z", "updateTime": format!("2026-03-21T00:00:{n:02}Z"),
    })
}

/// Бакеты `b:<n>` с раздачей `http://<n>` в каждом.
fn seeded(torrents: &[(u8, Value)]) -> impl FnOnce(&Path) + use<> {
    let buckets: BTreeMap<String, Rows> = torrents
        .iter()
        .map(|(n, t)| {
            (
                format!("b:{n}"),
                Rows::from([(format!("http://{n}"), t.clone())]),
            )
        })
        .collect();
    let info = json!({"updateTime": "2026-03-21T00:00:00Z", "fileTime": 134184384000000000i64});
    let master = buckets.keys().map(|k| (k.clone(), info.clone())).collect();
    let seed = Seed {
        buckets,
        broken: None,
        master: Value::Object(master),
        tracks: None,
    };
    move |data| seed.write(data)
}

fn plain(n: std::ops::RangeInclusive<u8>) -> impl FnOnce(&Path) {
    seeded(&n.map(|n| (n, torrent(n))).collect::<Vec<_>>())
}

fn audio(language: &str) -> Vec<FfStream> {
    vec![FfStream {
        codec_type: "audio".into(),
        tags: Some(tracks::FfTags {
            language: language.into(),
            ..Default::default()
        }),
        ..Default::default()
    }]
}

#[tokio::test(start_paused = true)]
async fn tracks_are_saved_and_not_asked_again() {
    // Вторая раздача: анализ без ошибки и без дорожек — тоже неудача.
    let fake = Fake::new(async |h| Ok(if h == hash(2) { vec![] } else { audio("rus") }));
    let s = stand(config(), fake.clone(), plain(1..=2));
    assert_eq!(s.pass(2, time(NOW)).await, 2);
    assert_eq!(fake.hashes(), [hash(2), hash(1)]);
    assert_eq!(s.tracks.get_by_info_hash(&hash(1)), Some(audio("rus")));
    assert_eq!(
        (s.attempt("b:1", "http://1"), s.attempt("b:2", "http://2")),
        (0, 1)
    );
    let (h1, h2) = (hash(1), hash(2));
    let log = s.messages(0);
    assert_eq!(
        log[2..7],
        [
            format!("Начало анализа треков для {h2}."),
            format!("Анализ треков для {h2} без результата. Осталось 4 попыток."),
            format!("Начало анализа треков для {h1}."),
            "Обнаружены аудио дорожки на языках: rus".to_owned(),
            format!("Анализ треков для {h1} успешно завершен!"),
        ]
    );
    // Дорожки есть — раздача в отборе остаётся, но не анализируется.
    assert_eq!(s.pass(2, time(NOW)).await, 1);
    assert_eq!(fake.hashes()[2..], [hash(2)]);
    assert!(s.messages(log.len())[1].contains("collected 2 "));
}

/// Дорожки, которые за время прохода записал соседний цикл, второй раз не
/// ищутся.
#[tokio::test(start_paused = true)]
async fn tracks_of_another_loop_are_noticed() {
    let fake = Fake::new(async |_| {
        tokio::time::sleep(Duration::from_secs(600)).await;
        Err("no peers".to_string())
    });
    let s = stand(config(), fake.clone(), plain(1..=2));
    let tracks = s.tracks.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(300)).await;
        tracks.put(&hash(1), &audio("eng")).unwrap();
    });
    assert_eq!(s.pass(2, time(NOW)).await, 1);
    assert_eq!(fake.hashes(), [hash(2)]);
}

#[tokio::test(start_paused = true)]
async fn an_unwritable_file_is_not_an_attempt() {
    let fake = Fake::new(async |_| Ok(audio("rus")));
    let s = stand(config(), fake, |data| {
        plain(1..=1)(data);
        write_file(&data.join("tracks").join(&hash(1)[..2]), b"a file");
    });
    assert_eq!(s.pass(2, time(NOW)).await, 0);
    assert_eq!(s.attempt("b:1", "http://1"), 0);
    assert_eq!(
        s.messages(3),
        [
            "Ошибка при сохранении данных в файл: not a directory",
            "end typetask=2"
        ]
    );
}

/// Правка парсера, сделанная во время анализа, остаётся, и попытка — вместе с
/// ней.
#[tokio::test(start_paused = true)]
async fn a_change_during_the_analysis_is_kept() {
    let db: Arc<std::sync::OnceLock<Arc<Db>>> = Arc::default();
    let shared = db.clone();
    let fake = Fake::new(move |h| {
        let db = shared.get().unwrap().clone();
        async move {
            let n = h[..2].parse::<u8>().unwrap();
            let (key, url) = (format!("b:{n}"), format!("http://{n}"));
            let mut bucket = db.open_read(&key).unwrap();
            let t = bucket.get_mut(&url).unwrap();
            match n {
                1 => drop(Arc::make_mut(t.as_mut().unwrap()).insert("sid".into(), 50.into())),
                // Раздачу перезалили: попытка не про неё.
                2 => drop(
                    Arc::make_mut(t.as_mut().unwrap()).insert("magnet".into(), magnet(9).into()),
                ),
                // Раздачу удалили, а бакет остался.
                3 => {
                    let t = bucket.remove(&url).unwrap();
                    bucket.insert("http://other".into(), t);
                }
                _ => *t = None,
            }
            db.save_bucket(&key, bucket, time("2026-03-31T11:00:00Z"));
            Err("no peers".into())
        }
    });
    let s = stand(config(), fake, plain(1..=4));
    db.set(s.db.clone()).ok().unwrap();
    assert_eq!(s.pass(2, time(NOW)).await, 4);
    for from_disk in [false, true] {
        let read = |key: &str| {
            if from_disk {
                s.on_disk(key)
            } else {
                rows(s.db.open_read(key).unwrap())
            }
        };
        let one = &read("b:1")["http://1"];
        assert_eq!(
            (&one["sid"], &one["ffprobe_tryingdata"]),
            (&json!(50), &json!(1))
        );
        let two = &read("b:2")["http://2"];
        assert_eq!(
            (&two["magnet"], two.get("ffprobe_tryingdata")),
            (&json!(magnet(9)), None)
        );
        assert_eq!(read("b:3").keys().collect::<Vec<_>>(), ["http://other"]);
        assert_eq!(read("b:3")["http://other"].get("ffprobe_tryingdata"), None);
        assert_eq!(read("b:4")["http://4"], Value::Null);
    }
}

/// Между отбором и анализом — до 30 дней: раздача берётся из базы такой, какая
/// она к своей очереди. Пропавшая не считается ни обработанной, ни неудачной.
#[tokio::test(start_paused = true)]
async fn the_queue_reads_torrents_when_their_turn_comes() {
    let fake = Fake::failing();
    // У шестой раздачи две записи в одном бакете и третья — в другом.
    let twin = |updated: &str| {
        let mut t = torrent(6);
        t["updateTime"] = updated.into();
        t
    };
    let s = stand(config(), fake.clone(), |data| {
        let mut all: Vec<_> = (1..=7).map(|n| (n, torrent(n))).collect();
        all[6].1 = twin("2026-03-21T00:00:01Z");
        seeded(&all)(data);
        let path = ulov_filedb::bucket_path(data, 2, "b:6");
        let two = json!({"http://6": torrent(6), "http://6b": twin("2026-03-21T00:00:02Z")});
        write_file(&path, &gzip(&two));
    });
    let queue = s.manager.collect_candidates(2, time(NOW), &s.stop);
    let sizes: Vec<_> = queue.torrents().map(<[_]>::len).collect();
    assert_eq!((queue.len(), sizes), (6, vec![3, 1, 1, 1, 1, 1]));

    let change = |n: u8, change: &dyn Fn(&mut Bucket)| {
        let key = format!("b:{n}");
        let mut bucket = s.db.open_read(&key).unwrap();
        change(&mut bucket);
        s.db.save_bucket(&key, bucket, time("2026-03-31T11:00:00Z"));
    };
    let set = |n: u8, field: &str, value: Value| {
        change(n, &|b| {
            let t = b.get_mut(&format!("http://{n}")).unwrap().as_mut().unwrap();
            Arc::make_mut(t).insert(field.into(), value.clone());
        });
    };
    let pass = {
        let (manager, mut stop) = (s.manager.clone(), s.stop.clone());
        tokio::spawn(async move { manager.process_once(2, time(NOW), &mut stop).await })
    };
    // Отбор уже кончился, идёт пауза перед первой раздачей.
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(s.messages(0)[1].contains("collected 6 "));
    let fresh = format!("{}&tr=udp://new", magnet(1));
    set(1, "magnet", json!(fresh));
    set(1, "ffprobe_tryingdata", json!(3));
    set(2, "magnet", json!(magnet(9)));
    change(3, &|b| {
        let t = b.remove("http://3").unwrap();
        b.insert("http://other".into(), t);
    });
    change(4, &|b| drop(b.insert("http://4".into(), None)));
    std::fs::write(s.db.path_db("b:5"), b"broken").unwrap();
    // Из трёх записей шестой одна пропала, у другой больше попыток.
    change(6, &|b| drop(b.remove("http://6b")));
    set(7, "ffprobe_tryingdata", json!(0));

    assert_eq!(pass.await.unwrap(), 2);
    assert_eq!(fake.hashes(), [hash(6), hash(1)]);
    let calls = fake.calls.lock().unwrap();
    assert_eq!(calls[0].2, [magnet(6), magnet(6)]);
    assert_eq!(calls[1].2, [fresh]);
    assert_eq!(s.attempt("b:1", "http://1"), 4);
    assert_eq!(s.attempt("b:2", "http://2"), 0);
    assert_eq!(s.attempt("b:3", "http://other"), 0);
    assert_eq!(s.attempt("b:6", "http://6"), 1);
    assert_eq!(s.attempt("b:7", "http://7"), 1);
    // О пропавших журнал молчит.
    assert_eq!(s.messages(2).len(), 2 * 3 + 1);
}

/// Бакет, который не читается к концу анализа, проходу не мешает.
#[tokio::test(start_paused = true)]
async fn an_attempt_that_cannot_be_written_is_skipped() {
    let fake = Fake::new(async |_| {
        tokio::time::sleep(Duration::from_secs(100)).await;
        Err("no peers".to_string())
    });
    let s = stand(config(), fake, plain(1..=2));
    let path = s.db.path_db("b:2");
    let (tx, stop) = (s.stop_tx.clone(), s.stop.clone());
    let manager = s.manager.clone();
    let pass = tokio::spawn(async move {
        let mut stop = stop;
        manager.process_once(2, time(NOW), &mut stop).await
    });
    tokio::time::sleep(Duration::from_secs(50)).await;
    std::fs::write(&path, b"broken").unwrap();
    assert_eq!(pass.await.unwrap(), 2);
    assert_eq!(s.attempt("b:1", "http://1"), 1);
    assert_eq!(std::fs::read(&path).unwrap(), b"broken");
    drop(tx);
}

/// Настройки действуют сразу: Go читает их один раз, при запуске.
#[tokio::test(start_paused = true)]
async fn settings_are_read_on_every_step() {
    let fake = Fake::new(async |_| {
        tokio::time::sleep(Duration::from_secs(100)).await;
        Err("no peers".to_string())
    });
    let s = Arc::new(stand(config(), fake.clone(), plain(1..=4)));
    let other = s.clone();
    tokio::spawn(async move {
        // Во время первого анализа: предел попыток — 7, журнал выключен.
        tokio::time::sleep(Duration::from_secs(50)).await;
        other.set(|c| (c.tracks_attempt, c.tracks_log) = (7, false));
        // Во время второго — снова включён.
        tokio::time::sleep(Duration::from_secs(100)).await;
        other.set(|c| c.tracks_log = true);
        // Во время третьего выключается сам анализ.
        tokio::time::sleep(Duration::from_secs(105)).await;
        other.set(|c| c.tracks = false);
    });
    assert_eq!(s.pass(2, time(NOW)).await, 3);
    assert_eq!(fake.hashes(), [hash(4), hash(3), hash(2)]);
    let (h2, h3, h4) = (hash(2), hash(3), hash(4));
    assert!(s.log().last().unwrap().contains("(elapsed 5."));
    assert_eq!(
        s.messages(0),
        [
            "start typetask=2".to_owned(),
            "typetask=2 collected 4 torrents to process".to_owned(),
            format!("Начало анализа треков для {h4}."),
            "Анализ треков завершился с ошибкой: no peers".to_owned(),
            format!("Анализ треков для {h3} без результата. Осталось 6 попыток."),
            format!("Начало анализа треков для {h2}."),
            "Анализ треков завершился с ошибкой: no peers".to_owned(),
            format!("Анализ треков для {h2} без результата. Осталось 6 попыток."),
            "end typetask=2 Tracks off in settings".to_owned(),
            "end typetask=2".to_owned(),
        ]
    );
}

/// Остановка: ни строки в журнал, ни попытки, и сразу.
#[tokio::test(start_paused = true)]
async fn a_stop_is_not_an_attempt() {
    // В паузе перед раздачей, посреди анализа, в паузе перед второй.
    for (at, analyzed, processed) in [(1, 0, 0), (60, 1, 0), (1001, 1, 1)] {
        let fake = Fake::new(async |_| {
            tokio::time::sleep(Duration::from_secs(998)).await;
            Err("no peers".to_string())
        });
        let s = stand(config(), fake.clone(), plain(1..=2));
        if at == 60 {
            // У второй дорожки уже есть: проход кончается и на ней.
            s.tracks.put(&hash(1), &audio("rus")).unwrap();
        }
        let start = Instant::now();
        // Анализ начинается через 2–5 с: последняя остановка — через секунду
        // после него.
        let (stop, calls) = (s.stop_tx.clone(), fake.clone());
        tokio::spawn(async move {
            if at > 1000 {
                tokio::time::sleep(Duration::from_secs(10)).await;
                let first = calls.times()[0];
                tokio::time::sleep_until(first + Duration::from_secs(999)).await;
            } else {
                tokio::time::sleep(Duration::from_secs(at)).await;
            }
            stop.send(true).unwrap();
        });
        assert_eq!(s.pass(2, time(NOW)).await, processed, "{at}");
        assert_eq!(fake.hashes().len(), analyzed, "{at}");
        assert_eq!(s.attempt("b:2", "http://2"), processed as i64, "{at}");
        let took = start.elapsed().as_secs();
        assert!((at..at + 6).contains(&took), "{at}: {took}");
        // Начало прохода, отбор, начало анализа, ошибка, попытка — и всё.
        assert_eq!(s.log().len(), 2 + analyzed + 2 * processed, "{at}");
    }
    // Остановка до отбора: базу никто не обходит.
    let s = stand(config(), Fake::failing(), plain(1..=2));
    s.stop_tx.send(true).unwrap();
    assert!(
        s.manager
            .collect_candidates(2, time(NOW), &s.stop)
            .is_empty()
    );
    assert_eq!(s.pass(2, time(NOW)).await, 0);
    assert_eq!(s.messages(0), ["start typetask=2"]);
}

/// Анализатор сам считает время на раздачу; сколько бы вызов ни простоял в
/// очереди к нему, попытка пишется только по его ответу. Предел прохода: цикл 2
/// — 10 дней, 3–5 — 30, у первого его нет.
#[tokio::test(start_paused = true)]
async fn waiting_for_the_analyzer_is_not_an_attempt() {
    let day = Duration::from_secs(24 * 60 * 60);
    for (task, created, updated, analyzed) in [
        (1, "2026-03-31T01:00:00Z", "2026-03-31T01:00:00Z", 6),
        (2, "2026-03-20T00:00:00Z", "2026-03-20T00:00:00Z", 2),
        (3, "2025-12-20T00:00:00Z", "2025-12-20T00:00:00Z", 5),
        (4, "2020-12-20T00:00:00Z", "2020-12-20T00:00:00Z", 5),
        (5, "2020-12-20T00:00:00Z", "2026-03-20T00:00:00Z", 5),
    ] {
        let fake = Fake::new(move |_| async move {
            tokio::time::sleep(day * 7).await;
            Err("no peers".to_string())
        });
        let torrents: Vec<(u8, Value)> = (1..=6)
            .map(|n| {
                let mut t = torrent(n);
                t["createTime"] = created.into();
                t["updateTime"] = updated.into();
                (n, t)
            })
            .collect();
        let s = stand(config(), fake.clone(), seeded(&torrents));
        let (stop, manager) = (s.stop.clone(), s.manager.clone());
        let pass = tokio::spawn(async move {
            let mut stop = stop;
            manager.process_once(task, time(NOW), &mut stop).await
        });
        tokio::time::sleep(day * 6).await;
        // Время обновления у всех одно, поэтому порядок — по ключу.
        assert_eq!(s.attempt("b:1", "http://1"), 0, "{task}");
        assert_eq!(fake.hashes(), [hash(1)], "{task}");
        assert_eq!(pass.await.unwrap(), analyzed, "{task}");
        assert_eq!(fake.hashes().len(), analyzed, "{task}");
        assert_eq!(s.attempt("b:1", "http://1"), i64::from(task != 1), "{task}");
        assert_eq!(
            s.messages(0).last().unwrap(),
            &format!("end typetask={task}")
        );
    }
}

/// Между раздачами — от 2 до 5 секунд, и каждый раз по-разному.
#[tokio::test(start_paused = true)]
async fn pauses_between_torrents() {
    let fake = Fake::failing();
    let s = stand(config(), fake.clone(), plain(1..=40));
    let start = Instant::now();
    assert_eq!(s.pass(2, time(NOW)).await, 40);
    let times = fake.times();
    let mut pauses = vec![times[0] - start];
    pauses.extend(times.windows(2).map(|w| w[1] - w[0]));
    // Часы tokio считают миллисекундами, с округлением вверх.
    let range = Duration::from_millis(2000)..=Duration::from_millis(5001);
    assert!(pauses.iter().all(|p| range.contains(p)), "{pauses:?}");
    let spread = *pauses.iter().max().unwrap() - *pauses.iter().min().unwrap();
    assert!(spread > Duration::from_secs(1), "{pauses:?}");
}

/// Ключ учётной записи из magnet в журнал не попадает, даже если анализатор
/// назвал magnet в тексте ошибки.
#[tokio::test(start_paused = true)]
async fn the_log_never_shows_a_magnet() {
    let fake = Fake::new(async |_| Err(format!("parse {:?}: no peers", magnet(1))));
    let s = stand(config(), fake, |data| {
        let mut bad = torrent(2);
        bad["magnet"] = "magnet:?dn=x&tr=http://bt/announce?passkey=SECRET2".into();
        seeded(&[(1, torrent(1)), (2, bad)])(data);
    });
    assert_eq!(s.pass(2, time(NOW)).await, 2);
    let log = s.log().concat();
    assert!(!log.contains("SECRET"), "{log}");
    assert!(log.contains("parse \"<magnet>\": no peers"), "{log}");
}

/// Время прохода `run_loop`, в секундах от запуска, без паузы перед раздачей:
/// у каждого цикла одна раздача его возраста, и анализ её всегда неудачен.
async fn loop_times(task: u8, cfg: Config, run: Duration, change: impl FnOnce(&Stand)) -> Vec<u64> {
    let now = GoTime::now();
    let ago = |days: i64| gotime::format_rfc3339_utc(gotime::add_date(now, 0, -days));
    let (created, updated) =
        [(0, 0), (10, 10), (100, 100), (1000, 1000), (1000, 1)][usize::from(task) - 1];
    let mut t = torrent(1);
    t["createTime"] = ago(created).into();
    t["updateTime"] = ago(updated).into();
    let fake = Fake::failing();
    let s = stand(cfg, fake.clone(), seeded(&[(1, t)]));
    let start = Instant::now();
    let running = tokio::spawn(s.manager.clone().run_loop(task, s.stop.clone()));
    tokio::time::sleep(run / 2).await;
    change(&s);
    tokio::time::sleep(run / 2).await;
    s.stop_tx.send(true).unwrap();
    let stopping = Instant::now();
    running.await.unwrap();
    assert_eq!(stopping.elapsed(), Duration::ZERO, "остановка не сразу");
    fake.times()
        .iter()
        .map(|t| (*t - start).as_secs())
        .collect()
}

/// `times` — с точностью до паузы перед каждой раздачей (2–5 с), которая
/// сдвигает и все следующие проходы.
fn close(times: &[u64], want: &[u64]) {
    let fits = |(i, (t, w)): (usize, (&u64, &u64))| {
        let n = i as u64 + 1;
        (w + 2 * n..=w + 5 * n + 1).contains(t)
    };
    assert!(
        times.len() == want.len() && times.iter().zip(want).enumerate().all(fits),
        "{times:?}, а не {want:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn loops_run_on_schedule() {
    let hours = |h: u64| Duration::from_secs(h * 3600);
    let mut cfg = config();
    // Первый цикл — через 20 с и дальше раз в task1 минут, остальные — через
    // task0 и номер цикла минут, и первый проход тоже.
    (cfg.tracks_interval.task0, cfg.tracks_interval.task1) = (100, 30);
    close(
        &loop_times(1, cfg.clone(), hours(1), |_| ()).await,
        &[20, 1820],
    );
    for task in 2..=5u8 {
        let every = 60 * (100 + u64::from(task));
        let times = loop_times(task, cfg.clone(), hours(4), |_| ()).await;
        close(&times, &[20 + every, 20 + 2 * every]);
    }
    // tracksmod: 1 — без третьего и четвёртого; другие значения — все.
    for (tracks_mod, without) in [(1, vec![3, 4]), (2, vec![])] {
        cfg.tracks_mod = tracks_mod;
        for task in 1..=5u8 {
            let times = loop_times(task, cfg.clone(), hours(3), |_| ()).await;
            assert_eq!(
                times.is_empty(),
                without.contains(&task),
                "{tracks_mod} {task}"
            );
        }
    }
    // Пауза не меньше минуты, даже если в конфиге ноль или меньше.
    cfg.tracks_mod = 0;
    for minutes in [0, -5, 1] {
        cfg.tracks_interval.task1 = minutes;
        let times = loop_times(1, cfg.clone(), Duration::from_secs(170), |_| ()).await;
        close(&times, &[20, 80, 140]);
    }
    cfg.tracks_interval.task1 = i64::MAX;
    assert_eq!(loop_times(1, cfg.clone(), hours(1), |_| ()).await.len(), 1);
    cfg.tracks_interval.task0 = i64::MAX;
    assert_eq!(loop_times(2, cfg.clone(), hours(1), |_| ()).await.len(), 0);
}

/// Анализ, включённый в `init.yaml` на ходу, начинается без перезапуска, и
/// новая пауза действует со следующего прохода.
#[tokio::test(start_paused = true)]
async fn loops_follow_the_live_config() {
    let mut cfg = config();
    cfg.tracks = false;
    cfg.tracks_interval.task1 = 10;
    let times = loop_times(1, cfg, Duration::from_secs(3600), |s| {
        // Выключенный цикл базу не обходит и в журнал не пишет.
        assert!(s.log().is_empty());
        s.set(|c| {
            c.tracks = true;
            c.tracks_interval.task1 = 20;
        });
    })
    .await;
    // Выключенный цикл спит по 10 минут: 20, 620, 1220; на 1820 — уже включён.
    close(&times, &[1820, 3020]);
}

/// Остановка до первого прохода.
#[tokio::test(start_paused = true)]
async fn loops_stop_at_once() {
    let s = stand(config(), Fake::failing(), plain(1..=1));
    let start = Instant::now();
    let running = tokio::spawn(s.manager.clone().run_loop(1, s.stop.clone()));
    tokio::time::sleep(Duration::from_secs(5)).await;
    s.stop_tx.send(true).unwrap();
    running.await.unwrap();
    assert_eq!(start.elapsed(), Duration::from_secs(5));
    assert!(s.log().is_empty());
}
