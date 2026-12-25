//! Запись init.yaml. Порт jacred-go `app/config_writer.go` (`MarshalYAML`).
//!
//! Вывод должен совпадать с Go побайтово, кроме ключей, которых здесь нет: файл,
//! сохранённый одной версией, читает другая, и сохранение из `/settings`
//! переписывает его целиком. Проверяется golden-тестами. Порядок фиксированный,
//! комментариев нет.

use std::fmt::Write as _;

use crate::types::{Config, TrackerSettings};

/// Значение, которое умеет стать YAML-скаляром так же, как `yamlScalar` в Go.
trait Scalar {
    fn yaml(&self) -> String;
}

impl Scalar for bool {
    fn yaml(&self) -> String {
        if *self { "true" } else { "false" }.to_string()
    }
}

impl Scalar for i64 {
    fn yaml(&self) -> String {
        self.to_string()
    }
}

impl Scalar for String {
    fn yaml(&self) -> String {
        yaml_quote_string(self)
    }
}

impl Scalar for str {
    fn yaml(&self) -> String {
        yaml_quote_string(self)
    }
}

/// Конфиг в форме init.yaml, которую читает [`crate::parse_into`].
pub fn marshal_yaml(cfg: &Config) -> String {
    let mut b = String::new();
    b.push_str("---\n");

    // Сервер
    scalar(&mut b, "listenip", &cfg.listen_ip);
    scalar(&mut b, "listenport", &cfg.listen_port);
    scalar(&mut b, "apikey", &cfg.api_key);
    scalar(&mut b, "devkey", &cfg.dev_key);
    b.push('\n');

    // БД и слияние
    scalar(&mut b, "fdbPathLevels", &cfg.fdb_path_levels);
    scalar(&mut b, "mergeduplicates", &cfg.merge_duplicates);
    scalar(&mut b, "mergenumduplicates", &cfg.merge_num_duplicates);
    b.push('\n');

    // Логи
    scalar(&mut b, "scheduler", &cfg.scheduler);
    scalar(&mut b, "schedulerfile", &cfg.scheduler_file);
    scalar(&mut b, "logParsers", &cfg.log_parsers);
    scalar(&mut b, "logFdb", &cfg.log_fdb);
    scalar(&mut b, "logFdbRetentionDays", &cfg.log_fdb_retention_days);
    scalar(&mut b, "logFdbMaxSizeMb", &cfg.log_fdb_max_size_mb);
    scalar(&mut b, "logFdbMaxFiles", &cfg.log_fdb_max_files);
    b.push('\n');

    // Доступ к API
    scalar(&mut b, "openstats", &cfg.open_stats);
    scalar(&mut b, "opensync", &cfg.open_sync);
    scalar(&mut b, "opensync_v1", &cfg.open_sync_v1);
    b.push('\n');

    // Тайминги статистики и синхронизации
    scalar(&mut b, "timeStatsUpdate", &cfg.time_stats_update);
    scalar(&mut b, "timeSync", &cfg.time_sync);
    scalar(&mut b, "timeSyncSpidr", &cfg.time_sync_spidr);
    b.push('\n');

    // Синхронизация
    scalar(&mut b, "syncapi", &cfg.sync_api);
    scalar(&mut b, "syncsport", &cfg.sync_sport);
    scalar(&mut b, "syncspidr", &cfg.sync_spidr);
    list(&mut b, "synctrackers", &cfg.sync_trackers);
    list(&mut b, "disable_trackers", &cfg.disable_trackers);
    b.push('\n');

    // Поиск
    scalar(&mut b, "maxreadfile", &cfg.max_read_file);
    b.push('\n');

    // Дорожки
    scalar(&mut b, "tracks", &cfg.tracks);
    scalar(&mut b, "tracksmod", &cfg.tracks_mod);
    scalar(&mut b, "trackslog", &cfg.tracks_log);
    scalar(&mut b, "tracksatempt", &cfg.tracks_attempt);
    b.push_str("tracksinterval:\n");
    indented(&mut b, 2, "task0", &cfg.tracks_interval.task0);
    indented(&mut b, 2, "task1", &cfg.tracks_interval.task1);
    b.push('\n');

    // Evercache
    b.push_str("evercache:\n");
    indented(&mut b, 2, "enable", &cfg.evercache.enable);
    indented(&mut b, 2, "validHour", &cfg.evercache.valid_hour);
    indented(
        &mut b,
        2,
        "maxOpenWriteTask",
        &cfg.evercache.max_open_write_task,
    );
    indented(&mut b, 2, "dropCacheTake", &cfg.evercache.drop_cache_take);
    b.push('\n');

    // Torznab XML
    b.push_str("torznab:\n");
    indented(&mut b, 2, "enable", &cfg.torznab.enable);
    indented(&mut b, 2, "enrichTitles", &cfg.torznab.enrich_titles);
    b.push('\n');

    // flaresolverr-go
    let f = &cfg.flaresolverr_go;
    b.push_str("flaresolverr_go:\n");
    indented(&mut b, 2, "max_concurrent_solves", &f.max_concurrent_solves);
    indented(&mut b, 2, "headless", &f.headless());
    indented(&mut b, 2, "browser_backend", &f.browser_backend);
    indented(&mut b, 2, "browser_path", &f.browser_path);
    indented(&mut b, 2, "driver_path", &f.driver_path);
    indented(&mut b, 2, "chrome_version", &f.chrome_version);
    b.push('\n');

    // Трекеры — в порядке реестра
    for (name, t) in cfg.trackers.iter() {
        tracker(&mut b, name, t);
    }

    // Прокси
    b.push_str("globalproxy:\n");
    if cfg.global_proxy.is_empty() {
        b.push_str("  []\n");
    } else {
        for p in &cfg.global_proxy {
            let _ = writeln!(b, "  - pattern: {}", p.pattern.yaml());
            let _ = writeln!(b, "    useAuth: {}", p.use_auth.yaml());
            let _ = writeln!(b, "    username: {}", p.username.yaml());
            let _ = writeln!(b, "    password: {}", p.password.yaml());
            b.push_str("    list:\n");
            if p.list.is_empty() {
                b.push_str("      []\n");
            } else {
                for v in &p.list {
                    let _ = writeln!(b, "      - {}", v.yaml());
                }
            }
        }
    }

    b
}

