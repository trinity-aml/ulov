//! flaresolverr-go дочерним процессом: запуск, пересоздание, остановка.
//! Служба — flaresolverr-go любой версии или flaresolverr-rust (его порт на
//! Rust с тем же `/v1`, `init.yaml`, переменными и флагами).
//!
//! Порт `InitFlareService`, `getFlareService`, `recycleFlareService`,
//! `CloseFlareService` и `startXvfb` из `core/fetcher.go` jacred-go. Там служба —
//! библиотека в том же процессе, здесь — отдельный процесс за HTTP API `/v1`,
//! а пересоздание — его перезапуск.
//!
//! Зачем пересоздавать: процесс flaresolverr-go `208b3a4` (на нём закреплён
//! jacred-go) проходит челлендж только первым браузером, следующие холодные
//! прохождения падают по таймауту, пока службу не перезапустят: их браузеры
//! запускались с `--user-agent`, запомненным от первого. В 1.1.6 и в
//! flaresolverr-rust этого нет (замеры 2026-12-18 и 2026-12-24), а
//! пересоздание осталось, как в Go. Когда пересоздавать, решает `Fetcher`
//! (только после неудачного холодного прохождения, не чаще раза в 5 минут);
//! здесь — как.
//!
//! Устройство:
//! - служба стартует при первом запросе и после пересоздания — тоже при
//!   следующем запросе; умершая сама — перезапускается так же;
//! - работает в своём каталоге (`<Data>/temp/flaresolverr-go/`) со своим
//!   `init.yaml`: иначе она прочла бы `init.yaml` рядом со своим бинарником, а
//!   это может оказаться конфиг Ulov. Переменные окружения, которыми служба
//!   перекрывает файл (`HOST`, `PORT`, `HEADLESS`, …), из её окружения убраны:
//!   встроенная библиотека в jacred-go их тоже не читала;
//! - у каждого запуска свой `TMPDIR` (`<системный>/ulov-flare-<pid>-…`):
//!   туда пишут Chrome и драйвер, и после остановки каталог удаляется целиком.
//!   Профили браузера служба кладёт не туда, а в `FLARESOLVERR_TMPDIR`,
//!   `$XDG_RUNTIME_DIR/flaresolverr-go` или `/dev/shm/flaresolverr-go`, с
//!   файлом владельца, и профили умерших процессов убирает сама при запуске.
//!   jacred-go чистит `$TMPDIR/flaresolverr-go-profile-*` — с отдельно
//!   запущенной службой это удалило бы её живые профили. Каталог — в
//!   системном временном, а не в `Data`: Chrome кладёт в `TMPDIR` сокет
//!   `SingletonSocket`, путь к unix-сокету ограничен 107 байтами (то есть
//!   `TMPDIR` — не длиннее 62), и при глубоком каталоге Ulov браузер молча
//!   завершался (живой прогон 2026-12-19). Каталоги умерших процессов Ulov
//!   удаляются при запуске;
//! - своя группа процессов: при остановке добиваются и браузеры, если служба не
//!   убрала их сама; на Linux служба и Xvfb получают SIGTERM, если Ulov умрёт.

use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use futures_util::FutureExt;
use futures_util::future::Shared;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use ulov_config::{FlareSolverrGoConfig, UnixMode};

use crate::camoufox::Camoufox;
use crate::chromepin::ChromePin;
use crate::cloak::CloakBrowser;
use crate::flare::{BoxFuture, FlareBackend, HttpFlare, V1Request, V1Response};

/// Путь к бинарнику службы, если он не рядом с Ulov и не в PATH.
pub const BINARY_ENV: &str = "ULOV_FLARESOLVERR";
/// Имена, под которыми служба ищется рядом с Ulov, затем в PATH. Бинарник
/// flaresolverr-rust собирается как `flaresolverr`: его переименовывают или
/// указывают в `ULOV_FLARESOLVERR`.
const BINARY_NAMES: [&str; 2] = ["flaresolverr-go", "flaresolverr-rust"];
const READY_TIMEOUT: Duration = Duration::from_secs(30);
/// Сколько ждать штатной остановки. Дольше нет смысла: служба ждёт
/// незавершённые запросы до 30 с, а `Close()` в jacred-go гасит браузеры сразу.
const STOP_GRACE: Duration = Duration::from_secs(5);

