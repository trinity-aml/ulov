//! Очередь анализа дорожек — порт `tracks/manager.go` jacred-go.
//!
//! Пять циклов, у каждого свой возраст раздач: 1 — созданные за сутки, 2 — за
//! месяц, 3 — за год, 4 — старше года и давно не обновлявшиеся, 5 — старше
//! года, но обновлённые за месяц. Проход отбирает раздачи без дорожек, от
//! новых к старым, и по одной отдаёт их [`Analyzer`]. Дорожки ложатся в
//! `Data/tracks`, а неудача прибавляет записи попытку (`ffprobe_tryingdata`):
//! после `tracksatempt` попыток раздачу больше не берут. В первом цикле попытки
//! не считаются, как в Go: у свежей раздачи сиды ещё появятся.
//!
//! Осознанные отличия от Go:
//! - **Раздача анализируется один раз за проход**, на скольких бы трекерах она
//!   ни лежала (как `GroupBy` в C#). Анализатор получает magnet всех её
//!   записей-кандидатов, то есть трекеры каждой, а неудача пишет попытку каждой.
//!   Место в очереди — по самой новой записи, число попыток — наибольшее. Go
//!   качает её заново для каждой записи, а попытку пишет случайной записи
//!   бакета с тем же infohash.
//! - Настройки читаются из живого конфига на каждом шаге (как в C#); Go
//!   работает с тем, что было при запуске.
//! - **Ожидание очереди к анализатору попытку не тратит.** В Go 10 минут на
//!   раздачу идут вместе с ожиданием соседних циклов: пока один анализирует,
//!   у остальных время кончается, и попытка записывается раздаче, до которой
//!   дело не дошло.
//! - Остановка прерывает паузу и анализ сразу, и попытка не записывается (Go
//!   записывает).
//! - Попытка пишется без `updateTime` и через несохранённую версию бакета
//!   ([`Db::set_ffprobe_attempt`]).
//! - Порядок раздач с одним временем постоянный; в Go это обход карты.
//! - **Очередь прохода не хранит строк базы** ([`Queued`]): magnet, адрес и число
//!   попыток читаются из бакета, когда до раздачи дошла очередь. Проход живёт до
//!   30 дней, а раздач в нём на большой базе больше миллиона: со строками это был
//!   гигабайт. Заодно анализ видит нынешние magnet и попытки. Раздача, которой в
//!   базе больше нет, пропускается.

use std::collections::HashMap;
use std::hash::{BuildHasher, DefaultHasher, Hash, Hasher, RandomState};
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::watch;
use tokio::task::spawn_blocking;
use tokio::time::Instant;
use ulov_filedb::gotime::{self, GoTime};
use ulov_filedb::tracks::{FfStream, TracksDb, parse_info_hash, the_bad};
use ulov_filedb::{
    Bucket, Db, Key, Torrent, as_int, as_string, as_string_slice, go_errno_text, torrent_time,
};

use crate::{Analyzer, parse_hash};

/// Пауза после запуска.
const START_DELAY: Duration = Duration::from_secs(20);
const DAY: Duration = Duration::from_secs(24 * 60 * 60);

type InfoHash = [u8; 20];

/// Запись базы в очереди прохода: 48 байт, ключ — общий с индексом.
#[derive(Debug, Clone)]
pub struct Queued {
    key: Key,
    /// Хеш адреса ([`url_id`]).
    url: u64,
    /// `None` — в magnet нет infohash.
    infohash: Option<InfoHash>,
    /// С этой записи начинается следующая раздача.
    first: bool,
}

// Их миллионы, и живут они до 30 дней.
const _: () = assert!(size_of::<Queued>() <= 48);

/// Очередь прохода: записи по раздачам, от новых к старым.
#[derive(Debug, Default)]
pub struct Queue(Box<[Queued]>);

impl Queue {
    /// Записи каждой раздачи.
    pub fn torrents(&self) -> impl Iterator<Item = &[Queued]> {
        self.0.chunk_by(|_, next| !next.first)
    }

    pub fn len(&self) -> usize {
        self.0.iter().filter(|q| q.first).count()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

fn url_id(url: &str) -> u64 {
    let mut h = DefaultHasher::new();
    url.hash(&mut h);
    h.finish()
}

fn hash_text(infohash: &InfoHash) -> String {
    infohash.iter().map(|b| format!("{b:02x}")).collect()
}

/// Раздача, у которой ещё нет дорожек.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    /// Infohash или почему его нет в magnet: такая раздача только попадает в
    /// журнал, как в Go.
    pub infohash: Result<String, &'static str>,
    /// Сколько попыток уже было — наибольшее из записей.
    pub attempt: i64,
    /// Записи с этим infohash, от новых к старым.
    pub records: Vec<Record>,
}

/// Запись базы: бакет, адрес раздачи и её magnet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub key: String,
    pub url: String,
    pub magnet: String,
}

