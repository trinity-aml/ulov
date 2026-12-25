package main

// kinozal: каталог закрыт, browse.php и get_srv_details.php требуют пару
// uid/pass. Вход — POST /takelogin.php; успешный ответ 302 ставит обе куки.
// Браузер эталону не нужен: seedFlare заранее кладёт cf_clearance и UA в
// хранилище Fetcher, откуда takeLogin забирает их для формы.
//
// Страницы списка отдаются в CP1251, details — в UTF-8, как на настоящем
// сайте. Основной сценарий использует снимок browse_cat46.html и блоки
// synthetic_rows.html для разделов 8, 45, 46, 49, 22, 21 и 20. Повторный
// прогон меняет строки с %RETITLE%; страница 1 раздела 46 содержит отдельный
// синтетический блок.
//
// UpdateTasksParse получает пейджеры только для аргументов 8/2026 (page=2)
// и 45/2026 (page=1). В файл заранее положены: лишняя страница 8/2026,
// которая обрежется; страница 6/1999, чей корень отвечает 500 и потому
// сохранится для бюджета ошибок ParseAllTask; и пустой аргумент 46/page=9,
// принадлежащий только ParseLatest и не входящий в полный цикл.
//
// get_srv_details.php: id на 90 оканчивается ответом без хеша, остальные
// обычно успешны. В отдельном quotaMode id=4591 отвечает дневным лимитом;
// 4592 стоит следом и уже не запрашивается. Следующий Parse тем же Parser
// тоже не делает details-запросов: 30-минутное окно живёт между прогонами.
//
// Отдельные прогоны проверяют мёртвую сохранённую куку, неверный пароль,
// ненастроенный вход и четыре отказа страницы посреди обхода: 500, пустое
// тело, форма входа и страница без бренда. Тот же сайт зеркалируется в
// crates/cron/tests/kinozal.rs.

import (
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"net/url"
	"os"
	"path/filepath"
	"regexp"
	"sort"
	"strconv"
	"strings"
	"sync"
	"time"

	"jacred/app"
	"jacred/core"
	"jacred/cron/kinozal"
	"jacred/filedb"
)

var kinozalSyntheticCats = map[string]bool{
	"8": true, "45": true, "46": true, "49": true,
	"22": true, "21": true, "20": true,
}

const (
	kinozalFlareCookie = "cf_clearance=stubcf; kz_guid=g1"
	kinozalFlareUA     = "Mozilla/5.0 GoldenBrowser"

	// %TODAY_UTC% — полчаса после местной полуночи Asia/Jerusalem, записанные
	// по UTC без смещения: для Go это «сегодня» (строка без смещения — UTC),
	// в зоне трекера — ещё вчера.
	kinozalPlantedTasks = `{"45":{"&d=2025&t=1":[{"updateTime":"%TODAY_UTC%","page":0}]},"8":{"&d=2026&t=1":[{"updateTime":"0001-01-01T00:00:00","page":7}]},"6":{"&d=1999&t=1":[{"updateTime":"0001-01-01T00:00:00","page":1}]},"46":{"": [{"updateTime":"0001-01-01T00:00:00","page":9}]}}`

	kinozalLoginWall = `<html><head><title>Login</title></head><body><form action="/takelogin.php"></form></body></html>`
	kinozalNoBrand   = `<html><head><title>Maintenance</title></head><body>maintenance</body></html>`
	// Страница без «Кинозал» в CP1251: Go оставляет её сырыми байтами, и
	// длина в тексте ошибки — в байтах CP1251.
	kinozalCyrillic = `<html><head><title>Технические работы</title></head><body>Сайт на обслуживании</body></html>`
	kinozalLogout   = `<div id="user"><a href="/login.php?m=1">Выход</a></div>`
)

var kinozalDuration = regexp.MustCompile(`for [0-9]+(?:\.[0-9]+)?(?:h|m|s|ms|µs|ns)(?:[0-9]+(?:\.[0-9]+)?(?:h|m|s|ms|µs|ns))*`)

type kinozalSite struct {
	mu sync.Mutex

	logins  int
	pages   int
	details int
	issued  int

	sessions  map[string]bool
	retitle   bool
	quota     bool
	errorMode string
	// forgetAt: на этом по счёту запросе browse.php сайт забывает все
	// сессии (0 — никогда).
	forgetAt int

	lastLogin map[string]string
	log       []string
}

