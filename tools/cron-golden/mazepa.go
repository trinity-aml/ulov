package main

// mazepa: вход выдаёт куки bb_ только на stub-user / "stub pass&=". Без куки
// сессии любая страница списка — гостевой снимок. С кукой раздел 12 с start=0
// — снимок списка и синтетические строки (synthetic_rows.html), остальное —
// пустая страница. dl.php — .torrent с passkey в адресе трекера, а id 666 —
// страница «Файл відсутній». Тот же сайт — `serve_site` в
// crates/cron/tests/mazepa.rs.

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"strings"
	"sync"
	"time"

	"jacred/app"
	"jacred/cron/mazepa"
	"jacred/filedb"
)

func mazepaTorrent(id string) []byte {
	ann := "http://t/ann?uk=SECRET"
	name := "mazepa-" + id + ".mkv"
	return []byte(fmt.Sprintf("d8:announce%d:%s4:infod6:lengthi1e4:name%d:%see", len(ann), ann, len(name), name))
}

type mazepaSite struct {
	mu        sync.Mutex
	logins    int
	loginBody string
}

func (s *mazepaSite) server(fixtures string) *httptest.Server {
	guest := readFixture(fixtures, "forum_f12_guest.html")
	listing := readFixture(fixtures, "forum_f12.html") + readFixture(fixtures, "synthetic_rows.html")
	authed := func(r *http.Request) bool {
		c, err := r.Cookie("bb_session")
		return err == nil && c.Value == "stub-session"
	}
	mux := http.NewServeMux()
	mux.HandleFunc("/login.php", func(w http.ResponseWriter, r *http.Request) {
		body, _ := io.ReadAll(r.Body)
		s.mu.Lock()
		s.logins++
		s.loginBody = string(body)
		s.mu.Unlock()
		r.Body = io.NopCloser(bytes.NewReader(body))
		check(r.ParseForm())
		if r.PostForm.Get("login_username") == "stub-user" && r.PostForm.Get("login_password") == "stub pass&=" {
			http.SetCookie(w, &http.Cookie{Name: "bb_session", Value: "stub-session", Path: "/"})
			http.SetCookie(w, &http.Cookie{Name: "bb_data", Value: "stub-data", Path: "/"})
			http.Redirect(w, r, "/index.php", http.StatusFound)
			return
		}
		w.WriteHeader(http.StatusOK)
	})
	mux.HandleFunc("/viewforum.php", func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "text/html; charset=utf-8")
		q := r.URL.Query()
		switch {
		case !authed(r):
			io.WriteString(w, guest)
		case q.Get("f") == "12" && q.Get("start") == "0":
			io.WriteString(w, listing)
		default:
			io.WriteString(w, "<html>пусто</html>")
		}
	})
	mux.HandleFunc("/dl.php", func(w http.ResponseWriter, r *http.Request) {
		id := r.URL.Query().Get("id")
		switch {
		case !authed(r):
			io.WriteString(w, `<html><a href="login.php">Вхід</a></html>`)
		case id == "666":
			io.WriteString(w, "<html>Файл відсутній</html>")
		default:
			w.Write(mazepaTorrent(id))
		}
	})
	return httptest.NewServer(mux)
}

func mazepaConfig(host, password string) app.Config {
	cfg := app.DefaultConfig()
	cfg.Mazepa.Host = host
	cfg.Mazepa.Login.U = "stub-user"
	cfg.Mazepa.Login.P = password
	cfg.Mazepa.ParseDelay = 0
	return cfg
}

// encoderLine — тело ответа как у writeJSON.
func encoderLine(v any) string {
	var b bytes.Buffer
	check(json.NewEncoder(&b).Encode(v))
	return b.String()
}

func mazepaGolden(fixtures string) map[string]any {
	ctx := context.Background()
	site := &mazepaSite{}
	srv := site.server(fixtures)
	defer srv.Close()

	work := workDir()
	defer os.RemoveAll(work)
	cfg := mazepaConfig(srv.URL, "stub pass&=")
	db := filedb.New(cfg, work)
	p := mazepa.New(cfg, db, work)

	result := func(r mazepa.ParseResult, err error) map[string]any {
		check(err)
		return map[string]any{"status": r.Status, "fetched": r.Fetched, "added": r.Added,
			"updated": r.Updated, "skipped": r.Skipped, "failed": r.Failed}
	}
	start := time.Now()
	first := result(p.Parse(ctx))
	second := result(p.Parse(ctx))
	tasks, err := p.UpdateTasksParse(ctx)
	check(err)
	latest, err := p.ParseLatest(ctx, 1)
	check(err)
	all, err := p.ParseAllTask(ctx, false)
	check(err)
	check(db.SaveChangesToFileNow())
	site.mu.Lock()
	logins, loginBody := site.logins, site.loginBody
	site.mu.Unlock()

	// Отвергнутый вход: тот же сайт, другой пароль, свой каталог Data.
	refusedWork := workDir()
	defer os.RemoveAll(refusedWork)
	rcfg := mazepaConfig(srv.URL, "wrong")
	refused := mazepa.New(rcfg, filedb.New(rcfg, refusedWork), refusedWork)
	res, err := refused.Parse(ctx)
	if err == nil {
		check(fmt.Errorf("mazepa: a refused login parsed: %+v", res))
	}

	return map[string]any{
		"first":            first,
		"second":           second,
		"updatetasksparse": encoderLine(map[string]any{"status": "ok", "tasks": tasks}),
		"parselatest":      latest,
		"parsealltask":     all,
		"logins":           logins,
		"loginBody":        strings.TrimSpace(loginBody),
		"refused":          map[string]any{"error": err.Error(), "status": res.Status},
		"buckets":          dumpBuckets(db, srv.URL, start),
	}
}
