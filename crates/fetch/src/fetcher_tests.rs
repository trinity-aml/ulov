//! Поведение сборщика на поддельной службе браузера и локальном HTTP-сервере.
//!
//! В jacred-go большая часть этих правил проверяется чтением исходника
//! (`strings.Contains(src, ...)`): вызвать `solveFlare` там значит запустить
//! браузер. Здесь браузер — подделка, и проверяется само поведение.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use axum::http::{HeaderMap, StatusCode};
use ulov_config::{Config, TrackerSettings};

use super::*;
use crate::flare::{BoxFuture, Cookie, FlareBackend, Solution, V1Request, V1Response};

const CHALLENGE: &str = "<html><head><title>Just a moment...</title></head></html>";

/// Служба браузера по сценарию: ответы по очереди, запросы записываются.
#[derive(Default)]
struct FakeFlare {
    responses: Mutex<VecDeque<V1Response>>,
    requests: Mutex<Vec<V1Request>>,
    recycles: AtomicUsize,
}

impl FakeFlare {
    fn push(&self, r: V1Response) {
        self.responses.lock().unwrap().push_back(r);
    }
    fn requests(&self) -> Vec<V1Request> {
        self.requests.lock().unwrap().clone()
    }
}

impl FlareBackend for FakeFlare {
    fn request(&self, req: V1Request, _timeout: Duration) -> BoxFuture<'_, V1Response> {
        self.requests.lock().unwrap().push(req);
        let r = self
            .responses
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| V1Response::error("no scripted response"));
        Box::pin(async move { r })
    }
    fn recycle<'a>(&'a self, _reason: &'a str) -> BoxFuture<'a, bool> {
        self.recycles.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { true })
    }
    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

fn solved(url: &str, cookies: &[(&str, &str)], body: &str) -> V1Response {
    V1Response {
        status: "ok".into(),
        message: String::new(),
        solution: Some(Solution {
            url: url.into(),
            status: 200,
            response: body.into(),
            cookies: cookies
                .iter()
                .map(|(n, v)| Cookie {
                    name: (*n).into(),
                    value: (*v).into(),
                    ..Cookie::default()
                })
                .collect(),
            user_agent: "BrowserUA".into(),
            turnstile_token: String::new(),
        }),
    }
}

struct Env {
    _dir: tempfile::TempDir,
    flare: Arc<FakeFlare>,
    f: Arc<Fetcher>,
}

fn env() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let flare = Arc::new(FakeFlare::default());
    let f = Fetcher::new(Config::defaults(), dir.path(), flare.clone());
    Env {
        _dir: dir,
        flare,
        f,
    }
}

fn flare_tracker() -> TrackerSettings {
    TrackerSettings {
        fetch_mode: "flaresolverr".into(),
        ..TrackerSettings::default()
    }
}

fn session(cookies: &str, age: Duration) -> FlareSession {
    FlareSession {
        cookies: cookies.into(),
        user_agent: "BrowserUA".into(),
        browser_id: SHARED_SESSION.into(),
        obtained: SystemTime::now() - age,
    }
}

/// Запрос, который видел сервер.
#[derive(Clone, Debug)]
struct Seen {
    path: String,
    headers: HeaderMap,
}

impl Seen {
    fn h(&self, name: &str) -> String {
        self.headers
            .get(name)
            .map(|v| v.to_str().unwrap().to_string())
            .unwrap_or_default()
    }
}

type Reply = Arc<dyn Fn(&Seen) -> (u16, Vec<(String, String)>, String) + Send + Sync>;

