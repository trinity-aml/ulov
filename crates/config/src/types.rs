//! Типы конфига. Порт jacred-go `app/types.go`.
//!
//! JSON-имена полей — контракт с `/admin/config` и `server/wwwroot/settings.html`:
//! страница получает конфиг этим JSON и присылает его обратно при сохранении.
//! `omitempty` из Go передан через `skip_serializing_if`.
//!
//! Ключей jacred-go, которые здесь ничего не меняют, нет (список —
//! `tests/support/removed.rs`): файл с ними читается, обратно они не пишутся.
//!
//! `Default` у всех типов — нулевые значения, как у Go-структуры без инициализации
//! (`var cfg Config`). Конфиг по умолчанию из Go (`DefaultConfig()`) — это
//! [`Config::defaults`].

use serde::{Deserialize, Deserializer, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LoginSettings {
    pub u: String,
    pub p: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProxySettings {
    pub pattern: String,
    #[serde(rename = "useAuth")]
    pub use_auth: bool,
    pub username: String,
    pub password: String,
    #[serde(deserialize_with = "null_as_empty")]
    pub list: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Evercache {
    pub enable: bool,
    #[serde(rename = "validHour")]
    pub valid_hour: i64,
    #[serde(rename = "maxOpenWriteTask")]
    pub max_open_write_task: i64,
    #[serde(rename = "dropCacheTake")]
    pub drop_cache_take: i64,
}

/// Только Torznab XML (Sonarr, Radarr, Prowlarr). Jackett JSON от этого не зависит.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TorznabSettings {
    pub enable: bool,
    /// Дописывать теги озвучки к заголовку в XML: `Title | [voice1 voice2].rus`.
    #[serde(rename = "enrichTitles")]
    pub enrich_titles: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TracksIntervalConfig {
    pub task0: i64,
    pub task1: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TrackerSettings {
    pub host: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub alias: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub cookie: String,
    pub log: bool,
    #[serde(rename = "useproxy")]
    pub use_proxy: bool,
    #[serde(rename = "insecureSkipVerify", skip_serializing_if = "is_false")]
    pub insecure_skip_verify: bool,
    /// `standard` (по умолчанию) или `flaresolverr`. Только подсказка: автоопределение
    /// Cloudflare главнее.
    #[serde(rename = "fetchmode", skip_serializing_if = "String::is_empty")]
    pub fetch_mode: String,
    /// Свой User-Agent для обычных запросов. Нужен, когда в `cookie` лежит
    /// `cf_clearance` из настоящего браузера: Cloudflare привязывает куку к UA.
    #[serde(rename = "useragent", skip_serializing_if = "String::is_empty")]
    pub user_agent: String,
    #[serde(rename = "parseDelay")]
    pub parse_delay: i64,
    pub login: LoginSettings,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FlareSolverrGoConfig {
    /// 1 — браузерная работа строго по очереди; 0 — прежний предел 2.
    #[serde(rename = "max_concurrent_solves", skip_serializing_if = "is_zero")]
    pub max_concurrent_solves: i64,
    /// `cloakbrowser` (по умолчанию; в jacred-go — `auto`), `chromedriver`,
    /// `geckodriver` или `auto` (он же — пустая строка).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub browser_backend: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub browser_path: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub driver_path: String,
    /// `None` — по браузеру: `FlareSolverrGoConfig::headless`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub headless: Option<bool>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub chrome_version: String,
}

impl FlareSolverrGoConfig {
    /// Без окна ли браузер. Не задано — без окна все, кроме CloakBrowser: он
    /// проходит управляемый челлендж Cloudflare только с окном. У Go — все.
    pub fn headless(&self) -> bool {
        self.headless.unwrap_or(
            !self
                .browser_backend
                .trim()
                .eq_ignore_ascii_case("cloakbrowser"),
        )
    }
}

/// Один реестр трекеров. Из него выводятся поля конфига, значения по умолчанию,
/// поиск секции по имени в init.yaml и порядок записи — в jacred-go это четыре
/// отдельно поддерживаемых списка (`types.go`, `DefaultConfig`, `trackerByName`,
/// `MarshalYAML`), и они расходились.
macro_rules! trackers {
    ($(
        $field:ident => $name:literal {
            host: $host:literal, parse_delay: $pd:literal
            $(, insecure_skip_verify: $isv:literal)?
        }
    ),* $(,)?) => {
        /// Настройки всех трекеров. В JSON — ключи верхнего уровня конфига (`"Rutor"`, …).
        #[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
        #[serde(default)]
        pub struct Trackers {
            $(
                #[serde(rename = $name)]
                pub $field: TrackerSettings,
            )*
        }

        impl Trackers {
            /// Имена секций init.yaml в порядке записи.
            pub const NAMES: &'static [&'static str] = &[$($name),*];

            /// Значения по умолчанию из jacred-go `DefaultConfig()`.
            pub fn defaults() -> Self {
                Self {
                    $(
                        $field: TrackerSettings {
                            host: $host.to_string(),
                            parse_delay: $pd,
                            $(insecure_skip_verify: $isv,)?
                            ..Default::default()
                        },
                    )*
                }
            }

            /// Секция по имени из init.yaml, с учётом старых имён (`Anilibria`).
            pub fn get(&self, name: &str) -> Option<&TrackerSettings> {
                match canonical_name(name) {
                    $($name => Some(&self.$field),)*
                    _ => None,
                }
            }

            pub fn get_mut(&mut self, name: &str) -> Option<&mut TrackerSettings> {
                match canonical_name(name) {
                    $($name => Some(&mut self.$field),)*
                    _ => None,
                }
            }

            /// Все трекеры в порядке записи.
            pub fn iter(&self) -> impl Iterator<Item = (&'static str, &TrackerSettings)> {
                [$(($name, &self.$field)),*].into_iter()
            }
        }
    };
}

/// Старые имена секций, которые всё ещё читаются.
const TRACKER_ALIASES: &[(&str, &str)] = &[("Anilibria", "Aniliberty")];

fn canonical_name(name: &str) -> &str {
    TRACKER_ALIASES
        .iter()
        .find(|(old, _)| *old == name)
        .map_or(name, |(_, new)| new)
}

trackers! {
    rutor => "Rutor" { host: "https://rutor.is", parse_delay: 7000 },
    megapeer => "Megapeer" { host: "https://megapeer.vip", parse_delay: 7000 },
    torrent_by => "TorrentBy" { host: "https://torrent.by", parse_delay: 7000, insecure_skip_verify: true },
    kinozal => "Kinozal" { host: "https://kinozal.guru", parse_delay: 7000 },
    nnm_club => "NNMClub" { host: "https://nnmclub.to", parse_delay: 7000 },
    bitru => "Bitru" { host: "https://bitru.org", parse_delay: 7000 },
    toloka => "Toloka" { host: "https://toloka.to", parse_delay: 7000 },
    mazepa => "Mazepa" { host: "https://mazepa.to", parse_delay: 7000 },
    rutracker => "Rutracker" { host: "https://rutracker.org", parse_delay: 7000 },
    selezen => "Selezen" { host: "https://use.selezen.club", parse_delay: 7000 },
    lostfilm => "Lostfilm" { host: "https://www.lostfilm.tv", parse_delay: 7000 },
    animelayer => "Animelayer" { host: "https://animelayer.ru", parse_delay: 7000 },
    anidub => "Anidub" { host: "https://tr.anidub.com", parse_delay: 7000 },
    aniliberty => "Aniliberty" { host: "https://aniliberty.top", parse_delay: 7000 },
    knaben => "Knaben" { host: "https://api.knaben.org", parse_delay: 7000 },
    anistar => "Anistar" { host: "https://anistar.org", parse_delay: 7000 },
    anifilm => "Anifilm" { host: "https://anifilm.pro", parse_delay: 7000 },
    leproduction => "Leproduction" { host: "https://www.le-production.tv", parse_delay: 7000 },
    korsars => "Korsars" { host: "https://korsars.pro", parse_delay: 7000 },
    ultradox => "Ultradox" { host: "https://ultradox.vip", parse_delay: 7000 },
    anibelka => "Anibelka" { host: "https://anibelka.com", parse_delay: 7000 },
    subs_please => "SubsPlease" { host: "https://subsplease.org", parse_delay: 1000 },
    rudub => "Rudub" { host: "https://rudub.world", parse_delay: 7000 },
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    #[serde(rename = "listenip")]
    pub listen_ip: String,
    #[serde(rename = "listenport")]
    pub listen_port: i64,
    /// Запускать задания из `scheduler_file` внутри процесса. По умолчанию выключено:
    /// на проде работает системный cron, и вместе они выполняли бы каждое задание дважды.
    pub scheduler: bool,
    #[serde(rename = "schedulerfile")]
    pub scheduler_file: String,
    #[serde(rename = "apikey", skip_serializing_if = "String::is_empty")]
    pub api_key: String,
    #[serde(rename = "devkey", skip_serializing_if = "String::is_empty")]
    pub dev_key: String,
    #[serde(rename = "mergeduplicates")]
    pub merge_duplicates: bool,
    #[serde(rename = "mergenumduplicates")]
    pub merge_num_duplicates: bool,
    #[serde(rename = "logParsers")]
    pub log_parsers: bool,
    #[serde(rename = "logFdb")]
    pub log_fdb: bool,
    #[serde(rename = "logFdbRetentionDays")]
    pub log_fdb_retention_days: i64,
    #[serde(rename = "logFdbMaxSizeMb")]
    pub log_fdb_max_size_mb: i64,
    #[serde(rename = "logFdbMaxFiles")]
    pub log_fdb_max_files: i64,
    #[serde(rename = "fdbPathLevels")]
    pub fdb_path_levels: i64,
    #[serde(rename = "openstats")]
    pub open_stats: bool,
    #[serde(rename = "opensync")]
    pub open_sync: bool,
    #[serde(rename = "opensync_v1")]
    pub open_sync_v1: bool,
    #[serde(rename = "syncapi", skip_serializing_if = "String::is_empty")]
    pub sync_api: String,
    #[serde(
        rename = "synctrackers",
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "null_as_empty"
    )]
    pub sync_trackers: Vec<String>,
    #[serde(
        rename = "disable_trackers",
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "null_as_empty"
    )]
    pub disable_trackers: Vec<String>,
    #[serde(rename = "syncsport")]
    pub sync_sport: bool,
    #[serde(rename = "syncspidr")]
    pub sync_spidr: bool,
    #[serde(rename = "maxreadfile")]
    pub max_read_file: i64,
    pub evercache: Evercache,
    pub torznab: TorznabSettings,
    #[serde(rename = "timeStatsUpdate")]
    pub time_stats_update: i64,
    #[serde(rename = "timeSync")]
    pub time_sync: i64,
    #[serde(rename = "timeSyncSpidr")]
    pub time_sync_spidr: i64,
    pub tracks: bool,
    #[serde(rename = "tracksmod")]
    pub tracks_mod: i64,
    #[serde(rename = "trackslog")]
    pub tracks_log: bool,
    /// Опечатка в имени ключа (`atempt`) — из jacred-go, это часть формата.
    #[serde(rename = "tracksatempt")]
    pub tracks_attempt: i64,
    #[serde(rename = "tracksinterval")]
    pub tracks_interval: TracksIntervalConfig,
    #[serde(rename = "flaresolverr_go")]
    pub flaresolverr_go: FlareSolverrGoConfig,
    #[serde(flatten)]
    pub trackers: Trackers,
    #[serde(rename = "globalproxy", deserialize_with = "null_as_empty")]
    pub global_proxy: Vec<ProxySettings>,
}