pub struct Manager {
    db: Arc<Db>,
    tracks: Arc<TracksDb>,
    log_dir: PathBuf,
    analyzer: Arc<dyn Analyzer>,
}

impl Manager {
    pub fn new(
        db: Arc<Db>,
        tracks: Arc<TracksDb>,
        data_dir: impl Into<PathBuf>,
        analyzer: Arc<dyn Analyzer>,
    ) -> Arc<Manager> {
        Arc::new(Manager {
            db,
            tracks,
            log_dir: data_dir.into().join("log"),
            analyzer,
        })
    }

    /// `RunLoop`: проходы одного возраста до остановки. Первый проход первого
    /// цикла — через 20 с после запуска, остальных — после паузы
    /// `tracksinterval`. При выключенных `tracks` проход пропускается.
    pub async fn run_loop(self: Arc<Self>, typetask: u8, mut stop: watch::Receiver<bool>) {
        if stopped_during(START_DELAY, &mut stop).await {
            return;
        }
        let mut first_run = typetask == 1;
        loop {
            if !first_run && stopped_during(self.interval(typetask), &mut stop).await {
                return;
            }
            first_run = false;
            let cfg = self.db.config();
            if !cfg.tracks || (cfg.tracks_mod == 1 && matches!(typetask, 3 | 4)) {
                continue;
            }
            self.process_once(typetask, GoTime::now(), &mut stop).await;
        }
    }

    /// Пауза между проходами. Не меньше минуты: Go с нулевым `task1` крутит
    /// цикл без остановки, и при выключенных `tracks` тоже.
    fn interval(&self, typetask: u8) -> Duration {
        let interval = &self.db.config().tracks_interval;
        let minutes = match typetask {
            1 => interval.task1,
            _ => interval.task0.saturating_add(i64::from(typetask)),
        };
        Duration::from_secs(minutes.max(1).unsigned_abs().saturating_mul(60))
    }

    /// `ProcessOnce`: один проход; возвращает, сколько раздач обработано.
    pub async fn process_once(
        self: &Arc<Self>,
        typetask: u8,
        now: GoTime,
        stop: &mut watch::Receiver<bool>,
    ) -> usize {
        self.log(typetask, &format!("start typetask={typetask}"));
        let start = Instant::now();
        let queue = {
            let (manager, stop) = (self.clone(), stop.clone());
            spawn_blocking(move || manager.collect_candidates(typetask, now, &stop))
                .await
                .unwrap_or_default()
        };
        if *stop.borrow() {
            return 0;
        }
        self.log(
            typetask,
            &format!(
                "typetask={typetask} collected {} torrents to process",
                queue.len()
            ),
        );
        let limit = match typetask {
            1 => Duration::MAX,
            2 => 10 * DAY,
            _ => 30 * DAY,
        };
        let mut processed = 0;
        for torrent in queue.torrents() {
            if !self.db.config().tracks {
                self.log(
                    typetask,
                    &format!("end typetask={typetask} Tracks off in settings"),
                );
                break;
            }
            if start.elapsed() > limit {
                break;
            }
            if *stop.borrow() {
                return processed;
            }
            if self.has_tracks(torrent).await {
                continue;
            }
            if stopped_during(random_delay(), stop).await {
                return processed;
            }
            let candidate = {
                let (manager, torrent) = (self.clone(), torrent.to_vec());
                spawn_blocking(move || manager.candidate(&torrent)).await
            };
            let Ok(Some(candidate)) = candidate else {
                continue;
            };
            if self.add(&candidate, typetask, stop).await {
                processed += 1;
            }
        }
        self.log(
            typetask,
            &format!(
                "end typetask={typetask} (elapsed {:.1}m)",
                start.elapsed().as_secs_f64() / 60.0
            ),
        );
        processed
    }

    /// Дорожки уже есть: их мог записать и соседний цикл. Файл, который не
    /// разбирается, не считается.
    async fn has_tracks(&self, torrent: &[Queued]) -> bool {
        let Some(infohash) = torrent[0].infohash else {
            return false;
        };
        let tracks = self.tracks.clone();
        spawn_blocking(move || tracks.get_by_info_hash(&hash_text(&infohash)).is_some())
            .await
            .unwrap_or(false)
    }