/// Локальный сервер: ответ задаёт `reply`, запросы записываются.
async fn server(reply: Reply) -> (String, Arc<Mutex<Vec<Seen>>>) {
    let seen: Arc<Mutex<Vec<Seen>>> = Arc::default();
    let log = seen.clone();
    let app = axum::Router::new().fallback(move |uri: axum::http::Uri, headers: HeaderMap| {
        let log = log.clone();
        let reply = reply.clone();
        async move {
            let s = Seen {
                path: uri
                    .path_and_query()
                    .map(|p| p.to_string())
                    .unwrap_or_default(),
                headers,
            };
            log.lock().unwrap().push(s.clone());
            let (status, hdrs, body) = reply(&s);
            let mut resp = axum::response::Response::new(axum::body::Body::from(body));
            *resp.status_mut() = StatusCode::from_u16(status).unwrap();
            for (k, v) in hdrs {
                resp.headers_mut().append(
                    axum::http::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                    axum::http::HeaderValue::from_str(&v).unwrap(),
                );
            }
            resp
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), seen)
}

fn ok(body: &str) -> (u16, Vec<(String, String)>, String) {
    (200, Vec::new(), body.into())
}

// ------------------------------------------------------------------ сессии

/// `TestACookielessSessionReadsAsNoSession`.
#[tokio::test]
async fn a_cookieless_session_reads_as_no_session() {
    let e = env();
    e.f.put_session("example.org", session("   ", Duration::ZERO));
    assert!(e.f.get_flare_session("example.org").is_none());
    e.f.put_session("example.net", session("cf_clearance=x", Duration::ZERO));
    assert!(e.f.get_flare_session("example.net").is_some());
    e.f.put_session(
        "old.net",
        session("cf_clearance=x", Duration::from_secs(3601)),
    );
    assert!(
        e.f.get_flare_session("old.net").is_none(),
        "сессия старше часа"
    );
}

/// `TestAZeroCookieSolveDoesNotCondemnTheBrowser`: решение без кук — не
/// отказ: тело браузера отдаётся, отсрочка не открывается, сессия не кэшируется.
#[tokio::test]
async fn a_zero_cookie_solve_does_not_condemn_the_browser() {
    let e = env();
    // Сервер отвечает челленджем на пробный запрос.
    let (base, _) = server(Arc::new(|_| (403, Vec::new(), CHALLENGE.into()))).await;
    let url = format!("{base}/browse.php");
    e.flare.push(solved(&url, &[], "<html>rows</html>"));
    let res = e.f.get(&url, &flare_tracker()).await.unwrap();
    assert_eq!(
        (res.status, res.text().as_str()),
        (200, "<html>rows</html>")
    );
    assert!(
        e.f.flare_cooldown(&url).is_none(),
        "браузер сделал своё дело — отсрочки быть не должно"
    );
    assert!(e.f.peek_flare_cookies(&url).is_none());
    assert_eq!(e.flare.recycles.load(Ordering::SeqCst), 0);
}

// --------------------------------------------------------------- отсрочка

/// После неудачи браузера страницы домена 3 минуты не идут в браузер
/// (`TestFlareCooldown`), а вход — идёт
/// (`TestOnlyPageFetchesAreHeldOffByTheBrowserCooldown`).
#[tokio::test]
async fn only_page_fetches_are_held_off_by_the_browser_cooldown() {
    let e = env();
    let (base, _) = server(Arc::new(|_| (403, Vec::new(), CHALLENGE.into()))).await;
    let url = format!("{base}/page");
    e.flare
        .push(V1Response::error("The browser stopped responding"));
    let res = e.f.get(&url, &flare_tracker()).await.unwrap();
    assert_eq!(res.status, 503);
    let remaining = e.f.flare_cooldown(&url).expect("отсрочка после неудачи");
    assert!(remaining > Duration::from_secs(170) && remaining <= Duration::from_secs(180));
    assert_eq!(e.flare.requests().len(), 1);

    // Страница в отсрочке: 503 без обращения к браузеру.
    let res = e.f.get(&url, &flare_tracker()).await.unwrap();
    assert_eq!(res.status, 503);
    assert_eq!(
        e.flare.requests().len(),
        1,
        "страница в отсрочке не должна идти в браузер"
    );
    let err =
        e.f.solve_flare(&url, "127.0.0.1", "", false, false)
            .await
            .unwrap_err();
    assert!(err.is_cooldown(), "{err}");

    // Все три пути входа — идут, и неудача снова отмечает домен.
    e.flare.push(solved(&url, &[("bb_session", "S")], "ok"));
    assert!(e.f.post_via_browser(&url, "login=1", "").await.is_ok());
    e.flare.push(solved(&url, &[("bb_session", "S")], "ok"));
    assert!(e.f.solve_for_login(&url).await.is_ok());
    e.flare.push(solved(&url, &[("bb_session", "S")], "ok"));
    assert!(e.f.login_via_flare(&url, "login=1").await.is_ok());
    assert_eq!(e.flare.requests().len(), 4);
    assert!(
        e.f.flare_cooldown(&url).is_none(),
        "удачный вход снимает отсрочку"
    );
    e.flare.push(V1Response::error("dead"));
    assert!(e.f.post_via_browser(&url, "login=1", "").await.is_err());
    assert!(
        e.f.flare_cooldown(&url).is_some(),
        "неудачный вход отмечает домен"
    );
}

/// `TestFlareCooldownIsPerDomain`.
#[tokio::test]
async fn cooldown_is_per_domain() {
    let e = env();
    e.f.mark_failure("a.org");
    assert!(e.f.flare_cooldown("https://a.org/x").is_some());
    assert!(e.f.flare_cooldown("https://b.org/x").is_none());
    e.f.age_state("a.org", "fail", Duration::from_secs(181));
    assert!(e.f.flare_cooldown("https://a.org/x").is_none());
}

// ---------------------------------------------------- пересоздание службы

/// `TestARecycleIsRateLimited`, `TestOnlyAColdSolveFailureRecyclesTheService`,
/// `TestAColdSolveFailureReachesTheRecycle`.
#[tokio::test]
async fn only_a_cold_solve_failure_recycles_and_not_too_often() {
    let e = env();
    e.f.note_cold_solve_failure("a.org", true).await;
    assert_eq!(
        e.flare.recycles.load(Ordering::SeqCst),
        0,
        "неудачная отрисовка службу не пересоздаёт"
    );
    e.f.note_cold_solve_failure("a.org", false).await;
    assert_eq!(e.flare.recycles.load(Ordering::SeqCst), 1);
    assert!(
        !e.f.recycle_flare_service("again").await,
        "второй раз в пределах 5 минут"
    );
    assert_eq!(e.flare.recycles.load(Ordering::SeqCst), 1);
    e.f.set_last_recycle(Instant::now().checked_sub(Duration::from_secs(301)));
    assert!(e.f.recycle_flare_service("later").await);
    assert!(e.f.last_recycle().unwrap().elapsed() < Duration::from_secs(5));
}

/// `TestTheRecycleKeepsTheCookieCache`: клиренс переживает пересоздание.
#[tokio::test]
async fn the_recycle_keeps_the_cookie_cache() {
    let e = env();
    e.f.put_session("a.org", session("cf_clearance=x", Duration::ZERO));
    e.f.cf_auto().mark("a.org");
    assert!(e.f.recycle_flare_service("test").await);
    assert!(e.f.get_flare_session("a.org").is_some());
    assert!(e.f.cf_auto().is_cf("a.org"));
}

/// Холодное решение, провалившееся на странице, доходит до пересоздания;
/// отрисовка при имеющемся клиренсе — нет.
#[tokio::test]
async fn failed_page_solve_recycles_only_when_cold() {
    let e = env();
    let (base, _) = server(Arc::new(|_| (403, Vec::new(), CHALLENGE.into()))).await;
    e.flare.push(V1Response::error("timeout"));
    e.f.get(&format!("{base}/x"), &flare_tracker())
        .await
        .unwrap();
    assert_eq!(e.flare.recycles.load(Ordering::SeqCst), 1);
    assert_eq!(e.flare.requests()[0].wait_in_seconds, SOLVE_WAIT);
}

// --------------------------------------------------- осуждение повтора

/// `TestOneStrikeDoesNotCondemnADomain`, `TestAnOldStrikeDoesNotCount`.
#[tokio::test]
async fn one_strike_does_not_condemn() {
    let e = env();
    assert!(!e.f.mark_replay_hostile("a.org"));
    assert!(!e.f.replay_hostile("a.org"));
    e.f.age_state("a.org", "strike", Duration::from_secs(601));
    assert!(
        !e.f.mark_replay_hostile("a.org"),
        "давний первый отказ не считается"
    );
    assert!(
        e.f.mark_replay_hostile("a.org"),
        "второй отказ подряд осуждает"
    );
    assert!(e.f.replay_hostile("a.org"));
}

/// `TestCondemnedDomainIsReprobed`, `TestASuccessfulProbeLiftsTheSentence`,
/// `TestHealthyDomainAlwaysReplays`.
#[tokio::test]
async fn condemned_domain_is_reprobed() {
    let e = env();
    assert!(
        !e.f.skip_replay("ok.org"),
        "здоровый домен всегда повторяет"
    );
    e.f.mark_replay_hostile("a.org");
    e.f.mark_replay_hostile("a.org");
    assert!(!e.f.skip_replay("a.org"), "первая проба пропускается");
    assert!(e.f.skip_replay("a.org"));
    e.f.age_state("a.org", "probe", Duration::from_secs(301));
    assert!(!e.f.skip_replay("a.org"), "через 5 минут — снова проба");
    e.f.clear_replay_hostile("a.org");
    assert!(!e.f.replay_hostile("a.org"));
    // Приговор истекает через 6 часов.
    e.f.mark_replay_hostile("b.org");
    e.f.mark_replay_hostile("b.org");
    e.f.age_state("b.org", "hostile", Duration::from_secs(6 * 3600 + 1));
    assert!(!e.f.replay_hostile("b.org"));
    assert!(!e.f.skip_replay("b.org"));
}

/// `TestAWorkingReplayClearsTheStrike`: удачный повтор снимает первый отказ.
#[tokio::test]
async fn a_working_replay_clears_the_strike() {
    let e = env();
    let (base, seen) = server(Arc::new(|_| ok("<html>page</html>"))).await;
    let url = format!("{base}/x");
    e.f.put_session("127.0.0.1", session("cf_clearance=S", Duration::ZERO));
    assert!(!e.f.mark_replay_hostile("127.0.0.1"));
    let res = e.f.get(&url, &flare_tracker()).await.unwrap();
    assert_eq!(res.text(), "<html>page</html>");
    assert!(
        e.flare.requests().is_empty(),
        "работающий повтор браузер не трогает"
    );
    assert!(
        !e.f.mark_replay_hostile("127.0.0.1"),
        "после удачного повтора счёт начинается заново"
    );
    let s = seen.lock().unwrap()[0].clone();
    assert_eq!(
        (s.h("cookie").as_str(), s.h("user-agent").as_str()),
        ("cf_clearance=S", "BrowserUA")
    );
}

/// `TestAProbeChallengeDoesNotDropTheSession`: челлендж на пробе осуждённого
/// домена — не протухшие куки. Сессия остаётся, и браузер лишь отрисовывает
/// страницу (короткое ожидание), а не решает челлендж заново.
#[tokio::test]
async fn a_probe_challenge_does_not_drop_the_session() {
    let e = env();
    let (base, _) = server(Arc::new(|_| (403, Vec::new(), CHALLENGE.into()))).await;
    let url = format!("{base}/x");
    e.f.put_session(
        "127.0.0.1",
        session("cf_clearance=S", Duration::from_secs(1800)),
    );
    e.f.mark_replay_hostile("127.0.0.1");
    e.f.mark_replay_hostile("127.0.0.1");
    e.flare.push(solved(
        &url,
        &[("cf_clearance", "N")],
        "<html>rendered</html>",
    ));
    let res = e.f.get(&url, &flare_tracker()).await.unwrap();
    assert_eq!(res.text(), "<html>rendered</html>");
    assert_eq!(e.flare.requests()[0].wait_in_seconds, RENDER_WAIT);
    assert_eq!(e.flare.recycles.load(Ordering::SeqCst), 0);
}

/// Устаревшие куки (челлендж через полчаса, домен не осуждён) — сессия
/// сбрасывается, и браузер решает челлендж заново.
#[tokio::test]
async fn a_stale_clearance_is_re_solved() {
    let e = env();
    let (base, _) = server(Arc::new(|_| (403, Vec::new(), CHALLENGE.into()))).await;
    let url = format!("{base}/x");
    e.f.put_session(
        "127.0.0.1",
        session("cf_clearance=S", Duration::from_secs(1800)),
    );
    e.flare.push(solved(
        &url,
        &[("cf_clearance", "N")],
        "<html>rendered</html>",
    ));
    e.f.get(&url, &flare_tracker()).await.unwrap();
    assert_eq!(e.flare.requests()[0].wait_in_seconds, SOLVE_WAIT);
    assert_eq!(e.f.peek_flare_cookies(&url).unwrap().0, "cf_clearance=N");
}

/// Свежий клиренс отвергнут дважды подряд — домен осуждён на браузер.
#[tokio::test]
async fn a_fresh_clearance_challenged_twice_condemns() {
    let e = env();
    let (base, _) = server(Arc::new(|_| (403, Vec::new(), CHALLENGE.into()))).await;
    let url = format!("{base}/x");
    for _ in 0..2 {
        e.f.put_session(
            "127.0.0.1",
            session("cf_clearance=S", Duration::from_secs(5)),
        );
        e.flare.push(solved(
            &url,
            &[("cf_clearance", "N")],
            "<html>rendered</html>",
        ));
        e.f.get(&url, &flare_tracker()).await.unwrap();
    }
    assert!(e.f.replay_hostile("127.0.0.1"));
    assert!(
        e.flare
            .requests()
            .iter()
            .all(|r| r.wait_in_seconds == RENDER_WAIT)
    );
}

// -------------------------------------------------------- куки вызывающего

/// `TestSessionClearanceIsStillTriedFirst`, `TestRetryUsesTheCallerCookieAlone`.
#[tokio::test]
async fn session_clearance_first_then_the_callers_own() {
    let e = env();
    let (base, seen) = server(Arc::new(|s: &Seen| {
        if s.h("cookie").contains("cf_clearance=CALLER") {
            ok("<html>page</html>")
        } else {
            (403, Vec::new(), CHALLENGE.into())
        }
    }))
    .await;
    let url = format!("{base}/x");
    let sess = session("cf_clearance=SESS; bb_guid=g", Duration::ZERO);
    let profile = FetchProfile::default();
    let caller = "bb_session=S; cf_clearance=CALLER";
    let res =
        e.f.fetch_with_cookies(&url, caller, &sess, &[], &profile)
            .await
            .unwrap();
    assert_eq!(res.status, 200);
    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 2);
    assert_eq!(
        seen[0].h("cookie"),
        "cf_clearance=SESS; bb_guid=g; bb_session=S"
    );
    assert_eq!(seen[0].h("user-agent"), "BrowserUA");
    assert_eq!(seen[1].h("cookie"), caller);
    assert_eq!(seen[1].h("user-agent"), DEFAULT_USER_AGENT);

    // Без своей cf_clearance второй попытки нет.
    let (base, seen) = server(Arc::new(|_| (403, Vec::new(), CHALLENGE.into()))).await;
    e.f.fetch_with_cookies(&format!("{base}/x"), "bb_session=S", &sess, &[], &profile)
        .await
        .unwrap();
    assert_eq!(seen.lock().unwrap().len(), 1);
}

