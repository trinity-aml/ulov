// Эталон aniliberty: настоящий Go-парсер обходит поддельный
// /api/v1/anime/torrents. Ответы — сырые файлы фикстур; сайт выбирает файл
// по фазе и номеру страницы. %BADUTF8% заменяется негодными байтами UTF-8.
//
// Время записи приходит из API, поэтому дамп маскирует createTime и
// updateTime, только если они не раньше начала прогона, и показывает время
// бакета в индексе (fileTime парсера).

package main

import (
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
	"jacred/cron/aniliberty"
	"jacred/filedb"
)

type anilibertySite struct {
	mu       sync.Mutex
	fixtures string
	phase    string
	requests []map[string]string
	held     chan struct{}
	release  chan struct{}
}

func (s *anilibertySite) file(name string) string {
	body := readFixture(s.fixtures, name)
	return strings.ReplaceAll(body, "%BADUTF8%", "\xF0\x9F\x98")
}

func (s *anilibertySite) setPhase(p string) {
	s.mu.Lock()
	s.phase = p
	s.mu.Unlock()
}

func (s *anilibertySite) take() []map[string]string {
	s.mu.Lock()
	defer s.mu.Unlock()
	out := s.requests
	if out == nil {
		out = []map[string]string{}
	}
	s.requests = nil
	return out
}

func (s *anilibertySite) handler() http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		s.mu.Lock()
		s.requests = append(s.requests, map[string]string{
			"uri":    r.URL.RequestURI(),
			"accept": r.Header.Get("Accept"),
			"cookie": r.Header.Get("Cookie"),
		})
		phase := s.phase
		held, release := s.held, s.release
		s.mu.Unlock()
		if r.URL.Path != "/api/v1/anime/torrents" {
			http.NotFound(w, r)
			return
		}
		page := r.URL.Query().Get("page")
		send := func(name string) {
			w.Header().Set("Content-Type", "application/json")
			io.WriteString(w, s.file(name))
		}
		switch phase {
		case "normal":
			switch page {
			case "1", "2", "3":
				send("p" + page + ".json")
			default:
				send("emptydata.json")
			}
		case "gap":
			switch page {
			case "1":
				send("gap1.json")
			case "3":
				send("gap3.json")
			default:
				send("emptydata.json")
			}
		case "fail2":
			if page == "1" {
				send("fail2_1.json")
				return
			}
			w.WriteHeader(http.StatusServiceUnavailable)
			io.WriteString(w, "busy")
		case "hold":
			held <- struct{}{}
			<-release
			send("emptydata.json")
		case "status503":
			w.WriteHeader(http.StatusServiceUnavailable)
			io.WriteString(w, "busy")
		case "status404":
			http.NotFound(w, r)
		case "empty":
			w.Header().Set("Content-Type", "application/json")
		default:
			send(phase + ".json")
		}
	})
}

func anilibertyConfig(host string) app.Config {
	cfg := app.DefaultConfig()
	cfg.Aniliberty.Host = host
	cfg.Aniliberty.Alias = ""
	cfg.Aniliberty.ParseDelay = 0
	cfg.LogParsers = true
	cfg.Aniliberty.Log = true
	return cfg
}

// anilibertyReply — то, что отдаёт /cron/aniliberty/parse: код, тело ответа.
func anilibertyReply(res aniliberty.ParseResult, err error) map[string]any {
	if err != nil {
		status := strings.TrimSpace(res.Status)
		if status == "" || status == "ok" {
			status = "error"
		}
		return map[string]any{"code": 500, "error": err.Error(), "status": status}
	}
	return map[string]any{
		"code": 200, "status": res.Status, "parsed": res.Parsed, "added": res.Added,
		"updated": res.Updated, "skipped": res.Skipped, "failed": res.Failed,
		"lastPage": res.LastPage,
		"text":     fmt.Sprintf("parsed=%d +%d ~%d =%d failed=%d", res.Parsed, res.Added, res.Updated, res.Skipped, res.Failed),
	}
}

// anilibertyMaskTime — время не раньше начала прогона становится «<now>».
func anilibertyMaskTime(v string, start time.Time) string {
	if t, err := time.Parse(time.RFC3339Nano, v); err == nil && !t.Before(start) {
		return "<now>"
	}
	return v
}

func anilibertyDump(db *filedb.DB, srvURL string, start time.Time) (map[string]any, map[string]string) {
	buckets := map[string]any{}
	index := map[string]string{}
	for key, info := range db.MasterEntries() {
		index[key] = anilibertyMaskTime(info.UpdateTime.UTC().Format(time.RFC3339Nano), start)
		b, err := db.OpenReadNoCache(key)
		check(err)
		raw, err := json.Marshal(b)
		check(err)
		var rows map[string]map[string]any
		check(json.Unmarshal([]byte(strings.ReplaceAll(string(raw), srvURL, "http://HOST")), &rows))
		for _, row := range rows {
			for _, k := range []string{"createTime", "updateTime"} {
				if v, ok := row[k].(string); ok {
					row[k] = anilibertyMaskTime(v, start)
				}
			}
			sortMapOrdered(row)
		}
		buckets[key] = rows
	}
	return buckets, index
}