func kinozalSessionKey(uid, pass string) string { return uid + "\x00" + pass }

func (s *kinozalSite) auth(r *http.Request) string {
	uid, uerr := r.Cookie("uid")
	pass, perr := r.Cookie("pass")
	if uerr == nil && perr == nil && s.sessions[kinozalSessionKey(uid.Value, pass.Value)] {
		return "live"
	}
	if uerr == nil || perr == nil {
		return "dead"
	}
	return "none"
}

func kinozalHasFlare(r *http.Request) bool {
	_, err := r.Cookie("cf_clearance")
	return err == nil
}

func (s *kinozalSite) note(r *http.Request, status int) {
	s.log = append(s.log, fmt.Sprintf("%s %s auth=%s flare=%t -> %d",
		r.Method, r.URL.RequestURI(), s.auth(r), kinozalHasFlare(r), status))
}

func kinozalRows(synthetic, cat string) string {
	startMark := "<!-- cat:" + cat + " -->"
	endMark := "<!-- /cat:" + cat + " -->"
	start := strings.Index(synthetic, startMark)
	if start < 0 {
		return ""
	}
	start += len(startMark)
	end := strings.Index(synthetic[start:], endMark)
	if end < 0 {
		return ""
	}
	return synthetic[start : start+end]
}

func kinozalPager(cat string, maxPage int) string {
	if maxPage <= 0 {
		return ""
	}
	return fmt.Sprintf(`<ul><li><a href="?c=%s&amp;page=%d">%d</a></li><li><a rel="next" href="?c=%s&amp;page=1">Вперед</a></li></ul>`,
		cat, maxPage, maxPage+1, cat)
}

func kinozalListing(cat, rows string, maxPage int) string {
	return `<!DOCTYPE HTML><html lang="ru"><head><meta charset="windows-1251">` +
		`<title>Раздачи :: Кинозал.GURU</title></head><body>` +
		kinozalLogout +
		`<table class="t_peer w100p"><tbody>` + rows + `</tbody></table>` +
		kinozalPager(cat, maxPage) + `</body></html>`
}

func kinozalQuotaRows() string {
	row := func(id, title string) string {
		return `<tr class=bg><td><a href="/details.php?id=` + id + `" class="r1">` + title +
			`</a></td><td class='s'>1.00 ГБ</td><td class='sl_s'>7</td>` +
			`<td class='sl_p'>1</td><td class='s'>18.12.2026 в 10:20</td></tr>`
	}
	return row("4501", "Успешный / Success / 2024") +
		row("4590", "Без хеша / No Hash / 2023") +
		row("4591", "Лимит / Quota / 2022") +
		row("4592", "После лимита / After Quota / 2021")
}

// kinozalBrokenRows: бакет второй строки не читается (на его месте каталог).
func kinozalBrokenRows() string {
	row := func(id, title string) string {
		return `<tr class=bg><td><a href="/details.php?id=` + id + `" class="r1">` + title +
			`</a></td><td class='s'>1.00 ГБ</td><td class='sl_s'>7</td>` +
			`<td class='sl_p'>1</td><td class='s'>18.12.2026 в 10:20</td></tr>`
	}
	return row("4510", "Перед / Before / 2020") + row("4511", "Сломанный / Broken / 2020")
}

func kinozalHash(id string) string {
	n, _ := strconv.ParseUint(id, 10, 64)
	return fmt.Sprintf("%040x", n)
}