/// `TestBrowserGetsTheCallersSession` и соседние: куки — браузеру один раз
/// на изменение, без кук Cloudflare; сброс сессии забывает переданное.
#[tokio::test]
async fn browser_cookie_injection() {
    let e = env();
    let got =
        e.f.cookies_for_browser("r.org", "cf_clearance=OLD; __cf_bm=OLD; bb_session=abc");
    assert_eq!(crate::cookies::cookie_name_list(&got), "bb_session");
    assert!(
        e.f.cookies_for_browser("r.org", "bb_session=abc")
            .is_empty(),
        "дважды то же"
    );
    assert!(
        e.f.cookies_for_browser("r.org", "bb_session=NEW").len() == 1,
        "новый вход"
    );
    e.f.cookies_for_browser("o.org", "a=1; b=2");
    assert!(
        e.f.cookies_for_browser("o.org", "b=2; a=1").is_empty(),
        "порядок — не изменение"
    );
    e.f.invalidate_session("https://o.org/");
    assert_eq!(e.f.cookies_for_browser("o.org", "a=1; b=2").len(), 2);
    for c in [
        "",
        "   ",
        "cf_clearance=x",
        "cf_clearance=x; __cf_bm=y",
        "novalue",
    ] {
        assert!(e.f.cookies_for_browser("n.org", c).is_empty(), "{c:?}");
    }
}

