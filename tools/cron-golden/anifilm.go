package main

// anifilm: каталог открыт гостям, гостя отличает шапка (%HEADER% в
// синтетике: ссылка на вход или на выход). Сессия — кука PHPSESSID, её
// выдаёт вход (stub-user / "stub pass&=" и токен CSRF со страницы входа)
// значениями s1, s2…; сессия "cfg" живёт всегда (кука из конфига).
// Раздел — list_<раздел>_<страница>.html (в фазах — сначала
// <фаза>_<раздел>_<страница>.html), иначе пустой список. ona/2 отвечает 503
// со списком. Страница раздачи — release_<адрес>.html (в фазе changed —
// сначала changed_release_…): адрес с 404- отвечает 404 с телом, с 500- —
// 500 без тела, без файла — 404 без шапки. .torrent гостю — 403, номер 9001
// — 404 с торрентом, 9002 — пустое тело, 9003 — HTML, 9004 — всегда 403 (с
// торрентом в теле),
// 9005 — без info. Режимы входа: alt (value до name), nocsrf, fail500,
// nocookie (ни одной Set-Cookie), samesid (вход не выдаёт кук, а делает
// участником гостевую сессию). Фазы: maint — разделы отдают страницу не
// AniFilm, forbidden — special/1 отвечает 403. Тот же сайт — `serve_site`
// в crates/cron/tests/anifilm.rs.

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"sort"
	"strconv"
	"strings"
	"time"

	"sync"

	"jacred/app"
	"jacred/core"
	"jacred/cron/anifilm"
	"jacred/filedb"
)

const (
	anifilmGuestHeader  = `<a rel="nofollow" href="/account/login"><i class="material-icons">input</i></a>`
	anifilmMemberHeader = `<a rel="nofollow" href="/account/logout">Выход</a>`
	anifilmMaint        = `<html><body>Технические работы <div class="releases__item"><a class="releases__image" href="/releases/999-maint"></a>` +
		`<a class="releases__title-russian" href="/releases/999-maint">Заглушка</a></div></body></html>`
	anifilmEmpty = "<!DOCTYPE html>\n<html lang=\"ru\"><head><title>Релизы — AniFilm</title></head><body>\n" +
		"<nav class=\"navigation\">%HEADER%</nav>\n<div class=\"releases\"><div class=\"js-pagination-content\"></div></div>\n</body></html>\n"
)

type anifilmSite struct {
	mu       sync.Mutex
	fixtures string
	phase    string
	login    string
	issued   int
	sessions map[string]bool
	requests []map[string]any
	held     chan struct{}
	release  chan struct{}
}

func (s *anifilmSite) member(r *http.Request) bool {
	c, err := r.Cookie("PHPSESSID")
	return err == nil && s.sessions[c.Value]
}

func (s *anifilmSite) take() []map[string]any {
	s.mu.Lock()
	defer s.mu.Unlock()
	out := s.requests
	s.requests = nil
	return out
}

func (s *anifilmSite) set(f func()) {
	s.mu.Lock()
	f()
	s.mu.Unlock()
}

func (s *anifilmSite) loginPage(mode string) string {
	input := `<input type="hidden" name="YII_CSRF_TOKEN" value="tok&amp;1" />`
	switch mode {
	case "alt":
		input = `<input type="hidden" value="tok&amp;1" name="YII_CSRF_TOKEN" />`
	case "nocsrf":
		input = `<input type="hidden" name="token" value="x" />`
	}
	return "<html><head><title>Вход — AniFilm</title></head><body><form id=\"login-form\" action=\"/account/login\" method=\"post\">" +
		input + `<input name="LoginForm[username]"><input type="password" name="LoginForm[password]">` +
		`<input name="LoginForm[pass]" style="display:none"></form></body></html>`
}

