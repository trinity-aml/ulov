package main

// rutracker: каталог закрыт, без сессии раздел отдаёт форму входа. Страницы
// и темы — в CP1251 (кодировка собирается из core.DecodeCP1251; символы вне
// CP1251 — «?»).
//
// Сессия — кука bb_session: «stub» или выданная входом (s1, s2…). Вход —
// POST /forum/login.php с полями формы; режим сайта решает, что ответить:
// 302 с bb_session, форму с капчей или снова форму входа.
//
// Разделы — настоящая таблица rutracker; почти все отдают пустой список.
// Особые:
//   - 2090 — снимок cleared_listing.html, пейджер «из 3»;
//   - 549 и 22 (фильмы), 921 (сериалы), 1105 (прочее) — синтетические строки
//     (synthetic_rows.html), @ — 1, 1, 2, 3: у 22 те же темы, что у 549
//     (повторы), а 921 и 1105 разбирают те же названия по своим правилам;
//     пейджер у 549 — «из 2», у 921 — «из 1»;
//   - 1666 — пустое тело на корне, 941 — 404 на корне;
//   - 709 (не обходится parse) — 500 на корне, всегда;
//   - 1950 — 403 без тела (челлендж), когда включён challenge;
//   - 2221 — всегда форма входа, когда включён loginWall.
//
// Страница темы — по двум последним цифрам номера: 90 — без magnet, 91 —
// 404, 92 — 503 на первый запрос, 93 — дата «18.12.26 21:47», 94 —
// «07.03.69 9:05», 95 — «30.02.26 10:00», 96 — class="magnet-link", 97 —
// «18.12.26  21:47»; остальные — «18-Дек-26 21:47» (её Go не разбирает).
// magnet по умолчанию — как на сайте с 2026-12-19: с адресом трекера через
// «&amp;tr=», который Go берёт из атрибута без разэкранирования; у 96 — голый
// infohash, как было раньше.
//
// Браузер Go-шному парсеру не нужен: сессия браузера (cf_clearance и UA)
// заранее лежит в Data/cookie/127.0.0.1.json, и NewFetcher её читает. После
// восстановления сессии посреди обхода парсер её сбрасывает, поэтому в
// прогонах с восстановлением второго входа нет.
//
// Тот же сайт — `serve_site` в crates/cron/tests/rutracker.rs.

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
	"jacred/cron/rutracker"
	"jacred/filedb"
)

// Раздел → замена @ в синтетических строках.
var rutrackerSynthetic = map[string]string{"549": "1", "22": "1", "921": "2", "1105": "3"}

// Последняя страница в пейджере раздела; нет — пейджера нет.
var rutrackerPager = map[string]int{"2090": 3, "549": 2, "921": 1}

const (
	rutrackerFixtureCat   = "2090"
	rutrackerEmptyBodyCat = "1666"
	rutrackerNotFoundCat  = "941"
	rutrackerBrokenCat    = "709"
	rutrackerChallengeCat = "1950"
	rutrackerWallCat      = "2221"
)

// Задачи прошлого запуска: страница за пейджером 2090 и страница раздела,
// корень которого не отвечает.
const rutrackerPlantedTasks = `{"2090":[{"updateTime":"0001-01-01T00:00:00","page":7}],"709":[{"updateTime":"0001-01-01T00:00:00","page":2}]}`

// Сессия браузера для 127.0.0.1: без неё вход запустил бы Chrome.
const (
	rutrackerFlareCookie = "cf_clearance=stubcf; bb_guid=g1"
	rutrackerFlareUA     = "Mozilla/5.0 GoldenBrowser"
)

var cp1251Encoder = func() map[rune]byte {
	m := map[rune]byte{}
	for b := 0x80; b <= 0xff; b++ {
		for _, r := range core.DecodeCP1251([]byte{byte(b)}) {
			if r != '\uFFFD' {
				if _, dup := m[r]; !dup {
					m[r] = byte(b)
				}
			}
		}
	}
	return m
}()

func toCP1251(s string) []byte {
	out := make([]byte, 0, len(s))
	for _, r := range s {
		switch b, ok := cp1251Encoder[r]; {
		case r < 0x80:
			out = append(out, byte(r))
		case ok:
			out = append(out, b)
		default:
			out = append(out, '?')
		}
	}
	return out
}

type rutrackerSite struct {
	mu        sync.Mutex
	logins    int
	pages     int
	topics    int
	issued    int
	sessions  map[string]bool
	loginMode string // ok, captcha, reject
	challenge bool
	loginWall bool
	retitle   bool
	flaky     map[string]bool
	lastLogin map[string]string
}