/// Сессия входа вызывающего доходит до браузера при решении челленджа.
#[tokio::test]
async fn the_solve_hands_the_callers_session_to_the_browser() {
    let e = env();
    let (base, _) = server(Arc::new(|_| (403, Vec::new(), CHALLENGE.into()))).await;
    let url = format!("{base}/x");
    let tracker = TrackerSettings {
        cookie: "bb_session=S; cf_clearance=OLD".into(),
        ..flare_tracker()
    };
    e.flare
        .push(solved(&url, &[("cf_clearance", "N")], "<html>p</html>"));
    e.f.get(&url, &tracker).await.unwrap();
    let r = &e.flare.requests()[0];
    assert_eq!(crate::cookies::cookie_name_list(&r.cookies), "bb_session");
    assert_eq!(r.session, SHARED_SESSION);
}

// ------------------------------------------------- автоопределение и прочее

/// Обычный запрос получил челлендж: домен отмечен, страница взята браузером.
#[tokio::test]
async fn a_challenge_on_a_standard_fetch_promotes_the_domain() {
    let e = env();
    let (base, _) = server(Arc::new(|_| (403, Vec::new(), CHALLENGE.into()))).await;
    let url = format!("{base}/x");
    e.flare
        .push(solved(&url, &[("cf_clearance", "N")], "<html>p</html>"));
    let res = e.f.get(&url, &TrackerSettings::default()).await.unwrap();
    assert_eq!(res.text(), "<html>p</html>");
    assert!(e.f.cf_auto().is_cf("127.0.0.1"));
}