func (s *anifilmSite) handler() http.Handler {
	mux := http.NewServeMux()
	mux.HandleFunc("/account/login", func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "text/html; charset=utf-8")
		s.mu.Lock()
		mode := s.login
		s.mu.Unlock()
		if r.Method != http.MethodPost {
			s.set(func() {
				s.requests = append(s.requests, map[string]any{"method": "GET", "uri": r.URL.RequestURI(), "cookie": r.Header.Get("Cookie")})
			})
			if mode != "nocookie" {
				http.SetCookie(w, &http.Cookie{Name: "YII_CSRF_TOKEN", Value: "c1", Path: "/", HttpOnly: true})
				http.SetCookie(w, &http.Cookie{Name: "PHPSESSID", Value: "guest", Path: "/"})
			}
			io.WriteString(w, s.loginPage(mode))
			return
		}
		body, _ := io.ReadAll(r.Body)
		s.set(func() {
			s.requests = append(s.requests, map[string]any{
				"method": "POST", "uri": r.URL.RequestURI(), "body": string(body),
				"cookie": r.Header.Get("Cookie"), "content-type": r.Header.Get("Content-Type"),
				"referer": r.Header.Get("Referer"),
			})
		})
		if mode == "fail500" {
			w.WriteHeader(http.StatusInternalServerError)
			io.WriteString(w, "server error")
			return
		}
		r.Body = io.NopCloser(bytes.NewReader(body))
		check(r.ParseForm())
		_, honeypot := r.PostForm["LoginForm[pass]"]
		csrf, _ := r.Cookie("YII_CSRF_TOKEN")
		if r.PostForm.Get("YII_CSRF_TOKEN") == "tok&1" && r.PostForm.Get("LoginForm[username]") == "stub-user" &&
			r.PostForm.Get("LoginForm[password]") == "stub pass&=" && honeypot && r.PostForm.Get("LoginForm[pass]") == "" &&
			(mode == "nocookie" || csrf != nil) {
			s.mu.Lock()
			s.issued++
			value := "s" + strconv.Itoa(s.issued)
			s.sessions[value] = true
			if mode == "samesid" {
				s.sessions["guest"] = true
			}
			s.mu.Unlock()
			if mode != "nocookie" && mode != "samesid" {
				http.SetCookie(w, &http.Cookie{Name: "PHPSESSID", Value: value, Path: "/"})
				http.SetCookie(w, &http.Cookie{Name: "remember", Value: "r" + value, Path: "/"})
			}
			http.Redirect(w, r, "/", http.StatusFound)
			return
		}
		// Отказ: форма и новая гостевая сессия.
		http.SetCookie(w, &http.Cookie{Name: "PHPSESSID", Value: "guest2", Path: "/"})
		io.WriteString(w, s.loginPage(mode))
	})
	mux.HandleFunc("/releases/", func(w http.ResponseWriter, r *http.Request) {
		s.mu.Lock()
		s.requests = append(s.requests, map[string]any{"method": "GET", "uri": r.URL.RequestURI(), "cookie": r.Header.Get("Cookie")})
		phase, held, release := s.phase, s.held, s.release
		if held != nil {
			s.held, s.release = nil, nil
		}
		member := s.member(r)
		s.mu.Unlock()
		if held != nil {
			close(held)
			<-release
		}
		header := anifilmGuestHeader
		if member {
			header = anifilmMemberHeader
		}
		page := func(b []byte) []byte { return bytes.ReplaceAll(b, []byte("%HEADER%"), []byte(header)) }
		rest := strings.TrimPrefix(r.URL.Path, "/releases/")
		w.Header().Set("Content-Type", "text/html; charset=utf-8")
		switch {
		case strings.HasPrefix(rest, "page/"):
			cat := r.URL.Query().Get("category")
			n := strings.TrimPrefix(rest, "page/")
			if phase == "maint" {
				io.WriteString(w, anifilmMaint)
				return
			}
			if phase == "forbidden" && cat == "special" && n == "1" {
				w.WriteHeader(http.StatusForbidden)
				return
			}
			if cat == "ona" && n == "2" {
				w.WriteHeader(http.StatusServiceUnavailable)
			}
			for _, name := range []string{phase + "_" + cat + "_" + n + ".html", "list_" + cat + "_" + n + ".html"} {
				if b, err := os.ReadFile(filepath.Join(s.fixtures, name)); err == nil {
					w.Write(page(b))
					return
				}
			}
			w.Write(page([]byte(anifilmEmpty)))
		case strings.HasPrefix(rest, "download-torrent/"):
			id := strings.TrimPrefix(rest, "download-torrent/")
			if !member {
				w.WriteHeader(http.StatusForbidden)
				io.WriteString(w, "Forbidden")
				return
			}
			if id == "9004" {
				w.WriteHeader(http.StatusForbidden)
				w.Write(anifilmTorrent(id))
				return
			}
			w.Header().Set("Content-Type", "application/x-bittorrent")
			switch id {
			case "9001":
				w.WriteHeader(http.StatusNotFound)
				w.Write(anifilmTorrent(id))
			case "9002":
			case "9003":
				w.Header().Set("Content-Type", "text/html; charset=utf-8")
				io.WriteString(w, "<html><body>Скачивание недоступно</body></html>")
			case "9005":
				io.WriteString(w, "d8:announce30:http://tracker.example/announcee")
			default:
				w.Write(anifilmTorrent(id))
			}
		default:
			if strings.HasPrefix(rest, "500-") {
				w.WriteHeader(http.StatusInternalServerError)
				return
			}
			for _, name := range []string{phase + "_release_" + rest + ".html", "release_" + rest + ".html"} {
				if b, err := os.ReadFile(filepath.Join(s.fixtures, name)); err == nil {
					if strings.HasPrefix(rest, "404-") {
						w.WriteHeader(http.StatusNotFound)
					}
					w.Write(page(b))
					return
				}
			}
			w.WriteHeader(http.StatusNotFound)
			io.WriteString(w, "not found")
		}
	})
	return mux
}