func anilibertyGolden(fixtures string) map[string]any {
	site := &anilibertySite{fixtures: fixtures, phase: "normal"}
	srv := httptest.NewServer(site.handler())
	defer srv.Close()
	work := workDir()
	defer os.RemoveAll(work)

	cfg := anilibertyConfig(srv.URL)
	db := filedb.New(cfg, work)
	p := aniliberty.New(cfg, db)
	ctx := context.Background()
	start := time.Now()

	out := map[string]any{}
	requests := map[string]any{}
	run := func(name, phase string, from, to int) {
		site.setPhase(phase)
		out[name] = anilibertyReply(p.Parse(ctx, from, to))
		requests[name] = site.take()
	}

	run("first", "normal", 0, 0)
	run("repeat", "normal", 1, 1)
	run("range", "normal", 1, 5)
	run("reverse", "normal", 3, 2)
	run("from_only", "normal", 2, 0)
	run("to_only", "normal", 0, 2)
	run("negative", "normal", -1, -5)
	run("nometa", "nometa", 1, 3)
	run("nullmeta", "nullmeta", 1, 2)
	run("shrink", "shrink", 1, 5)
	run("lowlast", "lowlast", 3, 5)
	run("gap", "gap", 1, 5)
	run("fail2", "fail2", 1, 3)
	// Последние страницы int64: обход кончается на MaxInt64 без переполнения.
	run("maxpage", "normal", math.MaxInt64, 0)
	run("maxrange", "normal", math.MaxInt64-1, math.MaxInt64)
	// У h02 лишний тип: запись без изменений, но бакет пишется из-за h01, и
	// типы заменяются на месте.
	naruto := db.KeyDb("Наруто", "Naruto")
	b, err := db.OpenRead(naruto)
	check(err)
	b[srv.URL+"/anime/releases/release/naruto?hash=h02"]["types"] = []string{"anime", "serial", "extra"}
	check(db.SaveBucket(naruto, b, time.Now()))
	// У h20 updateTime в макете с пробелом: смена сидов его не трогает, и
	// время бакета читается из него.
	minus := db.KeyDb("Минус ноль", "Minus Zero")
	b, err = db.OpenRead(minus)
	check(err)
	b[srv.URL+"/anime/releases/release/h20?hash=h20"]["updateTime"] = "2023-06-01 12:00:00"
	check(db.SaveBucket(minus, b, time.Now()))
	// У h04 оригинала нет: его место занимает имя, и старый оригинал
	// перезаписывается.
	russian := db.KeyDb("Только русское", "Только русское")
	b, err = db.OpenRead(russian)
	check(err)
	b[srv.URL+"/anime/releases/release/h04?hash=h04"]["originalname"] = "Старое имя"
	check(db.SaveBucket(russian, b, time.Now()))
	run("changed", "changed", 0, 0)
	run("dupdata", "dupdata", 0, 0)
	for _, phase := range []string{
		"dupnull", "badjson", "typeerr", "typeerr_deep", "floatint", "expint", "bigint",
		"strmeta", "strval", "nulljson", "nulldata", "emptydata", "ws", "empty",
		"trailing", "bom", "status503", "status404",
	} {
		run(phase, phase, 0, 0)
	}

	// Второй прогон, пока первый ждёт ответа: «work».
	site.mu.Lock()
	site.held, site.release = make(chan struct{}), make(chan struct{})
	site.mu.Unlock()
	site.setPhase("hold")
	done := make(chan map[string]any)
	go func() { done <- anilibertyReply(p.Parse(ctx, 0, 0)) }()
	<-site.held
	out["busy"] = anilibertyReply(p.Parse(ctx, 0, 0))
	close(site.release)
	out["held"] = <-done
	requests["held"] = site.take()

	disabled := anilibertyConfig(srv.URL)
	disabled.DisableTrackers = []string{"rutor", "  AniLiberty "}
	out["disabled"] = anilibertyReply(aniliberty.New(disabled, db).Parse(ctx, 0, 0))
	out["conf"] = anilibertyReply(aniliberty.New(anilibertyConfig("  /  "), db).Parse(ctx, 0, 0))
	site.setPhase("normal")
	out["slash"] = anilibertyReply(aniliberty.New(anilibertyConfig(" "+srv.URL+"// "), db).Parse(ctx, 3, 3))
	requests["slash"] = site.take()
	out["refused"] = anilibertyReply(aniliberty.New(anilibertyConfig("http://127.0.0.1:1"), db).Parse(ctx, 0, 0))

	core.FlushParserLogs()
	logRaw, err := os.ReadFile(filepath.Join(work, "log", "aniliberty.log"))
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
	return out
}
