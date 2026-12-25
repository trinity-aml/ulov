//! База раздач в каталоге `Data/` — порт `filedb.DB` из jacred-go.
//!
//! Сохранённый бакет сначала лежит в памяти среди «несохранённых», а на диск
//! уходит при `flush_dirty_buckets` (раз в 30 с из фонового цикла и перед
//! записью индекса). Индекс `masterDb.bz` пишется не чаще раза в 5 минут.
//!
//! Осознанное отличие от Go: при записи на диск бакет остаётся среди
//! несохранённых, пока не записан, и пишется под замком своего ключа. В Go
//! `FlushDirtyBuckets` сначала забирает весь набор, а потом пишет; читатель в
//! этом промежутке получает старую версию с диска, а парсер, дописав в неё
//! строки, затирает новую. Проверено на jacred-go 2026-12-18: 20 прогонов из 20.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::time::Duration;

use ulov_config::Config;

use crate::bucket::{self, BucketError};
use crate::cache::BucketCache;
use crate::fdblog::FdbLog;
use crate::fsutil::{self, WalkErrors};
use crate::fulldetails::{needs_details, update_full_details};
use crate::gotime::GoTime;
use crate::index::{self, Index, Key, Master, TorrentInfo};
use crate::tracks::{TracksDb, info_hash_from_magnet};
use crate::value::{self, Bucket};
use crate::{backup, gotime, keys, lock, read, write};

/// Потоки записи бакетов на диск и меньше скольких бакетов потоку не дают.
const FLUSH_THREADS: usize = 16;
const FLUSH_PART: usize = 16;
/// Число замков на ключи. Ключ попадает в замок по хэшу FNV-1a, как в Go.
const KEY_SHARDS: usize = 256;

/// Индекс пишется на диск не чаще, чем раз в этот промежуток (`masterDbSaveInterval`).
const MASTER_SAVE_INTERVAL: Duration = Duration::from_secs(5 * 60);

/// Ключ индекса и его запись.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MasterEntry {
    pub key: Key,
    pub value: TorrentInfo,
}

/// Замок ключа, взятый [`Db::open_read_or_empty_locked`]. Пока он держится,
/// бакет этого ключа никто другой не сохранит и не запишет на диск.
///
/// С замком на руках нельзя вызывать `save_bucket`, `flush_dirty_buckets` и
/// `save_changes_to_file*` — они берут замки ключей сами, и поток заблокирует
/// сам себя. Сохраняйте через [`Db::save_bucket_locked`], а индекс пишите после
/// того, как замок отпущен.
pub struct KeyGuard<'a> {
    shard: usize,
    _guard: MutexGuard<'a, ()>,
}

pub struct Db {
    data_dir: PathBuf,
    config: RwLock<Arc<Config>>,
    index: RwLock<Index>,
    /// В индексе есть изменения, которых нет в `masterDb.bz`.
    index_dirty: AtomicBool,
    /// Когда индекс последний раз записан, наносекунды Unix; 0 — ещё не писался.
    last_saved: AtomicI64,
    save_lock: Mutex<()>,
    shards: Box<[Mutex<()>]>,
    /// Сколько раз менялись бакеты каждой группы замков ([`Db::bucket_changed`]).
    changes: Box<[AtomicU64]>,
    /// Сохранённые, но ещё не записанные на диск бакеты.
    pub(crate) dirty: RwLock<HashMap<String, Arc<Bucket>>>,
    ordered: RwLock<Option<(u64, Arc<[MasterEntry]>)>>,
    ordered_build: Mutex<()>,
    pub(crate) cache: BucketCache,
    /// Дорожки для озвучек в [`update_full_details`] (`SetFFProbeLookup`).
    tracks: RwLock<Option<Arc<TracksDb>>>,
    /// Журнал изменений (`logFdb`); заводится при создании базы, как в Go, и
    /// перечитанный конфиг его не включает и не выключает.
    fdb_log: Option<FdbLog>,
}

