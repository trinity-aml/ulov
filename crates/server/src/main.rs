//! `ulov` — запуск сервера, как `cmd/main.go` в jacred-go: конфиг из
//! `./init.yaml`, база в `./Data`, порт из конфига (9117 по умолчанию).
//! flaresolverr-go запускается дочерним процессом при первом челлендже
//! (`FlareProcess`); загрузка браузера начинается сразу.

use std::future::IntoFuture;
use std::io::{self, IsTerminal};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use socket2::{Domain, Socket, Type};
use tokio::net::TcpListener;
use ulov_cron::Cron;
use ulov_fetch::{Fetcher, FlareProcess};
use ulov_filedb::Db;
use ulov_filedb::tracks::TracksDb;
use ulov_server::{Server, VersionInfo};

/// Аллокатор musl не отдаёт системе память, занятую мелкими кусками вперемешку, а
/// база — это они и есть: при 300 МБ живых данных процесс занимал полтора гигабайта.
#[cfg(target_os = "linux")]
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

const CONFIG_PATH: &str = "init.yaml";
const DATA_DIR: &str = "Data";
/// Сколько идущие запросы получают на завершение при остановке (как в Go).
const SHUTDOWN_GRACE: Duration = Duration::from_secs(15);
/// Библиотека BitTorrent (`tracks: true`, крейты `mtorrent_*`) считает ошибкой
/// каждого участника и трекер, которые не ответили: в журнале ей не место.
const DEFAULT_LOG: &str = "info,mtorrent=off";

/// Огромные страницы процессу не нужны. При `always` в
/// `/sys/kernel/mm/transparent_hugepage/enabled` (так в Debian) ядро выдаёт память
/// кусками по 2 МБ и держит кусок целиком, пока занята хоть часть, а аллокатор
/// возвращает его по частям. На проде так висели сотни мегабайт, и расход рос.
#[cfg(target_os = "linux")]
fn disable_huge_pages() {
    let on: libc::c_ulong = 1;
    let zero: libc::c_ulong = 0;
    // SAFETY: этот вызов prctl меняет только флаг процесса.
    let rc = unsafe { libc::prctl(libc::PR_SET_THP_DISABLE, on, zero, zero, zero) };
    if rc != 0 {
        eprintln!("ulov: huge pages: {}", io::Error::last_os_error());
    }
}

fn main() {
    // До потоков и до базы: флаг действует только на новую память.
    #[cfg(target_os = "linux")]
    disable_huge_pages();
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    // Цвета — только в терминале: в журнале systemd и Docker это мусор.
    let log = tracing_subscriber::fmt()
        .with_ansi(std::io::stdout().is_terminal())
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| DEFAULT_LOG.into()),
        );
    // Незнакомый аргумент — ошибка, а не второй сервер на той же базе; Go его не
    // замечает.
    match args.first().map(String::as_str) {
        None => log.init(),
        Some("maintain") => {
            log.with_ansi(std::io::stderr().is_terminal())
                .with_writer(std::io::stderr)
                .init();
            let code = ulov_server::maintain::run(
                &args[1..],
                Path::new(""),
                &mut std::io::stdout().lock(),
                &mut std::io::stderr(),
            );
            std::process::exit(code.unwrap_or(1));
        }
        Some("--version" | "-version" | "-V" | "version") => {
            let v = version();
            println!("ulov {} ({}, {})", v.version, v.git_sha, v.build_date);
            return;
        }
        Some(other) => {
            eprintln!("ulov: unknown argument {other:?}\nusage: ulov [maintain | --version]");
            std::process::exit(2);
        }
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    if let Err(e) = runtime.block_on(run()) {
        tracing::error!("{e}");
        std::process::exit(1);
    }
    // База записана; брошенная работа (долгий обход `/dev/*`) выход не держит.
    runtime.shutdown_timeout(Duration::from_secs(5));
}

