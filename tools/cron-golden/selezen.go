package main

// selezen: каталог DLE открыт гостям; участника отличает имя учётной записи
// в шапке. Страница 1 — снимок relizy_guest.html (адреса карточек
// переведены на поддельный сайт, последняя страница пейджера — pager),
// 2 — синтетика (блок p2), 3 — каталог без карточек, страница maint — ответ
// 200 без dle_root, остальные — 404. magnet — на странице раздачи и только
// участнику; страница выбирается по двум последним цифрам номера: 01 —
// 404, 02 — без magnet, 03 — двойное экранирование, 04 — 503. Участник —
// кука с PHPSESSID последней выданной сессии (или "cfg" при флаге
// cfgCookie). Флаги: anonPage2 — страница 2 гостевая для всех, rootMaint —
// корень каталога не каталог, moved — у карточки 12962 другой адрес с тем же
// номером, bump — сиды первой карточки. Вход (POST /): "ok" — 302 с
// PHPSESSID, "late" — сначала пустой PHPSESSID, потом настоящий, иначе — 200
// без PHPSESSID. Тот же сайт — в crates/cron/tests/selezen.rs.

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"regexp"
	"strconv"
	"strings"
	"sync"
	"time"

	"jacred/app"
	"jacred/core"
	"jacred/cron/selezen"
	"jacred/filedb"
)

const selezenUser = "golden_duck"

var selezenHeaderNames = []string{"Accept", "Accept-Language", "Content-Type", "Cookie", "Origin", "Referer", "User-Agent"}

var (
	selezenPageRe   = regexp.MustCompile(`^/relizy-ot-selezen/page/([0-9]+)/$`)
	selezenDetailRe = regexp.MustCompile(`^/relizy-ot-selezen/([0-9]+)-`)
	selezenCooldown = regexp.MustCompile(`retry in [0-9ms]+`)
)

// selezenDetail — страница раздачи участнику.
func selezenDetail(id int) (int, string) {
	switch id % 100 {
	case 1:
		return http.StatusNotFound, "<html><body>404</body></html>"
	case 2:
		return http.StatusOK, `<html><body id="dle_root">Раздача без magnet</body></html>`
	case 4:
		return http.StatusServiceUnavailable, "<html><body>503</body></html>"
	}
	amp := "&amp;"
	if id%100 == 3 {
		amp = "&amp;amp;"
	}
	return http.StatusOK, fmt.Sprintf(`<html><body id="dle_root"><a href="magnet:?xt=urn:btih:%040x%sdn=selezen-%d%str=http%%3A%%2F%%2Ftracker.example%%2Fannounce">Скачать</a></body></html>`, id, amp, id, amp)
}

type selezenSite struct {
	mu                                           sync.Mutex
	url                                          string
	login                                        string
	session                                      string
	issued                                       int
	pager                                        int
	maint                                        string
	cfgCookie, anonPage2, rootMaint, moved, bump bool
	listing, detail, logins, other               int
	log                                          []string
	headers                                      map[string]map[string]string
	forms                                        []map[string]string
}

func (s *selezenSite) note(kind string, r *http.Request) {
	if s.headers == nil {
		s.headers = map[string]map[string]string{}
	}
	if _, ok := s.headers[kind]; ok {
		return
	}
	h := map[string]string{}
	for _, n := range selezenHeaderNames {
		h[n] = r.Header.Get(n)
	}
	s.headers[kind] = h
}

func (s *selezenSite) take() map[string]any {
	s.mu.Lock()
	defer s.mu.Unlock()
	out := map[string]any{"listing": s.listing, "detail": s.detail, "login": s.logins, "other": s.other}
	s.listing, s.detail, s.logins, s.other = 0, 0, 0, 0
	return out
}

func (s *selezenSite) member(r *http.Request) bool {
	c := r.Header.Get("Cookie")
	if s.session != "" && strings.Contains(c, "PHPSESSID="+s.session) {
		return true
	}
	return s.cfgCookie && strings.Contains(c, "PHPSESSID=cfg")
}