fn shard_of(key: &str) -> usize {
    let mut h: u32 = 2_166_136_261;
    for b in key.bytes() {
        h ^= u32::from(b);
        h = h.wrapping_mul(16_777_619);
    }
    h as usize % KEY_SHARDS
}

fn now_nanos() -> i64 {
    GoTime::now().unix_nanos() as i64
}

fn has_suffix(path: &Path, suffix: &str) -> bool {
    path.as_os_str()
        .as_encoded_bytes()
        .ends_with(suffix.as_bytes())
}

impl Db {
    /// База в каталоге `data_dir` (обычно `Data`). Индекс пуст, пока не вызван
    /// [`Db::rebuild_indexes`].
    pub fn new(config: Config, data_dir: impl Into<PathBuf>) -> Db {
        let data_dir: PathBuf = data_dir.into();
        let fdb_log = config.log_fdb.then(|| {
            FdbLog::new(
                data_dir.join("log"),
                config.log_fdb_retention_days,
                config.log_fdb_max_size_mb,
                config.log_fdb_max_files,
            )
        });
        Db {
            data_dir,
            config: RwLock::new(Arc::new(config)),
            index: RwLock::default(),
            index_dirty: AtomicBool::new(false),
            last_saved: AtomicI64::new(0),
            save_lock: Mutex::new(()),
            shards: (0..KEY_SHARDS).map(|_| Mutex::new(())).collect(),
            changes: (0..KEY_SHARDS).map(|_| AtomicU64::new(0)).collect(),
            dirty: RwLock::default(),
            ordered: RwLock::new(None),
            ordered_build: Mutex::new(()),
            cache: BucketCache::default(),
            tracks: RwLock::new(None),
            fdb_log,
        }
    }

    /// Сведения о дорожках, из которых [`Db::save_bucket`] берёт озвучки по
    /// названиям аудиодорожек (`SetFFProbeLookup`).
    pub fn set_tracks(&self, tracks: Arc<TracksDb>) {
        *write(&self.tracks) = Some(tracks);
    }

    /// `prepareBucketDetails`: вычисляемые поля для всех записей бакета.
    pub(crate) fn prepare_bucket_details(&self, bucket: &mut Bucket) {
        let tracks = read(&self.tracks).clone();
        for t in bucket.values_mut().flatten() {
            // Запись, в которой нечего менять, остаётся общей с другими копиями бакета.
            if needs_details(t) {
                update_full_details(Arc::make_mut(t), tracks.as_deref());
            }
        }
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn config(&self) -> Arc<Config> {
        Arc::clone(&read(&self.config))
    }

    /// Подменяет конфиг (после сохранения из `/settings`).
    pub fn set_config(&self, config: Config) {
        *write(&self.config) = Arc::new(config);
    }

    /// Замок группы, в которую попадает ключ (`lockKey`).
    pub(crate) fn lock_key(&self, key: &str) -> MutexGuard<'_, ()> {
        lock(&self.shards[shard_of(key)])
    }

    /// Новая версия бакета уже в базе: копия в кэше больше не годится, а черновик,
    /// начатый раньше, сверится с ней. Только под замком ключа.
    pub(crate) fn bucket_changed(&self, key: &str, path: &Path) {
        self.cache.invalidate(path);
        self.changes[shard_of(key)].fetch_add(1, Ordering::SeqCst);
    }

    /// Счётчик изменений для ключа. Другие ключи той же группы его тоже двигают,
    /// поэтому прежнее значение — «бакет точно не менялся», а новое — «мог».
    /// Брать до чтения бакета.
    pub(crate) fn changes_of(&self, key: &str) -> u64 {
        self.changes[shard_of(key)].load(Ordering::SeqCst)
    }

    /// Путь к файлу бакета (`PathDb`).
    pub fn path_db(&self, key: &str) -> PathBuf {
        keys::bucket_path(&self.data_dir, self.config().fdb_path_levels, key)
    }