// anifilmTorrent — .torrent номера id: длина — id·1000 байт.
func anifilmTorrent(id string) []byte {
	ann := "http://tracker.example/announce"
	name := "anifilm-" + id + ".mkv"
	return []byte(fmt.Sprintf("d8:announce%d:%s4:infod6:lengthi%s000e4:name%d:%see", len(ann), ann, id, len(name), name))
}

func anifilmConfig(host, user, password string) app.Config {
	cfg := app.DefaultConfig()
	cfg.Anifilm.Host = host
	cfg.Anifilm.Login.U = user
	cfg.Anifilm.Login.P = password
	cfg.Anifilm.ParseDelay = 0
	cfg.Anifilm.Log = true
	cfg.LogParsers = true
	return cfg
}

func anifilmReply(r anifilm.ParseResult, err error) map[string]any {
	if err != nil {
		return map[string]any{"code": 500, "error": err.Error(), "status": korsarsErrStatus(err, r.Status)}
	}
	return map[string]any{"code": 200, "status": r.Status, "fetched": r.Fetched, "added": r.Added,
		"updated": r.Updated, "skipped": r.Skipped, "failed": r.Failed,
		"text": fmt.Sprintf("fetched=%d +%d ~%d =%d failed=%d", r.Fetched, r.Added, r.Updated, r.Skipped, r.Failed)}
}

// anifilmMaskTime: не раньше start — «<now>»; на 2·k суток раньше прогона
// (createTime страницы k при fullparse) — «<now-Nd>».
func anifilmMaskTime(v string, start, end time.Time) string {
	t, err := time.Parse(time.RFC3339Nano, v)
	if err != nil {
		return v
	}
	if !t.Before(start) {
		return "<now>"
	}
	for d := 2; d <= 140; d += 2 {
		shift := time.Duration(d) * 24 * time.Hour
		if !t.Before(start.Add(-shift)) && !t.After(end.Add(-shift)) {
			return fmt.Sprintf("<now-%dd>", d)
		}
	}
	return v
}

func anifilmDump(db *filedb.DB, srvURL string, start time.Time) (map[string]any, map[string]string) {
	end := time.Now()
	buckets := map[string]any{}
	index := map[string]string{}
	for key, info := range db.MasterEntries() {
		index[key] = anifilmMaskTime(info.UpdateTime.UTC().Format(time.RFC3339Nano), start, end)
		b, err := db.OpenReadNoCache(key)
		check(err)
		raw, err := json.Marshal(b)
		check(err)
		var rows map[string]map[string]any
		check(json.Unmarshal([]byte(strings.ReplaceAll(string(raw), srvURL, "http://HOST")), &rows))
		for _, row := range rows {
			for _, k := range []string{"createTime", "updateTime"} {
				if v, ok := row[k].(string); ok {
					row[k] = anifilmMaskTime(v, start, end)
				}
			}
			sortMapOrdered(row)
		}
		buckets[key] = rows
	}
	return buckets, index
}