func (s *selezenSite) handler(fixtures string) http.Handler {
	blocks := pageBlocks(readFixture(fixtures, "synthetic_cards.html"))
	snapshot := readFixture(fixtures, "relizy_guest.html")
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		s.mu.Lock()
		defer s.mu.Unlock()
		member := s.member(r)
		s.log = append(s.log, fmt.Sprintf("%s %s member=%v", r.Method, r.URL.RequestURI(), member))
		path := r.URL.Path
		page := ""
		if path == "/relizy-ot-selezen/" {
			page = "1"
		} else if m := selezenPageRe.FindStringSubmatch(path); m != nil {
			page = m[1]
		}
		switch {
		case r.Method == http.MethodPost && path == "/":
			s.logins++
			s.note("login", r)
			_ = r.ParseForm()
			form := map[string]string{}
			for k := range r.PostForm {
				form[k] = r.PostForm.Get(k)
			}
			s.forms = append(s.forms, form)
			s.issued++
			n := strconv.Itoa(s.issued)
			switch s.login {
			case "ok":
				s.session = "s" + n
				w.Header().Add("Set-Cookie", "dle_user_id=7; path=/")
				w.Header().Add("Set-Cookie", "PHPSESSID=s"+n+"; path=/; HttpOnly")
				w.Header().Set("Location", "/")
				w.WriteHeader(http.StatusFound)
			case "late":
				s.session = "s" + n
				w.Header().Add("Set-Cookie", "PHPSESSID= ; path=/")
				w.Header().Add("Set-Cookie", "PHPSESSID=s"+n)
				_, _ = io.WriteString(w, "<html><body>ok</body></html>")
			default:
				w.Header().Add("Set-Cookie", "dle_newpm=0; path=/")
				_, _ = io.WriteString(w, "<html><body>Ошибка авторизации</body></html>")
			}
		case page != "":
			s.listing++
			s.note("listing", r)
			if page == s.maint || (page == "1" && s.rootMaint) {
				_, _ = io.WriteString(w, "<html><body>Технические работы</body></html>")
				return
			}
			var body string
			switch page {
			case "1":
				body = strings.ReplaceAll(snapshot, "/relizy-ot-selezen/page/1004/", "/relizy-ot-selezen/page/"+strconv.Itoa(s.pager)+"/")
				if s.moved {
					body = strings.ReplaceAll(body, "12962-falshivomonetchik-laffaire-bojarski-2025-web-dlrip-avc-ot-domino-selezen-d.html", "12962-falshivomonetchik-2025.html")
				}
				if s.bump {
					body = strings.Replace(body, `<i class="bx bx-chevrons-up"></i> 8 `, `<i class="bx bx-chevrons-up"></i> 9 `, 1)
				}
				body = strings.ReplaceAll(body, "https://selezen.top", s.url)
			case "2":
				body = strings.ReplaceAll(blocks["p2"], "%HOST%", s.url)
				if s.anonPage2 {
					member = false
				}
			case "3":
				body = blocks["p3"]
			default:
				w.WriteHeader(http.StatusNotFound)
				_, _ = io.WriteString(w, "<html><body>404</body></html>")
				return
			}
			if member {
				body = strings.Replace(body, "<body", `<div class="user"><a href="/user/`+selezenUser+`/">`+selezenUser+`</a></div><body`, 1)
			}
			_, _ = io.WriteString(w, body)
		case selezenDetailRe.MatchString(path):
			s.detail++
			s.note("detail", r)
			id, _ := strconv.Atoi(selezenDetailRe.FindStringSubmatch(path)[1])
			if !member {
				_, _ = io.WriteString(w, `<html><body id="dle_root">Скачивание — после входа</body></html>`)
				return
			}
			code, body := selezenDetail(id)
			w.WriteHeader(code)
			_, _ = io.WriteString(w, body)
		default:
			s.other++
			_, _ = io.WriteString(w, "<html><body>index</body></html>")
		}
	})
}

func selezenConfig(host string) app.Config {
	cfg := app.DefaultConfig()
	cfg.Selezen.Host = host
	cfg.Selezen.ParseDelay = 0
	cfg.Selezen.Cookie = ""
	cfg.Selezen.Login.U = selezenUser
	cfg.Selezen.Login.P = "pa ss&wörd"
	return cfg
}