    /// Настройки кэша бакетов, если он включён: (срок, предел, сколько выбрасывать).
    fn cache_settings(&self) -> Option<(Duration, i64, i64)> {
        let cfg = self.config();
        let ec = &cfg.evercache;
        (ec.enable && ec.valid_hour > 0).then(|| {
            (
                Duration::from_secs(ec.valid_hour as u64 * 3600),
                ec.max_open_write_task,
                ec.drop_cache_take,
            )
        })
    }

    // ------------------------------------------------------------ чтение

    /// Бакет по ключу: несохранённая версия, иначе кэш, иначе файл (`OpenRead`).
    pub fn open_read(&self, key: &str) -> Result<Bucket, BucketError> {
        // Эпоху берём до проверки несохранённых: см. cache.rs.
        let epoch = self.cache.epoch();
        if let Some(b) = read(&self.dirty).get(key) {
            return Ok((**b).clone());
        }
        let path = self.path_db(key);
        let settings = self.cache_settings();
        if let Some((ttl, ..)) = settings
            && let Some(b) = self.cache.get(&path, ttl)
        {
            return Ok((*b).clone());
        }
        let bucket = bucket::read_bucket_file(&path)?;
        if let Some((_, max, take)) = settings {
            self.cache
                .put_if_unchanged(&path, Arc::new(bucket.clone()), epoch, max, take);
        }
        Ok(bucket)
    }

    /// Бакет без кэша — для полных обходов, которым кэш только мешает (`OpenReadNoCache`).
    pub fn open_read_no_cache(&self, key: &str) -> Result<Bucket, BucketError> {
        if let Some(b) = read(&self.dirty).get(key) {
            return Ok((**b).clone());
        }
        bucket::read_bucket_file(&self.path_db(key))
    }

    /// Бакет для дописывания (`OpenReadOrEmpty`): нет файла — пустой бакет;
    /// файл испорчен — он уходит в карантин (`<путь>.corrupt`), и бакет пустой.
    /// Без карантина парсер навсегда застревал бы на странице, сохранение которой
    /// каждый раз падает на одном и том же бакете.
    pub fn open_read_or_empty(&self, key: &str) -> Result<Bucket, BucketError> {
        match self.open_read(key) {
            Ok(b) => Ok(b),
            Err(e) if e.is_not_found() => Ok(Bucket::new()),
            Err(e) if e.is_corrupt() => {
                bucket::quarantine(e.path(), &e);
                Ok(Bucket::new())
            }
            Err(e) => Err(e),
        }
    }

    /// То же, что [`Db::open_read_or_empty`], но под замком ключа, который
    /// держится до конца жизни [`KeyGuard`] (`OpenReadOrEmptyLocked`).
    pub fn open_read_or_empty_locked(
        &self,
        key: &str,
    ) -> Result<(Bucket, KeyGuard<'_>), BucketError> {
        let shard = shard_of(key);
        let guard = lock(&self.shards[shard]);
        let bucket = self.open_read_or_empty(key)?;
        Ok((
            bucket,
            KeyGuard {
                shard,
                _guard: guard,
            },
        ))
    }

    // ------------------------------------------------------------ запись

    /// Сохраняет бакет: в память и в индекс; на диск он уйдёт при следующем
    /// `flush_dirty_buckets`. Пустой бакет пишется сразу и убирается из индекса.
    /// `updated_at` — время для индекса; нулевое время Go значит «сейчас».
    ///
    /// Перед этим, ещё без замка, записям считаются качество, озвучки, сезоны
    /// и размер ([`update_full_details`]), как в Go-шном `SaveBucket`.
    pub fn save_bucket(&self, key: &str, mut bucket: Bucket, updated_at: GoTime) {
        self.prepare_bucket_details(&mut bucket);
        let _guard = lock(&self.shards[shard_of(key)]);
        self.save_bucket_internal(key, bucket, updated_at);
    }