func anifilmGolden(fixtures string) map[string]any {
	site := &anifilmSite{fixtures: fixtures, phase: "normal", login: "normal", sessions: map[string]bool{"cfg": true}}
	srv := httptest.NewServer(site.handler())
	defer srv.Close()
	work := workDir()
	defer os.RemoveAll(work)
	ctx := context.Background()
	start := time.Now()

	cfg := anifilmConfig(srv.URL, "stub-user", "stub pass&=")
	db := filedb.New(cfg, work)
	out := map[string]any{}
	requests := map[string]any{}
	// Каждый прогон — своим парсером в своём хранилище кук, если не сказано
	// иначе.
	own := func(name string) string {
		dir := filepath.Join(work, name, "cookie")
		check(os.MkdirAll(dir, 0o755))
		core.SetSessionStoreDir(dir)
		return dir
	}
	run := func(name string, p *anifilm.Parser, full bool) {
		out[name] = anifilmReply(p.Parse(ctx, full))
		requests[name] = site.take()
	}
	session := func(name, dir string) {
		core.FlushSessionStore()
		out[name+"_session"] = korsarsSession(dir)
	}

	run("conf", anifilm.New(anifilmConfig("", "stub-user", "stub pass&="), db, work), false)
	// Логина нет: гостевые страницы разбираются, .torrent — 403.
	dir := own("noauth")
	run("noauth", anifilm.New(anifilmConfig(srv.URL, "", ""), db, work), false)
	session("noauth", dir)
	// Логин из пробелов: входа нет, а гостевая страница — ошибка.
	dir = own("blank")
	run("blank", anifilm.New(anifilmConfig(srv.URL, " ", "x"), db, work), false)
	session("blank", dir)
	// Вход не удался: страницы гостевые, каждая — ошибка. Второй прогон
	// того же парсера — в паузе входа, без запроса формы.
	// У refused кука из конфига — одни пробелы: вход всё равно нужен.
	for _, mode := range []string{"nocsrf", "fail500", "nocookie", "refused"} {
		dir = own(mode)
		site.set(func() { site.login = mode })
		c := anifilmConfig(srv.URL, "stub-user", "stub pass&=")
		if mode == "refused" {
			c.Anifilm.Login.P = "wrong"
			c.Anifilm.Cookie = " \t"
		}
		failed := anifilm.New(c, db, work)
		run(mode, failed, false)
		session(mode, dir)
		if mode == "nocsrf" {
			run("nocsrf_again", failed, false)
		}
	}

	// Вход без кук, но гостевая сессия стала участником: кука — со страницы
	// входа. Сайт потом её забывает.
	dir = own("samesid")
	site.set(func() { site.login = "samesid" })
	run("samesid", anifilm.New(cfg, db, work), false)
	session("samesid", dir)
	site.set(func() { delete(site.sessions, "guest") })

	// Пауза входа держит, только пока сессию никто не сбросил: на страницах
	// не AniFilm гостя не узнать, и второй прогон формы не запрашивает.
	own("cooldown")
	site.set(func() { site.login, site.phase = "nocsrf", "maint" })
	cooldown := anifilm.New(anifilmConfig(srv.URL, "stub-user", "stub pass&="), db, work)
	run("cooldown", cooldown, false)
	run("cooldown_again", cooldown, false)
	site.set(func() { site.phase = "normal" })

	// Вход с токеном value до name.
	main := own("main")
	site.set(func() { site.login = "alt" })
	p := anifilm.New(cfg, db, work)
	run("first", p, false)
	site.set(func() { site.login = "normal" })
	run("second", p, false)
	// disable_trackers не проверяется.
	p.Config.DisableTrackers = []string{" ANIFILM "}
	run("third", p, false)
	p.Config.DisableTrackers = nil

	// Правки базы. У первого «Евангелиона» пропал magnet, у второго лишний
	// тип: с fullparse createTime старше сохранённого, и запись без
	// изменений меняется на месте, когда бакет пишется из-за соседней.
	edit := func(name, original, url string, fields map[string]any) {
		key := db.KeyDb(name, original)
		b, err := db.OpenRead(key)
		check(err)
		row, ok := b[srv.URL+url]
		if !ok {
			panic("anifilm: no record " + url)
		}
		for k, v := range fields {
			row[k] = v
		}
		check(db.SaveBucket(key, b, time.Now()))
	}
	edit("Евангелион", "Evangelion", "/releases/110-eva-tv", map[string]any{"magnet": " "})
	edit("Евангелион", "Evangelion", "/releases/111-eva-movie", map[string]any{"types": []string{"anime", "serial"}})
	run("full", p, true)
	// Типы записей бакета сразу после прогона: позже их перепишут обычные
	// прогоны.
	eva, err := db.OpenRead(db.KeyDb("Евангелион", "Evangelion"))
	check(err)
	evaTypes := map[string]any{}
	for u, row := range eva {
		evaTypes[strings.ReplaceAll(u, srv.URL, "http://HOST")] = row["types"]
	}
	out["full_types"] = evaTypes
	// Страницы не AniFilm: пустые, сессия остаётся.
	site.set(func() { site.phase = "maint" })
	run("maint", p, false)

	// У Naruto пропал magnet: страница раздачи и .torrent снова.
	edit("Naruto", "Naruto", "/releases/102-naruto", map[string]any{"magnet": " "})
	site.set(func() { site.phase = "changed" })
	run("changed", p, false)

	// Бакет «Сломанный / Broken» не читается: страница serials/2 — failed.
	check(os.MkdirAll(db.PathDb(db.KeyDb("Сломанный", "Broken")), 0o755))
	site.set(func() { site.phase = "broken" })
	run("broken", p, false)

	// 403 на разделе посреди обхода: сессия сброшена, дальше всё гостевое;
	// следующий прогон входит заново.
	site.set(func() { site.phase = "forbidden" })
	run("forbidden", p, false)
	site.set(func() { site.phase = "normal" })
	run("after_forbidden", p, false)
	// .torrent 403 посреди страницы: раздача до него записывается.
	site.set(func() { site.phase = "dl403" })
	run("dl403", p, false)
	site.set(func() { site.phase = "normal" })
	run("after_dl403", p, false)
	// Сайт забыл сессии: восстановления внутри прогона нет.
	site.set(func() { site.sessions = map[string]bool{"cfg": true} })
	run("expired", p, false)
	run("relogin", p, false)
	session("main", main)

	// Сохранённая сессия (хост с // в конце): вход не нужен.
	core.SetSessionStoreDir(main)
	run("saved", anifilm.New(anifilmConfig(srv.URL+"//", "stub-user", "stub pass&="), db, work), false)

	// Мёртвая сохранённая сессия: возраст не проверяется, вход не нужен, и
	// весь прогон гостевой; файл сессии удаляется.
	dir = own("dead")
	check(os.WriteFile(filepath.Join(dir, "127.0.0.1.json"), []byte(fmt.Sprintf(
		`{"domain":"127.0.0.1","auth_cookie":"PHPSESSID=dead","auth_saved_at":%d}`, time.Now().Add(-48*time.Hour).Unix())), 0o600))
	run("dead", anifilm.New(cfg, db, work), false)
	session("dead", dir)

	// Кука из конфига: живая без логина и мёртвая с логином (входа нет).
	dir = own("cfg_live")
	live := anifilmConfig(srv.URL, "", "")
	live.Anifilm.Cookie = " PHPSESSID=cfg "
	site.set(func() { site.phase = "dl403" })
	run("cfg_live", anifilm.New(live, db, work), false)
	site.set(func() { site.phase = "normal" })
	session("cfg_live", dir)
	dir = own("cfg_dead")
	dead := anifilmConfig(srv.URL, "stub-user", "stub pass&=")
	dead.Anifilm.Cookie = "PHPSESSID=nope"
	run("cfg_dead", anifilm.New(dead, db, work), false)
	session("cfg_dead", dir)

	// Второй прогон, пока первый ждёт ответа, — «work».
	busy := anifilm.New(cfg, db, work)
	site.set(func() { site.held, site.release = make(chan struct{}), make(chan struct{}) })
	site.mu.Lock()
	held, release := site.held, site.release
	site.mu.Unlock()
	done := make(chan map[string]any)
	go func() { r, err := busy.Parse(ctx, false); done <- anifilmReply(r, err) }()
	<-held
	out["busy"] = anifilmReply(busy.Parse(ctx, false))
	close(release)
	out["held"] = <-done
	site.take()

	// Отказ соединения: и вход, и страницы.
	own("down")
	run("down", anifilm.New(anifilmConfig("http://127.0.0.1:1", "stub-user", "stub pass&="), db, work), false)

	core.FlushParserLogs()
	check(db.SaveChangesToFileNow())
	logRaw, err := os.ReadFile(filepath.Join(work, "log", "anifilm.log"))
	check(err)
	logLines := strings.Split(strings.TrimSpace(strings.ReplaceAll(string(logRaw), srv.URL, "http://HOST")), "\n")
	for i, l := range logLines {
		if _, rest, ok := strings.Cut(l, " | "); ok {
			logLines[i] = rest
		}
	}
	sort.Strings(logLines)
	buckets, index := anifilmDump(db, srv.URL, start)
	out["requests"] = requests
	out["log"] = logLines
	out["buckets"] = buckets
	out["index"] = index
	raw, err := json.Marshal(out)
	check(err)
	var masked map[string]any
	check(json.Unmarshal([]byte(strings.ReplaceAll(string(raw), srv.URL, "http://HOST")), &masked))
	return masked
}