func (s *kinozalSite) server(fixtures string) *httptest.Server {
	browse46 := readFixture(fixtures, "browse_cat46.html")
	synthetic := readFixture(fixtures, "synthetic_rows.html")

	html := func(w http.ResponseWriter, status int, body string) {
		w.Header().Set("Content-Type", "text/html; charset=windows-1251")
		w.WriteHeader(status)
		_, _ = w.Write(toCP1251(body))
	}
	utf8Body := func(w http.ResponseWriter, status int, body string) {
		w.Header().Set("Content-Type", "text/html; charset=UTF-8")
		w.WriteHeader(status)
		_, _ = io.WriteString(w, body)
	}

	mux := http.NewServeMux()
	mux.HandleFunc("/takelogin.php", func(w http.ResponseWriter, r *http.Request) {
		s.mu.Lock()
		defer s.mu.Unlock()
		s.logins++
		raw, _ := io.ReadAll(r.Body)
		s.lastLogin = map[string]string{
			"method":      r.Method,
			"path":        r.URL.RequestURI(),
			"body":        string(raw),
			"cookie":      r.Header.Get("Cookie"),
			"userAgent":   r.Header.Get("User-Agent"),
			"referer":     r.Header.Get("Referer"),
			"origin":      r.Header.Get("Origin"),
			"contentType": r.Header.Get("Content-Type"),
		}
		form, _ := url.ParseQuery(string(raw))
		good := r.Method == http.MethodPost && form.Get("username") == "stub-user" &&
			form.Get("password") == "stub pass&=" && form.Get("returnto") == ""
		if !good {
			s.note(r, http.StatusOK)
			html(w, http.StatusOK, kinozalLoginWall)
			return
		}
		s.issued++
		// uid на сайте числовой: Go берёт его шаблоном `uid=([0-9]+)`.
		uid, pass := fmt.Sprintf("%d", 1000+s.issued), fmt.Sprintf("p%d", s.issued)
		s.sessions[kinozalSessionKey(uid, pass)] = true
		w.Header().Add("Set-Cookie", "uid="+uid+"; Path=/; HttpOnly")
		w.Header().Add("Set-Cookie", "pass="+pass+"; Path=/; HttpOnly")
		w.Header().Set("Location", "/browse.php?c=45&page=0")
		s.note(r, http.StatusFound)
		w.WriteHeader(http.StatusFound)
	})

	mux.HandleFunc("/get_srv_details.php", func(w http.ResponseWriter, r *http.Request) {
		s.mu.Lock()
		defer s.mu.Unlock()
		s.details++
		if s.auth(r) != "live" {
			s.note(r, http.StatusForbidden)
			utf8Body(w, http.StatusForbidden, kinozalLoginWall)
			return
		}
		id := r.URL.Query().Get("id")
		body := `<ul><li>Инфо хеш: ` + kinozalHash(id) + `</li></ul>`
		if strings.HasSuffix(id, "90") {
			body = "Раздача удалена"
		} else if s.quota && id == "4591" {
			body = "Увы, вы Зритель. Вам доступно к просмотру всего 100 раздач в сутки"
		}
		s.note(r, http.StatusOK)
		utf8Body(w, http.StatusOK, body)
	})

	mux.HandleFunc("/browse.php", func(w http.ResponseWriter, r *http.Request) {
		s.mu.Lock()
		defer s.mu.Unlock()
		s.pages++
		if s.forgetAt > 0 && s.pages == s.forgetAt {
			s.sessions = map[string]bool{}
		}
		if s.auth(r) != "live" {
			s.note(r, http.StatusOK)
			html(w, http.StatusOK, kinozalLoginWall)
			return
		}

		q := r.URL.Query()
		cat := q.Get("c")
		page, _ := strconv.Atoi(q.Get("page"))
		arg := ""
		if q.Get("d") != "" || q.Get("t") != "" {
			arg = "&d=" + q.Get("d") + "&t=" + q.Get("t")
		}

		if arg == "" && cat == "46" && page == 0 {
			switch s.errorMode {
			case "status500":
				s.note(r, http.StatusInternalServerError)
				html(w, http.StatusInternalServerError, "boom")
				return
			case "empty":
				s.note(r, http.StatusOK)
				w.WriteHeader(http.StatusOK)
				return
			case "wall":
				s.note(r, http.StatusOK)
				html(w, http.StatusOK, kinozalLoginWall)
				return
			case "noBrand":
				s.note(r, http.StatusOK)
				html(w, http.StatusOK, kinozalNoBrand)
				return
			case "cyrillic":
				s.note(r, http.StatusOK)
				html(w, http.StatusOK, kinozalCyrillic)
				return
			case "noLogout":
				s.note(r, http.StatusOK)
				html(w, http.StatusOK, strings.Replace(kinozalListing(cat, kinozalRows(synthetic, cat), 0), kinozalLogout, "", 1))
				return
			}
		}

		if arg != "" {
			switch {
			case cat == "6" && arg == "&d=1999&t=1":
				s.note(r, http.StatusInternalServerError)
				html(w, http.StatusInternalServerError, "boom")
				return
			case cat == "8" && arg == "&d=2026&t=1":
				rows := ""
				if page == 0 {
					rows = kinozalRows(synthetic, cat)
				}
				rows = strings.ReplaceAll(rows, "%RETITLE%", map[bool]string{true: " Обновлено"}[s.retitle])
				s.note(r, http.StatusOK)
				html(w, http.StatusOK, kinozalListing(cat, rows, 2))
				return
			case cat == "45" && arg == "&d=2025&t=1":
				s.note(r, http.StatusOK)
				html(w, http.StatusOK, kinozalListing(cat, "", 0))
				return
			case s.errorMode == "wallAll":
				s.note(r, http.StatusOK)
				html(w, http.StatusOK, kinozalLoginWall)
				return
			case cat == "45" && arg == "&d=2026&t=1":
				rows := ""
				if page == 0 {
					rows = kinozalRows(synthetic, cat)
				}
				rows = strings.ReplaceAll(rows, "%RETITLE%", map[bool]string{true: " Обновлено"}[s.retitle])
				s.note(r, http.StatusOK)
				html(w, http.StatusOK, kinozalListing(cat, rows, 1))
				return
			default:
				s.note(r, http.StatusOK)
				w.WriteHeader(http.StatusOK)
				return
			}
		}

		rows := ""
		switch {
		case s.quota && cat == "45" && page == 0:
			rows = kinozalQuotaRows()
		case s.quota:
			// Keep the quota scenario small: every other category is an empty,
			// but valid, authorized listing.
		case s.errorMode == "broken" && cat == "45" && page == 0:
			rows = kinozalBrokenRows()
		case s.errorMode == "broken":
		case cat == "46" && page == 0:
			s.note(r, http.StatusOK)
			html(w, http.StatusOK, browse46)
			return
		case cat == "46" && page == 1:
			rows = kinozalRows(synthetic, cat)
		case page == 0 && kinozalSyntheticCats[cat]:
			rows = kinozalRows(synthetic, cat)
		}
		if s.retitle {
			rows = strings.ReplaceAll(rows, "%RETITLE%", " Обновлено")
		} else {
			rows = strings.ReplaceAll(rows, "%RETITLE%", "")
		}
		s.note(r, http.StatusOK)
		html(w, http.StatusOK, kinozalListing(cat, rows, 0))
	})

	return httptest.NewServer(mux)
}

