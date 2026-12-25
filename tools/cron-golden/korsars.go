package main

// korsars: каталог закрыт. Сессия — кука bb_data, её выдаёт вход
// (stub-user / "stub pass&=") значениями d1, d2… Без живой сессии раздел
// отвечает 302 на /login.php, а там — форма входа. С сессией раздел —
// forum_<раздел>_<страница>.html (в фазах changed и broken сначала
// <фаза>_…), иначе пустой список без строк. 288 отвечает 503 со списком,
// 303 — телом из пробелов.
// Режимы: wall — раздел 144 всегда отдаёт форму входа; hold — первый запрос
// раздела ждёт, пока его не отпустят. Вход по /kr/login.php — то же, что по
// /login.php (хост записей с путём /kr). Тот же сайт — `serve_site` в
// crates/cron/tests/korsars.rs.

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"math"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"sort"
	"strconv"
	"strings"
	"sync"
	"time"

	"jacred/app"
	"jacred/core"
	"jacred/cron/korsars"
	"jacred/filedb"
)

type korsarsSite struct {
	mu       sync.Mutex
	fixtures string
	phase    string
	wall     bool
	issued   int
	sessions map[string]bool
	requests []map[string]any
	held     chan struct{}
	release  chan struct{}
}

const korsarsLoginForm = `<html><head><title>Korsars</title></head><body>` +
	`<form action="login.php" method="post"><input type="text" name="login_username" value="">` +
	`<input type="password" name="login_password" value=""><input type="checkbox" name="autologin">` +
	`<input type="submit" name="login" value="Вход"></form>` +
	`<div class="side"><input name="login_username"><input name="login_username"></div></body></html>`

const korsarsEmptyListing = `<html><head><title>Korsars</title></head><body>` +
	`<div id="logged-in-username">stub-user</div><a href="login.php?logout=1">Выход</a>` +
	`<table class="forumline"><tr><td>Тем нет</td></tr></table></body></html>`

// Сессия запроса: значение bb_data, если оно выдано и не забыто.
func (s *korsarsSite) session(r *http.Request) string {
	c, err := r.Cookie("bb_data")
	if err != nil || !s.sessions[c.Value] {
		return ""
	}
	return c.Value
}

func (s *korsarsSite) take() []map[string]any {
	s.mu.Lock()
	defer s.mu.Unlock()
	out := s.requests
	s.requests = nil
	return out
}

