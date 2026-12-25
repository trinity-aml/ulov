//! Журнал пауз — для тестов: вместо того чтобы ждать и мерить время, тест
//! сверяет, между какими запросами парсер просил паузу и какую.

use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// Паузы парсера вперемешку с запросами, которые записывает поддельный сайт
/// ([`Ctx::record_pauses`](crate::Ctx::record_pauses)).
///
/// Свои часы журнала идут только на записанных паузах и в
/// [`PauseLog::advance`]. Поэтому остаток промежутка (bitru: не меньше 500 мс
/// между запросами) не зависит от того, насколько нагружена машина.
#[derive(Debug)]
pub struct PauseLog {
    start: Instant,
    state: Mutex<State>,
}

#[derive(Debug, Default)]
struct State {
    passed: Duration,
    lines: Vec<String>,
}

impl Default for PauseLog {
    fn default() -> PauseLog {
        PauseLog {
            start: Instant::now(),
            state: Mutex::default(),
        }
    }
}

impl PauseLog {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Запрос, дошедший до сайта. Сайт пишет его до ответа, а парсер просит
    /// следующую паузу после ответа, так что порядок строк — порядок событий.
    pub fn request(&self, what: impl Into<String>) {
        self.lock().lines.push(what.into());
    }

    /// Пауза: строка `pause <миллисекунды>`.
    pub(crate) fn pause(&self, d: Duration) {
        let mut st = self.lock();
        st.passed += d;
        st.lines.push(format!("pause {}", d.as_millis()));
    }

    /// Сдвигает часы журнала без записи: время, за которое сайт отвечает.
    pub fn advance(&self, d: Duration) {
        self.lock().passed += d;
    }

    pub(crate) fn now(&self) -> Instant {
        self.start + self.lock().passed
    }

    /// Строки по порядку (и забыть их); часы не сбрасываются.
    pub fn take(&self) -> Vec<String> {
        std::mem::take(&mut self.lock().lines)
    }
}
