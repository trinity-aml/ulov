// Эталон knaben: настоящий Go-парсер обходит поддельный POST /v1. Ответы —
// сырые файлы фикстур <фаза>_<from>.json (нет файла — пустой список); фаза
// full отвечает двумя раздачами на любой from. .torrent — /dl/<имя>.
// %HOST% в фикстурах — адрес сайта, %HOSTPORT% — он же без схемы,
// %BADUTF8% — байты F0 9F 98.
//
// Время записи приходит из API, поэтому дамп маскирует createTime и
// updateTime, только если они не раньше начала прогона, и показывает время
// бакета в индексе.

package main

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"io"
	"math"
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
	"jacred/cron/knaben"
	"jacred/filedb"
)

type knabenSite struct {
	mu        sync.Mutex
	fixtures  string
	host      string
	phase     string
	api       []map[string]string
	downloads []map[string]string
	held      chan struct{}
	release   chan struct{}
}

func (s *knabenSite) file(name string) (string, bool) {
	b, err := os.ReadFile(filepath.Join(s.fixtures, name))
	if err != nil {
		return "", false
	}
	body := strings.ReplaceAll(string(b), "%BADUTF8%", "\xF0\x9F\x98")
	body = strings.ReplaceAll(body, "%HOSTPORT%", strings.TrimPrefix(s.host, "http://"))
	return strings.ReplaceAll(body, "%HOST%", s.host), true
}

func (s *knabenSite) setPhase(p string) {
	s.mu.Lock()
	s.phase = p
	s.mu.Unlock()
}

func (s *knabenSite) take() map[string]any {
	s.mu.Lock()
	defer s.mu.Unlock()
	out := map[string]any{"api": s.api, "downloads": s.downloads}
	if s.api == nil {
		out["api"] = []map[string]string{}
	}
	if s.downloads == nil {
		out["downloads"] = []map[string]string{}
	}
	s.api, s.downloads = nil, nil
	return out
}

// knabenFull — ответ фазы full: две раздачи на любой from.
func knabenFull(from string) string {
	var hits []string
	for _, side := range []string{"A", "B"} {
		hits = append(hits, fmt.Sprintf(`{"title":"Full %s %s","magnetUrl":"magnet:?xt=urn:btih:%x","details":"https://knaben.example/full/%s/%s","categoryId":[3000000],"date":"2022-01-01T00:00:00Z","tracker":"1337x"}`,
			from, side, side+from, from, side))
	}
	return `{"hits":[` + strings.Join(hits, ",") + `]}`
}

func (s *knabenSite) handler() http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if strings.HasPrefix(r.URL.Path, "/dl/") {
			s.serveDownload(w, r)
			return
		}
		raw, err := io.ReadAll(r.Body)
		check(err)
		s.mu.Lock()
		s.api = append(s.api, map[string]string{
			"method":          r.Method,
			"uri":             r.URL.RequestURI(),
			"body":            string(raw),
			"content_type":    r.Header.Get("Content-Type"),
			"accept":          r.Header.Get("Accept"),
			"accept_language": r.Header.Get("Accept-Language"),
			"user_agent":      r.Header.Get("User-Agent"),
			"cookie":          r.Header.Get("Cookie"),
		})
		phase := s.phase
		held, release := s.held, s.release
		s.mu.Unlock()
		if r.URL.Path != "/v1" {
			http.NotFound(w, r)
			return
		}
		var params struct {
			From json.Number `json:"from"`
		}
		dec := json.NewDecoder(bytes.NewReader(raw))
		dec.UseNumber()
		check(dec.Decode(&params))
		from := params.From.String()
		send := func(body string) {
			w.Header().Set("Content-Type", "application/json")
			io.WriteString(w, body)
		}
		switch phase {
		case "full":
			send(knabenFull(from))
		case "hold":
			held <- struct{}{}
			<-release
			send(`{"hits":[]}`)
		case "status429":
			w.WriteHeader(http.StatusTooManyRequests)
			io.WriteString(w, "Too Many Requests")
		case "status503":
			w.WriteHeader(http.StatusServiceUnavailable)
			io.WriteString(w, "busy")
		case "empty":
			w.Header().Set("Content-Type", "application/json")
		case "fail2":
			if from != "0" {
				w.WriteHeader(http.StatusServiceUnavailable)
				io.WriteString(w, "busy")
				return
			}
			body, _ := s.file("fail2_0.json")
			send(body)
		default:
			body, ok := s.file(phase + "_" + from + ".json")
			if !ok {
				body = `{"hits":[]}`
			}
			send(body)
		}
	})
}