const rutrackerLoginForm = `<html><head><title>rutracker.org</title></head><body>` +
	`<form action="login.php" method="post"><input type="text" name="login_username" value="">` +
	`<input type="password" name="login_password" value="">%s` +
	`<input type="submit" name="login" value="Вход"></form></body></html>`

const rutrackerCaptcha = `<input type="hidden" name="cap_sid" value="9753a5746b94b964b6d70c2fdadaf3df">` +
	`<img src="/captcha/pic.php"><input type="text" name="cap_code_9753a5746b94b964b6d70c2fdadaf3df" value="">`

func rutrackerPagerHTML(cat string) string {
	n, ok := rutrackerPager[cat]
	if !ok {
		return ""
	}
	return fmt.Sprintf(`<table><tr><td class="nav">Страница <b>1</b> из <b>%d</b></td></tr></table>`, n)
}

func rutrackerListing(cat, rows string) string {
	return `<html><head><title>rutracker.org</title></head><body><table class="vf-table vf-tor forumline forum">` +
		rows + `</table>` + rutrackerPagerHTML(cat) + `</body></html>`
}

var rutrackerFixturePager = regexp.MustCompile(`Страница <b>1</b> из <b>[0-9]+</b>`)

func rutrackerTopic(id string) (int, string) {
	n, _ := strconv.ParseInt(id, 10, 64)
	magnet := fmt.Sprintf(`<a href="magnet:?xt=urn:btih:%040x&amp;tr=http%%3A%%2F%%2Fbt.t-ru.org%%2Fann%%3Fmagnet" class="med magnet-link">magnet</a>`, n)
	when := "18-Дек-26 21:47"
	suffix := id
	if len(id) > 2 {
		suffix = id[len(id)-2:]
	}
	switch suffix {
	case "90":
		magnet = ""
	case "91":
		return http.StatusNotFound, "<html><title>rutracker.org</title><body>Тема не найдена</body></html>"
	case "93":
		when = "18.12.26 21:47"
	case "94":
		when = "07.03.69 9:05"
	case "95":
		when = "30.02.26 10:00"
	case "96":
		magnet = fmt.Sprintf(`<a href="magnet:?xt=urn:btih:%040x" class="magnet-link">magnet</a>`, n)
	case "97":
		when = "18.12.26  21:47"
	}
	return http.StatusOK, `<html><head><title>rutracker.org</title></head><body><table class="topic">` +
		`<tr><td><a class="p-link small" href="viewtopic.php?t=` + id + `">` + when + `</a></td></tr>` +
		`<tr><td>` + magnet + `</td></tr></table></body></html>`
}

