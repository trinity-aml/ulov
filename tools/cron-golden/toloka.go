package main

// toloka: каталог закрыт, phpBB меняет toloka_sid на каждом ответе.
//
// Сессия сайта — набор выданных ей sid и последний из них. Страница раздела
// принимает только последний sid и отвечает новым (Set-Cookie toloka_sid и
// удаление toloka___lastvisit). Старый или чужой sid — 302 на
// /login.php?redirect=…, а GET /login.php — форма входа с гостевым sid.
// download.php принимает любой sid сессии и тоже выдаёт новый. Парсер,
// который не переносит Set-Cookie, споткнётся уже на второй странице.
//
// Вход — POST /login.php. Режимы: ok — 302 с toloka_sid и toloka_data
// (userid 444179); guest (и неверный пароль) — форма входа с гостевой
// сессией (userid −1); nosid — форма входа и только удаление
// toloka___lastvisit.
//
// Разделы:
//   - 16, 32, 127, 140, 12 — синтетические строки (synthetic_rows.html), @ —
//     1, 2, 3, 4, 5: фильмы, сериалы, аниме (правила сериалов), 140 (типов
//     нет — все строки пропускаются), 12 (документалистика, правила фильмов);
//     пейджер у 16 — 3, у 32 — 1, у 12 — 2;
//   - 96 и 173 — по две строки; корень 173 дважды отвечает 429;
//   - 174 — страница не на украинском (техработы);
//   - 227 — форма входа, хотя сессия жива (одиночный отказ);
//   - 226 — пустое тело на корне (и задача на нём), 230 — всегда 500,
//     131 — 404 на корне, хотя в теле есть пейджер;
//   - остальные — пустой список.
//
// В заголовке каждого списка, до первого </tr>, стоит строка-приманка: Go
// пропускает всё до первого </tr>. Успешный вход ставит toloka_sid дважды,
// сначала чужой: Go берёт последний.
//
// .torrent — по двум последним цифрам номера: 90 — 404, 91 — не торрент,
// 92 — 429 на первый запрос.
//
// Браузер Go-шному парсеру не нужен: GetFlareCookies берёт сессию браузера из
// Data/cookie/127.0.0.1.json (как у rutracker).
//
// Тот же сайт — `serve_site` в crates/cron/tests/toloka.rs.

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
	"strings"
	"sync"
	"time"

	"jacred/app"
	"jacred/core"
	"jacred/cron/toloka"
	"jacred/filedb"
)

// Раздел → замена @ в синтетических строках.
var tolokaSynthetic = map[string]string{"16": "1", "32": "2", "127": "3", "140": "4", "12": "5"}

// Последняя страница в пейджере раздела.
var tolokaPager = map[string]int{"16": 3, "32": 1, "12": 2, "131": 4}

// Короткие списки: номер темы и название.
var tolokaSmall = map[string][][2]string{
	"96":  {{"9601", "Дюна / Dune (2021) BDRip 1080p"}, {"9602", "Оппенгеймер / Oppenheimer (2023) WEB-DL"}},
	"173": {{"17301", "Відьмак (Сезон 2) / The Witcher (Season 2) (2021) WEB-DL"}, {"17302", "Слуга народу (Сезон 3) (2019) WEB-DL"}},
}

const (
	tolokaMaintenanceCat = "174"
	tolokaWallCat        = "227"
	tolokaEmptyBodyCat   = "226"
	tolokaBrokenCat      = "230"
	tolokaNotFoundCat    = "131"
	tolokaRateLimitedCat = "173"
)

// Задачи прошлого запуска: страница за пейджером 16, корень раздела с
// пустым телом и страница раздела, который всегда отвечает 500.
const tolokaPlantedTasks = `{"16":[{"updateTime":"0001-01-01T00:00:00","page":7}],"226":[{"updateTime":"0001-01-01T00:00:00","page":0}],"230":[{"updateTime":"0001-01-01T00:00:00","page":1}]}`

