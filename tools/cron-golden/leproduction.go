// Эталон leproduction: настоящий Go-парсер обходит поддельный сайт.
// Страницы разделов и раздач — синтетика в UTF-8
// (tests/fixtures/leproduction, %HOST% — адрес сайта, %UPHOST% — он же со
// схемой заглавными, %BADUTF8% — байты F0 9F 98); страница скачивания —
// /index.php?do=download&id=N.
//
// Разделы Go обходит в порядке карты, то есть случайно, поэтому запросы
// раскладываются по разделам: номер торрента начинается с цифры раздела
// (1 — anime, 2 — dorama, 5 — fulcartoon, 6 — cartoon).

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
	"jacred/cron/leproduction"
	"jacred/filedb"
)

type leproductionSite struct {
	mu       sync.Mutex
	fixtures string
	host     string
	phase    string
	requests map[string][]map[string]string
	held     chan struct{}
	release  chan struct{}
}

var leproductionPostRe = regexp.MustCompile(`/(\d+)-[^/]*\.html$`)

func (s *leproductionSite) file(name string) (string, bool) {
	b, err := os.ReadFile(filepath.Join(s.fixtures, name))
	if err != nil {
		return "", false
	}
	text := strings.ReplaceAll(string(b), "%UPHOST%", "HTTP://"+strings.TrimPrefix(s.host, "http://"))
	text = strings.ReplaceAll(text, "%HOST%", s.host)
	return strings.ReplaceAll(text, "%BADUTF8%", "\xf0\x9f\x98"), true
}

func (s *leproductionSite) setPhase(p string) {
	s.mu.Lock()
	s.phase = p
	s.mu.Unlock()
}

func (s *leproductionSite) take() map[string][]map[string]string {
	s.mu.Lock()
	defer s.mu.Unlock()
	out := s.requests
	if out == nil {
		out = map[string][]map[string]string{}
	}
	s.requests = nil
	return out
}

// leproductionCategory — раздел запроса: первая часть пути, у страницы
// скачивания — по первой цифре номера.
func leproductionCategory(r *http.Request) string {
	if r.URL.Path == "/index.php" {
		id := r.URL.Query().Get("id")
		cats := map[byte]string{'1': "anime", '2': "dorama", '5': "fulcartoon", '6': "cartoon"}
		if id != "" {
			if c, ok := cats[id[0]]; ok {
				return c
			}
		}
		return "other"
	}
	first, _, _ := strings.Cut(strings.TrimPrefix(r.URL.Path, "/"), "/")
	return first
}

func (s *leproductionSite) handler() http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		s.mu.Lock()
		if s.requests == nil {
			s.requests = map[string][]map[string]string{}
		}
		cat := leproductionCategory(r)
		s.requests[cat] = append(s.requests[cat], map[string]string{
			"uri":     r.URL.RequestURI(),
			"accept":  r.Header.Get("Accept"),
			"referer": r.Header.Get("Referer"),
			"cookie":  r.Header.Get("Cookie"),
		})
		phase := s.phase
		held, release := s.held, s.release
		s.mu.Unlock()
		if phase == "hold" {
			held <- struct{}{}
			<-release
			phase = "changed"
		}
		html := func(status int, body string) {
			w.Header().Set("Content-Type", "text/html; charset=utf-8")
			w.WriteHeader(status)
			io.WriteString(w, body)
		}
		path := r.URL.Path
		if path == "/index.php" {
			id := r.URL.Query().Get("id")
			switch {
			case r.URL.Query().Get("do") != "download":
				http.NotFound(w, r)
			case id == "121":
				html(http.StatusOK, `<a class="b" HREF = "magnet:?xt=urn:btih:1210000000000000000000000000000000000121&amp;dn=Header Name">m</a>`)
			case id == "1132":
				html(http.StatusOK, `<a href="magnet:?xt=urn:btih:1132000000000000000000000000000000001132">m</a>`)
			case id == "1112":
				html(http.StatusOK, "<p>magnet:?xt=urn:btih:1112000000000000000000000000000000001112&amp;dn=raw<br></p>")
			case id == "1111" && phase != "normal":
				html(http.StatusNotFound, `<a href="magnet:?xt=urn:btih:1111000000000000000000000000000000001111">m</a>`)
			default:
				html(http.StatusNotFound, "<p>Нет файла</p>")
			}
			return
		}
		lists := map[string]string{
			"/anime/": "list_anime_1.html", "/anime/page/2/": "list_anime_2.html",
			"/anime/page/3/": "list_anime_3.html", "/film/": "list_film_1.html",
			"/fulcartoon/": "list_fulcartoon_1.html", "/cartoon/": "list_cartoon_1.html",
			"/cartoon/page/2/": "list_cartoon_2.html",
		}
		if phase == "broken" {
			lists["/anime/"] = "broken_anime_1.html"
		}
		if name, ok := lists[path]; ok {
			body, _ := s.file(name)
			html(http.StatusOK, body)
			return
		}
		switch path {
		case "/dorama/":
			body, _ := s.file("list_dorama_1.html")
			html(http.StatusNotFound, body)
			return
		case "/serial/":
			w.WriteHeader(http.StatusOK)
			return
		}
		m := leproductionPostRe.FindStringSubmatch(path)
		if m == nil {
			http.NotFound(w, r)
			return
		}
		if m[1] == "1005" {
			w.WriteHeader(http.StatusOK)
			return
		}
		body, ok := "", false
		if phase != "normal" {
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
		switch m[1] {
		case "1004":
			status = http.StatusNotFound
		case "1013":
			status = http.StatusInternalServerError
		}
		html(status, body)
	})
}