func kinozalConfig(host, user, password string) app.Config {
	cfg := app.DefaultConfig()
	cfg.Kinozal.Host = host
	cfg.Kinozal.Alias = ""
	cfg.Kinozal.FetchMode = ""
	cfg.Kinozal.Cookie = ""
	cfg.Kinozal.Login.U = user
	cfg.Kinozal.Login.P = password
	cfg.Kinozal.ParseDelay = 0
	return cfg
}

func kinozalTasksAfter(work string) map[string]any {
	raw, err := os.ReadFile(filepath.Join(work, "temp", "kinozal_taskParse.json"))
	check(err)
	var tasks map[string]map[string][]map[string]any
	check(json.Unmarshal(raw, &tasks))
	out := map[string]any{}
	for cat, byArg := range tasks {
		args := map[string]any{}
		for arg, list := range byArg {
			for _, task := range list {
				if task["updateTime"] != "0001-01-01T00:00:00" {
					task["updateTime"] = "<today>"
				}
				if _, ok := task["parseAllCycleId"]; ok {
					task["parseAllCycleId"] = "<cycle>"
				}
			}
			args[arg] = list
		}
		out[cat] = args
	}
	return out
}

func kinozalGolden(fixtures string) map[string]any {
	// parseCreateTime uses time.Local; pin it just like the Rust test pins
	// Ctx::local_zone, so the database is independent of the generator host.
	savedLocal := time.Local
	time.Local = time.FixedZone("golden", 3*3600)
	defer func() { time.Local = savedLocal }()

	ctx := context.Background()
	site := &kinozalSite{
		sessions: map[string]bool{kinozalSessionKey("stub", "stub"): true},
	}
	srv := site.server(fixtures)
	defer srv.Close()
	domain := core.DomainFromHost(srv.URL)

	take := func(sorted bool) map[string]any {
		site.mu.Lock()
		defer site.mu.Unlock()
		journal := append([]string(nil), site.log...)
		if sorted {
			sort.Strings(journal)
		}
		out := map[string]any{
			"logins": site.logins, "pages": site.pages,
			"details": site.details, "log": journal,
		}
		site.logins, site.pages, site.details = 0, 0, 0
		site.log = nil
		return out
	}
	mask := func(s string) string { return kinozalDuration.ReplaceAllString(s, "for <d>") }
	result := func(r kinozal.ParseResult, err error) map[string]any {
		out := map[string]any{
			"status": r.Status, "fetched": r.Fetched, "added": r.Added,
			"updated": r.Updated, "skipped": r.Skipped, "failed": r.Failed,
			"by_category": r.PerCategory,
		}
		if err != nil {
			out["error"] = mask(err.Error())
			// Статус ответа сервера: cronErrorStatus(err, res.Status).
			out["status"] = korsarsErrStatus(err, r.Status)
		}
		return out
	}
	text := func(s string, err error) map[string]any {
		if err != nil {
			return map[string]any{"error": mask(err.Error())}
		}
		return map[string]any{"text": s}
	}

	work := workDir()
	defer os.RemoveAll(work)
	seedFlare(work, domain, kinozalFlareCookie, kinozalFlareUA)
	check(os.MkdirAll(filepath.Join(work, "temp"), 0o755))
	jerusalem, err := time.LoadLocation("Asia/Jerusalem")
	check(err)
	jnow := time.Now().In(jerusalem)
	todayUTC := time.Date(jnow.Year(), jnow.Month(), jnow.Day(), 0, 30, 0, 0, jerusalem).UTC().Format("2006-01-02T15:04:05")
	check(os.WriteFile(filepath.Join(work, "temp", "kinozal_taskParse.json"),
		[]byte(strings.Replace(kinozalPlantedTasks, "%TODAY_UTC%", todayUTC, 1)), 0o644))
	cfg := kinozalConfig(srv.URL, "stub-user", "stub pass&=")
	db := filedb.New(cfg, work)
	p := kinozal.New(cfg, db, work)
	start := time.Now()

	ops := map[string]any{}
	ops["first"] = map[string]any{"result": result(p.Parse(ctx, 0)), "requests": take(false)}
	site.mu.Lock()
	login := map[string]string{}
	for key, value := range site.lastLogin {
		login[key] = strings.ReplaceAll(value, srv.URL, "http://HOST")
	}
	site.retitle = true
	site.mu.Unlock()
	ops["second"] = map[string]any{"result": result(p.Parse(ctx, 0)), "requests": take(false)}
	ops["pageOne"] = map[string]any{"result": result(p.Parse(ctx, 1)), "requests": take(false)}

	tasks, err := p.UpdateTasksParse(ctx)
	check(err)
	ops["updatetasksparse"] = map[string]any{
		"body":     encoderLine(map[string]any{"status": "ok", "tasks": tasks}),
		"requests": take(false),
	}
	latest, err := p.ParseLatest(ctx, 2)
	check(err)
	ops["parselatestFirst"] = map[string]any{"result": text(latest, nil), "requests": take(false)}
	latest, err = p.ParseLatest(ctx, 2)
	check(err)
	ops["parselatestSecond"] = map[string]any{"result": text(latest, nil), "requests": take(false)}
	all, err := p.ParseAllTask(ctx, false)
	check(err)
	ops["parsealltask"] = map[string]any{"result": text(all, nil), "requests": take(true)}
	forced, err := p.ParseAllTask(ctx, true)
	check(err)
	ops["parsealltaskForce"] = map[string]any{"result": text(forced, nil), "requests": take(true)}

	savedAuth, _ := core.DefaultSessionStore().LoadAuth(domain)
	// A fresh parser must load the just-written live session and reach a page
	// without another POST. Page 99 is a valid empty listing, so this proves
	// the session path without changing the database assembled above.
	storedParser := kinozal.New(cfg, db, work)
	stored := map[string]any{"result": result(storedParser.Parse(ctx, 99)), "requests": take(false)}
	check(db.SaveChangesToFileNow())
	buckets := dumpBuckets(db, srv.URL, start)
	tasksAfter := kinozalTasksAfter(work)

	// Additional parsers use the same DB, as the other golden scenarios do:
	// jacred-go's filedb path cache makes multiple DB directories in one
	// process non-isolated anyway. Their writes are deliberately after dump.
	run := func(user, password, savedCookie string, quota bool, errorMode string) (*kinozal.Parser, func()) {
		w := workDir()
		seedFlare(w, domain, kinozalFlareCookie, kinozalFlareUA)
		if savedCookie != "" {
			check(core.DefaultSessionStore().SaveAuth(domain, savedCookie))
		}
		site.mu.Lock()
		site.retitle = false
		site.quota = quota
		site.errorMode = errorMode
		site.mu.Unlock()
		parser := kinozal.New(kinozalConfig(srv.URL, user, password), db, w)
		return parser, func() { os.RemoveAll(w) }
	}

	deadParser, done := run("stub-user", "stub pass&=", "uid=dead; pass=dead;", false, "")
	dead := map[string]any{"result": result(deadParser.Parse(ctx, 0)), "requests": take(false)}
	done()

	rejectParser, done := run("stub-user", "wrong", "", false, "")
	reject := map[string]any{
		"first":  result(rejectParser.Parse(ctx, 0)),
		"second": result(rejectParser.Parse(ctx, 0)),
	}
	_, err = rejectParser.ParseAllTask(ctx, false)
	reject["parsealltask"] = mask(errString(err))
	_, err = rejectParser.ParseLatest(ctx, 1)
	reject["parselatest"] = mask(errString(err))
	reject["requests"] = take(false)
	done()

	unconfiguredParser, done := run("", "", "", false, "")
	unconfigured := map[string]any{
		"parse": result(unconfiguredParser.Parse(ctx, 0)),
	}
	_, err = unconfiguredParser.UpdateTasksParse(ctx)
	unconfigured["updatetasksparse"] = mask(errString(err))
	unconfigured["requests"] = take(false)
	done()

	quotaParser, done := run("stub-user", "stub pass&=", "uid=stub; pass=stub;", true, "")
	quota := map[string]any{}
	quota["first"] = map[string]any{"result": result(quotaParser.Parse(ctx, 0)), "requests": take(false)}
	quota["second"] = map[string]any{"result": result(quotaParser.Parse(ctx, 0)), "requests": take(false)}
	done()

	errorsOut := map[string]any{}
	for _, mode := range []string{"status500", "empty", "wall", "noBrand", "cyrillic"} {
		ep, finish := run("stub-user", "stub pass&=", "uid=stub; pass=stub;", false, mode)
		out := map[string]any{"result": result(ep.Parse(ctx, 0)), "requests": take(false)}
		// parselatest на той же странице: ошибка считается, обход идёт дальше.
		latest, err := ep.ParseLatest(ctx, 1)
		out["parselatest"] = text(latest, err)
		out["parselatestRequests"] = take(false)
		errorsOut[mode] = out
		finish()
	}

	// Список без «Выход» (раздел 46): строки разбираются, сессия освежается входом.
	noLogoutParser, done := run("stub-user", "stub pass&=", "uid=stub; pass=stub;", false, "noLogout")
	noLogout := map[string]any{"result": result(noLogoutParser.Parse(ctx, 0)), "requests": take(false)}
	done()

	// Мёртвая кука: вход перед обходом, а на разделе 46 — форма входа. Вход
	// посреди обхода упирается в паузу, и её Go ошибкой не считает.
	deadWallParser, done := run("stub-user", "stub pass&=", "uid=dead; pass=dead;", false, "wall")
	deadWall := map[string]any{"result": result(deadWallParser.Parse(ctx, 0)), "requests": take(false)}
	done()

	// parsealltask, у которого годовые страницы — форма входа: после входа
	// снова форма, и обход останавливается.
	aw := workDir()
	seedFlare(aw, domain, kinozalFlareCookie, kinozalFlareUA)
	check(core.DefaultSessionStore().SaveAuth(domain, "uid=stub; pass=stub;"))
	check(os.MkdirAll(filepath.Join(aw, "temp"), 0o755))
	check(os.WriteFile(filepath.Join(aw, "temp", "kinozal_taskParse.json"),
		[]byte(`{"45":{"&d=2026&t=1":[{"updateTime":"0001-01-01T00:00:00","page":0},{"updateTime":"0001-01-01T00:00:00","page":1}]}}`), 0o644))
	site.mu.Lock()
	site.errorMode = "wallAll"
	site.mu.Unlock()
	_, err = kinozal.New(cfg, db, aw).ParseAllTask(ctx, false)
	wallAll := map[string]any{"parsealltask": mask(errString(err)), "requests": take(false)}
	os.RemoveAll(aw)

	// Правки базы: у «Двойник» 8015 пропал magnet (запрашивается снова), у
	// 8014 лишний тип — запись без изменений меняется на месте, когда бакет
	// пишется из-за соседней.
	double := db.KeyDb("Двойник", "Double")
	db2, err := db.OpenRead(double)
	check(err)
	db2[srv.URL+"/details.php?id=8015"]["magnet"] = " "
	db2[srv.URL+"/details.php?id=8014"]["types"] = []string{"movie", "extra"}
	check(db.SaveBucket(double, db2, time.Now()))
	lostParser, done := run("stub-user", "stub pass&=", "uid=stub; pass=stub;", false, "")
	lostMagnet := map[string]any{"result": result(lostParser.Parse(ctx, 0)), "requests": take(false)}
	done()

	// Сохранённая живая сессия, которую сайт забывает на третьем запросе
	// browse.php (раздел 46): вход посреди обхода и повтор страницы.
	forgotParser, done := run("stub-user", "stub pass&=", "uid=2000; pass=q;", false, "")
	site.mu.Lock()
	site.sessions[kinozalSessionKey("2000", "q")] = true
	site.forgetAt = 3
	site.mu.Unlock()
	forgotten := map[string]any{"result": result(forgotParser.Parse(ctx, 0)), "requests": take(false)}
	site.mu.Lock()
	site.forgetAt = 0
	site.sessions[kinozalSessionKey("stub", "stub")] = true
	site.mu.Unlock()
	done()

	// Кука из конфига без логина, запросы через alias, адреса записей — от host.
	cookieCfg := kinozalConfig("http://kinozal.test/", "", "")
	cookieCfg.Kinozal.Alias = " " + srv.URL + "/ "
	cookieCfg.Kinozal.Cookie = " uid=stub; pass=stub; "
	cw := workDir()
	seedFlare(cw, domain, kinozalFlareCookie, kinozalFlareUA)
	cookieParser := kinozal.New(cookieCfg, db, cw)
	configCookie := map[string]any{"result": result(cookieParser.Parse(ctx, 0)), "requests": take(false)}
	os.RemoveAll(cw)

	disabledCfg := kinozalConfig(srv.URL, "stub-user", "stub pass&=")
	disabledCfg.DisableTrackers = []string{"kinozal"}
	dw := workDir()
	disabledParser := kinozal.New(disabledCfg, db, dw)
	disabled := map[string]any{"result": result(disabledParser.Parse(ctx, 0)), "requests": take(false)}
	os.RemoveAll(dw)

	// Бакет «Сломанный» не читается (в разделе 45 оригинала нет): Parse — ошибка (запись «Перед»
	// тоже не пишется), ParseLatest — ошибка записи страницы и дальше.
	check(os.MkdirAll(db.PathDb(db.KeyDb("Сломанный", "")), 0o755))
	brokenParser, done := run("stub-user", "stub pass&=", "uid=stub; pass=stub;", false, "broken")
	brokenResult := result(brokenParser.Parse(ctx, 0))
	if e, ok := brokenResult["error"].(string); ok {
		brokenResult["error"] = strings.ReplaceAll(e, work, "<work>")
	}
	broken := map[string]any{
		"result":   brokenResult,
		"requests": take(false),
		"path":     strings.TrimPrefix(db.PathDb(db.KeyDb("Сломанный", "")), work+"/"),
	}
	latestBroken, err := brokenParser.ParseLatest(ctx, 1)
	broken["parselatest"] = text(latestBroken, err)
	broken["parselatestRequests"] = take(false)
	done()

	check(db.SaveChangesToFileNow())
	bucketsEnd := dumpBuckets(db, srv.URL, start)

	return map[string]any{
		"forgotten":    forgotten,
		"noLogout":     noLogout,
		"deadWall":     deadWall,
		"wallAll":      wallAll,
		"lostMagnet":   lostMagnet,
		"configCookie": configCookie,
		"disabled":     disabled,
		"broken":       broken,
		"bucketsEnd":   bucketsEnd,
		"ops":          ops,
		"login":        login,
		"savedAuth":    savedAuth,
		"stored":       stored,
		"tasks":        tasksAfter,
		"buckets":      buckets,
		"dead":         dead,
		"reject":       reject,
		"unconfigured": unconfigured,
		"quota":        quota,
		"errors":       errorsOut,
	}
}