const (
	tolokaFlareCookie = "cf_clearance=stubcf"
	tolokaFlareUA     = "Mozilla/5.0 GoldenBrowser"
	tolokaUserData    = "a%3A2%3A%7Bs%3A11%3A%22autologinid%22%3Bs%3A0%3A%22%22%3Bs%3A6%3A%22userid%22%3Bi%3A444179%3B%7D"
	tolokaGuestData   = "a%3A2%3A%7Bs%3A11%3A%22autologinid%22%3Bs%3A0%3A%22%22%3Bs%3A6%3A%22userid%22%3Bi%3A-1%3B%7D"
	tolokaLastVisit   = "toloka___lastvisit=; expires=Thu, 01-Jan-1970 00:00:01 GMT; path=/"
)

var tolokaCooldown = regexp.MustCompile(`login on cooldown for [0-9hms.]+`)

type tolokaSite struct {
	mu         sync.Mutex
	logins     int
	pages      int
	downloads  int
	loginPages int
	issued     int
	owner      map[string]string // sid → сессия
	current    map[string]string // сессия → последний sid
	loginMode  string
	refuseAll  bool
	retitle    bool
	hits       map[string]int
	lastLogin  map[string]string
	log        []string
}

func tolokaRow(id, title, size, date string) string {
	return `<tr><td class="row1"><a href="t` + id + `" class="topictitle">` + title + `</a></td>` +
		`<td class="row2"><a href="download.php?id=` + id + `" class="genmed" rel="nofollow">` + size + `</a></td>` +
		`<td class="row2"><span class="seedmed" title="Сідів"><b>7</b></span></td>` +
		`<td class="row2"><span class="leechmed" title="Лічерів"><b>1</b></span></td>` +
		`<td class="row3"><span class="postdetails">` + date + `</span></td></tr>`
}

func tolokaPagerHTML(cat string) string {
	n, ok := tolokaPager[cat]
	if !ok {
		return ""
	}
	return fmt.Sprintf(`<span class="nav">Сторінка <b>1</b> з <b>%d</b>&nbsp;&nbsp;<a href="f%s-45?sort=8">2</a>, <a href="f%s-%d?sort=8">%d</a>&nbsp;&nbsp;<a href="f%s-45?sort=8">наступна</a></span>`,
		n, cat, cat, (n-1)*45, n, cat)
}

// tolokaDecoy — строка раздачи без </tr>: она попадает в кусок до первого
// </tr>, который Go не разбирает.
var tolokaDecoy = strings.TrimSuffix(tolokaRow("99901", "Оголошення / Notice (2026)", "1&nbsp;GB", "2026-12-18 10:00"), "</tr>")

func tolokaListing(cat, rows string) string {
	return "<!DOCTYPE HTML PUBLIC \"-//W3C//DTD HTML 4.01 Transitional//EN\">\n<html lang=\"uk\" dir=\"ltr\">\n<head><title>Толока</title></head>\n<body>\n" +
		`<table class="forumline">` + tolokaDecoy + `<tr><th>Тема</th><th>Розмір</th><th>S</th><th>L</th><th>Додано</th></tr>` + "\n" +
		rows + "</table>\n" + tolokaPagerHTML(cat) + "\n</body></html>"
}

// tolokaTorrent — .torrent раздачи: хэш info зависит от номера, трекер — с
// ключом, как у toloka.
func tolokaTorrent(id string) []byte {
	ann := "http://bt.toloka.to/ann?uk=PASSKEY01"
	name := "toloka-" + id
	return []byte(fmt.Sprintf("d8:announce%d:%s4:infod6:lengthi%se4:name%d:%see", len(ann), ann, id, len(name), name))
}

var tolokaForumPath = regexp.MustCompile(`^/f([0-9]+)(?:-([0-9]+))?$`)

func (s *tolokaSite) sid(r *http.Request) string {
	c, err := r.Cookie("toloka_sid")
	if err != nil {
		return ""
	}
	return c.Value
}