func (s *korsarsSite) handler() http.Handler {
	mux := http.NewServeMux()
	login := func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "text/html; charset=utf-8")
		if r.Method != http.MethodPost {
			s.mu.Lock()
			s.requests = append(s.requests, map[string]any{"method": "GET", "uri": r.URL.RequestURI(), "cookie": r.Header.Get("Cookie")})
			s.mu.Unlock()
			io.WriteString(w, korsarsLoginForm)
			return
		}
		body, _ := io.ReadAll(r.Body)
		s.mu.Lock()
		s.requests = append(s.requests, map[string]any{
			"method": "POST", "uri": r.URL.RequestURI(), "body": string(body),
			"cookie": r.Header.Get("Cookie"), "content-type": r.Header.Get("Content-Type"),
			"referer": r.Header.Get("Referer"),
		})
		s.mu.Unlock()
		r.Body = io.NopCloser(bytes.NewReader(body))
		check(r.ParseForm())
		if r.PostForm.Get("login_username") == "stub-user" && r.PostForm.Get("login_password") == "stub pass&=" &&
			r.PostForm.Get("autologin") == "1" && r.PostForm.Get("login") == "Вход" {
			s.mu.Lock()
			s.issued++
			value := "d" + strconv.Itoa(s.issued)
			s.sessions[value] = true
			s.mu.Unlock()
			http.SetCookie(w, &http.Cookie{Name: "bb_data", Value: value, Path: "/"})
			http.SetCookie(w, &http.Cookie{Name: "bb_t", Value: "t", Path: "/"})
			http.Redirect(w, r, "/index.php", http.StatusFound)
			return
		}
		// Отказ: форма и гостевая кука, но не bb_data.
		http.SetCookie(w, &http.Cookie{Name: "bb_sid", Value: "guest", Path: "/"})
		io.WriteString(w, korsarsLoginForm)
	}
	mux.HandleFunc("/login.php", login)
	mux.HandleFunc("/kr/login.php", login)
	mux.HandleFunc("/viewforum.php", func(w http.ResponseWriter, r *http.Request) {
		s.mu.Lock()
		s.requests = append(s.requests, map[string]any{"method": "GET", "uri": r.URL.RequestURI(), "cookie": r.Header.Get("Cookie")})
		phase, wall, held, release := s.phase, s.wall, s.held, s.release
		if held != nil {
			s.held, s.release = nil, nil
		}
		session := s.session(r)
		s.mu.Unlock()
		if held != nil {
			close(held)
			<-release
		}
		q := r.URL.Query()
		f := q.Get("f")
		start, _ := strconv.Atoi(q.Get("start"))
		page := strconv.Itoa(start / 50)
		if session == "" || (wall && f == "144") {
			if session == "" {
				http.Redirect(w, r, "/login.php?redirect=viewforum.php%3Ff%3D"+f, http.StatusFound)
				return
			}
			io.WriteString(w, korsarsLoginForm)
			return
		}
		w.Header().Set("Content-Type", "text/html; charset=utf-8")
		switch f {
		case "303":
			io.WriteString(w, "\n  \n")
			return
		case "288":
			w.WriteHeader(http.StatusServiceUnavailable)
		}
		if phase == "changed" || phase == "broken" {
			if b, err := os.ReadFile(filepath.Join(s.fixtures, phase+"_"+f+"_"+page+".html")); err == nil {
				w.Write(b)
				return
			}
		}
		if b, err := os.ReadFile(filepath.Join(s.fixtures, "forum_"+f+"_"+page+".html")); err == nil {
			w.Write(b)
			return
		}
		io.WriteString(w, korsarsEmptyListing)
	})
	return mux
}

func korsarsConfig(host, user, password string) app.Config {
	cfg := app.DefaultConfig()
	cfg.Korsars.Host = host
	cfg.Korsars.Login.U = user
	cfg.Korsars.Login.P = password
	cfg.Korsars.ParseDelay = 0
	cfg.Korsars.Log = true
	cfg.LogParsers = true
	return cfg
}

// cronErrorStatus сервера.
func korsarsErrStatus(err error, status string) string {
	if errors.Is(err, core.ErrNotAuthorized) {
		return core.StatusWorkLogin
	}
	switch strings.TrimSpace(status) {
	case "", "ok":
		return "error"
	}
	return status
}

func korsarsReply(r korsars.ParseResult, err error) map[string]any {
	if err != nil {
		return map[string]any{"code": 500, "error": err.Error(), "status": korsarsErrStatus(err, r.Status)}
	}
	return map[string]any{"code": 200, "status": r.Status, "fetched": r.Fetched, "added": r.Added,
		"updated": r.Updated, "skipped": r.Skipped, "duplicates": r.Duplicates, "failed": r.Failed,
		"by_category": r.PerCategory,
		"text":        fmt.Sprintf("fetched=%d +%d ~%d =%d dup=%d failed=%d", r.Fetched, r.Added, r.Updated, r.Skipped, r.Duplicates, r.Failed)}
}

func korsarsText(text string, err error) map[string]any {
	if err != nil {
		return map[string]any{"code": 500, "error": err.Error(), "status": korsarsErrStatus(err, "")}
	}
	return map[string]any{"code": 200, "status": "ok", "text": text}
}