/// Переменные, которыми служба перекрывает свой `init.yaml` (у flaresolverr-go
/// с 1.1.6 и у flaresolverr-rust — ещё часовой пояс и язык браузера).
const SERVICE_ENV: [&str; 20] = [
    "HOST",
    "PORT",
    "BROWSER_BACKEND",
    "BROWSER_PATH",
    "DRIVER_PATH",
    "DRIVER_CACHE_DIR",
    "DRIVER_AUTO_DOWNLOAD",
    "CHROME_FOR_TESTING_URL",
    "HEADLESS",
    "STARTUP_USER_AGENT",
    "LOG_HTML",
    "DISABLE_MEDIA",
    "PROMETHEUS_ENABLED",
    "PROMETHEUS_PORT",
    "LOG_LEVEL",
    "PROXY_URL",
    "PROXY_USERNAME",
    "PROXY_PASSWORD",
    "BROWSER_TIMEZONE",
    "BROWSER_LANGUAGE",
];

/// Браузер для службы — итог `InitFlareService` + `getFlareService`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BrowserSetup {
    pub backend: String,
    pub browser_path: String,
    pub driver_path: String,
    pub headless: bool,
    pub driver_auto_download: bool,
}

impl BrowserSetup {
    /// Настройки как есть, без загрузок.
    fn plain(cfg: &FlareSolverrGoConfig) -> BrowserSetup {
        let path = |v: &str| {
            if v.trim().is_empty() {
                v.to_string()
            } else {
                anchored(PathBuf::from(v)).to_string_lossy().into_owned()
            }
        };
        BrowserSetup {
            backend: cfg.browser_backend.clone(),
            browser_path: path(&cfg.browser_path),
            driver_path: path(&cfg.driver_path),
            headless: cfg.headless(),
            // Явный драйвер — выбор оператора: другой, возможно несовместимый,
            // библиотека качать не должна.
            driver_auto_download: cfg.driver_path.is_empty(),
        }
    }
}

/// Откуда браузеры качаются: CloakBrowser, Chrome for Testing и Camoufox.
#[derive(Clone, Default)]
pub struct BrowserDownloads {
    pub cloak: CloakBrowser,
    pub chrome: ChromePin,
    pub camoufox: Camoufox,
}