async fn run() -> Result<(), String> {
    let loaded =
        ulov_config::load_config(CONFIG_PATH).map_err(|e| format!("{CONFIG_PATH}: {e}"))?;
    for w in &loaded.warnings {
        tracing::warn!("{w}");
    }
    if loaded.wrote_default {
        tracing::info!("config: {CONFIG_PATH} not found — wrote default config");
    }
    let cfg = loaded.config;
    for dir in ["fdb", "temp", "log", "tracks", "cookie"] {
        let _ = std::fs::create_dir_all(Path::new(DATA_DIR).join(dir));
    }

    // Как InitFlareService в Go — первым: браузер (CloakBrowser) начинает
    // загружаться, пока строится индекс. Сама служба стартует при первом запросе.
    let flare = Arc::new(FlareProcess::new(&cfg.flaresolverr_go, Path::new(DATA_DIR)));
    flare.prepare();
    let fetcher = Fetcher::new(cfg.clone(), Path::new(DATA_DIR), flare);
    fetcher.start();

    let db = Arc::new(Db::new(cfg.clone(), DATA_DIR));
    let db2 = db.clone();
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        db2.rebuild_indexes()
            .map_err(|e| format!("rebuild indexes: {e}"))?;
        match db2.recover_lost_buckets() {
            Ok(0) => {}
            Ok(n) => tracing::warn!("filedb: {n} buckets were missing from the index, added back"),
            Err(e) => tracing::warn!("filedb: looking for lost buckets failed: {e}"),
        }
        if let Err(e) = db2.save_changes_to_file_now() {
            tracing::warn!("failed to persist migrated index: {e}");
        }
        let n = db2.rebuild_ordered_cache().len();
        tracing::info!("filedb: ordered cache built ({n} entries)");
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())??;

    let tracks = Arc::new(TracksDb::new(DATA_DIR));
    match tracks.load() {
        Ok(n) => tracing::info!("tracks loaded: {n}"),
        Err(e) => tracing::warn!("tracks load error: {e}"),
    }

    db.set_tracks(tracks.clone());

    let server = Server::new(cfg.clone(), db.clone(), tracks.clone(), version());
    // Как в Go: каталог `wwwroot` рядом с процессом главнее встроенных файлов.
    if Path::new("wwwroot").is_dir() {
        server.set_wwwroot("wwwroot");
    }
    server.set_cf_auto(fetcher.cf_auto().clone());
    server.set_sessions(fetcher.sessions().clone());
    let cron = Cron::new(cfg.clone(), db.clone(), fetcher.clone(), DATA_DIR);
    cron.ctx().set_config_path(CONFIG_PATH);
    server.set_cron(cron);
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let jobs = tokio::spawn(background_jobs(db.clone(), stop_rx.clone()));
    if cfg.evercache.enable && cfg.evercache.valid_hour > 0 {
        let take = if cfg.evercache.drop_cache_take > 0 {
            cfg.evercache.drop_cache_take
        } else {
            100
        };
        tokio::spawn(evercache_cron(db.clone(), take, stop_rx.clone()));
    }
    tokio::spawn(config_reloader(server.clone(), stop_rx.clone()));
    tokio::spawn(ulov_server::synccron::run_sync_cron(
        db.clone(),
        stop_rx.clone(),
    ));
    tokio::spawn(ulov_server::synccron::run_sync_spidr(
        db.clone(),
        stop_rx.clone(),
    ));
    // Data/trackers.txt — только при вечном кэше (`validHour <= 0`), как в Go.
    tokio::spawn(ulov_server::trackerscron::run_trackers_cron(
        db.clone(),
        DATA_DIR.into(),
        cfg.evercache.enable && cfg.evercache.valid_hour <= 0,
        stop_rx.clone(),
    ));
    // Дорожки раздач: работает, пока в живом конфиге `tracks: true`.
    let analysis = tokio::spawn(ulov_tracks::service::run(
        db.clone(),
        tracks,
        DATA_DIR.into(),
        stop_rx.clone(),
    ));
    let stats = tokio::spawn(ulov_server::stats::run_stats_loop(
        server.clone(),
        stop_rx.clone(),
    ));

    let addr = listen_address(&cfg.listen_ip, cfg.listen_port);
    let listener = match addr.strip_prefix(':') {
        Some(port) => listen_any(port),
        None => TcpListener::bind(&addr).await,
    }
    .map_err(|e| format!("listen {addr}: {e}"))?;
    let shown = listener.local_addr().map_or(addr, |a| a.to_string());
    tracing::info!("Ulov listening on {shown}");
    // Встроенный планировщик — после слушателя: задания идут GET-запросами на
    // свой адрес, как curl системного cron. Работает всегда; стреляет, только
    // пока в живом конфиге `scheduler: true`.
    let (shown, path) = server.scheduler_file();
    let sched = ulov_server::scheduler::Scheduler::new(
        path,
        shown,
        &format!("http://127.0.0.1:{}", cfg.listen_port),
        {
            let server = server.clone();
            move || server.config()
        },
    );
    server.set_scheduler(sched.clone());
    let (sched_stop_tx, sched_stop_rx) = tokio::sync::watch::channel(false);
    tokio::spawn(sched.run(sched_stop_rx));
    let app = server
        .clone()
        .router()
        .into_make_service_with_connect_info::<SocketAddr>();
    let (signalled_tx, signalled_rx) = tokio::sync::oneshot::channel::<()>();
    let serve = axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            shutdown_signal().await;
            // Как `cancel()` у Go до `Shutdown`: идущие запросы планировщика
            // бросаются, сами обходы продолжаются на сервере.
            let _ = sched_stop_tx.send(true);
            let _ = signalled_tx.send(());
        })
        .into_future();
    // Обход, которого ждёт curl, может идти часами: после сигнала запросам
    // даётся SHUTDOWN_GRACE, потом остановка продолжается без них.
    tokio::select! {
        r = serve => r.map_err(|e| format!("http server error: {e}"))?,
        _ = async {
            if signalled_rx.await.is_ok() {
                tokio::time::sleep(SHUTDOWN_GRACE).await;
            } else {
                std::future::pending::<()>().await;
            }
        } => tracing::warn!("http server shutdown: requests still running after {SHUTDOWN_GRACE:?}"),
    }

    let _ = stop_tx.send(true);
    server.stop_background();
    // База должна записаться раньше, чем systemd потеряет терпение, поэтому
    // фоновые задачи ждут не дольше SHUTDOWN_GRACE.
    let background = async {
        let _ = jobs.await;
        let _ = stats.await;
        let _ = analysis.await;
        server.wait_background().await;
    };
    if tokio::time::timeout(SHUTDOWN_GRACE, background)
        .await
        .is_err()
    {
        tracing::warn!("background tasks still running after {SHUTDOWN_GRACE:?}, not waiting");
    }
    // Браузерные операции получают до 10 с, затем служба и Xvfb закрываются,
    // куки и реестр Cloudflare пишутся на диск.
    fetcher.shutdown().await;
    tracing::info!("saving database...");
    tokio::task::spawn_blocking(move || {
        let n = db.flush_dirty_buckets();
        if n > 0 {
            tracing::info!("flushed {n} dirty buckets");
        }
        match db.save_changes_to_file_now() {
            Ok(()) => tracing::info!("database saved successfully"),
            Err(e) => tracing::error!("error saving masterDb: {e}"),
        }
        // Последние строки журнала изменений — на диск (`CloseFdbLog`).
        db.close_fdb_log();
    })
    .await
    .map_err(|e| e.to_string())?;
    tracing::info!("Ulov stopped");
    Ok(())
}

