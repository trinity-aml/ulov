// Эталон anistar: настоящий Go-парсер обходит поддельный сайт. Списки и
// страницы раздач — синтетика в CP1251 (tests/fixtures/anistar, %HOST% —
// адрес сайта); .torrent — /engine/gettorrent.php?id=N.
//
// Время раздачи без даты и год у неё — «сейчас», поэтому дамп маскирует
// createTime и updateTime не раньше начала прогона, а у такой раздачи — и
// relased.

package main

import (
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"regexp"
	"sort"
	"strings"
	"sync"
	"time"

	"jacred/app"
	"jacred/core"
	"jacred/cron/anistar"
	"jacred/filedb"
)

type anistarSite struct {
	mu       sync.Mutex
	fixtures string
	host     string
	phase    string
	requests []map[string]string
	held     chan struct{}
	release  chan struct{}
}

var anistarPostRe = regexp.MustCompile(`^/(\d+)-[^/]+\.html$`)

func (s *anistarSite) file(name string) (string, bool) {
	b, err := os.ReadFile(filepath.Join(s.fixtures, name))
	if err != nil {
		return "", false
	}
	return strings.ReplaceAll(string(b), "%HOST%", s.host), true
}

func (s *anistarSite) setPhase(p string) {
	s.mu.Lock()
	s.phase = p
	s.mu.Unlock()
}

func (s *anistarSite) take() []map[string]string {
	s.mu.Lock()
	defer s.mu.Unlock()
	out := s.requests
	if out == nil {
		out = []map[string]string{}
	}
	s.requests = nil
	return out
}

func (s *anistarSite) handler() http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		s.mu.Lock()
		s.requests = append(s.requests, map[string]string{
			"uri":     r.URL.RequestURI(),
			"accept":  r.Header.Get("Accept"),
			"referer": r.Header.Get("Referer"),
			"cookie":  r.Header.Get("Cookie"),
		})
		phase := s.phase
		held, release := s.held, s.release
		s.mu.Unlock()
		html := func(status int, body string) {
			w.Header().Set("Content-Type", "text/html; charset=windows-1251")
			w.WriteHeader(status)
			io.WriteString(w, body)
		}
		forbidden := func() { html(http.StatusForbidden, "<html>Forbidden</html>") }
		// 403 с телом, которое разобралось бы: Go его отбрасывает.
		forbiddenFile := func(name string) {
			body, _ := s.file(name)
			html(http.StatusForbidden, body)
		}
		switch phase {
		case "forbidden":
			forbidden()
			return
		case "hold":
			held <- struct{}{}
			<-release
			forbidden()
			return
		}
		path := r.URL.Path
		if path == "/engine/gettorrent.php" {
			id := r.URL.Query().Get("id")
			torrent := func(status int) {
				w.Header().Set("Content-Type", "application/x-bittorrent")
				w.WriteHeader(status)
				file := "anistar-" + id + ".mkv"
				fmt.Fprintf(w, "d8:announce13:http://t/annc13:announce-listll13:http://t/anncel17:udp://u.example:1ee4:infod6:lengthi1e4:name%d:%see", len(file), file)
			}
			switch id {
			case "503":
				torrent(http.StatusForbidden)
			case "601":
				html(http.StatusNotFound, "<html>Нет такого торрента</html>")
			case "602":
				torrent(http.StatusInternalServerError)
			case "801":
				w.WriteHeader(http.StatusOK)
			default:
				torrent(http.StatusOK)
			}
			return
		}
		list := map[string]string{
			"/anime/": "list_anime_1.html", "/anime/page/2/": "list_anime_2.html",
			"/hentai/": "list_hentai_1.html", "/dorams/": "list_dorams_1.html",
		}
		switch path {
		case "/anime/page/3/":
			forbiddenFile("list_anime_3.html")
			return
		case "/dorams/page/2/":
			w.WriteHeader(http.StatusOK)
			return
		}
		if name, ok := list[path]; ok {
			body, _ := s.file(name)
			status := http.StatusOK
			if path == "/dorams/" {
				status = http.StatusNotFound
			}
			html(status, body)
			return
		}
		m := anistarPostRe.FindStringSubmatch(path)
		if m == nil {
			http.NotFound(w, r)
			return
		}
		switch m[1] {
		case "1005":
			forbiddenFile("post_1005.html")
			return
		case "1006":
			w.WriteHeader(http.StatusOK)
			return
		}
		body, ok := "", false
		if phase == "changed" {
			body, ok = s.file("changed_" + m[1] + ".html")
		}
		if !ok {
			body, ok = s.file("post_" + m[1] + ".html")
		}
		if !ok {
			http.NotFound(w, r)
			return
		}
		status := http.StatusOK
		if m[1] == "1004" {
			status = http.StatusNotFound
		}
		html(status, body)
	})
}

func anistarConfig(host string) app.Config {
	cfg := app.DefaultConfig()
	cfg.Anistar.Host = host
	cfg.Anistar.ParseDelay = 0
	cfg.LogParsers = true
	cfg.Anistar.Log = true
	return cfg
}