/// `InitFlareService` + `getFlareService`.
///
/// `chrome_version` — Chrome for Testing этой версии (качается при
/// необходимости); его пути идут в службу, только если путь браузера или
/// драйвера не задан явно. Не вышло — системный Chrome.
///
/// `cloakbrowser` — псевдоним jacred-go, служба его не знает: браузер и
/// chromedriver берутся из архива CloakBrowser (качается при необходимости),
/// а службе передаётся обычный `chromedriver` с этими путями — безусловно,
/// чтобы забытый `browser_path` от другого бэкенда не победил. Не вышло —
/// обычный Chrome (или закреплённый, если он есть).
///
/// `geckodriver` без пути браузера (после обрезки пробелов) — Camoufox:
/// установленный или последний релиз. Его путь главнее закреплённого Chrome;
/// не вышло — служба ищет браузер сама, а путь закреплённого Chrome всё равно
/// идёт ей, как у Go.
pub(crate) async fn resolve_browser(
    cfg: &FlareSolverrGoConfig,
    dl: &BrowserDownloads,
) -> BrowserSetup {
    let mut s = BrowserSetup::plain(cfg);
    let mut pinned = None;
    let version = cfg.chrome_version.trim();
    if !version.is_empty() {
        tracing::info!("chrome-pin: ensuring Chrome for Testing {version}");
        match dl.chrome.ensure(version).await {
            Ok((b, d)) => {
                tracing::info!("chrome-pin: chrome={} driver={}", b.display(), d.display());
                pinned = Some((b, d));
            }
            Err(e) => tracing::warn!("chrome-pin: {e} (falling back to system Chrome)"),
        }
    }
    if s.backend.trim().eq_ignore_ascii_case("cloakbrowser") {
        s.backend = "chromedriver".into();
        match dl.cloak.ensure().await {
            Ok((b, d)) => {
                s.browser_path = b.to_string_lossy().into_owned();
                s.driver_path = d.to_string_lossy().into_owned();
                s.driver_auto_download = false;
                // Замер jacred-go на rutracker: с окном управляемый челлендж
                // проходит за ~7 с без клика, без окна — зацикливается на
                // виджете Turnstile. Окно даёт Xvfb.
                if s.headless {
                    tracing::warn!(
                        "cloakbrowser: headless is on — CF managed challenges that need an interactive Turnstile will loop; set flaresolverr_go.headless: false"
                    );
                }
            }
            Err(e) => {
                tracing::warn!("cloakbrowser: {e} (falling back to stock Chrome)");
                s.browser_path.clear();
            }
        }
    }
    // Camoufox — при `geckodriver` без пути браузера: установленный или
    // скачанный. Текст ошибки уже начинается с «camoufox: », как у Go.
    if s.browser_path.trim().is_empty() && s.backend.trim().eq_ignore_ascii_case("geckodriver") {
        match dl.camoufox.ensure().await {
            Ok(p) => {
                tracing::info!("camoufox: using {}", p.display());
                s.browser_path = p.to_string_lossy().into_owned();
            }
            Err(e) => {
                tracing::warn!("camoufox: {e} (flaresolverr-go will try its own discovery)")
            }
        }
    }
    // Явный путь — выбор оператора, он главнее закреплённого (у Go —
    // сравнение с "" без обрезки пробелов).
    if let Some((b, d)) = pinned {
        if s.browser_path.is_empty() {
            s.browser_path = b.to_string_lossy().into_owned();
        }
        if s.driver_path.is_empty() {
            s.driver_path = d.to_string_lossy().into_owned();
            s.driver_auto_download = false;
        }
    }
    s
}

/// `init.yaml` службы. Строки — в JSON-кавычках: это корректные YAML-строки.
pub(crate) fn service_yaml(s: &BrowserSetup, port: u16) -> String {
    let q = |v: &str| serde_json::to_string(v).expect("строка");
    let backend = if s.backend.trim().is_empty() {
        "auto"
    } else {
        s.backend.trim()
    };
    format!(
        "# Пишется ulov при каждом запуске службы; правки затрутся.\n\
         host: \"127.0.0.1\"\n\
         port: {port}\n\
         browser_backend: {}\n\
         browser_path: {}\n\
         driver_path: {}\n\
         driver_auto_download: {}\n\
         headless: {}\n\
         log_level: \"info\"\n\
         log_html: false\n\
         disable_media: false\n\
         prometheus_enabled: false\n",
        q(backend),
        q(&s.browser_path),
        q(&s.driver_path),
        s.driver_auto_download,
        s.headless,
    )
}

/// Путь от каталога Ulov. Служба запускается в своём рабочем каталоге, и
/// относительный путь там значил бы другое; в Go служба работает внутри
/// процесса, и пути отсчитываются от его каталога. Голое имя остаётся как
/// есть: его ищут в PATH.
fn anchored(p: PathBuf) -> PathBuf {
    if p.is_relative() && p.parent().is_some_and(|d| !d.as_os_str().is_empty()) {
        std::path::absolute(&p).unwrap_or(p)
    } else {
        p
    }
}

/// Где браузеру показать окно.
enum Display {
    /// Дисплей процесса или система, где он не нужен.
    Inherited,
    Own(String),
    Missing,
}

fn no_binary() -> String {
    format!(
        "flaresolverr-go: binary not found — set {BINARY_ENV}, or put flaresolverr-go or flaresolverr-rust next to ulov or in PATH"
    )
}