func (s *rutrackerSite) server(fixtures string) *httptest.Server {
	listing := rutrackerFixturePager.ReplaceAllString(readFixture(fixtures, "cleared_listing.html"),
		fmt.Sprintf("Страница <b>1</b> из <b>%d</b>", rutrackerPager[rutrackerFixtureCat]))
	synthetic := readFixture(fixtures, "synthetic_rows.html")
	known := map[string]bool{}
	for _, id := range rutrackerAllCats() {
		known[id] = true
	}
	authed := func(r *http.Request) bool {
		c, err := r.Cookie("bb_session")
		return err == nil && s.sessions[c.Value]
	}
	write := func(w http.ResponseWriter, status int, body string) {
		w.Header().Set("Content-Type", "text/html; charset=windows-1251")
		w.WriteHeader(status)
		w.Write(toCP1251(body))
	}
	mux := http.NewServeMux()
	mux.HandleFunc("/forum/login.php", func(w http.ResponseWriter, r *http.Request) {
		s.mu.Lock()
		defer s.mu.Unlock()
		s.logins++
		raw, _ := io.ReadAll(r.Body)
		s.lastLogin = map[string]string{
			"method":      r.Method,
			"body":        string(raw),
			"cookie":      r.Header.Get("Cookie"),
			"userAgent":   r.Header.Get("User-Agent"),
			"referer":     r.Header.Get("Referer"),
			"origin":      r.Header.Get("Origin"),
			"contentType": r.Header.Get("Content-Type"),
		}
		form, _ := url.ParseQuery(string(raw))
		good := form.Get("login_username") == "stub-user" && form.Get("login_password") == "stub pass&=" &&
			form.Get("login") == "\xc2\xf5\xee\xe4"
		switch {
		case s.loginMode == "captcha":
			write(w, http.StatusOK, fmt.Sprintf(rutrackerLoginForm, rutrackerCaptcha))
		case s.loginMode == "reject" || !good:
			write(w, http.StatusOK, fmt.Sprintf(rutrackerLoginForm, ""))
		default:
			s.issued++
			id := fmt.Sprintf("s%d", s.issued)
			s.sessions[id] = true
			w.Header().Add("Set-Cookie", "bb_session="+id+"; path=/forum/; HttpOnly")
			w.Header().Add("Set-Cookie", "bb_data=1-"+id+"; expires=Fri, 01 Jan 2100 00:00:00 GMT; path=/forum/")
			w.Header().Set("Location", "index.php")
			w.WriteHeader(http.StatusFound)
		}
	})
	mux.HandleFunc("/forum/viewforum.php", func(w http.ResponseWriter, r *http.Request) {
		s.mu.Lock()
		defer s.mu.Unlock()
		s.pages++
		q := r.URL.Query()
		cat, start := q.Get("f"), q.Get("start")
		if !known[cat] {
			http.NotFound(w, r)
			return
		}
		switch {
		case s.challenge && cat == rutrackerChallengeCat:
			w.WriteHeader(http.StatusForbidden)
			return
		case cat == rutrackerBrokenCat && start == "":
			write(w, http.StatusInternalServerError, "boom")
			return
		case !authed(r) || (s.loginWall && cat == rutrackerWallCat):
			write(w, http.StatusOK, fmt.Sprintf(rutrackerLoginForm, ""))
			return
		case cat == rutrackerEmptyBodyCat && start == "":
			w.WriteHeader(http.StatusOK)
			return
		case cat == rutrackerNotFoundCat && start == "":
			write(w, http.StatusNotFound, "<html><title>rutracker.org</title><body>Форум не найден</body></html>")
			return
		}
		page := 0
		if start != "" {
			n, _ := strconv.Atoi(start)
			page = n / 50
		}
		body := rutrackerListing(cat, "")
		switch at, synth := rutrackerSynthetic[cat]; {
		case page == 0 && cat == rutrackerFixtureCat:
			body = listing
		case page == 0 && synth:
			rows := strings.ReplaceAll(synthetic, "@", at)
			retitle := ""
			if s.retitle {
				retitle = " Обновлено"
			}
			body = rutrackerListing(cat, strings.ReplaceAll(rows, "%RETITLE%", retitle))
		}
		write(w, http.StatusOK, body)
	})
	mux.HandleFunc("/forum/viewtopic.php", func(w http.ResponseWriter, r *http.Request) {
		s.mu.Lock()
		defer s.mu.Unlock()
		s.topics++
		id := r.URL.Query().Get("t")
		if strings.HasSuffix(id, "92") && !s.flaky[id] {
			s.flaky[id] = true
			write(w, http.StatusServiceUnavailable, "busy")
			return
		}
		status, body := rutrackerTopic(id)
		write(w, status, body)
	})
	return httptest.NewServer(mux)
}

// rutrackerAllCats — номера разделов таблицы rutracker: их видно по задачам
// UpdateTasksParse, а пакет их не экспортирует. Список берётся из исходника.
func rutrackerAllCats() []string {
	src, err := os.ReadFile(filepath.Join(goSourceDir(), "cron", "rutracker", "rutracker.go"))
	check(err)
	body := string(src)
	start := strings.Index(body, "var rutrackerCategories = []rutrackerCategory{")
	end := start + strings.Index(body[start:], "\n}\n")
	var out []string
	for _, m := range regexp.MustCompile(`\{"([0-9]+)", \[\]string`).FindAllStringSubmatch(body[start:end], -1) {
		out = append(out, m[1])
	}
	if len(out) != 246 {
		check(fmt.Errorf("rutracker: %d разделов в таблице, ожидалось 246", len(out)))
	}
	return out
}

// goSourceDir — корень jacred-go (replace в go.mod).
func goSourceDir() string {
	dir, err := filepath.Abs(filepath.Join("..", "..", "..", "jacred-go"))
	check(err)
	return dir
}

func rutrackerConfig(host, user, password string) app.Config {
	cfg := app.DefaultConfig()
	cfg.Rutracker.Host = host
	cfg.Rutracker.Alias = ""
	cfg.Rutracker.FetchMode = ""
	cfg.Rutracker.Cookie = ""
	cfg.Rutracker.Login.U = user
	cfg.Rutracker.Login.P = password
	cfg.Rutracker.ParseDelay = 0
	return cfg
}