    /// [`Db::save_bucket`] под уже взятым замком (`SaveBucketUnlocked`).
    ///
    /// # Panics
    /// Если замок взят для ключа из другой группы — тогда сохранение не защищено.
    pub fn save_bucket_locked(
        &self,
        guard: &KeyGuard<'_>,
        key: &str,
        mut bucket: Bucket,
        updated_at: GoTime,
    ) {
        self.prepare_bucket_details(&mut bucket);
        assert_eq!(
            guard.shard,
            shard_of(key),
            "KeyGuard взят для ключа из другой группы замков: {key}"
        );
        self.save_bucket_internal(key, bucket, updated_at);
    }

    pub(crate) fn save_bucket_internal(&self, key: &str, bucket: Bucket, updated_at: GoTime) {
        if key.trim().is_empty() {
            return;
        }
        let updated_at = if updated_at == gotime::ZERO {
            GoTime::now()
        } else {
            updated_at
        };
        if let Some(log) = &self.fdb_log {
            // Прежняя версия — как её видит читатель; не читается — пустая.
            let old = self.open_read(key).unwrap_or_default();
            log.log_bucket_changes(key, &old, &bucket);
        }
        let path = self.path_db(key);
        if bucket.is_empty() {
            if let Err(e) = bucket::write_bucket_file(&path, &bucket) {
                tracing::warn!("filedb: write empty bucket {}: {e}", path.display());
            }
            write(&self.dirty).remove(key);
            self.bucket_changed(key, &path);
            let mut idx = write(&self.index);
            idx.remove(key);
            self.index_dirty.store(true, Ordering::SeqCst);
            return;
        }
        self.put_pending(key, &path, bucket);
        let mut idx = write(&self.index);
        idx.upsert(key, TorrentInfo::at(updated_at));
        self.index_dirty.store(true, Ordering::SeqCst);
    }

    /// Кладёт новую версию бакета к несохранённым; индекс не трогает. Только под
    /// замком ключа.
    fn put_pending(&self, key: &str, path: &Path, bucket: Bucket) {
        write(&self.dirty).insert(key.to_owned(), Arc::new(bucket));
        // После вставки в несохранённые — иначе читатель успеет положить в кэш старую версию.
        self.bucket_changed(key, path);
    }

    /// Число попыток анализа дорожек (`ffprobe_tryingdata`) у записи `url` бакета
    /// `key` — вместо Go-шного `UpdateTorrentFfprobeInfo`. `false` — менять
    /// нечего: записи уже нет, в ней другая раздача (не `infohash`) или число то же.
    ///
    /// Осознанные отличия от Go:
    /// - Меняется последняя версия бакета, под замком ключа. Go читает и пишет
    ///   файл без замка: правка парсера, попавшая между чтением и записью,
    ///   пропадает. А если у бакета есть несохранённая версия или копия в кэше,
    ///   пропадает само число: на диск следом уходит несохранённая версия.
    /// - `updateTime` записи и время бакета в индексе прежние. Go ставит «сейчас»,
    ///   и каждая неудача поднимала бы старую раздачу в ленте Torznab и отдавала
    ///   бы её клиентам `/sync`.
    /// - Индекс не пишется на диск после каждой попытки.
    pub fn set_ffprobe_attempt(
        &self,
        key: &str,
        url: &str,
        infohash: &str,
        attempt: i64,
    ) -> Result<bool, BucketError> {
        let _guard = self.lock_key(key);
        let mut bucket = self.open_read_no_cache(key)?;
        let Some(Some(t)) = bucket.get_mut(url) else {
            return Ok(false);
        };
        let magnet = value::as_string(t.get("magnet"));
        if info_hash_from_magnet(&magnet).as_deref() != Some(infohash)
            || value::as_int(t.get("ffprobe_tryingdata")) == attempt
        {
            return Ok(false);
        }
        Arc::make_mut(t).insert("ffprobe_tryingdata".into(), attempt.into());
        self.put_pending(key, &self.path_db(key), bucket);
        Ok(true)
    }