/// `listenAddress`: `any` — все адреса, `:порт`.
fn listen_address(host: &str, port: i64) -> String {
    let host = host.trim();
    if host.is_empty() || host.eq_ignore_ascii_case("any") {
        format!(":{port}")
    } else if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

/// `net.Listen("tcp", ":порт")`: один сокет на IPv6 и IPv4, а если IPv6 на машине
/// нет — на IPv4.
fn listen_any(port: &str) -> io::Result<TcpListener> {
    let port: u16 = port
        .parse()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid port"))?;
    let listener = or_ipv4(listen_on((Ipv6Addr::UNSPECIFIED, port).into()), || {
        listen_on((Ipv4Addr::UNSPECIFIED, port).into())
    })?;
    TcpListener::from_std(listener)
}

/// Порт, занятый на IPv6, — ошибка: по IPv4 его слушал бы кто-то один, а по IPv6
/// отвечал другой.
fn or_ipv4<T>(v6: io::Result<T>, v4: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
    match v6 {
        Err(e) if e.kind() != io::ErrorKind::AddrInUse => v4(),
        done => done,
    }
}

fn listen_on(addr: SocketAddr) -> io::Result<std::net::TcpListener> {
    let socket = Socket::new(Domain::for_address(addr), Type::STREAM, None)?;
    if addr.is_ipv6() {
        // Иначе при `net.ipv6.bindv6only=1` сервер не отвечал бы по IPv4.
        socket.set_only_v6(false)?;
    }
    // На Windows этот флаг пустил бы на занятый порт второй сервер.
    #[cfg(not(windows))]
    socket.set_reuse_address(true)?;
    socket.set_nonblocking(true)?;
    socket.bind(&addr.into())?;
    socket.listen(1024)?;
    Ok(socket.into())
}

fn version() -> VersionInfo {
    VersionInfo {
        version: option_env!("ULOV_VERSION")
            .unwrap_or(env!("CARGO_PKG_VERSION"))
            .into(),
        git_sha: option_env!("ULOV_GIT_SHA").unwrap_or("unknown").into(),
        git_branch: option_env!("ULOV_GIT_BRANCH").unwrap_or("unknown").into(),
        build_date: option_env!("ULOV_BUILD_DATE")
            .map(str::to_string)
            .unwrap_or_else(|| {
                let now = ulov_filedb::gotime::format_rfc3339_utc(ulov_filedb::GoTime::now());
                format!("{} UTC", now.trim_end_matches('Z').replace('T', " "))
            }),
    }
}

#[cfg(unix)]
async fn shutdown_signal() {
    use tokio::signal::unix::{SignalKind, signal};
    let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
    tokio::select! {
        _ = tokio::signal::ctrl_c() => tracing::info!("received SIGINT, shutting down..."),
        _ = term.recv() => tracing::info!("received SIGTERM, shutting down..."),
    }
}

/// Ctrl+C, закрытие окна консоли и выключение компьютера. После двух последних
/// Windows даёт процессу около пяти секунд.
#[cfg(windows)]
async fn shutdown_signal() {
    use tokio::signal::windows::{ctrl_break, ctrl_close, ctrl_shutdown};
    let mut stop = ctrl_break().expect("Ctrl+Break handler");
    let mut close = ctrl_close().expect("console close handler");
    let mut off = ctrl_shutdown().expect("system shutdown handler");
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = stop.recv() => {}
        _ = close.recv() => {}
        _ = off.recv() => {}
    }
    tracing::info!("shutting down...");
}