// rutrackerSeedFlare кладёт сессию браузера для домена сайта в текущий
// каталог кук (его выбрал workDir).
func rutrackerSeedFlare(work, domain string) {
	seedFlare(work, domain, rutrackerFlareCookie, rutrackerFlareUA)
}

// seedFlare — сессия браузера (куки и UA) в Data/cookie/<домен>.json: её
// читает NewFetcher, и GetFlareCookies не запускает браузер.
func seedFlare(work, domain, cookie, ua string) {
	b, err := json.Marshal(map[string]any{
		"domain":           domain,
		"flare_cookie":     cookie,
		"flare_user_agent": ua,
		"flare_obtained":   time.Now().Unix(),
	})
	check(err)
	check(os.MkdirAll(filepath.Join(work, "cookie"), 0o755))
	check(os.WriteFile(filepath.Join(work, "cookie", domain+".json"), b, 0o600))
}

func rutrackerTasksAfter(work string) map[string]any {
	raw, err := os.ReadFile(filepath.Join(work, "temp", "rutracker_taskParse.json"))
	check(err)
	var tasks map[string][]map[string]any
	check(json.Unmarshal(raw, &tasks))
	out := map[string]any{}
	for cat, list := range tasks {
		for _, t := range list {
			if t["updateTime"] != "0001-01-01T00:00:00" {
				t["updateTime"] = "<today>"
			}
			if _, ok := t["parseAllCycleId"]; ok {
				t["parseAllCycleId"] = "<cycle>"
			}
		}
		out[cat] = list
	}
	return out
}