func (s *knabenSite) serveDownload(w http.ResponseWriter, r *http.Request) {
	name := strings.TrimPrefix(r.URL.Path, "/dl/")
	s.mu.Lock()
	s.downloads = append(s.downloads, map[string]string{
		"method": r.Method,
		"uri":    r.URL.RequestURI(),
		"accept": r.Header.Get("Accept"),
		"cookie": r.Header.Get("Cookie"),
	})
	s.mu.Unlock()
	switch name {
	case "404":
		http.NotFound(w, r)
	case "503":
		w.WriteHeader(http.StatusServiceUnavailable)
		io.WriteString(w, "busy")
	case "html":
		w.Header().Set("Content-Type", "text/html")
		io.WriteString(w, "<!DOCTYPE html><html><body>Not a torrent</body></html>")
	case "t404":
		w.Header().Set("Content-Type", "application/x-bittorrent")
		w.WriteHeader(http.StatusNotFound)
		io.WriteString(w, "d8:announce13:http://t/annc4:infod6:lengthi1e4:name4:t404ee")
	case "noinfo":
		w.Header().Set("Content-Type", "application/x-bittorrent")
		io.WriteString(w, "d8:announce13:http://t/annce")
	default:
		w.Header().Set("Content-Type", "application/x-bittorrent")
		file := "knaben-" + name + ".mkv"
		fmt.Fprintf(w, "d8:announce13:http://t/annc13:announce-listll13:http://t/anncel17:udp://u.example:1ee4:infod6:lengthi1e4:name%d:%see", len(file), file)
	}
}

func knabenConfig(host string) app.Config {
	cfg := app.DefaultConfig()
	cfg.Knaben.Host = host
	cfg.Knaben.ParseDelay = 0
	cfg.LogParsers = true
	cfg.Knaben.Log = true
	return cfg
}

// knabenReply — то, что отдаёт /cron/knaben/parse: код, тело ответа.
func knabenReply(res knaben.ParseResult, err error) map[string]any {
	if err != nil {
		status := strings.TrimSpace(res.Status)
		if status == "" || status == "ok" {
			status = "error"
		}
		return map[string]any{"code": 500, "error": err.Error(), "status": status}
	}
	return map[string]any{
		"code": 200, "status": res.Status, "fetched": res.Fetched, "added": res.Added,
		"updated": res.Updated, "skipped": res.Skipped, "failed": res.Failed,
		"text": fmt.Sprintf("fetched=%d +%d ~%d =%d failed=%d", res.Fetched, res.Added, res.Updated, res.Skipped, res.Failed),
	}
}

type knabenArgs struct {
	from, size, pages int
	query             string
	hours             int
	orderBy           string
	categories        string
}

// knabenDefaults — параметры обработчика без query-строки.
var knabenDefaults = knabenArgs{size: 300, pages: 1, orderBy: "date"}

