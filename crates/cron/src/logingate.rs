//! `LoginGate` — порт `core/logingate.go`: два отсчёта времени, которые нужны
//! каждому парсеру со входом посреди обхода.
//!
//! - **Пауза после отказа** считается от входа, который сервер **отверг**, и
//!   никогда — от удачного. За удачным входом сразу идёт страница, ради
//!   которой входили; пауза от успеха заблокировала бы как раз то
//!   восстановление, ради которого она есть. В Go эту ошибку однажды сделали
//!   и поймали только тестом.
//! - **Окно восстановления** — отдельно от паузы. Опасный случай — вход
//!   удаётся, а страница всё равно гостевая: ничего не падает, пауза не
//!   взводится, и обход тратил бы по входу на каждую страницу.
//!
//! Парсер, который на неисправимой гостевой странице останавливает весь обход
//! (mazepa, korsars, rutracker), ограничен этой остановкой, и ему хватает
//! [`LoginGate::hold_off`] и [`LoginGate::note`]. Парсер, который разбирает
//! гостевую страницу дальше (torrentby, nnmclub), такой границы не имеет и
//! должен ограничивать восстановление [`LoginGate::begin_recovery`].

use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use ulov_fetch::go_duration;

use crate::CronError;

/// Наименьший промежуток после отвергнутого входа (`LoginRetryCooldown`):
/// именно отвергнутые пароли приносят блокировку от перебора, а у обхода
/// сотни страниц, на которых можно было бы повторить.
pub const LOGIN_RETRY_COOLDOWN: Duration = Duration::from_secs(120);

/// Как часто страничный путь может повторно входить (`GuestRecoveryInterval`).
pub const GUEST_RECOVERY_INTERVAL: Duration = Duration::from_secs(120);

#[derive(Default)]
struct State {
    last_failure: Option<Instant>,
    last_recovery: Option<Instant>,
}

pub struct LoginGate {
    tracker: String,
    fail_cooldown: Duration,
    recovery_every: Duration,
    state: Mutex<State>,
}

impl LoginGate {
    /// Окна по умолчанию. Имя трекера попадает только в текст ошибки.
    pub fn new(tracker: &str) -> LoginGate {
        LoginGate::with_windows(tracker, LOGIN_RETRY_COOLDOWN, GUEST_RECOVERY_INTERVAL)
    }

    /// Свои окна — для тестов, которым не ждать по две минуты.
    pub fn with_windows(
        tracker: &str,
        fail_cooldown: Duration,
        recovery_every: Duration,
    ) -> LoginGate {
        LoginGate {
            tracker: tracker.into(),
            fail_cooldown,
            recovery_every,
            state: Mutex::new(State::default()),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `HoldOff`: вход ещё придержан после отказа — ошибка с оставшимся
    /// временем, отказ авторизации.
    ///
    /// Ошибка, а не `bool`, намеренно: «пробовали две минуты назад, и нас
    /// развернули» и «мы вошли» не должны выглядеть одинаково. В Go несколько
    /// парсеров отвечали на этом пути «всё хорошо», и обход шёл дальше гостем.
    pub fn hold_off(&self) -> Result<(), CronError> {
        let Some(failed) = self.state().last_failure else {
            return Ok(());
        };
        let Some(wait) = self.fail_cooldown.checked_sub(failed.elapsed()) else {
            return Ok(());
        };
        if wait.is_zero() {
            return Ok(());
        }
        Err(CronError::not_authorized(format!(
            "{}: login retry held off for {} after a refused attempt",
            self.tracker,
            go_duration(wait)
        )))
    }

    /// `Note`: запоминает исход входа и возвращает его же, чтобы можно было
    /// написать `gate.note(self.take_login().await)`. Удача снимает паузу.
    pub fn note<T>(&self, res: Result<T, CronError>) -> Result<T, CronError> {
        self.state().last_failure = res.is_err().then(Instant::now);
        res
    }

    /// `BeginRecovery`: может ли страничный путь сейчас потратить вход. Отметка
    /// ставится при разрешении, чем бы вход ни кончился — в этом весь смысл.
    pub fn begin_recovery(&self) -> bool {
        let mut st = self.state();
        if st
            .last_recovery
            .is_some_and(|t| t.elapsed() < self.recovery_every)
        {
            return false;
        }
        st.last_recovery = Some(Instant::now());
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Окно считается от отказа, а не от удачи.
    #[test]
    fn the_cooldown_follows_a_refusal_and_not_a_success() {
        let g = LoginGate::new("stub");
        assert!(g.hold_off().is_ok(), "a fresh gate holds off a login");

        let _ = g.note::<()>(Err(CronError::new("refused")));
        let err = g.hold_off().expect_err("a refused login is not held off");
        assert!(err.not_authorized, "hold-off must report work_login");
        assert!(
            err.message
                .starts_with("stub: login retry held off for 2m0s after a refused attempt")
                || err
                    .message
                    .starts_with("stub: login retry held off for 1m59s"),
            "{}",
            err.message
        );
        assert!(err.message.ends_with(": not authorized"), "{}", err.message);

        let _ = g.note(Ok(()));
        assert!(
            g.hold_off().is_ok(),
            "a login right after a successful one is held off"
        );
    }

    #[test]
    fn the_hold_off_branch_is_never_silent() {
        let g = LoginGate::new("stub");
        let _ = g.note::<()>(Err(CronError::new("refused")));
        for i in 0..3 {
            assert!(
                g.hold_off().is_err(),
                "attempt {i}: hold-off returned ok while the cooldown was open"
            );
        }
    }

    #[test]
    fn note_passes_the_cause_back() {
        let g = LoginGate::new("stub");
        let want = CronError::new("the cause");
        assert_eq!(g.note::<()>(Err(want.clone())), Err(want));
        assert_eq!(g.note(Ok(7)), Ok(7));
    }

    #[test]
    fn the_cooldown_expires() {
        let g = LoginGate::with_windows("stub", Duration::from_millis(30), GUEST_RECOVERY_INTERVAL);
        let _ = g.note::<()>(Err(CronError::new("refused")));
        assert!(g.hold_off().is_err());
        std::thread::sleep(Duration::from_millis(40));
        assert!(g.hold_off().is_ok());
    }

    /// Окно восстановления не зависит от паузы после отказа.
    #[test]
    fn the_recovery_window_is_independent_of_the_failure_cooldown() {
        let g = LoginGate::new("stub");
        assert!(g.begin_recovery(), "the first recovery was refused");
        for i in 0..5 {
            assert!(
                !g.begin_recovery(),
                "recovery {} was allowed inside the window",
                i + 2
            );
        }
        let _ = g.note(Ok(()));
        assert!(
            g.hold_off().is_ok(),
            "the failure cooldown is armed after successes only"
        );

        g.state().last_recovery =
            Instant::now().checked_sub(GUEST_RECOVERY_INTERVAL + Duration::from_secs(1));
        assert!(
            g.begin_recovery(),
            "recovery is still refused after the window elapsed"
        );
    }
}
