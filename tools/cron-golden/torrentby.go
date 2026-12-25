package main

// torrentby: каталог открыт гостям. Вход выдаёт uid/pass только на
// stub-user / "stub pass&=". Страница участника отличается от гостевой одним
// меню аккаунта (/login/ → /logout/). films: корень и ?page=0 — снимок и
// синтетические строки (synthetic_rows.html), ?page=10 — пейджер, на котором
// первая «...» ведёт назад. Остальные разделы: корень и ?page=0 —
// синтетические строки и пейджер до ?page=1. Прочие страницы без строк.
// Символ @ в синтетических адресах — номер раздела. Тот же сайт —
// `serve_site` в crates/cron/tests/torrentby.rs.

import (
	"bytes"
	"context"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"sort"
	"strings"
	"sync"
	"time"

	"jacred/app"
	"jacred/core"
	"jacred/cron/torrentby"
	"jacred/filedb"
)

var torrentbyCategories = []string{"films", "movies", "serials", "series", "tv", "humor", "cartoons", "anime", "sport"}

type torrentbySite struct {
	mu        sync.Mutex
	logins    int
	loginBody string
}

func (s *torrentbySite) server(fixtures string) *httptest.Server {
	films := readFixture(fixtures, "films_guest.html")
	synthetic := readFixture(fixtures, "synthetic_rows.html")
	header := `<html><a href="/login/">Вход</a>`
	authed := func(r *http.Request) bool {
		uid, err1 := r.Cookie("uid")
		pass, err2 := r.Cookie("pass")
		return err1 == nil && err2 == nil && uid.Value == "42" && pass.Value == "stub"
	}
	mux := http.NewServeMux()
	mux.HandleFunc("/login/", func(w http.ResponseWriter, r *http.Request) {
		body, _ := io.ReadAll(r.Body)
		s.mu.Lock()
		s.logins++
		s.loginBody = string(body)
		s.mu.Unlock()
		r.Body = io.NopCloser(bytes.NewReader(body))
		check(r.ParseForm())
		if r.PostForm.Get("username") == "stub-user" && r.PostForm.Get("password") == "stub pass&=" {
			http.SetCookie(w, &http.Cookie{Name: "uid", Value: "42", Path: "/"})
			http.SetCookie(w, &http.Cookie{Name: "pass", Value: "stub", Path: "/"})
			http.Redirect(w, r, "/", http.StatusFound)
			return
		}
		w.WriteHeader(http.StatusOK)
	})
	mux.HandleFunc("/", func(w http.ResponseWriter, r *http.Request) {
		cat := strings.Trim(r.URL.Path, "/")
		idx := -1
		for i, c := range torrentbyCategories {
			if c == cat && r.URL.Path == "/"+cat+"/" {
				idx = i
			}
		}
		if idx < 0 {
			http.NotFound(w, r)
			return
		}
		page := r.URL.Query().Get("page")
		rows := strings.ReplaceAll(synthetic, "@", fmt.Sprint(idx))
		var body string
		switch {
		case page == "" || page == "0":
			if cat == "films" {
				body = films + rows
			} else {
				body = header + rows + `<a href="?page=1">2</a></html>`
			}
		case cat == "films" && page == "10":
			body = header + `<a href="?page=5"><span class="circle_page">...</span></a> <a href="?page=11">12</a> <a href="?page=12"><span class="circle_page">...</span></a></html>`
		default:
			body = header + `</html>`
		}
		if authed(r) {
			body = strings.Replace(body, "/login/", "/logout/", 1)
		}
		w.Header().Set("Content-Type", "text/html; charset=utf-8")
		io.WriteString(w, body)
	})
	return httptest.NewServer(mux)
}

func torrentbyConfig(host, user, password string) app.Config {
	cfg := app.DefaultConfig()
	cfg.TorrentBy.Host = host
	cfg.TorrentBy.Alias = ""
	cfg.TorrentBy.Login.U = user
	cfg.TorrentBy.Login.P = password
	cfg.TorrentBy.ParseDelay = 0
	return cfg
}

func torrentbyGolden(fixtures string) map[string]any {
	// Даты списка читаются в time.Local; эталон не должен зависеть от машины.
	saved := time.Local
	time.Local = time.FixedZone("golden", 3*3600)
	defer func() { time.Local = saved }()

	ctx := context.Background()
	site := &torrentbySite{}
	srv := site.server(fixtures)
	defer srv.Close()
	takeLogins := func() (int, string) {
		site.mu.Lock()
		defer site.mu.Unlock()
		n, body := site.logins, site.loginBody
		site.logins, site.loginBody = 0, ""
		return n, body
	}
	result := func(r torrentby.ParseResult, err error) map[string]any {
		check(err)
		return map[string]any{"status": r.Status, "fetched": r.Fetched, "added": r.Added,
			"updated": r.Updated, "skipped": r.Skipped, "failed": r.Failed, "by_category": r.PerCategory}
	}

	// Основной прогон: сохранённая кука, которую сервер уже не знает, — первая
	// же страница гостевая, и сессия восстанавливается посреди обхода.
	work := workDir()
	defer os.RemoveAll(work)
	cfg := torrentbyConfig(srv.URL, "stub-user", "stub pass&=")
	check(core.DefaultSessionStore().SaveAuth(core.DomainFromHost(srv.URL), "uid=1; pass=dead"))
	db := filedb.New(cfg, work)
	p := torrentby.New(cfg, db, work)
	start := time.Now()
	first := result(p.Parse(ctx, 0))
	second := result(p.Parse(ctx, 0))
	tasks, err := p.UpdateTasksParse(ctx)
	check(err)
	latest, err := p.ParseLatest(ctx, 1)
	check(err)
	// Разделы ParseLatest обходит как карту, порядок строк случаен.
	lines := strings.Split(strings.TrimSuffix(latest, "\n"), "\n")
	sort.Strings(lines)
	latest = strings.Join(lines, "\n") + "\n"
	all, err := p.ParseAllTask(ctx, false)
	check(err)
	check(db.SaveChangesToFileNow())
	logins, loginBody := takeLogins()
	buckets := dumpBuckets(db, srv.URL, start)

	// Следующие прогоны — по той же базе, но со своими куками и задачами.
	// Своя база тут не получится: filedb кэширует путь бакета глобально
	// (pathCache) вместе с каталогом первой базы процесса.

	// Вход отвергнут: обход идёт гостем, второй попытки нет.
	refusedWork := workDir()
	defer os.RemoveAll(refusedWork)
	rcfg := torrentbyConfig(srv.URL, "stub-user", "wrong")
	refused := result(torrentby.New(rcfg, db, refusedWork).Parse(ctx, 0))
	refusedLogins, _ := takeLogins()

	// Логин не настроен: гостевой режим.
	guestWork := workDir()
	defer os.RemoveAll(guestWork)
	gcfg := torrentbyConfig(srv.URL, "", "")
	guest := result(torrentby.New(gcfg, db, guestWork).Parse(ctx, 0))
	guestLogins, _ := takeLogins()

	return map[string]any{
		"first":            first,
		"second":           second,
		"updatetasksparse": encoderLine(map[string]any{"status": "ok", "tasks": tasks}),
		"parselatest":      latest,
		"parsealltask":     all,
		"logins":           logins,
		"loginBody":        strings.TrimSpace(loginBody),
		"refused":          map[string]any{"result": refused, "logins": refusedLogins},
		"guest":            map[string]any{"result": guest, "logins": guestLogins},
		"buckets":          buckets,
	}
}
