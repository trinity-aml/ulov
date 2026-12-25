//! Анализ целиком: пока в `init.yaml` стоит `tracks: true`, работают
//! BitTorrent-клиент и пять циклов анализа. Порт RunLoop-горутин и подготовки из
//! `cmd/main.go` jacred-go.
//!
//! Отличие от Go: настройка читается на ходу. Go готовит анализатор только при
//! запуске, и `tracks: true` из `/settings` ждёт перезапуска.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures_util::FutureExt;
use futures_util::future::BoxFuture;
use tokio::sync::watch;
use tokio::task::JoinSet;
use ulov_filedb::Db;
use ulov_filedb::tracks::TracksDb;

use crate::Analyzer;
use crate::manager::Manager;

/// Виды проходов (`typetask` 1–5).
const TASKS: std::ops::RangeInclusive<u8> = 1..=5;
/// Как часто смотреть, не сменилась ли настройка.
const CONFIG_POLL: Duration = Duration::from_secs(5);
/// Пауза после неудачной подготовки: не скачался ffprobe.
const RETRY: Duration = Duration::from_secs(30 * 60);

/// Работает до остановки (`stop`); начатая запись на диск доводится до конца.
pub async fn run(
    db: Arc<Db>,
    tracks: Arc<TracksDb>,
    data_dir: PathBuf,
    stop: watch::Receiver<bool>,
) {
    let prepare = || analyzer(data_dir.clone()).boxed();
    supervise(&db, &tracks, &data_dir, stop, prepare).await;
}

#[cfg(not(target_os = "freebsd"))]
async fn analyzer(data_dir: PathBuf) -> Result<Arc<dyn Analyzer>, String> {
    use crate::torrent::{Options, TorrentAnalyzer};
    let ffprobe = crate::ffprobe::Ffprobe::new(&data_dir).ensure().await?;
    let options = Options {
        dht: Some(data_dir.join("temp")),
        ..Default::default()
    };
    Ok(Arc::new(TorrentAnalyzer::new(ffprobe, options)))
}

#[cfg(target_os = "freebsd")]
async fn analyzer(_: PathBuf) -> Result<Arc<dyn Analyzer>, String> {
    Err("it does not work on FreeBSD".into())
}

type Prepared = BoxFuture<'static, Result<Arc<dyn Analyzer>, String>>;

async fn supervise(
    db: &Arc<Db>,
    tracks: &Arc<TracksDb>,
    data_dir: &Path,
    mut stop: watch::Receiver<bool>,
    prepare: impl Fn() -> Prepared,
) {
    loop {
        let analyzer = tokio::select! {
            _ = stop.wait_for(|s| *s) => return,
            analyzer = ready(db, &prepare) => analyzer,
        };
        tracing::info!("tracks: analysis started");
        let manager = Manager::new(db.clone(), tracks.clone(), data_dir, analyzer);
        let (stop_tx, stop_rx) = watch::channel(false);
        let mut loops = JoinSet::new();
        for task in TASKS {
            loops.spawn(manager.clone().run_loop(task, stop_rx.clone()));
        }
        tokio::select! {
            _ = stop.wait_for(|s| *s) => {}
            () = wait_for(db, false) => {}
        }
        let _ = stop_tx.send(true);
        loops.join_all().await;
        tracing::info!("tracks: analysis stopped");
    }
}

/// Анализатор, как только анализ включат.
async fn ready(db: &Db, prepare: &impl Fn() -> Prepared) -> Arc<dyn Analyzer> {
    loop {
        wait_for(db, true).await;
        match prepare().await {
            Ok(analyzer) => return analyzer,
            Err(e) => {
                tracing::warn!("tracks: analysis is unavailable, next try in 30 minutes: {e}");
                // Выключили и снова включили — ждать незачем.
                let _ = tokio::time::timeout(RETRY, wait_for(db, false)).await;
            }
        }
    }
}