/// Сколько записей может ждать записи на диск. Изменённый бакет лежит в памяти
/// разобранным, около 3 КБ на запись, и за 30 с дюжина обходов копила сотни мегабайт.
const MAX_DIRTY_RECORDS: usize = 20_000;

/// `RunBackgroundJobs`: раз в 30 с — бакеты на диск (и индекс, если пора),
/// раз в 10 минут — упорядоченный индекс для обходов. Накопилось много записей —
/// бакеты пишутся раньше.
async fn background_jobs(db: Arc<Db>, mut stop: tokio::sync::watch::Receiver<bool>) {
    let mut flush = tokio::time::interval(Duration::from_secs(30));
    let mut ordered = tokio::time::interval(Duration::from_secs(600));
    let mut full = tokio::time::interval(Duration::from_secs(1));
    flush.tick().await;
    ordered.tick().await;
    loop {
        tokio::select! {
            _ = stop.changed() => return,
            _ = flush.tick() => {
                let db = db.clone();
                let _ = tokio::task::spawn_blocking(move || db.persist_pending_changes()).await;
            }
            _ = full.tick() => if db.dirty_records() >= MAX_DIRTY_RECORDS {
                let db = db.clone();
                let _ = tokio::task::spawn_blocking(move || db.flush_dirty_buckets()).await;
            },
            _ = ordered.tick() => {
                let db = db.clone();
                let _ = tokio::task::spawn_blocking(move || { db.rebuild_ordered_cache(); }).await;
            }
        }
    }
}

/// `RunEvercacheCron`: раз в 10 минут выбрасывает из кэша протухшие бакеты.
async fn evercache_cron(db: Arc<Db>, take: i64, mut stop: tokio::sync::watch::Receiver<bool>) {
    let mut tick = tokio::time::interval(Duration::from_secs(600));
    tick.tick().await;
    loop {
        tokio::select! {
            _ = stop.changed() => return,
            _ = tick.tick() => {
                let db2 = db.clone();
                if let Ok(n) = tokio::task::spawn_blocking(move || db2.evict_cache(take)).await
                    && n > 0
                {
                    tracing::info!("evercache: evicted {n} stale entries (cache size={})", db.cache_size());
                }
            }
        }
    }
}