func leproductionConfig(host string) app.Config {
	cfg := app.DefaultConfig()
	cfg.Leproduction.Host = host
	cfg.Leproduction.ParseDelay = 0
	cfg.LogParsers = true
	cfg.Leproduction.Log = true
	return cfg
}

// leproductionReply — то, что отдаёт /cron/leproduction/parse. Ошибку Parse
// возвращает только при отмене контекста, а cronCtx запроса не отменяется.
func leproductionReply(res leproduction.ParseResult, err error) map[string]any {
	check(err)
	return map[string]any{
		"code": 200, "status": res.Status, "fetched": res.Fetched, "added": res.Added,
		"updated": res.Updated, "skipped": res.Skipped, "failed": res.Failed,
		"text": fmt.Sprintf("fetched=%d +%d ~%d =%d failed=%d", res.Fetched, res.Added, res.Updated, res.Skipped, res.Failed),
	}
}

func leproductionGolden(fixtures string) map[string]any {
	site := &leproductionSite{fixtures: fixtures, phase: "normal"}
	srv := httptest.NewServer(site.handler())
	defer srv.Close()
	site.host = srv.URL
	work := workDir()
	defer os.RemoveAll(work)

	cfg := leproductionConfig(srv.URL)
	db := filedb.New(cfg, work)
	p := leproduction.New(cfg, db, work)
	ctx := context.Background()
	start := time.Now()

	out := map[string]any{}
	requests := map[string]any{}
	run := func(name, phase string, p *leproduction.Parser, limit int) {
		site.setPhase(phase)
		out[name] = leproductionReply(p.Parse(ctx, limit))
		requests[name] = site.take()
	}

	run("first", "normal", p, 0)
	// disable_trackers не проверяется; «/» в конце хоста отрезается.
	repeat := leproductionConfig(srv.URL + "//")
	repeat.DisableTrackers = []string{"leproduction"}
	run("repeat", "normal", leproduction.New(repeat, db, work), 1)

	edit := func(name, original, url string, fields map[string]any) {
		key := db.KeyDb(name, original)
		b, err := db.OpenRead(key)
		check(err)
		row, ok := b[srv.URL+url]
		if !ok {
			panic("leproduction: no record " + url)
		}
		for k, v := range fields {
			row[k] = v
		}
		check(db.SaveBucket(key, b, time.Now()))
	}
	// magnet из пробела: качается снова.
	edit("Заголовок & Ко", "Заголовок & Ко", "/anime/1002-zagolovok.html?q=480&id=121", map[string]any{"magnet": " "})
	// createTime в базе новее времени прогона — запись 142 без изменений
	// (иначе каждый прогон её обновляет). У неё лишний тип, а бакет пишется
	// из-за 141 (сиды), и типы заменяются на месте.
	edit("Далёкие", "Far Away", "/anime/1004-404.html?q=0&id=142", map[string]any{
		"types": []string{"anime", "extra"}, "createTime": "2999-01-01T00:00:00Z",
	})
	// Отрицательный limit_page — по пейджеру.
	run("changed", "changed", p, -1)

	// Бакет «Каталог / Directory» не читается (на его месте каталог): все
	// записи страницы failed, и бакеты этой страницы не пишутся.
	check(os.MkdirAll(db.PathDb(db.KeyDb("Каталог", "Directory")), 0o755))
	run("broken", "broken", p, 1)

	// Второй прогон, пока первый ждёт ответа: «work».
	site.mu.Lock()
	site.held, site.release = make(chan struct{}), make(chan struct{})
	site.mu.Unlock()
	site.setPhase("hold")
	done := make(chan map[string]any)
	go func() { done <- leproductionReply(p.Parse(ctx, 1)) }()
	<-site.held
	out["busy"] = leproductionReply(p.Parse(ctx, 1))
	site.setPhase("changed")
	close(site.release)
	out["held"] = <-done
	requests["held"] = site.take()

	run("conf", "normal", leproduction.New(leproductionConfig("///"), db, work), 0)
	run("spaced", "normal", leproduction.New(leproductionConfig(" "), db, work), 0)
	run("refused", "normal", leproduction.New(leproductionConfig("http://127.0.0.1:1"), db, work), 0)

	core.FlushParserLogs()
	logRaw, err := os.ReadFile(filepath.Join(work, "log", "leproduction.log"))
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
	out["buckets"], out["index"] = anilibertyDump(db, srv.URL, start)
	// Адрес со схемой заглавными: «HTTP://HOST».
	raw, err = json.Marshal(out)
	check(err)
	var final map[string]any
	upper := "HTTP://" + strings.TrimPrefix(srv.URL, "http://")
	check(json.Unmarshal([]byte(strings.ReplaceAll(string(raw), upper, "HTTP://HOST")), &final))
	return final
}