    /// Пишет несохранённые бакеты на диск; возвращает, сколько записано
    /// (`FlushDirtyBuckets`). Бакет, который не удалось записать, остаётся в памяти.
    pub fn flush_dirty_buckets(&self) -> usize {
        let keys: Vec<String> = read(&self.dirty).keys().cloned().collect();
        // Время уходит на `fsync`, а не на процессор: одновременные записи
        // файловая система подтверждает вместе.
        let part = keys.len().div_ceil(FLUSH_THREADS).max(FLUSH_PART);
        if keys.len() <= part {
            return self.flush_keys(&keys);
        }
        std::thread::scope(|scope| {
            let parts: Vec<_> = keys
                .chunks(part)
                .map(|keys| scope.spawn(|| self.flush_keys(keys)))
                .collect();
            parts
                .into_iter()
                .map(|p| p.join().unwrap_or_else(|e| std::panic::resume_unwind(e)))
                .sum()
        })
    }

    fn flush_keys(&self, keys: &[String]) -> usize {
        let mut flushed = 0;
        for key in keys {
            let _guard = lock(&self.shards[shard_of(key)]);
            // Под замком ключа эта версия — последняя: сохранить новую сейчас никто не может.
            let Some(bucket) = read(&self.dirty).get(key).cloned() else {
                continue;
            };
            match bucket::write_bucket_file(&self.path_db(key), &bucket) {
                Ok(()) => {
                    write(&self.dirty).remove(key);
                    flushed += 1;
                }
                Err(e) => tracing::warn!("filedb: flush error key={key}: {e}"),
            }
        }
        flushed
    }

    /// Сколько бакетов ждут записи на диск (`DirtyCount`).
    pub fn dirty_count(&self) -> usize {
        read(&self.dirty).len()
    }

    /// Сколько записей в бакетах, которые ждут записи на диск.
    pub fn dirty_records(&self) -> usize {
        read(&self.dirty).values().map(|b| b.len()).sum()
    }

    // ------------------------------------------------------------ индекс

    /// Загружает индекс из `masterDb.bz`, а если его нет, он пуст или не
    /// читается — собирает по всем бакетам в `Data/fdb` (`RebuildIndexes`).
    /// Значения FILETIME от эпохи C# (больше 2e17) переводятся к эпохе Windows.
    ///
    /// Заменяет индекс в памяти тем, что на диске: всё, что сохранено после
    /// последней записи `masterDb.bz`, из индекса пропадёт. Вызывайте при запуске,
    /// а не посреди работы (Go-шный `lostfilm.Stats` так делает и теряет ключи).
    pub fn rebuild_indexes(&self) -> io::Result<()> {
        let master_path = self.data_dir.join("masterDb.bz");
        let mut master = HashMap::new();
        if master_path.exists() {
            match index::read_master_db(&master_path) {
                Ok(mut loaded) if !loaded.is_empty() => {
                    const DOTNET_TO_WINDOWS: i64 = 504_911_232_000_000_000;
                    const THRESHOLD: i64 = 200_000_000_000_000_000;
                    for info in loaded.values_mut() {
                        if info.file_time > THRESHOLD {
                            info.file_time -= DOTNET_TO_WINDOWS;
                        }
                    }
                    master = loaded;
                }
                Ok(_) => {}
                Err(e) => tracing::warn!("filedb: {}: {e}", master_path.display()),
            }
        }
        if master.is_empty() {
            tracing::warn!(
                "filedb: masterDb.bz missing or corrupt, rebuilding from .gz files (may take minutes)..."
            );
            let mut rebuilt = Master::new();
            fsutil::walk_files(&self.data_dir.join("fdb"), WalkErrors::Fail, &mut |path| {
                // Недописанный бакет: его записи посчитались бы второй раз под путём,
                // на который не указывает ни один ключ.
                if has_suffix(path, bucket::TMP_SUFFIX) {
                    return;
                }
                let Ok(b) = bucket::read_bucket_file(path) else {
                    return;
                };
                for t in b.values().flatten() {
                    let key = value::torrent_key(t);
                    if key == ":" {
                        continue;
                    }
                    let key = Key::from(key);
                    let info = TorrentInfo::at(value::torrent_time(t, "updateTime"));
                    match rebuilt.get(&key) {
                        Some(prev) if info.update_time <= prev.update_time => {}
                        _ => {
                            rebuilt.insert(key, info);
                        }
                    }
                }
            })?;
            master = rebuilt;
        }
        let mut fresh = Index::from_master(master);
        let mut idx = write(&self.index);
        fresh.version = idx.version + 1;
        *idx = fresh;
        Ok(())
    }