async fn wait_for(db: &Db, enabled: bool) {
    while db.config().tracks != enabled {
        tokio::time::sleep(CONFIG_POLL).await;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use ulov_config::Config;
    use ulov_filedb::GoTime;
    use ulov_filedb::tracks::FfStream;

    use super::*;

    const HASH: &str = "0123456789abcdef0123456789abcdef01234567";

    /// Анализатор, который сообщает о каждом анализе и не кончает его никогда.
    struct Endless(Arc<AtomicUsize>);

    impl Analyzer for Endless {
        fn analyze<'a>(
            &'a self,
            _: &'a str,
            _: &'a [String],
        ) -> BoxFuture<'a, Result<Vec<FfStream>, String>> {
            self.0.fetch_add(1, Ordering::SeqCst);
            std::future::pending().boxed()
        }
    }

    struct Bed {
        _dir: tempfile::TempDir,
        db: Arc<Db>,
        stop: watch::Sender<bool>,
        task: tokio::task::JoinHandle<()>,
        /// Сколько раз готовили анализатор и сколько анализов он начал.
        prepared: Arc<AtomicUsize>,
        analyses: Arc<AtomicUsize>,
        /// Последний готовый анализатор, если им ещё пользуются.
        live: Arc<Mutex<std::sync::Weak<Endless>>>,
    }

    /// `failures` — сколько первых подготовок не удастся.
    fn bed(enabled: bool, failures: usize) -> Bed {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Db::new(config(enabled), dir.path()));
        let now = ulov_filedb::gotime::format_rfc3339_utc(GoTime::now());
        let record = serde_json::json!({
            "url": "http://a/1", "title": "a", "name": "a", "originalname": "a",
            "trackerName": "a", "types": ["movie"], "sid": 5,
            "magnet": format!("magnet:?xt=urn:btih:{HASH}"),
            "createTime": now, "updateTime": now,
        });
        let bucket = [(
            "http://a/1".to_owned(),
            record.as_object().cloned().map(Arc::new),
        )];
        db.save_bucket("a:a", bucket.into(), GoTime::now());
        let (stop, stop_rx) = watch::channel(false);
        let (prepared, analyses) = (Arc::<AtomicUsize>::default(), Arc::<AtomicUsize>::default());
        let live: Arc<Mutex<std::sync::Weak<Endless>>> = Arc::default();
        let task = tokio::spawn({
            let (db, data) = (db.clone(), dir.path().to_owned());
            let (prepared, analyses, live) = (prepared.clone(), analyses.clone(), live.clone());
            async move {
                let prepare = || -> Prepared {
                    if prepared.fetch_add(1, Ordering::SeqCst) < failures {
                        return std::future::ready(Err("no ffprobe".into())).boxed();
                    }
                    let analyzer = Arc::new(Endless(analyses.clone()));
                    *live.lock().unwrap() = Arc::downgrade(&analyzer);
                    std::future::ready(Ok(analyzer as Arc<dyn Analyzer>)).boxed()
                };
                let tracks = Arc::new(TracksDb::new(&data));
                supervise(&db, &tracks, &data, stop_rx, prepare).await;
            }
        });
        Bed {
            _dir: dir,
            db,
            stop,
            task,
            prepared,
            analyses,
            live,
        }
    }

    fn config(enabled: bool) -> Config {
        Config {
            tracks: enabled,
            ..Config::defaults()
        }
    }

    impl Bed {
        /// Подготовок, начатых анализов и жив ли анализатор — через `secs` секунд.
        async fn after(&self, secs: u64) -> (usize, usize, bool) {
            tokio::time::sleep(Duration::from_secs(secs)).await;
            (
                self.prepared.load(Ordering::SeqCst),
                self.analyses.load(Ordering::SeqCst),
                self.live.lock().unwrap().strong_count() > 0,
            )
        }
    }

    #[tokio::test(start_paused = true)]
    async fn follows_the_live_setting() {
        let bed = bed(false, 0);
        assert_eq!(bed.after(3600).await, (0, 0, false));
        bed.db.set_config(config(true));
        // До первого прохода — 20 с и пауза перед раздачей.
        assert_eq!(bed.after(15).await, (1, 0, true));
        assert_eq!(bed.after(25).await, (1, 1, true));
        // Выключили посреди анализа: он брошен, клиент закрыт.
        bed.db.set_config(config(false));
        assert_eq!(bed.after(10).await, (1, 1, false));
        bed.db.set_config(config(true));
        assert_eq!(bed.after(40).await, (2, 2, true));

        bed.stop.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(1), bed.task)
            .await
            .expect("остановлен сразу")
            .unwrap();
        assert_eq!(bed.live.lock().unwrap().strong_count(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_preparation_is_retried() {
        let bed = bed(true, 2);
        assert_eq!(bed.after(29 * 60).await, (1, 0, false));
        assert_eq!(bed.after(2 * 60).await, (2, 0, false));
        // Выключили и включили: ждать полчаса незачем.
        bed.db.set_config(config(false));
        assert_eq!(bed.after(10).await, (2, 0, false));
        bed.db.set_config(config(true));
        assert_eq!(bed.after(10).await, (3, 0, true));
        bed.stop.send(true).unwrap();
        bed.task.await.unwrap();
    }
}
