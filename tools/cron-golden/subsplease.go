package main

// subsplease: настоящий парсер обходит снимки latest/schedule/show и небольшой
// синтетический каталог. Фазы сервера дают повторный обход с обновлением,
// проверяют default/max/reset и по одному разу проводят парсер через 5xx,
// пустой JSON, битый JSON и оборванное соединение. Тот же сайт повторён в
// crates/cron/tests/subsplease.rs.

import (
	"context"
	"encoding/json"
	"fmt"
	"io"
	"log"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"time"

	"jacred/app"
	"jacred/cron/subsplease"
	"jacred/filedb"
)

type subspleasePhase int

const (
	subspleaseLatestOld subspleasePhase = iota
	subspleaseLatestNew
	subspleaseLatestClamp
	subspleaseLatestFirstHTTP503
	subspleaseLatestFirstMalformed
	subspleaseLatestLateHTTP503
	subspleaseLatestLateMalformed
	subspleaseLatestEmptyPage
	subspleaseLatestFirstLimitReached
	subspleaseShowsOld
	subspleaseShowsNew
	subspleaseShowsScheduleHTTP503
	subspleaseShowsIndexHTTP503
	subspleaseShowsNoSID
	subspleaseShowsAPIHTTP503
	subspleaseShowsAPILimitReached
	subspleaseShowsEmptyCatalog
	subspleaseLatestFirstHTTP404
)

type subspleaseRequestCounts struct {
	Latest      int64
	LatestPages []string
	Schedule    int64
	Index       int64
	ShowPage    int64
	ShowAPI     int64
}

func (c subspleaseRequestCounts) mapValue() map[string]any {
	latestPages := append([]string{}, c.LatestPages...)
	return map[string]any{
		"latest":       c.Latest,
		"latest_pages": latestPages,
		"schedule":     c.Schedule,
		"index":        c.Index,
		"show_page":    c.ShowPage,
		"show_api":     c.ShowAPI,
	}
}

type subspleaseSite struct {
	mu       sync.Mutex
	phase    subspleasePhase
	requests subspleaseRequestCounts
	// accept — заголовок Accept первого запроса каждого вида.
	accept map[string]string
}

func (s *subspleaseSite) noteAccept(kind string, r *http.Request) {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.accept == nil {
		s.accept = map[string]string{}
	}
	if _, ok := s.accept[kind]; !ok {
		s.accept[kind] = r.Header.Get("Accept")
	}
}

func (s *subspleaseSite) setPhase(phase subspleasePhase) {
	s.mu.Lock()
	s.phase = phase
	s.mu.Unlock()
}

func (s *subspleaseSite) currentPhase() subspleasePhase {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.phase
}

func (s *subspleaseSite) count(kind string) {
	s.mu.Lock()
	defer s.mu.Unlock()
	switch kind {
	case "schedule":
		s.requests.Schedule++
	case "index":
		s.requests.Index++
	case "show_page":
		s.requests.ShowPage++
	case "show_api":
		s.requests.ShowAPI++
	default:
		panic("unknown subsplease request kind: " + kind)
	}
}

func (s *subspleaseSite) countLatest(page string) {
	s.mu.Lock()
	s.requests.Latest++
	s.requests.LatestPages = append(s.requests.LatestPages, page)
	s.mu.Unlock()
}

func (s *subspleaseSite) takeRequests() map[string]any {
	s.mu.Lock()
	got := s.requests
	s.requests = subspleaseRequestCounts{}
	s.mu.Unlock()
	return got.mapValue()
}

// subspleaseLatestBody adds two controlled releases from the synthetic
// fixture to the real latest capture. Stable is unchanged on the second run;
// Mutable keeps its URL but gets a different magnet, so one is skipped and
// the other updated.
func subspleaseLatestBody(snapshot, synthetic string, updated bool) string {
	var root map[string]json.RawMessage
	check(json.Unmarshal([]byte(snapshot), &root))
	hash, size := "2222222222222222222222222222222222222222", int64(3<<30)
	if updated {
		hash, size = "3333333333333333333333333333333333333333", size+1
	}
	synthetic = strings.NewReplacer(
		"%MUTABLE_HASH%", hash,
		"%MUTABLE_SIZE%", fmt.Sprint(size),
	).Replace(synthetic)
	var added map[string]json.RawMessage
	check(json.Unmarshal([]byte(synthetic), &added))
	for key, value := range added {
		root[key] = value
	}

	body, err := json.Marshal(root)
	check(err)
	return string(body)
}

func subspleaseIndexBody(snapshot, synthetic string) string {
	var b strings.Builder
	b.WriteString(snapshot)
	b.WriteByte('\n')
	b.WriteString(synthetic)
	return b.String()
}