/// Бинарник службы: из `ULOV_FLARESOLVERR`, иначе `flaresolverr-go` или
/// `flaresolverr-rust` рядом с исполняемым файлом Ulov, иначе в PATH. Только
/// под этими именами: в PATH `flaresolverr` может оказаться Python-версией,
/// которая не понимает ни `init.yaml`, ни флагов.
pub fn find_binary() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os(BINARY_ENV).filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(p));
    }
    let dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf));
    locate(dir.as_deref(), std::env::var_os("PATH").as_deref())
}

fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join(name))
        .find(|p| is_executable(p))
}

/// Сначала все имена рядом с Ulov (`beside`), затем все — по каталогам PATH.
pub(crate) fn locate(beside: Option<&Path>, path: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    let near = beside.and_then(|d| {
        BINARY_NAMES
            .iter()
            .map(|n| d.join(exe(n)))
            .find(|p| is_executable(p))
    });
    near.or_else(|| {
        let path = path?;
        BINARY_NAMES.iter().find_map(|n| {
            std::env::split_paths(path)
                .map(|d| d.join(exe(n)))
                .find(|p| is_executable(p))
        })
    })
}

/// `flaresolverr-go.exe` на Windows.
fn exe(name: &str) -> String {
    format!("{name}{}", std::env::consts::EXE_SUFFIX)
}

fn is_executable(p: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    p.is_file()
}

type SetupFuture = Shared<BoxFuture<'static, BrowserSetup>>;

struct Running {
    child: Child,
    pid: u32,
    http: HttpFlare,
    tmp: PathBuf,
}

#[derive(Default)]
struct Xvfb {
    child: Option<Child>,
    display: Option<String>,
}

/// Служба браузера, которую Ulov запускает и перезапускает сам.
pub struct FlareProcess {
    cfg: FlareSolverrGoConfig,
    binary: Option<PathBuf>,
    work: PathBuf,
    downloads: BrowserDownloads,
    setup: Mutex<Option<SetupFuture>>,
    running: tokio::sync::Mutex<Option<Running>>,
    xvfb: tokio::sync::Mutex<Xvfb>,
    /// `DISPLAY` процесса и путь к Xvfb.
    display_var: Option<std::ffi::OsString>,
    xvfb_path: Option<PathBuf>,
    generation: AtomicU64,
    closed: AtomicBool,
    /// Где заводятся каталоги запусков (`TMPDIR` службы).
    tmp_root: PathBuf,
    /// `ulov-flare-<pid>-<экземпляр>.`: экземпляров в одном процессе
    /// бывает несколько (тесты), и их каталоги не должны совпадать.
    tmp_prefix: String,
}

/// Начало имени каталога запуска; дальше — pid процесса Ulov.
const RUN_DIR_PREFIX: &str = "ulov-flare-";

static INSTANCES: AtomicU64 = AtomicU64::new(0);

impl FlareProcess {
    /// Бинарник — `find_binary`, рабочий каталог — `<data>/temp/flaresolverr-go`,
    /// CloakBrowser и Chrome for Testing — в кэше пользователя, как у jacred-go.
    pub fn new(cfg: &FlareSolverrGoConfig, data_dir: &Path) -> FlareProcess {
        FlareProcess::with(
            cfg,
            find_binary(),
            data_dir.join("temp").join("flaresolverr-go"),
            BrowserDownloads::default(),
        )
    }

    pub fn with(
        cfg: &FlareSolverrGoConfig,
        binary: Option<PathBuf>,
        work: PathBuf,
        downloads: BrowserDownloads,
    ) -> FlareProcess {
        // Служба запускается в `work`: её TMPDIR и сам `work` должны значить
        // то же, что для Ulov (у бинарника каталог данных — `Data`).
        let work = std::path::absolute(&work).unwrap_or(work);
        let binary = binary.map(anchored);
        // Остатки после аварийного завершения: профили прошлых запусков (и
        // каталог прежнего устройства, `work/tmp`).
        let _ = std::fs::remove_dir_all(work.join("tmp"));
        let tmp_root = std::env::temp_dir();
        sweep_dead_runs(&tmp_root);
        let tmp_prefix = format!(
            "{RUN_DIR_PREFIX}{}-{}.",
            std::process::id(),
            INSTANCES.fetch_add(1, Ordering::SeqCst) + 1
        );
        FlareProcess {
            tmp_root,
            tmp_prefix,
            cfg: cfg.clone(),
            binary,
            work,
            downloads,
            setup: Mutex::new(None),
            running: tokio::sync::Mutex::new(None),
            xvfb: tokio::sync::Mutex::new(Xvfb::default()),
            display_var: std::env::var_os("DISPLAY"),
            xvfb_path: which("Xvfb"),
            generation: AtomicU64::new(0),
            closed: AtomicBool::new(false),
        }
    }