impl Config {
    /// Конфиг по умолчанию — jacred-go `DefaultConfig()`.
    pub fn defaults() -> Self {
        Self {
            listen_ip: "any".into(),
            listen_port: 9117,
            scheduler: false,
            scheduler_file: "crontab".into(),
            merge_duplicates: true,
            merge_num_duplicates: true,
            fdb_path_levels: 2,
            open_stats: true,
            open_sync: true,
            open_sync_v1: false,
            disable_trackers: vec![],
            sync_sport: true,
            sync_spidr: true,
            max_read_file: 200,
            evercache: Evercache {
                enable: true,
                valid_hour: 1,
                max_open_write_task: 500,
                drop_cache_take: 100,
            },
            torznab: TorznabSettings {
                enable: true,
                enrich_titles: true,
            },
            time_stats_update: 90,
            time_sync: 60,
            time_sync_spidr: 60,
            tracks: false,
            tracks_attempt: 5,
            tracks_interval: TracksIntervalConfig {
                task0: 180,
                task1: 60,
            },
            log_fdb_retention_days: 7,
            // Отличие от Go (`auto` без окна): с обычным Chrome управляемый
            // челлендж не проходит, и без `init.yaml` rutracker не работал бы.
            flaresolverr_go: FlareSolverrGoConfig {
                browser_backend: "cloakbrowser".into(),
                ..Default::default()
            },
            trackers: Trackers::defaults(),
            global_proxy: vec![ProxySettings {
                pattern: r"\.onion".into(),
                list: vec!["socks5://127.0.0.1:9050".into()],
                ..Default::default()
            }],
            ..Default::default()
        }
    }
}

fn is_false(b: &bool) -> bool {
    !*b
}

fn is_zero(n: &i64) -> bool {
    *n == 0
}

/// Go отдаёт пустой срез как `null`, и страница настроек может прислать его обратно.
/// Для Rust-списка `null` — это пустой список.
fn null_as_empty<'de, D, T>(d: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Ok(Option::<Vec<T>>::deserialize(d)?.unwrap_or_default())
}