/// Перечитывает `init.yaml`, когда меняется время его изменения. В Go — через
/// fsnotify с опросом про запас; здесь — опрос раз в 2 с.
async fn config_reloader(server: Arc<Server>, mut stop: tokio::sync::watch::Receiver<bool>) {
    let mtime = || {
        std::fs::metadata(CONFIG_PATH)
            .and_then(|m| m.modified())
            .ok()
    };
    let mut last: Option<SystemTime> = mtime();
    let mut tick = tokio::time::interval(Duration::from_secs(2));
    loop {
        tokio::select! {
            _ = stop.changed() => return,
            _ = tick.tick() => {}
        }
        let now = mtime();
        if now.is_none() || now == last {
            continue;
        }
        match ulov_config::load_config(CONFIG_PATH) {
            Ok(loaded) => {
                last = now;
                for w in &loaded.warnings {
                    tracing::warn!("{w}");
                }
                tracing::info!("config reload: {CONFIG_PATH} updated");
                server.update_config(loaded.config);
            }
            Err(e) => tracing::warn!("config reload: error reading {CONFIG_PATH}: {e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Много изменённых записей пишутся сразу, а не через 30 с; немного — ждут.
    #[tokio::test]
    async fn many_pending_records_are_written_early() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Db::new(ulov_config::Config::default(), dir.path()));
        let save = |key: &str, n: usize| {
            let row = |i: usize| serde_json::json!({"url": i.to_string(), "title": "x"});
            let bucket = (0..n)
                .map(|i| {
                    (
                        i.to_string(),
                        Some(row(i).as_object().unwrap().clone().into()),
                    )
                })
                .collect();
            db.save_bucket(key, bucket, ulov_filedb::GoTime::now());
        };
        save("мало:few", MAX_DIRTY_RECORDS - 1);
        let (_stop, stopped) = tokio::sync::watch::channel(false);
        tokio::spawn(background_jobs(db.clone(), stopped));
        tokio::time::sleep(Duration::from_millis(2500)).await;
        assert_eq!(db.dirty_count(), 1);
        save("ещё:one", 1);
        assert_eq!(db.dirty_records(), MAX_DIRTY_RECORDS);
        for _ in 0..100 {
            if db.dirty_count() == 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("still {} pending", db.dirty_records());
    }

    #[test]
    fn listen_addresses_like_go() {
        for (host, want) in [
            ("any", ":9117"),
            (" ANY ", ":9117"),
            ("", ":9117"),
            ("127.0.0.1", "127.0.0.1:9117"),
            ("::1", "[::1]:9117"),
            ("localhost", "localhost:9117"),
        ] {
            assert_eq!(listen_address(host, 9117), want, "{host:?}");
        }
    }

    #[tokio::test]
    async fn any_address_answers_over_ipv4() {
        let listener = listen_any("0").unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        // Порт занят — ошибка.
        let busy = listen_any(&port.to_string()).unwrap_err();
        assert_eq!(busy.kind(), io::ErrorKind::AddrInUse);
        for bad in ["65536", "-1", ""] {
            assert_eq!(listen_any(bad).unwrap_err().to_string(), "invalid port");
        }
    }

    #[test]
    fn ipv4_is_used_only_without_ipv6() {
        let no_ipv6 = || io::Error::from(io::ErrorKind::Unsupported);
        let busy = || io::Error::from(io::ErrorKind::AddrInUse);
        assert_eq!(or_ipv4(Ok(6), || Ok(4)).unwrap(), 6);
        assert_eq!(or_ipv4(Err(no_ipv6()), || Ok(4)).unwrap(), 4);
        assert!(or_ipv4(Err(busy()), || Ok(4)).is_err());
        let both = or_ipv4::<u8>(Err(no_ipv6()), || Err(busy())).unwrap_err();
        assert_eq!(both.kind(), io::ErrorKind::AddrInUse);
    }
}