    /// `TMPDIR` запуска номер `generation`.
    pub(crate) fn run_dir(&self, generation: u64) -> PathBuf {
        self.tmp_root
            .join(format!("{}{generation}", self.tmp_prefix))
    }

    /// Начать готовить браузер (CloakBrowser может качаться минутами) сразу,
    /// а не при первом челлендже — как `InitFlareService` при запуске jacred-go.
    /// Вызывать внутри runtime tokio: подготовка идёт его задачей.
    /// Без службы браузер не нужен, и 217 МБ не качаются.
    pub fn prepare(&self) {
        if self.binary.is_some() {
            drop(self.setup_future());
        } else {
            tracing::info!("{}; trackers behind Cloudflare will not work", no_binary());
        }
    }

    /// Подготовка идёт отдельной задачей: запрос, не дождавшийся её, не
    /// прерывает загрузку, и следующий ждёт ту же.
    fn setup_future(&self) -> SetupFuture {
        let mut slot = self.setup.lock().unwrap();
        if let Some(f) = slot.as_ref() {
            return f.clone();
        }
        let (cfg, dl) = (self.cfg.clone(), self.downloads.clone());
        let task = tokio::spawn(async move { resolve_browser(&cfg, &dl).await });
        let plain = BrowserSetup::plain(&self.cfg);
        let fut: BoxFuture<'static, BrowserSetup> = Box::pin(async move {
            task.await.unwrap_or_else(|e| {
                tracing::error!("flaresolverr-go: preparing the browser failed: {e}");
                plain
            })
        });
        let shared = fut.shared();
        *slot = Some(shared.clone());
        shared
    }

    /// Работающая служба; если её нет или она умерла — запуск.
    async fn client(&self, timeout: Duration) -> Result<HttpFlare, String> {
        if self.closed.load(Ordering::SeqCst) {
            return Err("flaresolverr-go: shutting down".into());
        }
        let binary = self.binary.as_deref().ok_or_else(no_binary)?;
        let setup = tokio::time::timeout(timeout, self.setup_future())
            .await
            .map_err(|_| "flaresolverr-go: the browser is still being prepared".to_string())?;
        let mut running = self.running.lock().await;
        if let Some(r) = running.as_mut() {
            match r.child.try_wait() {
                Ok(None) => return Ok(r.http.clone()),
                Ok(Some(status)) => tracing::warn!(
                    "flaresolverr-go: pid {} exited ({status}); starting a new one",
                    r.pid
                ),
                Err(e) => tracing::warn!("flaresolverr-go: pid {}: {e}; starting a new one", r.pid),
            }
            if let Some(r) = running.take() {
                stop(r).await;
            }
        }
        if self.closed.load(Ordering::SeqCst) {
            return Err("flaresolverr-go: shutting down".into());
        }
        let r = self.spawn(binary, setup).await?;
        let http = r.http.clone();
        *running = Some(r);
        Ok(http)
    }

    pub(crate) fn command(
        &self,
        binary: &Path,
        port: u16,
        tmp: &Path,
        display: Option<&str>,
    ) -> Command {
        let mut cmd = Command::new(binary);
        cmd.current_dir(&self.work)
            .args(["-host", "127.0.0.1", "-port", &port.to_string()])
            .env("TMPDIR", tmp)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        cmd.env("TEMP", tmp).env("TMP", tmp);
        for k in SERVICE_ENV {
            cmd.env_remove(k);
        }
        if let Some(d) = display {
            cmd.env("DISPLAY", d);
        }
        #[cfg(unix)]
        cmd.process_group(0);
        die_with_parent(&mut cmd);
        cmd
    }

    async fn spawn(&self, binary: &Path, mut setup: BrowserSetup) -> Result<Running, String> {
        let mut display = None;
        if !setup.headless {
            match self.display().await {
                Display::Inherited => {}
                Display::Own(d) => display = Some(d),
                // Без дисплея браузер с окном не запустится совсем.
                Display::Missing => {
                    tracing::warn!(
                        "flaresolverr-go: no display (install xvfb) — running the browser headless; most Cloudflare challenges need a window"
                    );
                    setup.headless = true;
                }
            }
        }
        let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let tmp = self.run_dir(generation);
        make_private_dir(&tmp)
            .map_err(|e| format!("flaresolverr-go: mkdir {}: {e}", tmp.display()))?;
        std::fs::create_dir_all(&self.work)
            .map_err(|e| format!("flaresolverr-go: mkdir {}: {e}", self.work.display()))?;
        let port = free_port().map_err(|e| format!("flaresolverr-go: no free port: {e}"))?;
        let conf = self.work.join("init.yaml");
        std::fs::write(&conf, service_yaml(&setup, port))
            .map_err(|e| format!("flaresolverr-go: write {}: {e}", conf.display()))?;
        let mut child = self
            .command(binary, port, &tmp, display.as_deref())
            .spawn()
            .map_err(|e| {
                let _ = std::fs::remove_dir_all(&tmp);
                format!("flaresolverr-go: start {}: {e}", binary.display())
            })?;
        let pid = child.id().unwrap_or(0);
        forward_lines(child.stdout.take());
        forward_lines(child.stderr.take());
        let running = Running {
            child,
            pid,
            http: HttpFlare::new(&format!("http://127.0.0.1:{port}")),
            tmp,
        };
        match wait_ready(running, port).await {
            Ok(r) => {
                tracing::info!(
                    "flaresolverr-go: started pid {pid} on 127.0.0.1:{port} (backend {}, headless {})",
                    if setup.backend.is_empty() {
                        "auto"
                    } else {
                        &setup.backend
                    },
                    setup.headless
                );
                Ok(r)
            }
            Err(e) => Err(format!("flaresolverr-go: {e}")),
        }
    }

    /// Дисплей для браузера с окном: свой Xvfb, если у процесса нет `DISPLAY`.
    /// Один на всё время работы, как в jacred-go: в замере пересоздания его не
    /// было. Умер — запускается заново.
    async fn display(&self) -> Display {
        // На Windows и macOS окна есть и без X-сервера.
        if cfg!(any(windows, target_os = "macos"))
            || self.display_var.as_ref().is_some_and(|d| !d.is_empty())
        {
            return Display::Inherited;
        }
        let mut x = self.xvfb.lock().await;
        if let Some(child) = x.child.as_mut()
            && matches!(child.try_wait(), Ok(None))
            && let Some(d) = &x.display
        {
            return Display::Own(d.clone());
        }
        *x = Xvfb::default();
        match start_xvfb(self.xvfb_path.as_deref()).await {
            Some((child, display)) => {
                x.child = Some(child);
                x.display = Some(display.clone());
                Display::Own(display)
            }
            None => Display::Missing,
        }
    }

    #[cfg(test)]
    pub(crate) async fn pid(&self) -> Option<u32> {
        self.running.lock().await.as_ref().map(|r| r.pid)
    }
}