/// Браузер увезли на другую страницу — его тело не годится, страница
/// берётся повтором с новыми куками.
#[tokio::test]
async fn a_redirected_render_is_refetched() {
    let e = env();
    let (base, seen) = server(Arc::new(|s: &Seen| {
        if s.h("cookie").contains("cf_clearance=N") {
            ok("<html>category</html>")
        } else {
            (403, Vec::new(), CHALLENGE.into())
        }
    }))
    .await;
    let url = format!("{base}/forum/viewforum.php?f=1");
    e.flare.push(solved(
        &format!("{base}/forum/index.php"),
        &[("cf_clearance", "N")],
        "<html>index</html>",
    ));
    let res = e.f.get(&url, &flare_tracker()).await.unwrap();
    assert_eq!(res.text(), "<html>category</html>");
    assert_eq!(
        seen.lock().unwrap().last().unwrap().path,
        "/forum/viewforum.php?f=1"
    );
}

/// Для файла браузер открывает корень сайта.
#[tokio::test]
async fn a_binary_download_is_solved_on_the_origin() {
    let e = env();
    let (base, _) = server(Arc::new(|s: &Seen| {
        if s.h("cookie").contains("cf_clearance=N") {
            ok("d8:announce")
        } else {
            (403, Vec::new(), CHALLENGE.into())
        }
    }))
    .await;
    e.flare.push(solved(
        &format!("{base}/"),
        &[("cf_clearance", "N")],
        "<html>home</html>",
    ));
    let res =
        e.f.get(&format!("{base}/download.php?id=1"), &flare_tracker())
            .await
            .unwrap();
    assert_eq!(res.text(), "d8:announce");
    assert_eq!(e.flare.requests()[0].url, format!("{base}/"));
}