fn tracker(b: &mut String, name: &str, t: &TrackerSettings) {
    b.push_str(name);
    b.push_str(":\n");
    indented(b, 2, "host", &t.host);
    if !t.alias.is_empty() {
        indented(b, 2, "alias", &t.alias);
    }
    if !t.cookie.is_empty() {
        indented(b, 2, "cookie", &t.cookie);
    }
    if !t.fetch_mode.is_empty() {
        indented(b, 2, "fetchmode", &t.fetch_mode);
    }
    if !t.user_agent.is_empty() {
        indented(b, 2, "useragent", &t.user_agent);
    }
    if t.insecure_skip_verify {
        indented(b, 2, "insecureSkipVerify", &true);
    }
    indented(b, 2, "useproxy", &t.use_proxy);
    indented(b, 2, "parseDelay", &t.parse_delay);
    indented(b, 2, "log", &t.log);
    b.push_str("  login:\n");
    indented(b, 4, "u", &t.login.u);
    indented(b, 4, "p", &t.login.p);
    b.push('\n');
}

fn scalar<V: Scalar + ?Sized>(b: &mut String, key: &str, v: &V) {
    let _ = writeln!(b, "{key}: {}", v.yaml());
}

fn indented<V: Scalar + ?Sized>(b: &mut String, indent: usize, key: &str, v: &V) {
    let _ = writeln!(b, "{:indent$}{key}: {}", "", v.yaml());
}

fn list(b: &mut String, key: &str, items: &[String]) {
    if items.is_empty() {
        let _ = writeln!(b, "{key}: []");
        return;
    }
    let _ = writeln!(b, "{key}:");
    for v in items {
        let _ = writeln!(b, "  - {}", v.yaml());
    }
}

/// Строка как YAML-скаляр: в двойных кавычках, если она содержит спецсимволы,
/// пробел по краям, похожа на зарезервированное слово или на число.
pub(crate) fn yaml_quote_string(s: &str) -> String {
    if s.is_empty() {
        return r#""""#.to_string();
    }
    const SPECIAL: &[char] = &[
        ':', '#', '"', '\'', '\n', '\t', '{', '}', '[', ']', ',', '&', '*', '!', '|', '>', '%',
        '@', '`',
    ];
    if s.contains(SPECIAL) || s.starts_with(' ') || s.ends_with(' ') {
        return format!("\"{}\"", s.replace('\\', r"\\").replace('"', r#"\""#));
    }
    if matches!(
        s.to_lowercase().as_str(),
        "true" | "false" | "null" | "yes" | "no" | "on" | "off" | "~"
    ) {
        return format!("\"{s}\"");
    }
    if looks_numeric(s) {
        return format!("\"{s}\"");
    }
    s.to_string()
}

fn looks_numeric(s: &str) -> bool {
    let mut has_digit = false;
    for (i, c) in s.char_indices() {
        match c {
            '0'..='9' => has_digit = true,
            '-' | '+' if i == 0 => {}
            '.' | 'e' | 'E' => {}
            _ => return false,
        }
    }
    has_digit
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoting_rules() {
        assert_eq!(yaml_quote_string(""), r#""""#);
        assert_eq!(yaml_quote_string("any"), "any");
        assert_eq!(
            yaml_quote_string("https://rutor.is"),
            r#""https://rutor.is""#
        );
        assert_eq!(yaml_quote_string(r"\.onion"), r"\.onion");
        assert_eq!(yaml_quote_string("On"), r#""On""#);
        assert_eq!(yaml_quote_string("146"), r#""146""#);
        assert_eq!(yaml_quote_string("1e5"), r#""1e5""#);
        assert_eq!(yaml_quote_string("e"), "e");
        assert_eq!(yaml_quote_string("-"), "-");
        assert_eq!(yaml_quote_string(" x"), r#"" x""#);
        assert_eq!(yaml_quote_string(r#"a"b\c:"#), r#""a\"b\\c:""#);
    }
}