func subspleaseUpdatedShow(body string) string {
	const oldSize = "xl=16444053233"
	if strings.Count(body, oldSize) != 1 {
		check(fmt.Errorf("show fixture contains %d occurrences of %q, want 1", strings.Count(body, oldSize), oldSize))
	}
	return strings.Replace(body, oldSize, "xl=16444053234", 1)
}

func subspleaseMiniSchedule(slug string) string {
	body, err := json.Marshal(map[string]any{
		"schedule": map[string]any{
			"Monday": []map[string]string{{"page": slug}},
		},
	})
	check(err)
	return string(body)
}

func subspleaseMiniIndex(slug string) string {
	return fmt.Sprintf(`<a href="/shows/%s/">show</a>`, slug)
}

func subspleaseServer(fixtures string, site *subspleaseSite) *httptest.Server {
	syntheticLatest := readFixture(fixtures, "synthetic_latest.json")
	latestOld := subspleaseLatestBody(readFixture(fixtures, "latest.json"), syntheticLatest, false)
	latestNew := subspleaseLatestBody(readFixture(fixtures, "latest.json"), syntheticLatest, true)
	schedule := readFixture(fixtures, "schedule.json")
	index := subspleaseIndexBody(readFixture(fixtures, "shows_index.html"), readFixture(fixtures, "synthetic_shows.html"))
	showPage := readFixture(fixtures, "show_page_sid96.html")
	showOld := readFixture(fixtures, "show_sid96.json")
	showNew := subspleaseUpdatedShow(showOld)

	write := func(w http.ResponseWriter, contentType, body string) {
		w.Header().Set("Content-Type", contentType)
		_, _ = io.WriteString(w, body)
	}

	mux := http.NewServeMux()
	mux.HandleFunc("/api/", func(w http.ResponseWriter, r *http.Request) {
		if r.Method != http.MethodGet || r.URL.Query().Get("tz") != "UTC" {
			http.NotFound(w, r)
			return
		}
		switch r.URL.Query().Get("f") {
		case "latest":
			page := r.URL.Query().Get("p")
			if page == "" {
				page = "0"
			}
			site.countLatest(page)
			site.noteAccept("latest", r)
			phase := site.currentPhase()
			switch {
			case phase == subspleaseLatestFirstHTTP404:
				http.NotFound(w, r)
			case phase == subspleaseLatestFirstHTTP503:
				w.WriteHeader(http.StatusServiceUnavailable)
				write(w, "application/json", latestNew)
			case phase == subspleaseLatestFirstMalformed:
				write(w, "application/json", "{")
			case phase == subspleaseLatestFirstLimitReached:
				write(w, "application/json", `{"status":"limit_reached"}`)
			case phase == subspleaseLatestLateHTTP503 && page == "1":
				w.WriteHeader(http.StatusServiceUnavailable)
				write(w, "application/json", latestNew)
			case phase == subspleaseLatestLateMalformed && page == "1":
				write(w, "application/json", "{")
			case phase == subspleaseLatestEmptyPage && page == "1":
				write(w, "application/json", "[]")
			case phase == subspleaseLatestOld:
				write(w, "application/json", latestOld)
			default:
				write(w, "application/json", latestNew)
			}
		case "schedule":
			site.count("schedule")
			site.noteAccept("schedule", r)
			phase := site.currentPhase()
			switch phase {
			case subspleaseShowsScheduleHTTP503:
				w.WriteHeader(http.StatusServiceUnavailable)
				write(w, "application/json", subspleaseMiniSchedule("schedule-only"))
			case subspleaseShowsIndexHTTP503:
				write(w, "application/json", subspleaseMiniSchedule("index-only"))
			case subspleaseShowsNoSID:
				write(w, "application/json", subspleaseMiniSchedule("no-sid"))
			case subspleaseShowsAPIHTTP503:
				write(w, "application/json", subspleaseMiniSchedule("api-error"))
			case subspleaseShowsAPILimitReached:
				write(w, "application/json", subspleaseMiniSchedule("rate-limited"))
			case subspleaseShowsEmptyCatalog:
				write(w, "application/json", `{"schedule":{}}`)
			default:
				write(w, "application/json", schedule)
			}
		case "show":
			site.count("show_api")
			site.noteAccept("show_api", r)
			switch r.URL.Query().Get("sid") {
			case "96":
				body := showOld
				if site.currentPhase() == subspleaseShowsNew {
					body = showNew
				}
				write(w, "application/json", body)
			case "9001":
				// An empty JSON response is a successful show with no rows.
				write(w, "application/json", "")
			case "9002":
				write(w, "application/json", "{")
			case "3000":
				write(w, "application/json", "[]")
			case "9003":
				write(w, "application/json", "[]")
			case "9100":
				w.WriteHeader(http.StatusServiceUnavailable)
				write(w, "application/json", showOld)
			case "9101":
				write(w, "application/json", `{"status":"limit_reached"}`)
			default:
				http.NotFound(w, r)
			}
		default:
			http.NotFound(w, r)
		}
	})
	mux.HandleFunc("/shows/", func(w http.ResponseWriter, r *http.Request) {
		if r.Method != http.MethodGet {
			http.NotFound(w, r)
			return
		}
		if r.URL.Path == "/shows/" {
			site.count("index")
			site.noteAccept("index", r)
			switch site.currentPhase() {
			case subspleaseShowsScheduleHTTP503:
				write(w, "text/html; charset=utf-8", subspleaseMiniIndex("catalog-only"))
			case subspleaseShowsIndexHTTP503:
				w.WriteHeader(http.StatusServiceUnavailable)
				write(w, "text/html; charset=utf-8", subspleaseMiniIndex("index-only"))
			case subspleaseShowsEmptyCatalog, subspleaseShowsNoSID, subspleaseShowsAPIHTTP503, subspleaseShowsAPILimitReached:
				write(w, "text/html; charset=utf-8", "")
			default:
				write(w, "text/html; charset=utf-8", index)
			}
			return
		}

		slug := strings.TrimSuffix(strings.TrimPrefix(r.URL.Path, "/shows/"), "/")
		if slug == "" || r.URL.Path != "/shows/"+slug+"/" {
			http.NotFound(w, r)
			return
		}
		if slug == "kore-kaite-shine" {
			// Do not count aborted requests: net/http and hyper retry transport
			// failures differently, while the parser sees one failed show.
			panic(http.ErrAbortHandler)
		}
		site.count("show_page")
		site.noteAccept("show_page", r)
		switch slug {
		case "link-click-s3":
			write(w, "text/html; charset=utf-8", showPage)
		case "tensei-shitara-slime-datta-ken-s4":
			w.WriteHeader(http.StatusServiceUnavailable)
			write(w, "text/html; charset=utf-8", `<table id="show-release-table" sid="9003">`)
		case "nige-jouzu-no-wakagimi-s2":
			write(w, "text/html; charset=utf-8", `<table id="show-release-table" sid="9001">`)
		case "hell-mode-s2":
			write(w, "text/html; charset=utf-8", `<table sid="9002" id="show-release-table">`)
		case "no-sid":
			write(w, "text/html; charset=utf-8", "<html>missing sid</html>")
		case "api-error":
			write(w, "text/html; charset=utf-8", `<table id="show-release-table" sid="9100">`)
		case "rate-limited":
			write(w, "text/html; charset=utf-8", `<table id="show-release-table" sid="9101">`)
		default:
			// Every other schedule/catalogue row is a cheap successful empty
			// show. This advances the checkpoint cursor without filling the DB.
			write(w, "text/html; charset=utf-8", `<table id="show-release-table" sid="3000">`)
		}
	})
	return httptest.NewServer(mux)
}