/// `TestPlainFetchCarriesTheChromeHeaderSet`.
#[tokio::test]
async fn plain_fetch_carries_the_chrome_header_set() {
    let e = env();
    let (base, seen) = server(Arc::new(|_| ok("ok"))).await;
    e.f.get_ext(
        &format!("{base}/"),
        &TrackerSettings::default(),
        "sid=1",
        "",
    )
    .await
    .unwrap();
    let s = seen.lock().unwrap()[0].clone();
    for (name, value) in crate::headers::NAVIGATION_HEADERS {
        assert_eq!(s.h(name), value, "{name}");
    }
    assert_eq!(s.h("sec-fetch-site"), "none");
    assert_eq!(s.h("user-agent"), DEFAULT_USER_AGENT);
    assert_eq!(s.h("cookie"), "sid=1");
    assert_eq!(s.h("accept-encoding"), "gzip, deflate, br");
}

/// Редиректы: по умолчанию до цели; с `no_redirect` — сам 302 и его `Set-Cookie`.
#[tokio::test]
async fn redirects_and_set_cookie() {
    let e = env();
    let (base, _) = server(Arc::new(|s: &Seen| {
        if s.path == "/login" {
            (
                302,
                vec![
                    ("location".into(), "/index".into()),
                    ("set-cookie".into(), "bb_session=S; Path=/; HttpOnly".into()),
                ],
                String::new(),
            )
        } else {
            ok("index")
        }
    }))
    .await;
    let url = format!("{base}/login");
    let t = TrackerSettings::default();
    let res =
        e.f.request(&url, &t, FetchOptions::default())
            .await
            .unwrap();
    assert_eq!((res.status, res.text().as_str()), (200, "index"));
    let opts = FetchOptions {
        method: "post".into(),
        body: b"login=1".to_vec(),
        content_type: "application/x-www-form-urlencoded".into(),
        no_redirect: true,
        ..FetchOptions::default()
    };
    let res = e.f.request(&url, &t, opts).await.unwrap();
    assert_eq!(res.status, 302);
    assert_eq!(
        crate::cookies::cookie_names(&res.set_cookies()),
        "bb_session"
    );
}

