// Эталон anidub: настоящий Go-парсер обходит поддельный каталог DLE.
// Страницы каталога и раздач — синтетика в UTF-8 (tests/fixtures/anidub,
// %HOST% — адрес сайта, %HOSTPORT% — он же без схемы, %BADUTF8% — байты
// F0 9F 98); .torrent — /engine/download.php?id=N.
//
// Время «сейчас» дамп маскирует как «<now>», а «Вчера» (ровно сутки назад) —
// как «<yesterday>».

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
	"jacred/cron/anidub"
	"jacred/filedb"
)

type anidubSite struct {
	mu       sync.Mutex
	fixtures string
	host     string
	phase    string
	requests []map[string]string
	held     chan struct{}
	release  chan struct{}
}

var anidubPostRe = regexp.MustCompile(`/(\d+)-[^/]*\.html$`)

func (s *anidubSite) file(name string) (string, bool) {
	b, err := os.ReadFile(filepath.Join(s.fixtures, name))
	if err != nil {
		return "", false
	}
	text := strings.ReplaceAll(string(b), "%HOST%", s.host)
	text = strings.ReplaceAll(text, "%HOSTPORT%", strings.TrimPrefix(s.host, "http://"))
	return strings.ReplaceAll(text, "%BADUTF8%", "\xf0\x9f\x98"), true
}

func (s *anidubSite) setPhase(p string) {
	s.mu.Lock()
	s.phase = p
	s.mu.Unlock()
}

func (s *anidubSite) take() []map[string]string {
	s.mu.Lock()
	defer s.mu.Unlock()
	out := s.requests
	if out == nil {
		out = []map[string]string{}
	}
	s.requests = nil
	return out
}

func (s *anidubSite) handler() http.Handler {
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
			w.Header().Set("Content-Type", "text/html; charset=utf-8")
			w.WriteHeader(status)
			io.WriteString(w, body)
		}
		if phase == "hold" {
			held <- struct{}{}
			<-release
			html(http.StatusOK, "<html>dle-content</html>")
			return
		}
		path := r.URL.Path
		if path == "/engine/download.php" {
			id := r.URL.Query().Get("id")
			switch id {
			case "1014":
				http.NotFound(w, r)
			case "1015":
				html(http.StatusOK, "<html>Войдите, чтобы скачать</html>")
			default:
				w.Header().Set("Content-Type", "application/x-bittorrent")
				if id == "1029" {
					w.WriteHeader(http.StatusInternalServerError)
				}
				file := "anidub-" + id + ".mkv"
				fmt.Fprintf(w, "d8:announce13:http://t/annc13:announce-listll13:http://t/anncel17:udp://u.example:1ee4:infod6:lengthi1e4:name%d:%see", len(file), file)
			}
			return
		}
		list := map[string]string{"/": "list_1.html", "/page/2/": "list_2.html", "/page/3/": "list_3.html", "/page/5/": "list_5.html"}
		if name, ok := list[path]; ok {
			body, _ := s.file(name)
			html(http.StatusOK, body)
			return
		}
		switch path {
		case "/page/4/":
			body, _ := s.file("list_4.html")
			html(http.StatusNotFound, body)
			return
		case "/page/6/":
			w.WriteHeader(http.StatusOK)
			return
		}
		m := anidubPostRe.FindStringSubmatch(path)
		if m == nil {
			http.NotFound(w, r)
			return
		}
		body, ok := "", false
		if phase == "changed" {
			if m[1] == "1003" {
				http.NotFound(w, r)
				return
			}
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
		if m[1] == "1028" {
			status = http.StatusMultipleChoices
		}
		html(status, body)
	})
}

func anidubConfig(host string) app.Config {
	cfg := app.DefaultConfig()
	cfg.Anidub.Host = host
	cfg.Anidub.ParseDelay = 0
	cfg.LogParsers = true
	cfg.Anidub.Log = true
	return cfg
}

// anidubReply — то, что отдаёт /cron/anidub/parse: код, тело ответа.
func anidubReply(res anidub.ParseResult, err error) map[string]any {
	if err != nil {
		// cronErrorStatus сервера: отказа авторизации у anidub не бывает.
		status := strings.TrimSpace(res.Status)
		if status == "" || status == "ok" {
			status = "error"
		}
		return map[string]any{"code": 500, "error": err.Error(), "status": status}
	}
	return map[string]any{
		"code": 200, "status": res.Status, "parsed": res.Parsed, "added": res.Added,
		"updated": res.Updated, "skipped": res.Skipped, "failed": res.Failed,
		"text": fmt.Sprintf("parsed=%d +%d ~%d =%d failed=%d", res.Parsed, res.Added, res.Updated, res.Skipped, res.Failed),
	}
}