    /// `Add`: анализ одной раздачи. `false` — остановка или дорожки не
    /// записались на диск.
    async fn add(
        self: &Arc<Self>,
        candidate: &Candidate,
        typetask: u8,
        stop: &mut watch::Receiver<bool>,
    ) -> bool {
        let infohash = match &candidate.infohash {
            Ok(h) => h.clone(),
            Err(e) => {
                self.log(typetask, &format!("Ошибка парсинга magnet-ссылки: {e}"));
                return true;
            }
        };
        self.log(typetask, &format!("Начало анализа треков для {infohash}."));
        let magnets: Vec<String> = candidate.records.iter().map(|r| r.magnet.clone()).collect();
        let result = tokio::select! {
            // Анализ, который сорвала сама остановка, — не попытка.
            biased;
            _ = stop.wait_for(|s| *s) => return false,
            r = self.analyzer.analyze(&infohash, &magnets) => r,
        };
        match result {
            Ok(streams) if !streams.is_empty() => {
                let (manager, hash) = (self.clone(), infohash.clone());
                let saved =
                    spawn_blocking(move || manager.save_track_results(&streams, &hash, typetask))
                        .await
                        .is_ok_and(|r| r.is_ok());
                if saved {
                    self.log(
                        typetask,
                        &format!("Анализ треков для {infohash} успешно завершен!"),
                    );
                }
                return saved;
            }
            Ok(_) => {}
            Err(mut e) => {
                // В magnet бывает личный ключ трекера, а журнал хранится.
                for magnet in &magnets {
                    e = e.replace(magnet, "<magnet>");
                }
                self.log(
                    typetask,
                    &format!("Анализ треков завершился с ошибкой: {e}"),
                );
            }
        }
        let mut attempt = candidate.attempt;
        if typetask != 1 {
            attempt = attempt.saturating_add(1);
            self.write_attempt(&infohash, candidate.records.clone(), attempt)
                .await;
        }
        let left = self.db.config().tracks_attempt.saturating_sub(attempt);
        self.log(
            typetask,
            &format!("Анализ треков для {infohash} без результата. Осталось {left} попыток."),
        );
        true
    }

    /// Число попыток — каждой записи раздачи.
    async fn write_attempt(&self, infohash: &str, records: Vec<Record>, attempt: i64) {
        let (db, infohash) = (self.db.clone(), infohash.to_owned());
        let _ = spawn_blocking(move || {
            for r in &records {
                if let Err(e) = db.set_ffprobe_attempt(&r.key, &r.url, &infohash, attempt) {
                    tracing::warn!("tracks: attempt of {infohash} in {}: {e}", r.key);
                }
            }
        })
        .await;
    }

    /// `SaveTrackResults`: дорожки — в `Data/tracks`, языки звука — в журнал.
    pub fn save_track_results(
        &self,
        streams: &[FfStream],
        infohash: &str,
        typetask: u8,
    ) -> io::Result<()> {
        if streams.is_empty() {
            return Ok(());
        }
        if let Err(e) = self.tracks.put(infohash, streams) {
            self.log(
                typetask,
                &format!("Ошибка при сохранении данных в файл: {}", go_errno_text(&e)),
            );
            return Err(e);
        }
        let mut languages: Vec<String> = streams
            .iter()
            .filter(|s| s.codec_type == "audio")
            .filter_map(|s| s.tags.as_ref())
            .map(|t| ulov_filedb::gostr::to_lower(t.language.trim()))
            .filter(|l| !l.is_empty())
            .collect();
        if !languages.is_empty() {
            languages.sort();
            self.log(
                typetask,
                &format!(
                    "Обнаружены аудио дорожки на языках: {}",
                    languages.join(", ")
                ),
            );
        }
        Ok(())
    }

    /// `CollectCandidates`: раздачи нужного возраста без дорожек, от новых к
    /// старым. Обходит всю базу — только в `spawn_blocking`; остановка обрывает
    /// обход.
    pub fn collect_candidates(
        &self,
        typetask: u8,
        now: GoTime,
        stop: &watch::Receiver<bool>,
    ) -> Queue {
        let max_attempts = self.db.config().tracks_attempt;
        let ages = Ages::new(now);
        let mut found: Vec<(GoTime, Queued)> = Vec::new();
        for key in self.db.sorted_master_keys() {
            if *stop.borrow() {
                break;
            }
            let Ok(bucket) = self.db.open_read_no_cache(&key) else {
                continue;
            };
            for (url, t) in &bucket {
                let Some(t) = t else { continue };
                let magnet = as_string(t.get("magnet"));
                if magnet.trim().is_empty()
                    || !ages.include(t, typetask)
                    || the_bad(&as_string_slice(t.get("types")).unwrap_or_default())
                    || t.get("ffprobe").is_some_and(|v| !v.is_null())
                    || as_int(t.get("ffprobe_tryingdata")) >= max_attempts
                    || (typetask > 2 && as_int(t.get("sid")) <= 0)
                {
                    continue;
                }
                let queued = Queued {
                    key: key.clone(),
                    url: url_id(url),
                    infohash: parse_info_hash(&magnet).ok().and_then(|h| parse_hash(&h)),
                    first: false,
                };
                found.push((torrent_time(t, "updateTime"), queued));
            }
        }
        // Ключи и адреса идут по порядку, а сортировка устойчива.
        found.sort_by_key(|(updated, _)| std::cmp::Reverse(*updated));

        // Записи одной раздачи — подряд, на месте самой новой из них.
        let mut places: HashMap<InfoHash, usize> = HashMap::new();
        let mut queue: Vec<(usize, Queued)> = found
            .into_iter()
            .enumerate()
            .map(|(n, (_, mut queued))| {
                let place = queued
                    .infohash
                    .map_or(n, |hash| *places.entry(hash).or_insert(n));
                queued.first = place == n;
                (place, queued)
            })
            .collect();
        queue.sort_by_key(|(place, _)| *place);
        Queue(queue.into_iter().map(|(_, queued)| queued).collect())
    }