/// Явный `Referer` проходит редирект на другой хост без изменений, как у
/// Go (`refererForURL` отдаёт `explicitRef`): ultradox ходит с Referer
/// поисковика, а хост отвечает 307 на зеркало. У wreq по умолчанию Referer
/// режется до origin на чужом хосте и пропадает, если сам он https, а цель —
/// http. Без явного Referer его нет и после редиректа (Go поставил бы адрес
/// предыдущего шага).
#[tokio::test]
async fn an_explicit_referer_survives_a_cross_host_redirect() {
    let e = env();
    let (mirror, seen) = server(Arc::new(|_| ok("mirror"))).await;
    let target = mirror.clone();
    let (front, _) = server(Arc::new(move |s: &Seen| {
        (
            307,
            vec![("location".into(), format!("{target}{}", s.path))],
            String::new(),
        )
    }))
    .await;
    let t = TrackerSettings::default();
    for referer in [
        "https://www.google.com/",
        "https://www.google.com/search?q=x",
    ] {
        let opts = FetchOptions {
            extra_headers: vec![("Referer".into(), referer.into())],
            ..FetchOptions::default()
        };
        let res =
            e.f.request(&format!("{front}/page"), &t, opts)
                .await
                .unwrap();
        assert_eq!(res.text(), "mirror");
        assert_eq!(seen.lock().unwrap().last().unwrap().h("referer"), referer);
    }
    e.f.request(&format!("{front}/plain"), &t, FetchOptions::default())
        .await
        .unwrap();
    assert_eq!(seen.lock().unwrap().last().unwrap().h("referer"), "");
}

/// `TestNonCFBlockReportsOnlyRefusals` и соседние.
#[tokio::test]
async fn non_cf_block_reports_only_refusals_once_an_hour() {
    let e = env();
    assert!(!e.f.should_report_non_cf_block("a.org", 200));
    assert!(!e.f.should_report_non_cf_block("a.org", 404));
    assert!(!e.f.should_report_non_cf_block(" ", 403));
    assert!(e.f.should_report_non_cf_block("a.org", 503));
    assert!(!e.f.should_report_non_cf_block("a.org", 403));
    assert!(e.f.should_report_non_cf_block("b.org", 403));
}

/// Вход через браузер без кук: повторное чтение с корня сайта, а если и там
/// пусто — ошибка и отметка домена.
#[tokio::test]
async fn login_via_flare_probes_the_origin_for_cookies() {
    let e = env();
    e.flare.push(solved(
        "https://t.org/login.php",
        &[],
        "<html>posted</html>",
    ));
    e.flare.push(solved(
        "https://t.org/",
        &[("uid", "1"), ("pass", "x")],
        "<html>home</html>",
    ));
    let got =
        e.f.login_via_flare("https://t.org/login.php", "u=a&p=b")
            .await
            .unwrap();
    assert_eq!(got.cookies, "uid=1; pass=x");
    let reqs = e.flare.requests();
    assert_eq!(
        (reqs[1].cmd.as_str(), reqs[1].url.as_str()),
        ("request.get", "https://t.org/")
    );
    assert_eq!(
        e.f.peek_flare_cookies("https://t.org/x").unwrap().0,
        "uid=1; pass=x"
    );

    e.flare.push(solved("https://u.org/login.php", &[], ""));
    e.flare.push(solved("https://u.org/", &[], ""));
    assert!(
        e.f.login_via_flare("https://u.org/login.php", "u=a")
            .await
            .is_err()
    );
    assert!(e.f.flare_cooldown("https://u.org/").is_some());
}