// anidubMaskYesterday — «Вчера» (сутки до начала прогона и позже) —
// «<yesterday>».
func anidubMaskYesterday(v any, start time.Time) any {
	s, ok := v.(string)
	if !ok {
		return v
	}
	t, err := time.Parse(time.RFC3339Nano, s)
	if err != nil || t.Before(start.Add(-24*time.Hour)) || !t.Before(start) {
		return v
	}
	return "<yesterday>"
}

func anidubGolden(fixtures string) map[string]any {
	site := &anidubSite{fixtures: fixtures, phase: "normal"}
	srv := httptest.NewServer(site.handler())
	defer srv.Close()
	site.host = srv.URL
	work := workDir()
	defer os.RemoveAll(work)

	cfg := anidubConfig(srv.URL)
	db := filedb.New(cfg, work)
	p := anidub.New(cfg, db)
	ctx := context.Background()
	start := time.Now()

	out := map[string]any{}
	requests := map[string]any{}
	run := func(name, phase string, from, to int) {
		site.setPhase(phase)
		out[name] = anidubReply(p.Parse(ctx, from, to))
		requests[name] = site.take()
	}

	run("first", "normal", 0, 0)
	run("range", "normal", 4, 2)
	run("tail", "normal", 6, 0)
	run("repeat", "normal", 1, 1)
	// У «Год ноль» дата 0000 не новее неразборчивого createTime, а sid
	// меняется без updateTime: время fileTime — нулевое, и SaveBucket берёт
	// «сейчас». У 1025 updateTime неразборчив, pir меняется без updateTime:
	// время бакета — createTime.
	edit := func(name, original, url string, fields map[string]any) {
		key := db.KeyDb(name, original)
		b, err := db.OpenRead(key)
		check(err)
		for k, v := range fields {
			b[srv.URL+url][k] = v
		}
		check(db.SaveBucket(key, b, time.Now()))
	}
	edit("Год ноль", "Year Zero", "/anime_tv/1011-god0.html", map[string]any{
		"sid": 5, "updateTime": "2020-01-01 10:00:00", "createTime": "2021-01-01 00:00:00",
	})
	edit("Имя", "Имя", "/anime_tv/1025-slash.html", map[string]any{
		"pir": 7, "updateTime": "garbage",
	})
	// У 1041 лишний тип: запись без изменений, но бакет пишется из-за 1040
	// («Сегодня»), и типы заменяются на месте.
	edit("Дубль", "Double", "/anime_tv/1041-dubl.html", map[string]any{
		"types": []string{"anime", "serial", "extra"},
	})
	run("changed", "changed", 0, 1)
	// Бакет «Каталог / Directory» не читается (на его месте каталог):
	// ошибка, и «Свежая» с той же страницы не записывается.
	check(os.MkdirAll(db.PathDb(db.KeyDb("Каталог", "Directory")), 0o755))
	run("broken", "normal", 5, 0)
	broken := out["broken"].(map[string]any)
	broken["error"] = strings.ReplaceAll(broken["error"].(string), work, "WORK")

	// Второй прогон, пока первый ждёт ответа: «work».
	site.mu.Lock()
	site.held, site.release = make(chan struct{}), make(chan struct{})
	site.mu.Unlock()
	site.setPhase("hold")
	done := make(chan map[string]any)
	go func() { done <- anidubReply(p.Parse(ctx, 3, 0)) }()
	<-site.held
	out["busy"] = anidubReply(p.Parse(ctx, 3, 0))
	site.setPhase("normal")
	close(site.release)
	out["held"] = <-done
	requests["held"] = site.take()

	disabled := anidubConfig(srv.URL)
	disabled.DisableTrackers = []string{"rutor", " AniDub "}
	out["disabled"] = anidubReply(anidub.New(disabled, db).Parse(ctx, 0, 0))
	out["conf"] = anidubReply(anidub.New(anidubConfig(" / "), db).Parse(ctx, 0, 0))
	out["spaced"] = anidubReply(anidub.New(anidubConfig("  "+srv.URL+"//  "), db).Parse(ctx, 3, 0))
	requests["spaced"] = site.take()
	out["refused"] = anidubReply(anidub.New(anidubConfig("http://127.0.0.1:1"), db).Parse(ctx, 0, 0))

	core.FlushParserLogs()
	logRaw, err := os.ReadFile(filepath.Join(work, "log", "anidub.log"))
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
	buckets, index := anilibertyDump(db, srv.URL, start)
	for _, b := range buckets {
		for _, row := range b.(map[string]map[string]any) {
			for _, k := range []string{"createTime", "updateTime"} {
				row[k] = anidubMaskYesterday(row[k], start)
			}
		}
	}
	out["buckets"], out["index"] = buckets, index
	// Адрес со схемой заглавными: «HTTP://HOST».
	raw, err = json.Marshal(out)
	check(err)
	var final map[string]any
	upper := "HTTP://" + strings.TrimPrefix(srv.URL, "http://")
	check(json.Unmarshal([]byte(strings.ReplaceAll(string(raw), upper, "HTTP://HOST")), &final))
	return final
}