func selezenError(err error, status string) map[string]any {
	if errors.Is(err, core.ErrNotAuthorized) {
		status = core.StatusWorkLogin
	} else if strings.TrimSpace(status) == "" || status == "ok" {
		status = "error"
	}
	msg := selezenCooldown.ReplaceAllString(err.Error(), "retry in <d>")
	return map[string]any{"code": 500, "body": map[string]any{"error": msg, "status": status}}
}

// Ответы маршрутов /cron/selezen/*, как их пишет сервер.
func selezenParseReply(res selezen.ParseResult, err error) map[string]any {
	if err != nil {
		return selezenError(err, res.Status)
	}
	return map[string]any{"code": 200, "body": map[string]any{
		"status": res.Status, "parsed": res.Parsed, "added": res.Added, "updated": res.Updated,
		"skipped": res.Skipped, "failed": res.Failed,
		"text": fmt.Sprintf("parsed=%d +%d ~%d =%d failed=%d", res.Parsed, res.Added, res.Updated, res.Skipped, res.Failed),
	}}
}

func selezenTextReply(text string, err error) map[string]any {
	if err != nil {
		return selezenError(err, "")
	}
	return map[string]any{"code": 200, "body": map[string]any{"status": text}}
}

func selezenTasksReply(tasks []selezen.Task, err error) map[string]any {
	if err != nil {
		return selezenError(err, "")
	}
	return map[string]any{"code": 200, "raw": encoderLine(map[string]any{"status": "ok", "tasks": tasks})}
}

// selezenTasksFile — файл задач: отметки сегодняшнего дня и номера циклов
// от прогона к прогону разные.
func selezenTasksFile(dir string) []map[string]any {
	b, err := os.ReadFile(filepath.Join(dir, "temp", "selezen_taskParse.json"))
	check(err)
	var tasks []map[string]any
	check(json.Unmarshal(b, &tasks))
	today := time.Date(time.Now().Year(), time.Now().Month(), time.Now().Day(), 0, 0, 0, 0, time.Local).Format(time.RFC3339)
	for _, t := range tasks {
		if t["updateTime"] == today {
			t["updateTime"] = "<today>"
		}
		if c, ok := t["parseAllCycleId"].(string); ok && c != "" {
			t["parseAllCycleId"] = "<cycle>"
		}
	}
	return tasks
}