impl FlareBackend for FlareProcess {
    fn request(&self, req: V1Request, timeout: Duration) -> BoxFuture<'_, V1Response> {
        Box::pin(async move {
            match self.client(timeout).await {
                Ok(http) => http.call(&req, timeout).await,
                Err(e) => V1Response::error(e),
            }
        })
    }

    /// `recycleFlareService`: остановить службу; новая стартует при следующем
    /// запросе. Кэш кук живёт в `Fetcher` и не трогается.
    fn recycle<'a>(&'a self, reason: &'a str) -> BoxFuture<'a, bool> {
        Box::pin(async move {
            if self.closed.load(Ordering::SeqCst) {
                return false;
            }
            let Some(old) = self.running.lock().await.take() else {
                return false;
            };
            let pid = old.pid;
            stop(old).await;
            tracing::info!(
                "flaresolverr-go: stopped pid {pid} ({reason}); the next request starts a new one"
            );
            true
        })
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            self.closed.store(true, Ordering::SeqCst);
            if let Some(r) = self.running.lock().await.take() {
                stop(r).await;
            }
            let mut x = self.xvfb.lock().await;
            if let Some(mut child) = x.child.take() {
                let _ = child.kill().await;
                tracing::info!("xvfb: stopped");
            }
            *x = Xvfb::default();
            for g in 1..=self.generation.load(Ordering::SeqCst) {
                let _ = std::fs::remove_dir_all(self.run_dir(g));
            }
        })
    }
}