/// Сессии браузера переживают перезапуск: новый сборщик читает их с диска.
#[tokio::test]
async fn sessions_survive_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let flare = Arc::new(FakeFlare::default());
    let f = Fetcher::new(Config::defaults(), dir.path(), flare.clone());
    flare.push(solved(
        "https://t.org/",
        &[("cf_clearance", "C")],
        "<html>x</html>",
    ));
    let got = f.solve_for_login("https://t.org/").await.unwrap();
    assert_eq!(got.user_agent, "BrowserUA");
    f.shutdown().await;
    let again = Fetcher::new(Config::defaults(), dir.path(), flare);
    assert_eq!(
        again.peek_flare_cookies("https://t.org/a"),
        Some(("cf_clearance=C".into(), "BrowserUA".into()))
    );
}

/// Остановка отклоняет новые браузерные операции.
#[tokio::test]
async fn shutdown_refuses_new_browser_work() {
    let e = env();
    e.f.shutdown().await;
    assert!(matches!(
        e.f.solve_for_login("https://t.org/").await,
        Err(FetchError::ShuttingDown)
    ));
    assert!(e.flare.requests().is_empty());
}

/// `max_concurrent_solves: 1` — браузерная работа строго по очереди.
#[tokio::test]
async fn serial_solves() {
    let mut cfg = Config::defaults();
    cfg.flaresolverr_go.max_concurrent_solves = 1;
    let dir = tempfile::tempdir().unwrap();
    let f = Fetcher::new(cfg, dir.path(), Arc::new(FakeFlare::default()));
    let first = f.acquire_slot().await;
    assert!(
        tokio::time::timeout(Duration::from_millis(50), f.acquire_slot())
            .await
            .is_err(),
        "второй слот при последовательном режиме"
    );
    drop(first);
    // После смены конфига освобождение не ломается.
    let second = f.acquire_slot().await;
    f.update_config(Config::defaults());
    drop(second);
    let _a = f.acquire_slot().await;
    let _b = f.acquire_slot().await;
}

/// После редиректа на чужой хост кука не уходит, на тот же — уходит
/// (`shouldCopyHeaderOnRedirect` в Go). По HTTP/1.1 кука — одним полем.
#[tokio::test]
async fn cookies_follow_redirects_only_on_the_same_host() {
    let e = env();
    let (base, log) = server(Arc::new(|s: &Seen| match s.path.as_str() {
        "/same" => (
            302,
            vec![("location".into(), "/target".into())],
            String::new(),
        ),
        p if p.starts_with("/away") => {
            let port = s.h("host").rsplit(':').next().unwrap().to_string();
            (
                302,
                vec![("location".into(), format!("http://localhost:{port}/target"))],
                String::new(),
            )
        }
        _ => ok("target"),
    }))
    .await;
    let t = TrackerSettings {
        cookie: "sid=1; uid=2".into(),
        ..TrackerSettings::default()
    };
    e.f.get(&format!("{base}/same"), &t).await.unwrap();
    e.f.get(&format!("{base}/away"), &t).await.unwrap();
    let cookies: Vec<(String, String)> = log
        .lock()
        .unwrap()
        .iter()
        .map(|s| (s.path.clone(), s.h("cookie")))
        .collect();
    assert_eq!(
        cookies,
        [
            ("/same".into(), "sid=1; uid=2".into()),
            ("/target".into(), "sid=1; uid=2".into()),
            ("/away".into(), "sid=1; uid=2".into()),
            ("/target".into(), String::new()),
        ]
    );
    // Кука среди дополнительных заголовков заменяет куку трекера, как `Header.Set`.
    let opts = FetchOptions {
        extra_headers: vec![("Cookie".into(), "x=9".into())],
        ..FetchOptions::default()
    };
    e.f.request(&format!("{base}/target"), &t, opts)
        .await
        .unwrap();
    assert_eq!(log.lock().unwrap().last().unwrap().h("cookie"), "x=9");
}
