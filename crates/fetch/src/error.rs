use std::time::Duration;

/// Ошибка запроса. [`FetchError::Cooldown`] — отказ самого процесса: домен в
/// отсрочке после неудачи браузера, и запрос в сеть не уходил. Обход не должен
/// списывать такую страницу как неудачную (`ErrFlareCooldown` в Go).
#[derive(Debug)]
pub enum FetchError {
    /// Сбой соединения, тайм-аут, негодный адрес или заголовок.
    Request(String),
    /// Браузер не смог: статус службы, нет решения, нет кук.
    Flare(String),
    Cooldown {
        domain: String,
        remaining: Duration,
    },
    ShuttingDown,
}

impl FetchError {
    pub fn is_cooldown(&self) -> bool {
        matches!(self, FetchError::Cooldown { .. })
    }
}

impl std::fmt::Display for FetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FetchError::Request(m) | FetchError::Flare(m) => f.write_str(m),
            FetchError::Cooldown { domain, remaining } => write!(
                f,
                "flaresolverr: {domain} in cooldown for {} after recent failure: flaresolverr: domain in post-failure cooldown",
                go_duration(*remaining)
            ),
            FetchError::ShuttingDown => f.write_str("flaresolverr: service is shutting down"),
        }
    }
}

impl std::error::Error for FetchError {}

/// Длительность как `time.Duration.Round(time.Second).String()` в Go: `2m39s`, `59s`, `1h0m5s`.
pub fn go_duration(d: Duration) -> String {
    let secs = (d.as_millis() + 500) / 1000;
    let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
    if h > 0 {
        format!("{h}h{m}m{s}s")
    } else if m > 0 {
        format!("{m}m{s}s")
    } else {
        format!("{s}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_like_go() {
        assert_eq!(go_duration(Duration::from_millis(159_400)), "2m39s");
        assert_eq!(go_duration(Duration::from_millis(59_500)), "1m0s");
        assert_eq!(go_duration(Duration::from_secs(3605)), "1h0m5s");
        assert_eq!(go_duration(Duration::ZERO), "0s");
    }

    #[test]
    fn cooldown_is_recognisable() {
        let e = FetchError::Cooldown {
            domain: "bitru.org".into(),
            remaining: Duration::from_secs(159),
        };
        assert!(e.is_cooldown());
        assert!(e.to_string().contains("bitru.org in cooldown for 2m39s"));
        assert!(!FetchError::Request("rutracker: status 403".into()).is_cooldown());
    }
}