// Задачи на диске: сегодняшняя полночь по Москве — «<today>», номер цикла —
// «<cycle>».
func korsarsTasks(work string) any {
	raw, err := os.ReadFile(filepath.Join(work, "temp", "korsars_taskParse.json"))
	if err != nil {
		return "missing"
	}
	msk, err := time.LoadLocation("Europe/Moscow")
	check(err)
	now := time.Now().In(msk)
	today := time.Date(now.Year(), now.Month(), now.Day(), 0, 0, 0, 0, msk).Format(time.RFC3339)
	var v map[string][]map[string]any
	check(json.Unmarshal([]byte(strings.ReplaceAll(string(raw), today, "<today>")), &v))
	// Номер цикла случаен.
	for _, list := range v {
		for _, t := range list {
			if _, ok := t["parseAllCycleId"]; ok {
				t["parseAllCycleId"] = "<cycle>"
			}
		}
	}
	return v
}

// Файл сессии домена 127.0.0.1 без времени.
func korsarsSession(dir string) any {
	raw, err := os.ReadFile(filepath.Join(dir, "127.0.0.1.json"))
	if err != nil {
		return "missing"
	}
	var v map[string]any
	check(json.Unmarshal(raw, &v))
	if _, ok := v["auth_saved_at"]; ok {
		v["auth_saved_at"] = "<time>"
	}
	return v
}