func rutrackerGolden(fixtures string) map[string]any {
	// Даты списка и тем читаются в time.Local; эталон не должен зависеть от машины.
	saved := time.Local
	time.Local = time.FixedZone("golden", 3*3600)
	defer func() { time.Local = saved }()

	ctx := context.Background()
	site := &rutrackerSite{sessions: map[string]bool{"stub": true}, loginMode: "ok", flaky: map[string]bool{}}
	srv := site.server(fixtures)
	defer srv.Close()
	domain := core.DomainFromHost(srv.URL)
	take := func() map[string]any {
		site.mu.Lock()
		defer site.mu.Unlock()
		m := map[string]any{"logins": site.logins, "pages": site.pages, "topics": site.topics}
		site.logins, site.pages, site.topics = 0, 0, 0
		return m
	}
	result := func(r rutracker.ParseResult, err error) map[string]any {
		m := map[string]any{"status": r.Status, "fetched": r.Fetched, "added": r.Added,
			"updated": r.Updated, "skipped": r.Skipped, "duplicates": r.Duplicates,
			"failed": r.Failed, "by_category": r.PerCategory}
		if err != nil {
			m["error"] = err.Error()
		}
		return m
	}
	errText := func(err error) any {
		if err == nil {
			return nil
		}
		return err.Error()
	}
	sortLines := func(s string) string {
		lines := strings.Split(s, "\n")
		sort.Strings(lines)
		return strings.Join(lines, "\n")
	}

	// Основной прогон: вход (сессии нет), все операции.
	work := workDir()
	defer os.RemoveAll(work)
	rutrackerSeedFlare(work, domain)
	check(os.MkdirAll(filepath.Join(work, "temp"), 0o755))
	check(os.WriteFile(filepath.Join(work, "temp", "rutracker_taskParse.json"), []byte(rutrackerPlantedTasks), 0o644))
	cfg := rutrackerConfig(srv.URL, "stub-user", "stub pass&=")
	db := filedb.New(cfg, work)
	p := rutracker.New(cfg, db, work)
	start := time.Now()
	ops := map[string]any{}
	ops["first"] = map[string]any{"result": result(p.Parse(ctx, 0)), "requests": take()}
	site.mu.Lock()
	login := map[string]string{}
	for k, v := range site.lastLogin {
		login[k] = strings.ReplaceAll(v, srv.URL, "http://HOST")
	}
	site.retitle = true
	site.mu.Unlock()
	ops["second"] = map[string]any{"result": result(p.Parse(ctx, 0)), "requests": take()}
	ops["pageOne"] = map[string]any{"result": result(p.Parse(ctx, 1)), "requests": take()}
	tasks, err := p.UpdateTasksParse(ctx)
	check(err)
	ops["updatetasksparse"] = map[string]any{"body": encoderLine(map[string]any{"status": "ok", "tasks": tasks}), "requests": take()}
	latest, err := p.ParseLatest(ctx, 2)
	check(err)
	// Разделы ParseLatest обходит как карту, порядок строк случаен.
	ops["parselatest"] = map[string]any{"text": sortLines(latest), "requests": take()}
	all, err := p.ParseAllTask(ctx, false)
	check(err)
	ops["parsealltask"] = map[string]any{"text": all, "requests": take()}
	forced, err := p.ParseAllTask(ctx, true)
	check(err)
	ops["parsealltaskForce"] = map[string]any{"text": forced, "requests": take()}
	savedAuth, _ := core.DefaultSessionStore().LoadAuth(domain)
	check(db.SaveChangesToFileNow())
	buckets := dumpBuckets(db, srv.URL, start)
	tasksAfter := rutrackerTasksAfter(work)

	// Следующие прогоны — по той же базе (см. pathCache в torrentby.go).
	run := func(user, password, savedCookie string, prepare func()) (*rutracker.Parser, func()) {
		w := workDir()
		rutrackerSeedFlare(w, domain)
		if savedCookie != "" {
			check(core.DefaultSessionStore().SaveAuth(domain, savedCookie))
		}
		prepare()
		return rutracker.New(rutrackerConfig(srv.URL, user, password), db, w), func() { os.RemoveAll(w) }
	}

	// Сохранённая кука мертва: форма входа на первой же странице, вход,
	// повтор страницы.
	dp, done := run("stub-user", "stub pass&=", "bb_session=dead; bb_data=x", func() {})
	dead := map[string]any{"result": result(dp.Parse(ctx, 0)), "requests": take()}
	done()

	// Капча: вход не удался, второй вызов — пауза 2 часа.
	cp, done := run("stub-user", "stub pass&=", "", func() { site.mu.Lock(); site.loginMode = "captcha"; site.mu.Unlock() })
	captcha := map[string]any{"first": result(cp.Parse(ctx, 0)), "second": result(cp.Parse(ctx, 0))}
	_, err = cp.UpdateTasksParse(ctx)
	captcha["updatetasksparse"] = errText(err)
	captcha["requests"] = take()
	done()

	// Неверный пароль.
	rp, done := run("stub-user", "wrong", "", func() { site.mu.Lock(); site.loginMode = "ok"; site.mu.Unlock() })
	reject := map[string]any{"first": result(rp.Parse(ctx, 0)), "second": result(rp.Parse(ctx, 0))}
	_, err = rp.ParseAllTask(ctx, false)
	reject["parsealltask"] = errText(err)
	_, err = rp.ParseLatest(ctx, 1)
	reject["parselatest"] = errText(err)
	reject["requests"] = take()
	done()

	// Логин не настроен.
	up, done := run("", "", "", func() {})
	unconfigured := map[string]any{"parse": result(up.Parse(ctx, 0))}
	_, err = up.UpdateTasksParse(ctx)
	unconfigured["updatetasksparse"] = errText(err)
	unconfigured["requests"] = take()
	done()

	// Челлендж на разделе 1950: parse останавливается на нём.
	chp, done := run("stub-user", "stub pass&=", "bb_session=stub", func() { site.mu.Lock(); site.challenge = true; site.mu.Unlock() })
	challenge := map[string]any{"parse": result(chp.Parse(ctx, 0))}
	_, err = chp.ParseLatest(ctx, 1)
	challenge["parselatest"] = errText(err)
	challenge["requests"] = take()
	site.mu.Lock()
	site.challenge = false
	site.mu.Unlock()
	done()

	// Раздел 2221 отдаёт форму входа и после свежего входа.
	wp, done := run("stub-user", "stub pass&=", "bb_session=stub", func() { site.mu.Lock(); site.loginWall = true; site.mu.Unlock() })
	wall := map[string]any{"parse": result(wp.Parse(ctx, 0))}
	_, err = wp.UpdateTasksParse(ctx)
	wall["updatetasksparse"] = errText(err)
	wall["requests"] = take()
	site.mu.Lock()
	site.loginWall = false
	site.mu.Unlock()
	done()

	return map[string]any{
		"ops":          ops,
		"login":        login,
		"savedAuth":    savedAuth,
		"tasks":        tasksAfter,
		"buckets":      buckets,
		"dead":         dead,
		"captcha":      captcha,
		"reject":       reject,
		"unconfigured": unconfigured,
		"challenge":    challenge,
		"wall":         wall,
	}
}