    /// Возвращает в индекс бакеты, файлы которых есть, а ключей нет; отдаёт их
    /// число. Go этого не делает. Индекс пишется раз в 5 минут, бакеты — раз в
    /// 30 с, и после убитого процесса новые бакеты остаются без ключа: поиск их
    /// не видит, а раздача без изменений не сохраняется снова.
    ///
    /// Ключ берётся из записей и должен давать этот же путь. Иначе это не
    /// потеря, а старый файл, раздачи которого лежат под другим ключом. Время
    /// ключа — сейчас: клиенты `/sync` этих раздач ещё не получали.
    ///
    /// Вызывается при запуске, после [`Db::rebuild_indexes`].
    pub fn recover_lost_buckets(&self) -> io::Result<usize> {
        let known: HashSet<u128> = read(&self.index)
            .master
            .keys()
            .map(|k| keys::md5_number(k))
            .collect();
        let mut lost = Vec::new();
        fsutil::walk_files(&self.data_dir.join("fdb"), WalkErrors::Skip, &mut |path| {
            if keys::md5_from_path(path).is_none_or(|md5| known.contains(&md5)) {
                return;
            }
            let Ok(bucket) = bucket::read_bucket_file(path) else {
                return;
            };
            let key = bucket
                .values()
                .flatten()
                .map(|t| value::torrent_key(t))
                .find(|key| key != ":" && self.path_db(key) == path);
            lost.extend(key);
        })?;
        let mut idx = write(&self.index);
        for key in &lost {
            idx.upsert(key, TorrentInfo::at(GoTime::now()));
        }
        if !lost.is_empty() {
            self.index_dirty.store(true, Ordering::SeqCst);
        }
        Ok(lost.len())
    }

    /// Пишет индекс, если в нём есть изменения и с прошлой записи прошло
    /// 5 минут (`SaveChangesToFile`).
    pub fn save_changes_to_file(&self) -> io::Result<()> {
        if !self.index_dirty.load(Ordering::SeqCst) {
            return Ok(());
        }
        let since = now_nanos().saturating_sub(self.last_saved.load(Ordering::SeqCst));
        if since < MASTER_SAVE_INTERVAL.as_nanos() as i64 {
            return Ok(());
        }
        self.do_save()
    }

    /// Пишет несохранённые бакеты и индекс сразу (`SaveChangesToFileNow`): при
    /// запуске, остановке и после служебных операций.
    pub fn save_changes_to_file_now(&self) -> io::Result<()> {
        self.do_save()
    }

    fn do_save(&self) -> io::Result<()> {
        let _save = lock(&self.save_lock);
        self.flush_dirty_buckets();
        let (version, master) = {
            let idx = read(&self.index);
            (idx.version, idx.master.clone())
        };
        let path = self.data_dir.join("masterDb.bz");
        index::write_master_db(&path, &master)?;
        drop(master);
        {
            // Пока индекс писался, его могли изменить — тогда он всё ещё не сохранён.
            let idx = read(&self.index);
            self.index_dirty
                .store(idx.version != version, Ordering::SeqCst);
        }
        self.last_saved.store(now_nanos(), Ordering::SeqCst);
        backup::daily_backup(&self.data_dir, &path);
        // У Go — в отдельной горутине; удаление старых файлов недолгое.
        if let Some(log) = &self.fdb_log {
            log.cleanup();
        }
        Ok(())
    }