    /// Раздача из очереди, какая она в базе сейчас. `None` — её там больше нет:
    /// запись удалена или в ней уже другая раздача.
    pub fn candidate(&self, torrent: &[Queued]) -> Option<Candidate> {
        let mut out: Option<Candidate> = None;
        // У соседних записей раздачи бакет часто один.
        let mut open: Option<(&Key, Bucket)> = None;
        for queued in torrent {
            if open.as_ref().is_none_or(|(key, _)| **key != queued.key) {
                let bucket = self.db.open_read_no_cache(&queued.key);
                open = Some((&queued.key, bucket.unwrap_or_default()));
            }
            let (_, bucket) = open.as_ref()?;
            let Some((url, Some(t))) = bucket.iter().find(|(url, _)| url_id(url) == queued.url)
            else {
                continue;
            };
            let magnet = as_string(t.get("magnet")).trim().to_owned();
            let infohash = parse_info_hash(&magnet);
            if infohash.as_deref().ok().and_then(parse_hash) != queued.infohash {
                continue;
            }
            let attempt = as_int(t.get("ffprobe_tryingdata"));
            let record = Record {
                key: queued.key.to_string(),
                url: url.clone(),
                magnet,
            };
            match &mut out {
                Some(c) => {
                    c.attempt = c.attempt.max(attempt);
                    c.records.push(record);
                }
                None => {
                    out = Some(Candidate {
                        infohash,
                        attempt,
                        records: vec![record],
                    });
                }
            }
        }
        out
    }

    /// `Log`: строка в журнал процесса, а при `trackslog` — и в
    /// `Data/log/tracks.log`. Там строка целиком в формате Go, со временем; в
    /// журнале процесса время уже есть.
    fn log(&self, typetask: u8, message: &str) {
        tracing::info!("tracks: [task:{typetask}] {message}");
        if !self.db.config().tracks_log {
            return;
        }
        let line = format!(
            "tracks: [{}] [task:{typetask}] {message}\n",
            gotime::local_clock_now()
        );
        // Журнал не пишется — анализ идёт дальше, как в Go.
        let _ = std::fs::create_dir_all(&self.log_dir);
        let _ = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.log_dir.join("tracks.log"))
            .and_then(|mut f| f.write_all(line.as_bytes()));
    }
}

/// Границы возраста раздач (`includeByTask`), по UTC.
struct Ages {
    day: GoTime,
    month: GoTime,
    year: GoTime,
}

impl Ages {
    fn new(now: GoTime) -> Ages {
        Ages {
            day: gotime::add_date(now, 0, -1),
            month: gotime::add_date(now, -1, 0),
            year: gotime::add_date(now, -12, 0),
        }
    }

    /// Подходит ли запись циклу. Время, которое не разбирается, — нулевое, то
    /// есть «очень давно».
    fn include(&self, t: &Torrent, typetask: u8) -> bool {
        let created = torrent_time(t, "createTime");
        let updated = torrent_time(t, "updateTime");
        match typetask {
            1 => created > self.day,
            2 => created <= self.day && created > self.month,
            3 => created <= self.month && created > self.year,
            4 => created <= self.year && updated <= self.month,
            5 => created <= self.year && updated > self.month,
            _ => false,
        }
    }
}

/// Ждёт `pause`; `true` — раньше пришла остановка.
async fn stopped_during(pause: Duration, stop: &mut watch::Receiver<bool>) -> bool {
    tokio::select! {
        _ = stop.wait_for(|s| *s) => true,
        _ = tokio::time::sleep(pause) => false,
    }
}

/// `GetRandomDelay`: от 2 до 5 секунд между раздачами.
fn random_delay() -> Duration {
    Duration::from_millis(2000 + RandomState::new().hash_one(0) % 3001)
}