func selezenGolden(fixtures string) map[string]any {
	// Отметки задач — полночь в time.Local.
	saved := time.Local
	time.Local = time.FixedZone("golden", 3*3600)
	defer func() { time.Local = saved }()

	site := &selezenSite{pager: 7, maint: "4"}
	srv := httptest.NewServer(site.handler(fixtures))
	defer srv.Close()
	site.url = srv.URL
	work := workDir()
	defer os.RemoveAll(work)

	db := filedb.New(selezenConfig(srv.URL), work)
	ctx := context.Background()
	start := time.Now().Truncate(time.Second)
	domain := core.DomainFromHost(srv.URL)

	replies := map[string]any{}
	requests := map[string]any{}
	record := func(name string, reply map[string]any) {
		if body, ok := reply["body"].(map[string]any); ok {
			if e, ok := body["error"].(string); ok {
				body["error"] = strings.ReplaceAll(e, srv.URL, "http://HOST")
			}
		}
		replies[name] = reply
		requests[name] = site.take()
	}
	flag := func(f func()) {
		site.mu.Lock()
		f()
		site.mu.Unlock()
	}
	savedCookie := func() string {
		c, _ := core.DefaultSessionStore().LoadAuth(domain)
		return c
	}
	dir := func(name string) string {
		d := filepath.Join(work, name)
		check(os.MkdirAll(d, 0o755))
		return d
	}
	sessions := map[string]string{}

	// Вход не настроен, трекер отключён, хоста нет, вход отвергнут.
	missing := selezenConfig(srv.URL)
	missing.Selezen.Login.U, missing.Selezen.Login.P = "", ""
	record("missing", selezenParseReply(selezen.New(missing, db, dir("a")).Parse(ctx, 0, 0)))
	nopass := selezenConfig(srv.URL)
	nopass.Selezen.Login.P = ""
	record("nopass", selezenParseReply(selezen.New(nopass, db, dir("a")).Parse(ctx, 0, 0)))
	record("tasks_nocred", selezenTasksReply(selezen.New(missing, db, dir("a")).UpdateTasksParse(ctx)))
	disabled := selezenConfig(srv.URL)
	disabled.DisableTrackers = []string{" Selezen "}
	record("disabled", selezenParseReply(selezen.New(disabled, db, dir("a")).Parse(ctx, 0, 0)))
	record("nohost", selezenParseReply(selezen.New(selezenConfig("  "), db, dir("a")).Parse(ctx, 0, 0)))
	flag(func() { site.login = "reject" })
	rejected := selezen.New(selezenConfig(srv.URL), db, dir("a"))
	record("login_reject", selezenParseReply(rejected.Parse(ctx, 0, 0)))
	record("cooldown", selezenParseReply(rejected.Parse(ctx, 0, 0)))
	sessions["reject"] = savedCookie()

	// Вход удался; страницы по диапазону.
	workDir()
	flag(func() {
		site.login = "ok"
		site.headers = nil
	})
	main := dir("main")
	p := selezen.New(selezenConfig(srv.URL), db, main)
	record("first", selezenParseReply(p.Parse(ctx, 0, 0)))
	site.mu.Lock()
	firstLog := append([]string(nil), site.log...)
	headers := site.headers
	site.headers = nil
	site.mu.Unlock()
	record("second", selezenParseReply(p.Parse(ctx, 1, 3)))
	record("reversed", selezenParseReply(p.Parse(ctx, 3, 2)))
	record("page4", selezenParseReply(p.Parse(ctx, 4, 0)))
	record("page9", selezenParseReply(p.Parse(ctx, 9, 0)))
	flag(func() {
		site.moved = true
		site.bump = true
	})
	record("moved", selezenParseReply(p.Parse(ctx, 0, 0)))
	sessions["first"] = savedCookie()

	// Сохранённая сессия читается при запуске; сайт её забыл; гостевая
	// страница посреди обхода.
	s := selezen.New(selezenConfig(srv.URL), db, main)
	record("saved", selezenParseReply(s.Parse(ctx, 0, 0)))
	flag(func() { site.session = "" })
	record("expired", selezenParseReply(s.Parse(ctx, 0, 0)))
	flag(func() { site.anonPage2 = true })
	record("anon_mid", selezenParseReply(s.Parse(ctx, 1, 2)))
	flag(func() { site.anonPage2 = false })

	// Задачи: пейджер до 7, затем до 5 (обрезка), затем корень — не каталог.
	record("tasks7", selezenTasksReply(s.UpdateTasksParse(ctx)))
	flag(func() { site.pager = 5 })
	record("tasks5", selezenTasksReply(s.UpdateTasksParse(ctx)))
	flag(func() { site.rootMaint = true })
	record("tasks_root_maint", selezenTasksReply(s.UpdateTasksParse(ctx)))
	flag(func() { site.rootMaint = false })
	record("latest2", selezenTextReply(s.ParseLatest(ctx, 2)))
	for i := 1; i <= 4; i++ {
		record("all"+strconv.Itoa(i), selezenTextReply(s.ParseAllTask(ctx, false)))
	}
	record("forced", selezenTextReply(s.ParseAllTask(ctx, true)))
	record("latest0", selezenTextReply(s.ParseLatest(ctx, 0)))
	flag(func() { site.anonPage2 = true })
	record("all_auth", selezenTextReply(s.ParseAllTask(ctx, true)))
	record("latest_auth", selezenTextReply(s.ParseLatest(ctx, 2)))
	flag(func() { site.anonPage2 = false })
	tasks := selezenTasksFile(main)

	// Задач нет: parsealltask и parselatest сначала строят их.
	workDir()
	freshAll := dir("fresh_all")
	record("fresh_all", selezenTextReply(selezen.New(selezenConfig(srv.URL), db, freshAll).ParseAllTask(ctx, false)))
	workDir()
	freshLatest := dir("fresh_latest")
	record("fresh_latest", selezenTextReply(selezen.New(selezenConfig(srv.URL), db, freshLatest).ParseLatest(ctx, 0)))

	// Кука из конфига: входа нет, сбросить её нельзя.
	workDir()
	flag(func() {
		site.cfgCookie = true
		site.headers = nil
	})
	withCookie := selezenConfig(srv.URL)
	withCookie.Selezen.Cookie = " PHPSESSID=cfg "
	c := selezen.New(withCookie, db, dir("cfg"))
	record("config_cookie", selezenParseReply(c.Parse(ctx, 0, 0)))
	site.mu.Lock()
	cookieHeaders := site.headers
	site.headers = nil
	site.mu.Unlock()
	flag(func() { site.anonPage2 = true })
	record("config_anon_mid", selezenParseReply(c.Parse(ctx, 1, 2)))
	flag(func() {
		site.anonPage2 = false
		site.cfgCookie = false
	})
	record("config_dead", selezenParseReply(c.Parse(ctx, 0, 0)))
	// Кука без логина: гостя не видно, и страницы раздач — без magnet.
	cookieOnly := withCookie
	cookieOnly.Selezen.Login.U, cookieOnly.Selezen.Login.P = "", ""
	record("config_nouser", selezenParseReply(selezen.New(cookieOnly, db, dir("cfg")).Parse(ctx, 0, 0)))
	noHost := selezenConfig("")
	noHost.Selezen.Cookie = "PHPSESSID=cfg"
	record("config_tasks_nohost", selezenTasksReply(selezen.New(noHost, db, dir("cfg")).UpdateTasksParse(ctx)))

	// Пустой PHPSESSID перед настоящим.
	workDir()
	flag(func() { site.login = "late" })
	record("late", selezenParseReply(selezen.New(selezenConfig(srv.URL), db, dir("late")).Parse(ctx, 0, 0)))
	sessions["late"] = savedCookie()

	// Задачи с диска не по порядку: parselatest берёт меньшие номера, а
	// пустую страницу тоже отмечает сегодняшним днём.
	writeTasks := func(d string, pages ...int) {
		var parts []string
		for _, n := range pages {
			parts = append(parts, fmt.Sprintf(`{"updateTime":"0001-01-01T00:00:00","page":%d}`, n))
		}
		check(os.MkdirAll(filepath.Join(d, "temp"), 0o755))
		check(os.WriteFile(filepath.Join(d, "temp", "selezen_taskParse.json"), []byte("["+strings.Join(parts, ",")+"]"), 0o644))
	}
	workDir()
	unsorted := dir("unsorted")
	writeTasks(unsorted, 3, 2, 1)
	record("latest_unsorted", selezenTextReply(selezen.New(selezenConfig(srv.URL), db, unsorted).ParseLatest(ctx, 1)))
	workDir()
	emptyPage := dir("empty_page")
	writeTasks(emptyPage, 3)
	record("latest_empty", selezenTextReply(selezen.New(selezenConfig(srv.URL), db, emptyPage).ParseLatest(ctx, 0)))

	site.mu.Lock()
	forms := site.forms
	site.mu.Unlock()
	check(db.SaveChangesToFileNow())
	maskHeaders := func(v map[string]map[string]string) map[string]map[string]string {
		for _, h := range v {
			for k, val := range h {
				h[k] = strings.ReplaceAll(val, srv.URL, "http://HOST")
			}
		}
		return v
	}
	return map[string]any{
		"replies":        replies,
		"requests":       requests,
		"firstLog":       firstLog,
		"headers":        maskHeaders(headers),
		"cookieHeaders":  maskHeaders(cookieHeaders),
		"forms":          forms,
		"sessions":       sessions,
		"tasks":          tasks,
		"freshAllTasks":  selezenTasksFile(freshAll),
		"unsortedTasks":  selezenTasksFile(unsorted),
		"emptyPageTasks": selezenTasksFile(emptyPage),
		"buckets":        dumpBuckets(db, srv.URL, start),
	}
}