    /// Буфер журнала изменений на диск (`FlushFdbLog`).
    pub fn flush_fdb_log(&self) {
        if let Some(log) = &self.fdb_log {
            log.flush();
        }
    }

    /// Буфер журнала изменений на диск и файл закрыт (`CloseFdbLog`): при остановке.
    pub fn close_fdb_log(&self) {
        if let Some(log) = &self.fdb_log {
            log.close();
        }
    }

    /// Шаг фонового цикла (раз в 30 с): записать бакеты и, если пора, индекс.
    /// Нужен и без синхронизации — иначе локальные парсеры теряют индекс.
    pub fn persist_pending_changes(&self) {
        let n = self.flush_dirty_buckets();
        if n > 0 {
            tracing::info!("filedb: flushed {n} dirty buckets");
        }
        if let Err(e) = self.save_changes_to_file() {
            tracing::warn!("filedb: periodic index save failed: {e}");
        }
    }

    /// Убирает ключ из индекса, не трогая файл бакета (`RemoveKeyFromMasterDb`).
    pub fn remove_key_from_master_db(&self, key: &str) {
        let mut idx = write(&self.index);
        idx.remove(key);
        self.index_dirty.store(true, Ordering::SeqCst);
    }

    /// Есть ли ключ в индексе (`masterDb.ContainsKey` C#-версии).
    pub fn has_key(&self, key: &str) -> bool {
        read(&self.index).master.contains_key(key)
    }

    /// Сколько ключей в индексе.
    pub fn key_count(&self) -> usize {
        read(&self.index).master.len()
    }

    /// Копия индекса (`MasterEntries`): на большой базе — сотни мегабайт, нужна
    /// только тестам и проверкам.
    pub fn master_entries(&self) -> HashMap<String, TorrentInfo> {
        read(&self.index)
            .master
            .iter()
            .map(|(k, v)| (k.to_string(), *v))
            .collect()
    }

    /// Ключи индекса, для которых `keep` истинно, в произвольном порядке. Не
    /// копирует индекс целиком, в отличие от `MasterEntries` в Go.
    pub fn master_keys_where(&self, keep: impl Fn(&str) -> bool) -> Vec<Key> {
        read(&self.index)
            .master
            .keys()
            .filter(|k| keep(k))
            .cloned()
            .collect()
    }

    /// То же вместе с временем обновления ключа.
    pub fn master_entries_where(&self, keep: impl Fn(&str) -> bool) -> Vec<(Key, GoTime)> {
        read(&self.index)
            .master
            .iter()
            .filter(|(k, _)| keep(k))
            .map(|(k, v)| (k.clone(), v.update_time))
            .collect()
    }

    /// Все записи индекса в произвольном порядке — для полных обходов, где
    /// порядок не нужен (`UnorderedMasterEntries`).
    pub fn unordered_master_entries(&self) -> Vec<MasterEntry> {
        read(&self.index)
            .master
            .iter()
            .map(|(k, v)| MasterEntry {
                key: k.clone(),
                value: *v,
            })
            .collect()
    }

    /// Индекс, отсортированный по FILETIME, затем по ключу (`OrderedMasterEntries`).
    /// Отдаёт кэш, даже если он отстал: обновляет его фоновый цикл раз в 10 минут.
    pub fn ordered_master_entries(&self) -> Arc<[MasterEntry]> {
        if let Some((_, entries)) = &*read(&self.ordered)
            && !entries.is_empty()
        {
            return Arc::clone(entries);
        }
        self.rebuild_ordered_cache()
    }