// anistarReply — то, что отдаёт /cron/anistar/parse: код, тело ответа.
func anistarReply(res anistar.ParseResult, err error) map[string]any {
	if err != nil {
		return map[string]any{"code": 500, "error": err.Error(), "status": "error"}
	}
	return map[string]any{
		"code": 200, "status": res.Status, "fetched": res.Fetched, "added": res.Added,
		"updated": res.Updated, "skipped": res.Skipped, "failed": res.Failed,
		"text": fmt.Sprintf("fetched=%d +%d ~%d =%d failed=%d", res.Fetched, res.Added, res.Updated, res.Skipped, res.Failed),
	}
}

// anistarLimit — limit_page обработчика: limit_page, а если он 0 — limitPage.
func anistarLimit(limitPage, alias int) int {
	if limitPage == 0 {
		return alias
	}
	return limitPage
}

func anistarDump(db *filedb.DB, srvURL string, start time.Time) (map[string]any, map[string]string) {
	buckets, index := anilibertyDump(db, srvURL, start)
	for _, b := range buckets {
		for _, row := range b.(map[string]map[string]any) {
			if row["createTime"] == "<now>" {
				row["relased"] = "<now>"
			}
		}
	}
	return buckets, index
}

func anistarGolden(fixtures string) map[string]any {
	site := &anistarSite{fixtures: fixtures, phase: "normal"}
	srv := httptest.NewServer(site.handler())
	defer srv.Close()
	site.host = srv.URL
	work := workDir()
	defer os.RemoveAll(work)

	cfg := anistarConfig(srv.URL)
	db := filedb.New(cfg, work)
	p := anistar.New(cfg, db, work)
	ctx := context.Background()
	start := time.Now()

	out := map[string]any{}
	requests := map[string]any{}
	run := func(name, phase string, limit int) {
		site.setPhase(phase)
		out[name] = anistarReply(p.Parse(ctx, limit))
		requests[name] = site.take()
	}

	// Бакет «Каталог / Directory» не читается (на его месте каталог): все
	// записи страницы — failed.
	check(os.MkdirAll(db.PathDb(db.KeyDb("Каталог", "Directory")), 0o755))
	run("first", "normal", anistarLimit(0, 0))
	run("repeat", "normal", anistarLimit(1, 0))
	// У 502 лишний тип: запись без изменений, но бакет пишется из-за 501
	// (название и сиды), и типы заменяются на месте; так же у 1102, соседа
	// 1101. У 1101 magnet в базе — пробел, а у хентая название с пробелом в
	// конце: .torrent качается снова.
	edit := func(name, original, url, field string, value any) {
		key := db.KeyDb(name, original)
		b, err := db.OpenRead(key)
		check(err)
		b[srv.URL+url][field] = value
		check(db.SaveBucket(key, b, time.Now()))
	}
	edit("Наруто\u00a0& друзья", "Naruto", "/1001-naruto.html?e=13&id=502", "types", []string{"anime", "extra"})
	edit("Дорама", "Drama", "/3001-dorama.html?e=01&id=1101", "magnet", " ")
	edit("Дорама", "Drama", "/3001-dorama.html?e=03&id=1102", "types", []string{"serial", "extra"})
	edit("Хентай", "Hentai", "/2001-hentai.html?e=7&id=1001", "title", "Хентай / Hentai — Серия 7 ")
	run("changed", "changed", anistarLimit(0, 1))
	run("negative", "forbidden", anistarLimit(-1, 5))

	// Второй прогон, пока первый ждёт ответа: «work».
	site.mu.Lock()
	site.held, site.release = make(chan struct{}), make(chan struct{})
	site.mu.Unlock()
	site.setPhase("hold")
	done := make(chan map[string]any)
	go func() { done <- anistarReply(p.Parse(ctx, 1)) }()
	<-site.held
	out["busy"] = anistarReply(p.Parse(ctx, 1))
	site.setPhase("forbidden")
	close(site.release)
	out["held"] = <-done
	requests["held"] = site.take()

	out["conf"] = anistarReply(anistar.New(anistarConfig("///"), db, work).Parse(ctx, 1))
	site.setPhase("forbidden")
	out["slash"] = anistarReply(anistar.New(anistarConfig(srv.URL+"//"), db, work).Parse(ctx, 1))
	requests["slash"] = site.take()
	out["refused"] = anistarReply(anistar.New(anistarConfig("http://127.0.0.1:1"), db, work).Parse(ctx, 0))

	core.FlushParserLogs()
	logRaw, err := os.ReadFile(filepath.Join(work, "log", "anistar.log"))
	check(err)
	logLines := strings.Split(strings.TrimSpace(strings.ReplaceAll(string(logRaw), srv.URL, "http://HOST")), "\n")
	for i, l := range logLines {
		if _, rest, ok := strings.Cut(l, " | "); ok {
			logLines[i] = rest
		}
	}
	sort.Strings(logLines)
	raw, err := json.Marshal(requests)
	check(err)
	var masked map[string]any
	check(json.Unmarshal([]byte(strings.ReplaceAll(string(raw), srv.URL, "http://HOST")), &masked))
	out["requests"] = masked
	out["log"] = logLines
	out["buckets"], out["index"] = anistarDump(db, srv.URL, start)
	return out
}