// rotate выдаёт сессии новый sid. Вызывать под s.mu.
func (s *tolokaSite) rotate(w http.ResponseWriter, sess string) string {
	s.issued++
	sid := fmt.Sprintf("s%d", s.issued)
	s.owner[sid] = sess
	s.current[sess] = sid
	w.Header().Add("Set-Cookie", "toloka_sid="+sid+"; path=/; secure; HttpOnly")
	w.Header().Add("Set-Cookie", tolokaLastVisit)
	return sid
}

func (s *tolokaSite) guest(w http.ResponseWriter, data bool) string {
	s.issued++
	sid := fmt.Sprintf("g%d", s.issued)
	w.Header().Add("Set-Cookie", "toloka_sid="+sid+"; path=/; secure; HttpOnly")
	if data {
		w.Header().Add("Set-Cookie", "toloka_data="+tolokaGuestData+"; expires=Sat, 19-Dec-2027 10:00:00 GMT; path=/")
	}
	return sid
}

func (s *tolokaSite) server(fixtures string) *httptest.Server {
	loginForm := readFixture(fixtures, "login_form.html")
	synthetic := readFixture(fixtures, "synthetic_rows.html")
	html := func(w http.ResponseWriter, status int, body string) {
		w.Header().Set("Content-Type", "text/html; charset=UTF-8")
		w.WriteHeader(status)
		io.WriteString(w, body)
	}
	note := func(r *http.Request, sid string, status int, issued string) {
		s.log = append(s.log, fmt.Sprintf("%s %s sid=%s -> %d %s", r.Method, r.URL.RequestURI(), sid, status, issued))
	}
	mux := http.NewServeMux()
	mux.HandleFunc("/login.php", func(w http.ResponseWriter, r *http.Request) {
		s.mu.Lock()
		defer s.mu.Unlock()
		if r.Method != http.MethodPost {
			s.loginPages++
			g := s.guest(w, false)
			note(r, s.sid(r), http.StatusOK, g)
			html(w, http.StatusOK, loginForm)
			return
		}
		s.logins++
		raw, _ := io.ReadAll(r.Body)
		s.lastLogin = map[string]string{
			"body":        string(raw),
			"cookie":      r.Header.Get("Cookie"),
			"userAgent":   r.Header.Get("User-Agent"),
			"referer":     r.Header.Get("Referer"),
			"origin":      r.Header.Get("Origin"),
			"contentType": r.Header.Get("Content-Type"),
		}
		form, _ := url.ParseQuery(string(raw))
		good := form.Get("username") == "stub-user" && form.Get("password") == "stub pass&=" &&
			form.Get("autologin") == "on" && form.Get("ssl") == "on" &&
			form.Get("redirect") == "index.php?" && form.Get("login") == "Вхід"
		switch {
		case s.loginMode == "nosid":
			w.Header().Add("Set-Cookie", tolokaLastVisit)
			note(r, "", http.StatusOK, "")
			html(w, http.StatusOK, loginForm)
		case s.loginMode == "guest" || !good:
			g := s.guest(w, true)
			note(r, "", http.StatusOK, g)
			html(w, http.StatusOK, loginForm)
		default:
			sess := fmt.Sprintf("u%d", s.logins)
			s.issued++
			sid := fmt.Sprintf("s%d", s.issued)
			s.owner[sid] = sess
			s.current[sess] = sid
			w.Header().Add("Set-Cookie", "toloka_sid=x0; path=/")
			w.Header().Add("Set-Cookie", "toloka_sid="+sid+"; path=/; secure; HttpOnly")
			w.Header().Add("Set-Cookie", "toloka_data="+tolokaUserData+"; expires=Sat, 19-Dec-2027 10:00:00 GMT; path=/; secure; HttpOnly")
			w.Header().Add("Set-Cookie", tolokaLastVisit)
			w.Header().Set("Location", "index.php")
			note(r, "", http.StatusFound, sid)
			w.WriteHeader(http.StatusFound)
		}
	})
	mux.HandleFunc("/download.php", func(w http.ResponseWriter, r *http.Request) {
		s.mu.Lock()
		defer s.mu.Unlock()
		s.downloads++
		id := r.URL.Query().Get("id")
		sid := s.sid(r)
		sess := s.owner[sid]
		if sess == "" {
			w.Header().Set("Location", "/login.php?redirect=download.php")
			note(r, sid, http.StatusFound, "")
			w.WriteHeader(http.StatusFound)
			return
		}
		key := r.URL.RequestURI()
		s.hits[key]++
		if strings.HasSuffix(id, "92") && s.hits[key] == 1 {
			note(r, sid, http.StatusTooManyRequests, "")
			html(w, http.StatusTooManyRequests, "Too Many Requests")
			return
		}
		issued := s.rotate(w, sess)
		switch {
		case strings.HasSuffix(id, "90"):
			note(r, sid, http.StatusNotFound, issued)
			html(w, http.StatusNotFound, "<html>not found</html>")
		case strings.HasSuffix(id, "91"):
			note(r, sid, http.StatusOK, issued)
			html(w, http.StatusOK, "<html>not a torrent</html>")
		default:
			note(r, sid, http.StatusOK, issued)
			w.Header().Set("Content-Type", "application/x-bittorrent")
			w.Write(tolokaTorrent(id))
		}
	})
	mux.HandleFunc("/", func(w http.ResponseWriter, r *http.Request) {
		s.mu.Lock()
		defer s.mu.Unlock()
		m := tolokaForumPath.FindStringSubmatch(r.URL.Path)
		if m == nil {
			http.NotFound(w, r)
			return
		}
		s.pages++
		cat, start := m[1], m[2]
		sid := s.sid(r)
		switch {
		case cat == tolokaBrokenCat:
			note(r, sid, http.StatusInternalServerError, "")
			html(w, http.StatusInternalServerError, "boom")
			return
		case cat == tolokaNotFoundCat && start == "":
			note(r, sid, http.StatusNotFound, "")
			html(w, http.StatusNotFound, tolokaListing(cat, ""))
			return
		case cat == tolokaEmptyBodyCat && start == "":
			note(r, sid, http.StatusOK, "")
			w.WriteHeader(http.StatusOK)
			return
		}
		key := r.URL.RequestURI()
		s.hits[key]++
		if cat == tolokaRateLimitedCat && start == "" && s.hits[key] <= 2 {
			note(r, sid, http.StatusTooManyRequests, "")
			html(w, http.StatusTooManyRequests, "Too Many Requests")
			return
		}
		sess := s.owner[sid]
		if sess == "" || s.current[sess] != sid {
			w.Header().Set("Location", "/login.php?redirect=f"+cat)
			note(r, sid, http.StatusFound, "")
			w.WriteHeader(http.StatusFound)
			return
		}
		issued := s.rotate(w, sess)
		note(r, sid, http.StatusOK, issued)
		switch {
		case s.refuseAll || cat == tolokaWallCat:
			html(w, http.StatusOK, loginForm)
			return
		case cat == tolokaMaintenanceCat:
			html(w, http.StatusOK, "<html><head><title>Toloka</title></head><body>Технічні роботи</body></html>")
			return
		}
		rows := ""
		if start == "" {
			if at, ok := tolokaSynthetic[cat]; ok {
				retitle := ""
				if s.retitle {
					retitle = " Оновлено"
				}
				rows = strings.ReplaceAll(strings.ReplaceAll(synthetic, "@", at), "%RETITLE%", retitle)
			}
			for _, r := range tolokaSmall[cat] {
				rows += tolokaRow(r[0], r[1], "2.5&nbsp;GB", "2026-12-17 10:30") + "\n"
			}
		}
		html(w, http.StatusOK, tolokaListing(cat, rows))
	})
	return httptest.NewServer(mux)
}