    /// Пересортировывает индекс, если он изменился с прошлой сортировки.
    pub fn rebuild_ordered_cache(&self) -> Arc<[MasterEntry]> {
        let _build = lock(&self.ordered_build);
        let (version, mut out) = {
            let idx = read(&self.index);
            if let Some((v, entries)) = &*read(&self.ordered)
                && *v == idx.version
            {
                return Arc::clone(entries);
            }
            let out: Vec<MasterEntry> = idx
                .master
                .iter()
                .map(|(k, v)| MasterEntry {
                    key: k.clone(),
                    value: *v,
                })
                .collect();
            (idx.version, out)
        };
        out.sort_unstable_by(|a, b| {
            a.value
                .file_time
                .cmp(&b.value.file_time)
                .then_with(|| a.key.cmp(&b.key))
        });
        let entries: Arc<[MasterEntry]> = out.into();
        *write(&self.ordered) = Some((version, Arc::clone(&entries)));
        entries
    }

    /// Копия быстрого индекса: часть ключа → ключи (`FastDB`).
    pub fn fast_db(&self) -> BTreeMap<String, Vec<String>> {
        let copy = |keys: &index::Keys| keys.as_slice().iter().map(|k| k.to_string()).collect();
        read(&self.index)
            .fast
            .iter()
            .map(|(part, keys)| (part.as_str().to_owned(), copy(keys)))
            .collect()
    }

    /// Ключи бакетов, у которых часть ключа совпадает с одним из `terms`
    /// (`matchingShardKeys`). При `partial` добавляются и части, которые
    /// начинаются с термина, а затем содержащие его. `limit` ограничивает
    /// только неточный подбор; 0 — без ограничения. Отличие от Go: части
    /// перебираются по алфавиту, а не в порядке обхода карты, поэтому при
    /// лимите набор ключей не случаен.
    pub fn matching_shard_keys(&self, terms: &[&str], partial: bool, limit: usize) -> HashSet<Key> {
        let idx = read(&self.index);
        let mut out = HashSet::new();
        let add = |out: &mut HashSet<Key>, keys: &index::Keys| {
            for k in keys.as_slice() {
                if limit > 0 && out.len() >= limit {
                    return;
                }
                out.insert(k.clone());
            }
        };
        // Точные совпадения — всегда, до того как неточный подбор потратит лимит.
        for term in terms.iter().filter(|t| !t.is_empty()) {
            if let Some(keys) = idx.fast.get(*term) {
                add(&mut out, keys);
            }
        }
        if !partial {
            return out;
        }
        // Сначала префиксы, потом вхождения: «F1: The Movie» не должна отдавать
        // лимит чужим ключам, где f1 стоит в середине.
        for prefix in [true, false] {
            for (alias, keys) in &idx.fast {
                if limit > 0 && out.len() >= limit {
                    return out;
                }
                let hit = terms.iter().any(|term| {
                    !term.is_empty()
                        && if prefix {
                            alias.as_str().starts_with(term)
                        } else {
                            alias.as_str().contains(term)
                        }
                });
                if hit {
                    add(&mut out, keys);
                }
            }
        }
        out
    }

    /// Время последнего обновления базы по UTC, `ДД.ММ.ГГГГ ЧЧ:ММ`; для пустой
    /// базы — `01.01.2000 01:01` (`LastUpdateDB`, показывается на stats.html).
    pub fn last_update_db(&self) -> String {
        let idx = read(&self.index);
        match idx
            .master
            .values()
            .map(|v| v.update_time)
            .filter(|t| *t > gotime::ZERO)
            .max()
        {
            Some(t) => gotime::format_dd_mm_yyyy_hh_mm(t),
            None => "01.01.2000 01:01".into(),
        }
    }

    // ------------------------------------------------------------ кэш

    /// Убирает до `take` записей кэша, к которым не обращались дольше
    /// `validHour` (`take <= 0` — все такие) (`EvictCache`).
    pub fn evict_cache(&self, take: i64) -> usize {
        match self.cache_settings() {
            Some((ttl, ..)) => self.cache.evict_stale(ttl, take),
            None => 0,
        }
    }

    /// Сколько бакетов в кэше (`CacheSize`).
    pub fn cache_size(&self) -> usize {
        self.cache.len()
    }
}
