package main

// nnmclub: портал открыт гостям, страницы в CP1251. Страница участника
// отличается от гостевой одним местом: форма входа (action="login.php")
// заменена ссылкой на выход, как в deriveAuthorized из nnmclub_test.go.
// Участник — кука phpbb2mysql_4_sid=stub.
//
// Раздел 10: корень и start=0 — снимок портала с синтетическими строками
// (synthetic_rows.html) перед пейджером. Остальные разделы — короткая
// страница с синтетическими строками. start>0 — страница без строк, кроме
// двух ошибок: раздел 3 отвечает 500, раздел 7 — чужой страницей. Пейджер
// раздела — nnmclubPager (11 — за пределом 400 страниц). Символ @ в
// синтетических адресах — номер раздела.
//
// Вход через браузер здесь не проверяется: Go-шный takeLogin запустил бы
// настоящий Chrome (служба браузера создаётся при первом обращении). Поэтому
// сценарии такие, где входа нет: сохранённая сессия участника, мёртвая кука
// из конфига (восстановление идёт, но входа не требует) и гостевой режим.
// Тот же сайт — `serve_site` в crates/cron/tests/nnmclub.rs.

import (
	"context"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"sync"
	"time"

	"jacred/app"
	"jacred/core"
	"jacred/cron/nnmclub"
	"jacred/filedb"
)

var nnmclubCategories = []string{"10", "13", "6", "4", "3", "22", "23", "1", "7", "11"}

// Последняя страница в пейджере раздела; 0 — пейджера нет.
var nnmclubPager = map[string]int{"10": 2, "13": 1, "6": 0, "4": 1, "3": 1, "22": 1, "23": 0, "1": 1, "7": 1, "11": 9999}

// Задачи прошлого запуска: страницы за пределом 400 (в разделе 6 пейджера
// нет, и обрезка по нему ничего не меняет) и страница за пейджером.
const nnmclubPlantedTasks = `{"11":[{"updateTime":"0001-01-01T00:00:00","page":450}],"4":[{"updateTime":"0001-01-01T00:00:00","page":5}],"6":[{"updateTime":"0001-01-01T00:00:00","page":450}]}`

// «След.» в CP1251.
const nnmclubNext = "\xd1\xeb\xe5\xe4."

type nnmclubSite struct {
	mu     sync.Mutex
	logins int
	pages  int
}

func nnmclubPagerHTML(cat string) string {
	n := nnmclubPager[cat]
	if n == 0 {
		return ""
	}
	return fmt.Sprintf(`<a href="portal.php?c=%s&amp;start=0#pagestart">1</a>&nbsp;&nbsp;<a href="portal.php?c=%s&amp;start=%d#pagestart">%d</a>&nbsp;&nbsp;<a href="portal.php?c=%s&amp;start=25#pagestart">%s</a>`,
		cat, cat, n*25, n, cat, nnmclubNext)
}

func nnmclubShortPage(cat, rows string) string {
	return `<html><head><title>Portal :: NNM-Club</title></head><body>` +
		`<form action="login.php" method="post"><input type="text" name="username"></form>` +
		`<table><tr><td valign="top" width="80%">` + rows +
		`<div class="paginport nav">` + nnmclubPagerHTML(cat) + `</div></td></tr></table></body></html>`
}

func (s *nnmclubSite) server(fixtures string) *httptest.Server {
	portal := readFixture(fixtures, "portal_c10_guest.html")
	synthetic := readFixture(fixtures, "synthetic_rows.html")
	authed := func(r *http.Request) bool {
		c, err := r.Cookie("phpbb2mysql_4_sid")
		return err == nil && c.Value == "stub"
	}
	mux := http.NewServeMux()
	mux.HandleFunc("/forum/login.php", func(w http.ResponseWriter, r *http.Request) {
		s.mu.Lock()
		s.logins++
		s.mu.Unlock()
		w.WriteHeader(http.StatusOK)
	})
	mux.HandleFunc("/forum/portal.php", func(w http.ResponseWriter, r *http.Request) {
		s.mu.Lock()
		s.pages++
		s.mu.Unlock()
		q := r.URL.Query()
		cat, start := q.Get("c"), q.Get("start")
		idx := -1
		for i, c := range nnmclubCategories {
			if c == cat {
				idx = i
			}
		}
		if idx < 0 {
			http.NotFound(w, r)
			return
		}
		rows := strings.ReplaceAll(synthetic, "@", fmt.Sprint(idx))
		var body string
		switch {
		case start == "25" && cat == "3":
			w.WriteHeader(http.StatusInternalServerError)
			io.WriteString(w, "boom")
			return
		case start == "25" && cat == "7":
			body = "<html><body>not an nnmclub page at all</body></html>"
		case (start == "" || start == "0") && cat == "10":
			body = strings.Replace(portal, `<div class="paginport nav">`, rows+`<div class="paginport nav">`, 1)
			body = strings.Replace(body, ">258</a>", fmt.Sprintf(">%d</a>", nnmclubPager[cat]), 1)
		case start == "" || start == "0":
			body = nnmclubShortPage(cat, rows)
		default:
			body = nnmclubShortPage(cat, "")
		}
		if authed(r) {
			body = strings.Replace(body, `action="login.php"`, `href="login.php?logout=1"`, 1)
		}
		w.Header().Set("Content-Type", "text/html; charset=windows-1251")
		io.WriteString(w, body)
	})
	return httptest.NewServer(mux)
}