func subspleaseResponse(res subsplease.ParseResult, err error, srvURL string) map[string]any {
	if err != nil {
		status := strings.TrimSpace(res.Status)
		if status == "" || status == "ok" {
			status = "error"
		}
		message := strings.ReplaceAll(err.Error(), srvURL, "http://HOST")
		if at := strings.Index(message, "decode latest:"); at >= 0 {
			message = message[:at] + "decode latest: <decode error>"
		}
		return map[string]any{
			"error":  message,
			"status": status,
		}
	}
	return map[string]any{
		"status":  res.Status,
		"fetched": res.Fetched,
		"added":   res.Added,
		"updated": res.Updated,
		"skipped": res.Skipped,
		"failed":  res.Failed,
		"text": fmt.Sprintf("fetched=%d +%d ~%d =%d failed=%d",
			res.Fetched, res.Added, res.Updated, res.Skipped, res.Failed),
	}
}

func subspleaseStateAfter(work string) map[string]any {
	const name = "temp/subsplease_shows.json"
	raw, err := os.ReadFile(filepath.Join(work, filepath.FromSlash(name)))
	if os.IsNotExist(err) {
		return map[string]any{name: "<missing>"}
	}
	check(err)
	var state map[string]any
	check(json.Unmarshal(raw, &state))
	if value, ok := state["updatedAt"].(string); ok && value != "" {
		state["updatedAt"] = "<now>"
	}
	if shows, ok := state["shows"].(map[string]any); ok {
		for _, rawEntry := range shows {
			entry, ok := rawEntry.(map[string]any)
			if !ok {
				continue
			}
			if value, ok := entry["lastFetched"].(string); ok && value != "" {
				entry["lastFetched"] = "<now>"
			}
		}
	}
	return map[string]any{name: state}
}