func knabenGolden(fixtures string) map[string]any {
	site := &knabenSite{fixtures: fixtures, phase: "normal"}
	srv := httptest.NewServer(site.handler())
	defer srv.Close()
	site.host = srv.URL
	work := workDir()
	defer os.RemoveAll(work)

	cfg := knabenConfig(srv.URL)
	db := filedb.New(cfg, work)
	p := knaben.New(cfg, db)
	ctx := context.Background()
	start := time.Now()

	out := map[string]any{}
	requests := map[string]any{}
	call := func(p *knaben.Parser, a knabenArgs) map[string]any {
		return knabenReply(p.Parse(ctx, a.from, a.size, a.pages, a.query, a.hours, a.orderBy, a.categories))
	}
	run := func(name, phase string, a knabenArgs) {
		site.setPhase(phase)
		out[name] = call(p, a)
		requests[name] = site.take()
	}
	d := knabenDefaults

	run("first", "normal", d)
	run("repeat", "normal", d)
	run("paging", "paging", knabenArgs{10, 2, 3, "  Матрица <&> \u2028 ", 2, " Seeders ", "2001000, 3001000;x"})
	run("pages", "pages", knabenArgs{0, 2, 3, "", 0, "PEERS", "x"})
	run("pages_cap", "full", knabenArgs{5, 2, 11, "", 0, "foo", ";;"})
	run("size_min", "full", knabenArgs{0, 0, 0, "", -3, "", "+5,-7 9"})
	run("size_max", "full", knabenArgs{-3, 301, 1, "", 0, "date", "\t2003000\t"})
	run("from_wrap", "full", knabenArgs{math.MaxInt64 - 1, 2, 2, "", 0, "date", ""})
	run("hours_wrap", "emptyhits", knabenArgs{0, 300, 1, "", 2562047788015216, "date", ""})
	run("hours_max", "emptyhits", knabenArgs{0, 300, 1, "", 2562047788015215, "date", ""})
	run("hours_negwrap", "emptyhits", knabenArgs{0, 300, 1, "", -2562047788015216, "date", ""})
	run("pages_default", "full", knabenArgs{0, 2, 1, "", 0, "date", ""})
	run("query_bytes", "emptyhits", knabenArgs{0, 300, 1, " \u00a0\xff a\xf0\x9f\x98 b\xef\xbf\xbd\x00\"\\ \t", 0, "date", ""})
	run("short", "short", knabenArgs{0, 3, 5, "", 0, "date", ""})
	run("fail2", "fail2", knabenArgs{0, 2, 3, "", 0, "date", ""})

	// У r01 лишний тип: запись без изменений, но бакет пишется из-за r03, и
	// типы заменяются на месте. У t06 magnet пропал: .torrent качается снова.
	repeat := db.KeyDb("Repeat Me", "Repeat Me")
	b, err := db.OpenRead(repeat)
	check(err)
	b["https://knaben.example/d/r01"]["types"] = []string{"serial", "extra"}
	check(db.SaveBucket(repeat, b, time.Now()))
	upper := db.KeyDb("Torrent Upper Scheme", "Torrent Upper Scheme")
	b, err = db.OpenRead(upper)
	check(err)
	b["https://knaben.example/d/t06"]["magnet"] = ""
	check(db.SaveBucket(upper, b, time.Now()))
	run("changed", "changed", d)

	for _, phase := range []string{
		"dupkeys", "duphitsnull", "nulljson", "nullhits", "emptyhits", "badjson", "typeerr",
		"typeerr_deep", "floatint", "bigint", "trailing", "bom", "ws", "html", "array", "empty",
		"status429", "status503",
	} {
		run(phase, phase, d)
	}

	// Второй прогон, пока первый ждёт ответа: «work».
	site.mu.Lock()
	site.held, site.release = make(chan struct{}), make(chan struct{})
	site.mu.Unlock()
	site.setPhase("hold")
	done := make(chan map[string]any)
	go func() { done <- call(p, d) }()
	<-site.held
	out["busy"] = call(p, d)
	close(site.release)
	out["held"] = <-done
	requests["held"] = site.take()

	out["conf"] = call(knaben.New(knabenConfig("  "), db), d)
	site.setPhase("emptyhits")
	out["slash"] = call(knaben.New(knabenConfig(srv.URL+"///"), db), d)
	requests["slash"] = site.take()
	out["refused"] = call(knaben.New(knabenConfig("http://127.0.0.1:1"), db), d)

	core.FlushParserLogs()
	mask := func(s string) string {
		s = strings.ReplaceAll(s, srv.URL, "http://HOST")
		return strings.ReplaceAll(s, strings.TrimPrefix(srv.URL, "http://"), "HOST")
	}
	logRaw, err := os.ReadFile(filepath.Join(work, "log", "knaben.log"))
	check(err)
	logLines := strings.Split(strings.TrimSpace(mask(string(logRaw))), "\n")
	for i, l := range logLines {
		if _, rest, ok := strings.Cut(l, " | "); ok {
			logLines[i] = rest
		}
	}
	sort.Strings(logLines)
	raw, err := json.Marshal(requests)
	check(err)
	var masked map[string]any
	check(json.Unmarshal([]byte(mask(string(raw))), &masked))
	out["requests"] = masked
	out["log"] = logLines
	out["buckets"], out["index"] = anilibertyDump(db, srv.URL, start)
	return out
}