func nnmclubConfig(host, user, password, cookie string) app.Config {
	cfg := app.DefaultConfig()
	cfg.NNMClub.Host = host
	cfg.NNMClub.Alias = ""
	cfg.NNMClub.FetchMode = ""
	cfg.NNMClub.Cookie = cookie
	cfg.NNMClub.Login.U = user
	cfg.NNMClub.Login.P = password
	cfg.NNMClub.ParseDelay = 0
	return cfg
}

func nnmclubGolden(fixtures string) map[string]any {
	// Даты списка читаются в time.Local; эталон не должен зависеть от машины.
	saved := time.Local
	time.Local = time.FixedZone("golden", 3*3600)
	defer func() { time.Local = saved }()

	ctx := context.Background()
	site := &nnmclubSite{}
	srv := site.server(fixtures)
	defer srv.Close()
	take := func() (int, int) {
		site.mu.Lock()
		defer site.mu.Unlock()
		logins, pages := site.logins, site.pages
		site.logins, site.pages = 0, 0
		return logins, pages
	}
	result := func(r nnmclub.ParseResult, err error) map[string]any {
		m := map[string]any{"status": r.Status, "fetched": r.Fetched, "added": r.Added,
			"updated": r.Updated, "skipped": r.Skipped, "failed": r.Failed}
		if err != nil {
			m["error"] = err.Error()
		}
		return m
	}

	// Основной прогон: сессия участника с прошлого запуска, входа нет.
	work := workDir()
	defer os.RemoveAll(work)
	cfg := nnmclubConfig(srv.URL, "stub-user", "stub pass&=", "")
	check(core.DefaultSessionStore().SaveAuth(core.DomainFromHost(srv.URL), "phpbb2mysql_4_sid=stub; phpbb2mysql_4_data=stub"))
	check(os.MkdirAll(filepath.Join(work, "temp"), 0o755))
	check(os.WriteFile(filepath.Join(work, "temp", "nnmclub_taskParse.json"), []byte(nnmclubPlantedTasks), 0o644))
	db := filedb.New(cfg, work)
	p := nnmclub.New(cfg, db, work)
	start := time.Now()
	first := result(p.Parse(ctx, 0))
	second := result(p.Parse(ctx, 0))
	pageOne := result(p.Parse(ctx, 1))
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
	logins, pages := take()
	buckets := dumpBuckets(db, srv.URL, start)

	// Следующие прогоны — по той же базе (см. pathCache в torrentby.go).

	// Мёртвая кука из конфига: страница гостевая, восстановление один раз
	// повторяет её (вход не нужен — кука из конфига есть), дальше окно
	// восстановления закрыто.
	deadWork := workDir()
	defer os.RemoveAll(deadWork)
	dcfg := nnmclubConfig(srv.URL, "stub-user", "stub pass&=", "phpbb2mysql_4_sid=dead")
	dead := result(nnmclub.New(dcfg, db, deadWork).Parse(ctx, 0))
	deadLogins, deadPages := take()

	// Логин не настроен: гостевой режим, проверки гостевой страницы нет.
	guestWork := workDir()
	defer os.RemoveAll(guestWork)
	gcfg := nnmclubConfig(srv.URL, "", "", "")
	guest := result(nnmclub.New(gcfg, db, guestWork).Parse(ctx, 0))
	guestLogins, guestPages := take()

	return map[string]any{
		"first":            first,
		"second":           second,
		"pageOne":          pageOne,
		"updatetasksparse": encoderLine(map[string]any{"status": "ok", "tasks": tasks}),
		"parselatest":      latest,
		"parsealltask":     all,
		"logins":           logins,
		"pages":            pages,
		"dead":             map[string]any{"result": dead, "logins": deadLogins, "pages": deadPages},
		"guest":            map[string]any{"result": guest, "logins": guestLogins, "pages": guestPages},
		"buckets":          buckets,
	}
}