func tolokaConfig(host, user, password string) app.Config {
	cfg := app.DefaultConfig()
	cfg.Toloka.Host = host
	cfg.Toloka.FetchMode = ""
	cfg.Toloka.Cookie = ""
	cfg.Toloka.Login.U = user
	cfg.Toloka.Login.P = password
	// 1 мс, а не 0: при 0 parse ждёт по 2 с между разделами.
	cfg.Toloka.ParseDelay = 1
	return cfg
}

func tolokaTasksAfter(work string) map[string]any {
	raw, err := os.ReadFile(filepath.Join(work, "temp", "toloka_taskParse.json"))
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

func tolokaGolden(fixtures string) map[string]any {
	ctx := context.Background()
	site := &tolokaSite{owner: map[string]string{}, current: map[string]string{}, loginMode: "ok", hits: map[string]int{}}
	srv := site.server(fixtures)
	defer srv.Close()
	domain := core.DomainFromHost(srv.URL)
	take := func() map[string]any {
		site.mu.Lock()
		defer site.mu.Unlock()
		m := map[string]any{"logins": site.logins, "pages": site.pages, "downloads": site.downloads, "loginPages": site.loginPages}
		site.logins, site.pages, site.downloads, site.loginPages = 0, 0, 0, 0
		site.log = nil
		return m
	}
	takeLog := func() []string {
		site.mu.Lock()
		defer site.mu.Unlock()
		out := site.log
		site.log = nil
		return out
	}
	mask := func(s string) string { return tolokaCooldown.ReplaceAllString(s, "login on cooldown for <d>") }
	result := func(r toloka.ParseResult, err error) map[string]any {
		m := map[string]any{"status": r.Status, "fetched": r.Fetched, "added": r.Added,
			"updated": r.Updated, "skipped": r.Skipped, "failed": r.Failed, "by_category": r.PerCategory}
		if err != nil {
			m["error"] = mask(err.Error())
		}
		return m
	}
	text := func(s string, err error) map[string]any {
		if err != nil {
			return map[string]any{"error": mask(err.Error())}
		}
		lines := strings.Split(s, "\n")
		sort.Strings(lines)
		return map[string]any{"text": strings.Join(lines, "\n")}
	}

	// Основной прогон: вход (сессии нет), все операции.
	work := workDir()
	defer os.RemoveAll(work)
	seedFlare(work, domain, tolokaFlareCookie, tolokaFlareUA)
	check(os.MkdirAll(filepath.Join(work, "temp"), 0o755))
	check(os.WriteFile(filepath.Join(work, "temp", "toloka_taskParse.json"), []byte(tolokaPlantedTasks), 0o644))
	cfg := tolokaConfig(srv.URL, "stub-user", "stub pass&=")
	db := filedb.New(cfg, work)
	p := toloka.New(cfg, db, work)
	start := time.Now()
	ops := map[string]any{}
	first := result(p.Parse(ctx, 0))
	firstLog := takeLog()
	ops["first"] = map[string]any{"result": first, "requests": take()}
	site.mu.Lock()
	login := map[string]string{}
	for k, v := range site.lastLogin {
		login[k] = strings.ReplaceAll(v, srv.URL, "http://HOST")
	}
	site.retitle = true
	site.mu.Unlock()
	ops["second"] = map[string]any{"result": result(p.Parse(ctx, 0)), "requests": take()}
	pageOne := result(p.Parse(ctx, 1))
	pageOneLog := takeLog()
	ops["pageOne"] = map[string]any{"result": pageOne, "requests": take()}
	tasks, err := p.UpdateTasksParse(ctx)
	check(err)
	ops["updatetasksparse"] = map[string]any{"body": encoderLine(map[string]any{"status": "ok", "tasks": tasks}), "requests": take()}
	// Разделы ParseLatest и ParseAllTask обходят как карту, порядок строк случаен.
	ops["parselatest"] = map[string]any{"result": text(p.ParseLatest(ctx, 2)), "requests": take()}
	ops["parsealltask"] = map[string]any{"result": text(p.ParseAllTask(ctx, false)), "requests": take()}
	ops["parsealltaskForce"] = map[string]any{"result": text(p.ParseAllTask(ctx, true)), "requests": take()}
	savedAuth, _ := core.DefaultSessionStore().LoadAuth(domain)
	check(db.SaveChangesToFileNow())
	buckets := dumpBuckets(db, srv.URL, start)
	tasksAfter := tolokaTasksAfter(work)

	// Следующие прогоны — по той же базе (см. pathCache в torrentby.go).
	run := func(user, password, savedCookie string, prepare func()) (*toloka.Parser, func()) {
		w := workDir()
		seedFlare(w, domain, tolokaFlareCookie, tolokaFlareUA)
		if savedCookie != "" {
			check(core.DefaultSessionStore().SaveAuth(domain, savedCookie))
		}
		site.mu.Lock()
		prepare()
		site.mu.Unlock()
		return toloka.New(tolokaConfig(srv.URL, user, password), db, w), func() { os.RemoveAll(w) }
	}
	authNames := func() string {
		saved, _ := core.DefaultSessionStore().LoadAuth(domain)
		return core.CookieNames(saved)
	}

	// Сохранённая кука мертва. parse: одиночный отказ — ошибка страницы.
	// parsealltask: задач нет, updatetasksparse с той же кукой, три отказа
	// подряд — сессия сброшена. parselatest: вход (пауза не взведена — входа
	// ещё не было) и обход.
	dp, done := run("stub-user", "stub pass&=", "toloka_sid=dead; toloka_ssl=1; toloka_data=x;", func() {})
	dead := map[string]any{"parse": result(dp.Parse(ctx, 0))}
	dead["parsealltask"] = text(dp.ParseAllTask(ctx, false))
	dead["afterDeath"] = authNames()
	dead["parselatest"] = text(dp.ParseLatest(ctx, 1))
	dead["requests"] = take()
	dead["savedAuth"] = authNames()
	done()

	// Сайт отказывает на всех разделах при живом входе: три отказа подряд,
	// сброс сессии, дальше — пауза входа, а не новый вход.
	sp, done := run("stub-user", "stub pass&=", "", func() { site.refuseAll = true })
	storm := map[string]any{"parsealltask": text(sp.ParseAllTask(ctx, false))}
	storm["parse"] = result(sp.Parse(ctx, 0))
	storm["parselatest"] = text(sp.ParseLatest(ctx, 1))
	storm["requests"] = take()
	site.mu.Lock()
	site.refuseAll = false
	site.mu.Unlock()
	done()

	// Неверный пароль: гостевая сессия, затем пауза.
	gp, done := run("stub-user", "wrong", "", func() {})
	guest := map[string]any{"first": result(gp.Parse(ctx, 0)), "second": result(gp.Parse(ctx, 0))}
	_, err = gp.UpdateTasksParse(ctx)
	guest["updatetasksparse"] = mask(errString(err))
	guest["requests"] = take()
	done()

	// Вход без toloka_sid.
	np, done := run("stub-user", "stub pass&=", "", func() { site.loginMode = "nosid" })
	nosid := map[string]any{"parse": result(np.Parse(ctx, 0)), "requests": take()}
	site.mu.Lock()
	site.loginMode = "ok"
	site.mu.Unlock()
	done()

	// Логин не настроен: и это попытка входа — второй вызов ждёт паузу.
	up, done := run("", "", "", func() {})
	unconfigured := map[string]any{"first": result(up.Parse(ctx, 0)), "second": result(up.Parse(ctx, 0)), "requests": take()}
	done()

	return map[string]any{
		"ops":          ops,
		"firstLog":     firstLog,
		"pageOneLog":   pageOneLog,
		"login":        login,
		"savedAuth":    savedAuth,
		"tasks":        tasksAfter,
		"buckets":      buckets,
		"dead":         dead,
		"storm":        storm,
		"guest":        guest,
		"nosid":        nosid,
		"unconfigured": unconfigured,
	}
}

func errString(err error) string {
	if err == nil {
		return ""
	}
	return err.Error()
}