func subspleaseGolden(fixtures string) map[string]any {
	site := &subspleaseSite{}
	srv := subspleaseServer(fixtures, site)
	defer srv.Close()
	// Оборванное соединение нарочно; httptest не должен печатать его стек.
	srv.Config.ErrorLog = log.New(io.Discard, "", 0)

	work := workDir()
	defer os.RemoveAll(work)
	check(os.MkdirAll(filepath.Join(work, "temp"), 0o755))
	cfg := app.DefaultConfig()
	cfg.SubsPlease.Host = srv.URL
	cfg.SubsPlease.ParseDelay = 0
	db := filedb.New(cfg, work)
	p := subsplease.New(cfg, db, work)
	ctx := context.Background()
	start := time.Now()

	requests := map[string]any{}
	files := map[string]any{}
	runParse := func(name string, phase subspleasePhase, pages int) map[string]any {
		site.setPhase(phase)
		res, err := p.Parse(ctx, pages)
		requests[name] = site.takeRequests()
		files[name] = subspleaseStateAfter(work)
		return subspleaseResponse(res, err, srv.URL)
	}
	runShows := func(name string, phase subspleasePhase, limit int, reset bool) map[string]any {
		site.setPhase(phase)
		res, err := p.ParseShows(ctx, limit, reset)
		requests[name] = site.takeRequests()
		files[name] = subspleaseStateAfter(work)
		return subspleaseResponse(res, err, srv.URL)
	}

	responses := map[string]any{}
	// These are the values the Go HTTP handlers pass when query parameters
	// are absent. The Rust test invokes the corresponding routes without them.
	responses["parse_default"] = runParse("parse_default", subspleaseLatestOld, 2)
	responses["parse_pages"] = runParse("parse_pages", subspleaseLatestNew, 3)
	// 51 is clamped to 50; non-empty responses ensure every allowed page is hit.
	responses["parse_max"] = runParse("parse_max", subspleaseLatestClamp, 51)
	responses["parse_first_http"] = runParse("parse_first_http", subspleaseLatestFirstHTTP503, 2)
	responses["parse_first_malformed"] = runParse("parse_first_malformed", subspleaseLatestFirstMalformed, 2)
	responses["parse_first_limit"] = runParse("parse_first_limit", subspleaseLatestFirstLimitReached, 2)
	responses["parse_late_http"] = runParse("parse_late_http", subspleaseLatestLateHTTP503, 3)
	responses["parse_late_malformed"] = runParse("parse_late_malformed", subspleaseLatestLateMalformed, 3)
	responses["parse_empty_page"] = runParse("parse_empty_page", subspleaseLatestEmptyPage, 3)
	responses["parse_first_404"] = runParse("parse_first_404", subspleaseLatestFirstHTTP404, 2)

	responses["parseshows_default"] = runShows("parseshows_default", subspleaseShowsOld, 50, false)
	responses["parseshows_continue"] = runShows("parseshows_continue", subspleaseShowsOld, 5, false)
	responses["parseshows_reset"] = runShows("parseshows_reset", subspleaseShowsNew, 5, true)
	responses["parseshows_schedule_http"] = runShows("parseshows_schedule_http", subspleaseShowsScheduleHTTP503, 1, true)
	responses["parseshows_index_http"] = runShows("parseshows_index_http", subspleaseShowsIndexHTTP503, 1, true)
	responses["parseshows_no_sid"] = runShows("parseshows_no_sid", subspleaseShowsNoSID, 1, true)
	responses["parseshows_api_http"] = runShows("parseshows_api_http", subspleaseShowsAPIHTTP503, 1, true)
	responses["parseshows_api_limit"] = runShows("parseshows_api_limit", subspleaseShowsAPILimitReached, 1, true)
	responses["parseshows_empty_catalog"] = runShows("parseshows_empty_catalog", subspleaseShowsEmptyCatalog, 1, true)
	// Курсор за концом каталога (каталог сократился) — обход с начала.
	check(os.WriteFile(filepath.Join(work, "temp", "subsplease_shows.json"), []byte(`{"cursor": 9999}`), 0o644))
	responses["parseshows_cursor_beyond"] = runShows("parseshows_cursor_beyond", subspleaseShowsOld, 1, false)

	check(db.SaveChangesToFileNow())
	site.mu.Lock()
	accept := site.accept
	site.mu.Unlock()
	result := map[string]any{
		"accept":   accept,
		"requests": requests,
		"files":    files,
		"buckets":  dumpBuckets(db, srv.URL, start),
	}
	for name, response := range responses {
		result[name] = response
	}
	return result
}