/// Ждёт, пока служба начнёт принимать соединения. Порт выбран заранее, и его
/// мог занять кто-то другой: тогда служба сразу выйдет с ошибкой — поэтому
/// после соединения ещё раз проверяется, что она жива.
async fn wait_ready(mut r: Running, port: u16) -> Result<Running, String> {
    let deadline = Instant::now() + READY_TIMEOUT;
    let mut connected = false;
    loop {
        if let Ok(Some(status)) = r.child.try_wait() {
            let _ = std::fs::remove_dir_all(&r.tmp);
            return Err(format!("pid {} exited at start ({status})", r.pid));
        }
        if connected {
            return Ok(r);
        }
        if tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .is_ok()
        {
            connected = true;
            tokio::time::sleep(Duration::from_millis(200)).await;
            continue;
        }
        if Instant::now() > deadline {
            let pid = r.pid;
            stop(r).await;
            return Err(format!(
                "pid {pid} did not listen on 127.0.0.1:{port} within {}s",
                READY_TIMEOUT.as_secs()
            ));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// SIGTERM и до `STOP_GRACE` на штатную остановку (служба сама гасит браузеры
/// и чистит за собой), затем SIGKILL всей группе — браузерам, которые она не
/// погасила, — и удаление `TMPDIR` этого запуска.
async fn stop(mut r: Running) {
    signal(r.pid, false, Signal::Term);
    let graceful = tokio::time::timeout(STOP_GRACE, r.child.wait())
        .await
        .is_ok();
    signal(r.pid, true, Signal::Kill);
    if !graceful {
        tracing::warn!(
            "flaresolverr-go: pid {} did not stop within {}s — killed",
            r.pid,
            STOP_GRACE.as_secs()
        );
        let _ = r.child.wait().await;
    }
    let _ = std::fs::remove_dir_all(&r.tmp);
}

enum Signal {
    Term,
    Kill,
}

/// Сигнал процессу или, при `group`, всей его группе (pgid = pid: группа
/// заведена при запуске).
fn signal(pid: u32, group: bool, sig: Signal) {
    #[cfg(unix)]
    {
        let Ok(pid) = i32::try_from(pid) else {
            return;
        };
        if pid <= 0 {
            return;
        }
        let sig = match sig {
            Signal::Term => libc::SIGTERM,
            Signal::Kill => libc::SIGKILL,
        };
        // SAFETY: kill(2) только посылает сигнал; pid проверен на > 0, так что
        // ни «все процессы» (-1), ни своя группа (0) не задеваются.
        unsafe {
            libc::kill(if group { -pid } else { pid }, sig);
        }
    }
    // На Windows штатной остановки нет: сразу всё дерево процессов.
    #[cfg(not(unix))]
    if matches!(sig, Signal::Term) && !group {
        let _ = std::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// На Linux — SIGTERM ребёнку, если Ulov умрёт (PR_SET_PDEATHSIG): иначе
/// служба с браузерами переживёт его. Сигнал приходит со смертью потока,
/// запустившего процесс: запуск идёт из рабочего потока tokio, а они живут до
/// конца runtime (из `spawn_blocking` запускать нельзя — его потоки уходят
/// через 10 с простоя).
fn die_with_parent(cmd: &mut Command) {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: в замыкании — только prctl(2), он безопасен между fork и exec.
        unsafe {
            cmd.pre_exec(|| {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = cmd;
}

fn free_port() -> io::Result<u16> {
    Ok(std::net::TcpListener::bind("127.0.0.1:0")?
        .local_addr()?
        .port())
}

/// Строки вывода службы — в журнал Ulov. На уровне `info` flaresolverr-go
/// значений кук не пишет.
fn forward_lines<R: tokio::io::AsyncRead + Unpin + Send + 'static>(stream: Option<R>) {
    let Some(stream) = stream else {
        return;
    };
    tokio::spawn(async move {
        let mut lines = BufReader::new(stream).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            tracing::info!(target: "flaresolverr-go", "{line}");
        }
    });
}

/// `startXvfb`: первый свободный дисплей :99–:119. Отличие от Go: занятый
/// дисплей пропускается, а не «чистится» — Go удалял сокет на любом дисплее,
/// где тот был, в том числе у живого чужого X-сервера.
async fn start_xvfb(path: Option<&Path>) -> Option<(Child, String)> {
    let Some(path) = path else {
        tracing::warn!("xvfb: not found");
        return None;
    };
    for n in 99..120 {
        let lock = PathBuf::from(format!("/tmp/.X{n}-lock"));
        if lock_owner(&lock).is_some_and(alive) {
            continue;
        }
        let disp = format!(":{n}");
        let mut cmd = Command::new(path);
        cmd.args([
            disp.as_str(),
            "-screen",
            "0",
            "1920x1080x24",
            "-nolisten",
            "tcp",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
        die_with_parent(&mut cmd);
        let Ok(mut child) = cmd.spawn() else {
            continue;
        };
        let pid = child.id();
        let socket = PathBuf::from(format!("/tmp/.X11-unix/X{n}"));
        let mut ready = false;
        for _ in 0..50 {
            if !matches!(child.try_wait(), Ok(None)) {
                break;
            }
            // Сокет мог остаться от умершего сервера; готовность — это наш
            // замок и сокет.
            if lock_owner(&lock) == pid && socket.exists() {
                ready = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        if !ready {
            let _ = child.kill().await;
            continue;
        }
        tracing::info!("xvfb: started on {disp} (pid {})", pid.unwrap_or(0));
        return Some((child, disp));
    }
    tracing::warn!("xvfb: failed to start on any display :99-:119");
    None
}

/// Свежий каталог только для себя (0700). Каталог с тем же именем от
/// прежнего процесса с тем же pid удаляется; ссылка не разыменовывается.
fn make_private_dir(dir: &Path) -> io::Result<()> {
    let _ = std::fs::remove_dir_all(dir);
    std::fs::DirBuilder::new().unix_mode(0o700).create(dir)
}

/// Каталоги запусков умерших процессов Ulov: остались после аварии.
/// Каталоги живых (другой экземпляр Ulov) не трогаются.
fn sweep_dead_runs(root: &Path) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for e in entries.flatten() {
        let name = e.file_name();
        let Some(pid) = name
            .to_str()
            .and_then(|n| n.strip_prefix(RUN_DIR_PREFIX))
            .and_then(|rest| rest.split('-').next())
            .and_then(|p| p.parse::<u32>().ok())
        else {
            continue;
        };
        if pid != std::process::id() && !alive(pid) {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
}

fn lock_owner(lock: &Path) -> Option<u32> {
    std::fs::read_to_string(lock).ok()?.trim().parse().ok()
}

pub(crate) fn alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        let Ok(pid) = i32::try_from(pid) else {
            return false;
        };
        if pid <= 0 {
            return false;
        }
        // SAFETY: сигнал 0 ничего не посылает, только проверяет процесс.
        let rc = unsafe { libc::kill(pid, 0) };
        rc == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    // Не узнать — считается живым: лишний каталог лучше удалённого у живого.
    #[cfg(not(unix))]
    {
        let _ = pid;
        true
    }
}

#[cfg(test)]
#[path = "flareproc_tests.rs"]
mod tests;