func korsarsGolden(fixtures string) map[string]any {
	site := &korsarsSite{fixtures: fixtures, phase: "normal", sessions: map[string]bool{}}
	srv := httptest.NewServer(site.handler())
	defer srv.Close()
	work := workDir()
	defer os.RemoveAll(work)
	ctx := context.Background()
	start := time.Now()

	// Задачи прошлого запуска: страница за пейджером 282 и страница раздела,
	// корень которого отвечает пустым телом.
	check(os.MkdirAll(filepath.Join(work, "temp"), 0o755))
	check(os.WriteFile(filepath.Join(work, "temp", "korsars_taskParse.json"),
		[]byte(`{"282":[{"updateTime":"0001-01-01T00:00:00","page":7}],"303":[{"updateTime":"0001-01-01T00:00:00","page":3}]}`), 0o644))

	cfg := korsarsConfig(srv.URL, "stub-user", "stub pass&=")
	db := filedb.New(cfg, work)
	out := map[string]any{}
	requests := map[string]any{}
	take := func(name string, sorted bool) {
		reqs := site.take()
		if sorted {
			sort.Slice(reqs, func(i, j int) bool {
				a, _ := json.Marshal(reqs[i])
				b, _ := json.Marshal(reqs[j])
				return string(a) < string(b)
			})
		}
		requests[name] = reqs
	}

	// Вход не настроен; пароль отвергнут, затем пауза входа.
	// parsealltask и parselatest входят до обхода: запросов нет, хотя задачи
	// на диске есть.
	unconfigured := korsars.New(korsarsConfig(srv.URL, " ", "x"), db, work)
	out["unconfigured"] = korsarsReply(unconfigured.Parse(ctx, 0))
	_, err := unconfigured.ParseAllTask(ctx, false)
	out["unconfigured_all"] = korsarsText("", err)
	_, err = unconfigured.ParseLatest(ctx, 5)
	out["unconfigured_latest"] = korsarsText("", err)
	take("unconfigured", false)
	refused := korsars.New(korsarsConfig(srv.URL, "stub-user", "wrong"), db, work)
	out["refused"] = korsarsReply(refused.Parse(ctx, 0))
	out["held_off"] = korsarsReply(refused.Parse(ctx, 0))
	take("refused", false)

	p := korsars.New(cfg, db, work)
	out["first"] = korsarsReply(p.Parse(ctx, 0))
	take("first", false)
	out["second"] = korsarsReply(p.Parse(ctx, 0))
	take("second", false)
	out["page1"] = korsarsReply(p.Parse(ctx, 1))
	take("page1", false)
	// page·50 переполняется, как int у Go: start=-50.
	out["bigpage"] = korsarsReply(p.Parse(ctx, math.MaxInt64))
	take("bigpage", false)

	out["negpage"] = korsarsReply(p.Parse(ctx, -1))
	take("negpage", false)

	tasks, err := p.UpdateTasksParse(ctx)
	if err != nil {
		out["updatetasksparse"] = korsarsText("", err)
	} else {
		out["updatetasksparse"] = encoderLine(map[string]any{"status": "ok", "tasks": tasks})
	}
	take("updatetasksparse", false)
	latest, err := p.ParseLatest(ctx, 2)
	out["parselatest"] = korsarsText(sortedLines(latest), err)
	take("parselatest", true)
	for i := 1; i <= 4; i++ {
		text, err := p.ParseAllTask(ctx, false)
		name := fmt.Sprintf("parsealltask%d", i)
		out[name] = korsarsText(text, err)
		take(name, true)
	}
	text, err := p.ParseAllTask(ctx, true)
	out["parsealltask_force"] = korsarsText(text, err)
	take("parsealltask_force", true)
	latest0, err := p.ParseLatest(ctx, 0)
	out["parselatest0"] = korsarsText(sortedLines(latest0), err)
	take("parselatest0", true)
	out["tasks"] = korsarsTasks(work)

	// Задач нет (свой каталог данных): parsealltask и parselatest сначала
	// строят их. Сессия — из общего хранилища.
	for _, name := range []string{"fresh_all", "fresh_latest"} {
		dir := filepath.Join(work, name)
		fresh := korsars.New(cfg, db, dir)
		var text string
		if name == "fresh_all" {
			text, err = fresh.ParseAllTask(ctx, false)
		} else {
			text, err = fresh.ParseLatest(ctx, 1)
			text = sortedLines(text)
		}
		out[name] = korsarsText(text, err)
		take(name, true)
		out[name+"_tasks"] = korsarsTasks(dir)
	}

	// Задачи на диске не по порядку: parselatest берёт страницы с меньшими
	// номерами.
	unordered := filepath.Join(work, "unordered")
	check(os.MkdirAll(filepath.Join(unordered, "temp"), 0o755))
	check(os.WriteFile(filepath.Join(unordered, "temp", "korsars_taskParse.json"),
		[]byte(`{"282":[{"updateTime":"0001-01-01T00:00:00","page":1},{"updateTime":"0001-01-01T00:00:00","page":0}]}`), 0o644))
	unorderedText, err := korsars.New(cfg, db, unordered).ParseLatest(ctx, 1)
	out["unordered_latest"] = korsarsText(unorderedText, err)
	take("unordered_latest", false)
	out["unordered_tasks"] = korsarsTasks(unordered)

	// Ни одной страницы с раздачами — «ok»; pages по умолчанию (5) — у
	// обработчика.
	emptyDir := filepath.Join(work, "empty")
	check(os.MkdirAll(filepath.Join(emptyDir, "temp"), 0o755))
	check(os.WriteFile(filepath.Join(emptyDir, "temp", "korsars_taskParse.json"),
		[]byte(`{"121":[{"updateTime":"0001-01-01T00:00:00","page":0},{"updateTime":"0001-01-01T00:00:00","page":1}]}`), 0o644))
	emptyText, err := korsars.New(cfg, db, emptyDir).ParseLatest(ctx, 5)
	out["empty_latest"] = korsarsText(emptyText, err)
	take("empty_latest", false)

	site.mu.Lock()
	site.phase = "changed"
	site.mu.Unlock()
	out["changed"] = korsarsReply(p.Parse(ctx, 0))
	take("changed", false)

	// Бакет «Сломанный / Broken» не читается (на его месте каталог): записи
	// страницы 46 не пишутся, остальные разделы — да.
	check(os.MkdirAll(db.PathDb(db.KeyDb("Сломанный", "Broken")), 0o755))
	site.mu.Lock()
	site.phase = "broken"
	site.mu.Unlock()
	out["broken"] = korsarsReply(p.Parse(ctx, 0))
	take("broken", false)
	// В parsealltask ошибка записи бюджет страницы не тратит.
	brokenAll, err := p.ParseAllTask(ctx, true)
	out["broken_all"] = korsarsText(brokenAll, err)
	take("broken_all", true)
	out["broken_tasks"] = korsarsTasks(work)
	site.mu.Lock()
	site.phase = "normal"
	site.mu.Unlock()

	// Хост записей сменился (с путём /kr), список — через alias: записи
	// переезжают по номеру темы. Сессия — с диска, вход не нужен.
	core.FlushSessionStore()
	moved := korsarsConfig(srv.URL+"/kr", "stub-user", "stub pass&=")
	moved.Korsars.Alias = " " + srv.URL + " "
	out["moved"] = korsarsReply(korsars.New(moved, db, work).Parse(ctx, 0))
	take("moved", false)

	// Сайт забыл сессии: страница — форма входа, вход, страница снова.
	site.mu.Lock()
	site.sessions = map[string]bool{}
	site.mu.Unlock()
	out["expired"] = korsarsReply(p.Parse(ctx, 0))
	take("expired", false)

	// Раздел 144 всегда отдаёт форму входа: в parse раздел пропускается, а
	// parselatest останавливается (порядок разделов у Go случаен, поэтому
	// сверяется только ответ).
	site.mu.Lock()
	site.wall = true
	site.mu.Unlock()
	out["wall"] = korsarsReply(p.Parse(ctx, 0))
	take("wall", false)
	_, err = p.ParseLatest(ctx, 1)
	out["wall_latest"] = korsarsText("", err)
	_, err = p.ParseAllTask(ctx, true)
	out["wall_all"] = korsarsText("", err)
	site.take()
	site.mu.Lock()
	site.wall = false
	site.mu.Unlock()

	// Лишний тип у записи 4302, бакет которой пишется из-за соседней на той
	// же странице (у 4303 другие сиды): заменяется на месте.
	edit := func(name, original, url string, fields map[string]any) {
		key := db.KeyDb(name, original)
		b, err := db.OpenRead(key)
		check(err)
		row, ok := b[srv.URL+url]
		if !ok {
			panic("korsars: no record " + url)
		}
		for k, v := range fields {
			row[k] = v
		}
		check(db.SaveBucket(key, b, time.Now()))
	}
	edit("Фильм два", "Film Two", "/viewtopic.php?t=4302", map[string]any{"types": []string{"movie", "multfilm", "multserial"}})
	edit("Фильм два", "Film Two", "/viewtopic.php?t=4303", map[string]any{"sid": 99})

	// Второй прогон, пока первый ждёт ответа: parse и parsealltask — «work».
	site.mu.Lock()
	site.held, site.release = make(chan struct{}), make(chan struct{})
	held, release := site.held, site.release
	site.mu.Unlock()
	done := make(chan map[string]any)
	go func() { done <- korsarsReply(p.Parse(ctx, 0)) }()
	<-held
	out["busy"] = korsarsReply(p.Parse(ctx, 0))
	busyAll, err := p.ParseAllTask(ctx, false)
	out["busy_all"] = korsarsText(busyAll, err)
	close(release)
	out["held"] = <-done
	site.take()

	disabled := korsarsConfig(srv.URL, "stub-user", "stub pass&=")
	disabled.DisableTrackers = []string{"rutor", " KORSARS "}
	out["disabled"] = korsarsReply(korsars.New(disabled, db, work).Parse(ctx, 0))
	out["conf"] = korsarsReply(korsars.New(korsarsConfig("", "stub-user", "stub pass&="), db, work).Parse(ctx, 0))
	// Отказ соединения: сессия домена 127.0.0.1 — из хранилища, вход не
	// нужен, а каждый раздел — ошибка запроса и пропускается.
	down := korsars.New(korsarsConfig("http://127.0.0.1:1", "stub-user", "stub pass&="), db, filepath.Join(work, "down"))
	out["down"] = korsarsReply(down.Parse(ctx, 0))
	// updatetasksparse пропускает разделы, корень которых не скачался.
	downTasks, err := down.UpdateTasksParse(ctx)
	if err != nil {
		out["down_tasks"] = korsarsText("", err)
	} else {
		out["down_tasks"] = encoderLine(map[string]any{"status": "ok", "tasks": downTasks})
	}
	take("tail", false)

	core.FlushSessionStore()
	out["session"] = korsarsSession(filepath.Join(work, "cookie"))

	// Сохранённая сессия старше суток не берётся: вход (по хосту записей с
	// путём /kr) и новая сессия. Значение — живая на сайте сессия d2.
	stale := filepath.Join(work, "stale")
	check(os.MkdirAll(filepath.Join(stale, "cookie"), 0o755))
	check(os.WriteFile(filepath.Join(stale, "cookie", "127.0.0.1.json"), []byte(fmt.Sprintf(
		`{"domain":"127.0.0.1","auth_cookie":"bb_data=d2; bb_t=t","auth_saved_at":%d}`,
		time.Now().Add(-25*time.Hour).Unix())), 0o600))
	core.SetSessionStoreDir(filepath.Join(stale, "cookie"))
	staleCfg := korsarsConfig(srv.URL+"/kr", "stub-user", "stub pass&=")
	staleCfg.Korsars.Alias = srv.URL
	// Кука из конфига на вход не уходит.
	staleCfg.Korsars.Cookie = "cfg=1"
	out["stale"] = korsarsReply(korsars.New(staleCfg, db, stale).Parse(ctx, 0))
	take("stale", false)
	core.FlushSessionStore()
	out["stale_session"] = korsarsSession(filepath.Join(stale, "cookie"))

	// Сессия, свежая по нашим часам и мёртвая на сайте (каждая — в своём
	// хранилище): refused — вход отвергнут, файл сессии удаляется, разделы
	// пропускаются; empty — после нового входа раздел 303 отдаёт пробелы, и
	// parselatest останавливается с work_login.
	for _, name := range []string{"relogin_refused", "relogin_empty"} {
		dir := filepath.Join(work, name)
		check(os.MkdirAll(filepath.Join(dir, "cookie"), 0o755))
		check(os.MkdirAll(filepath.Join(dir, "temp"), 0o755))
		check(os.WriteFile(filepath.Join(dir, "cookie", "127.0.0.1.json"), []byte(fmt.Sprintf(
			`{"domain":"127.0.0.1","auth_cookie":"bb_data=dead; bb_t=t","auth_saved_at":%d}`,
			time.Now().Unix())), 0o600))
		check(os.WriteFile(filepath.Join(dir, "temp", "korsars_taskParse.json"),
			[]byte(`{"303":[{"updateTime":"0001-01-01T00:00:00","page":0}]}`), 0o644))
		core.SetSessionStoreDir(filepath.Join(dir, "cookie"))
		if name == "relogin_refused" {
			out[name] = korsarsReply(korsars.New(korsarsConfig(srv.URL, "stub-user", "wrong"), db, dir).Parse(ctx, 0))
		} else {
			_, err := korsars.New(cfg, db, dir).ParseLatest(ctx, 1)
			out[name] = korsarsText("", err)
		}
		take(name, false)
		core.FlushSessionStore()
		out[name+"_session"] = korsarsSession(filepath.Join(dir, "cookie"))
	}
	core.FlushParserLogs()
	check(db.SaveChangesToFileNow())
	logRaw, err := os.ReadFile(filepath.Join(work, "log", "korsars.log"))
	check(err)
	logLines := strings.Split(strings.TrimSpace(strings.ReplaceAll(string(logRaw), srv.URL, "http://HOST")), "\n")
	for i, l := range logLines {
		if _, rest, ok := strings.Cut(l, " | "); ok {
			logLines[i] = rest
		}
	}
	sort.Strings(logLines)
	buckets, index := anilibertyDump(db, srv.URL, start)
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
