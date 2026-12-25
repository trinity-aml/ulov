// Эталон megapeer: настоящий Go-парсер обходит поддельный browse.php.
// Страницы списка — синтетика в CP1251 (tests/fixtures/megapeer, %HOST% —
// адрес сайта); страницы раздач сайт строит сам: magnet из номера.
//
// Пауза 30/60/90 с перед каждой страницей списка — пакетная переменная Go,
// и генератор обнуляет её через go:linkname; число пауз после каждого
// прогона берётся из её счётчика. Пустые страницы Go пишет в Data/temp
// относительно рабочего каталога, поэтому генератор переходит в свой
// каталог.

package main

import (
	"context"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"regexp"
	"sort"
	"strings"
	"sync"
	"time"
	_ "unsafe"

	"jacred/app"
	"jacred/core"
	"jacred/cron/megapeer"
	"jacred/filedb"
)

//go:linkname megapeerDelayCycle jacred/cron/megapeer.parseDelayCycle
var megapeerDelayCycle []time.Duration

//go:linkname megapeerDelayIndex jacred/cron/megapeer.parseDelayIndex
var megapeerDelayIndex int32

type megapeerSite struct {
	mu       sync.Mutex
	fixtures string
	host     string
	phase    string
	attempts map[string]int
	requests []map[string]string
	held     chan struct{}
	release  chan struct{}
}

var megapeerTorrentRe = regexp.MustCompile(`^(?:/mp)?/torrent/(\d+)(?:/|$)`)

// megapeerHeaders — заголовки, которые сверяются: у списка свои (Referer,
// sec-fetch-*), у страницы раздачи — обычные.
var megapeerHeaders = []string{
	"Accept", "Accept-Language", "Cookie", "Dnt", "Pragma", "Referer", "Sec-Fetch-Dest",
	"Sec-Fetch-Mode", "Sec-Fetch-Site", "Sec-Fetch-User", "Upgrade-Insecure-Requests", "User-Agent",
}

func (s *megapeerSite) file(name string) ([]byte, bool) {
	b, err := os.ReadFile(filepath.Join(s.fixtures, name))
	if err != nil {
		return nil, false
	}
	return []byte(strings.ReplaceAll(string(b), "%HOST%", s.host)), true
}

func (s *megapeerSite) setPhase(p string) {
	s.mu.Lock()
	s.phase = p
	s.attempts = map[string]int{}
	s.mu.Unlock()
}

func (s *megapeerSite) take() []map[string]string {
	s.mu.Lock()
	defer s.mu.Unlock()
	out := s.requests
	if out == nil {
		out = []map[string]string{}
	}
	s.requests = nil
	return out
}

func (s *megapeerSite) handler() http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		req := map[string]string{"uri": r.URL.RequestURI()}
		for _, h := range megapeerHeaders {
			req[strings.ToLower(h)] = r.Header.Get(h)
		}
		s.mu.Lock()
		s.requests = append(s.requests, req)
		phase := s.phase
		s.attempts[r.URL.RequestURI()]++
		attempt := s.attempts[r.URL.RequestURI()]
		held, release := s.held, s.release
		s.mu.Unlock()
		if phase == "hold" {
			held <- struct{}{}
			<-release
			phase = "normal"
		}
		send := func(status int, body []byte) {
			w.Header().Set("Content-Type", "text/html; charset=windows-1251")
			w.WriteHeader(status)
			w.Write(body)
		}
		if r.URL.Path == "/browse.php" {
			cat, page := r.URL.Query().Get("cat"), r.URL.Query().Get("page")
			switch {
			case phase == "invalid" && cat == "55":
				send(http.StatusServiceUnavailable, []byte("<html>id=\"logo\"</html>"))
				return
			case phase == "invalid" && cat == "57":
				send(http.StatusOK, megapeerCP1251("<html>Подождите</html>"))
				return
			case phase == "broken" && cat == "5":
				// Ещё одна пустая страница раздела, у которого пустая
				// страница уже записана: пишется и она.
				send(http.StatusOK, megapeerCP1251(`<html><div id="logo"></div><p>Пусто снова</p></html>`))
				return
			case phase == "empty" && cat == "76":
				send(http.StatusOK, megapeerCP1251(`<html><div id="logo"></div><p>Пусто</p></html>`))
				return
			case cat == "79" && page == "0" && attempt == 1:
				send(http.StatusOK, megapeerCP1251("<html>Проверка браузера</html>"))
				return
			case cat == "6" && page == "0" && attempt == 1:
				send(http.StatusTooManyRequests, []byte(`<html><div id="logo"></div></html>`))
				return
			}
			body, ok := []byte(nil), false
			if phase == "changed" || phase == "broken" {
				body, ok = s.file(phase + "_" + cat + "_" + page + ".html")
			}
			if !ok {
				body, ok = s.file("browse_" + cat + "_" + page + ".html")
			}
			if !ok {
				body = megapeerCP1251(`<html><div id="logo"></div><p>Ничего не найдено</p></html>`)
				if phase == "broken" {
					// Пустая страница, уже записанная раньше, не переписывается.
					body = megapeerCP1251(`<html><div id="logo"></div><p>Ничего не найдено снова</p></html>`)
				}
			}
			send(http.StatusOK, body)
			return
		}
		m := megapeerTorrentRe.FindStringSubmatch(r.URL.Path)
		if m == nil {
			http.NotFound(w, r)
			return
		}
		id := m[1]
		hash := fmt.Sprintf("%040s", id)
		if phase == "changed" {
			hash = "c" + hash[1:]
		}
		magnet := `<a href="magnet:?xt=urn:btih:` + hash + `&amp;dn=` + id + `&amp;tr=http%3A%2F%2Ft.example%2Fann">magnet</a>`
		switch id {
		case "80104":
			send(http.StatusNotFound, []byte(magnet))
		case "80105":
			send(http.StatusOK, megapeerCP1251("<html>Раздача удалена</html>"))
		case "80106":
			// dn кириллицей в CP1251: страница раздачи перекодируется.
			send(http.StatusOK, megapeerCP1251(`<A HREF="MAGNET:?xt=urn:btih:`+hash+`&amp;dn=Шестой">m</A>`))
		case "80107":
			send(http.StatusOK, []byte(`<a href="magnet:xt=urn:btih:`+hash+`">m</a>`))
		case "80108":
			send(http.StatusInternalServerError, []byte(magnet))
		default:
			send(http.StatusOK, megapeerCP1251("<html><h1>Раздача</h1>"+magnet+"</html>"))
		}
	})
}

// megapeerCP1251 — русский текст тела в CP1251, как отдаёт сайт (только
// а–я и А–Я; Ё в телах сайта нет).
func megapeerCP1251(s string) []byte {
	var out []byte
	for _, r := range s {
		switch {
		case r >= 'а' && r <= 'я':
			out = append(out, byte(r-'а'+0xE0))
		case r >= 'А' && r <= 'Я':
			out = append(out, byte(r-'А'+0xC0))
		case r < 0x80:
			out = append(out, byte(r))
		default:
			panic("megapeerCP1251: " + string(r))
		}
	}
	return out
}

func megapeerConfig(host string) app.Config {
	cfg := app.DefaultConfig()
	cfg.Megapeer.Host = host
	cfg.Megapeer.Cookie = "uid=7; pass=fake"
	cfg.LogParsers = true
	cfg.Megapeer.Log = true
	return cfg
}

// megapeerReply — то, что отдаёт /cron/megapeer/parse. Ошибку Parse
// возвращает только при отмене контекста.
func megapeerReply(res megapeer.ParseResult, err error) map[string]any {
	check(err)
	return map[string]any{
		"code": 200, "status": res.Status, "fetched": res.Fetched, "added": res.Added,
		"updated": res.Updated, "skipped": res.Skipped, "failed": res.Failed,
		"by_category": res.PerCategory,
		"text":        fmt.Sprintf("fetched=%d +%d ~%d =%d failed=%d", res.Fetched, res.Added, res.Updated, res.Skipped, res.Failed),
	}
}

// megapeerSession — файл сессии домена 127.0.0.1 без времени получения.
func megapeerSession(work string) any {
	raw, err := os.ReadFile(filepath.Join(work, "cookie", "127.0.0.1.json"))
	if err != nil {
		return "missing"
	}
	var v map[string]any
	check(json.Unmarshal(raw, &v))
	for _, k := range []string{"flare_obtained", "updated", "saved"} {
		if _, ok := v[k]; ok {
			v[k] = "<time>"
		}
	}
	return v
}

func megapeerGolden(fixtures string) map[string]any {
	fixtures, err := filepath.Abs(fixtures)
	check(err)
	megapeerDelayCycle = []time.Duration{0, 0, 0}
	saved := time.Local
	jerusalem, err := time.LoadLocation("Asia/Jerusalem")
	check(err)
	time.Local = jerusalem
	defer func() { time.Local = saved }()

	site := &megapeerSite{fixtures: fixtures, phase: "normal", attempts: map[string]int{}}
	srv := httptest.NewServer(site.handler())
	defer srv.Close()
	site.host = srv.URL
	work := workDir()
	defer os.RemoveAll(work)
	// Пустые страницы — в Data/temp рабочего каталога.
	cwd, err := os.Getwd()
	check(err)
	check(os.Chdir(work))
	defer os.Chdir(cwd)

	cfg := megapeerConfig(srv.URL)
	db := filedb.New(cfg, work)
	p := megapeer.New(cfg, db)
	ctx := context.Background()
	start := time.Now()

	out := map[string]any{}
	requests := map[string]any{}
	pauses := map[string]any{}
	last := megapeerDelayIndex
	run := func(name, phase string, p *megapeer.Parser, maxpage int) {
		site.setPhase(phase)
		out[name] = megapeerReply(p.Parse(ctx, maxpage))
		requests[name] = site.take()
		pauses[name] = megapeerDelayIndex - last
		last = megapeerDelayIndex
	}

	run("first", "normal", p, 1)
	// Со второй страницы раздела — пустая страница списка: она пишется в
	// Data/temp один раз на раздел и страницу.
	run("pages", "normal", p, 3)
	run("repeat", "normal", p, 0)

	edit := func(name, original, url string, fields map[string]any) {
		key := db.KeyDb(name, original)
		b, err := db.OpenRead(key)
		check(err)
		row, ok := b[srv.URL+url]
		if !ok {
			panic("megapeer: no record " + url)
		}
		for k, v := range fields {
			row[k] = v
		}
		check(db.SaveBucket(key, b, time.Now()))
	}
	// Пробел в конце названия: после обрезки оно то же, magnet не качается.
	edit("Третий", "", "/torrent/80103", map[string]any{"title": "Третий (2022) [Расширенная] "})
	// magnet из пробелов: качается снова.
	edit("Фильм", "", "/torrent/79101", map[string]any{"magnet": "  "})
	run("changed", "changed", p, 1)

	// Хост сменился (список — через alias): записи находятся по номеру и
	// переезжают на новый адрес.
	moved := megapeerConfig(" " + srv.URL + "/mp")
	moved.Megapeer.Alias = " " + srv.URL + "/ "
	run("moved", "normal", megapeer.New(moved, db), 1)

	// Годная страница без раздач (раздел 76) сессию браузера не трогает.
	seedFlare(work, "127.0.0.1", "cf_clearance=abc", "Mozilla/5.0 seeded")
	run("empty", "empty", megapeer.New(cfg, db), 1)
	core.FlushSessionStore()
	out["session_after_empty"] = megapeerSession(work)

	// Ни одной годной страницы в разделах 55 (503) и 57 (без id="logo"):
	// сессия браузера домена сбрасывается.
	run("invalid", "invalid", megapeer.New(cfg, db), 1)
	core.FlushSessionStore()
	out["session_after_invalid"] = megapeerSession(work)

	// Бакет «Сломанный / Broken» не читается (на его месте каталог, а в
	// кэше его нет): раздел 80 обрывается, и записи его страницы — тоже.
	check(os.MkdirAll(db.PathDb(db.KeyDb("Сломанный", "Broken")), 0o755))
	run("broken", "broken", p, 3)

	// Лишний тип у записи, бакет которой пишется из-за соседней (у 80101
	// другие сиды): заменяется на месте.
	edit("Первый", "First", "/torrent/80112", map[string]any{"types": []any{"movie", "serial"}})
	edit("Первый", "First", "/torrent/80101", map[string]any{"sid": 99})
	// Старые даты: список даёт createTime новее, updateTime остаётся, и он —
	// время бакета.
	edit("Сериал четыре", "", "/torrent/6104", map[string]any{"createTime": "2001-01-01T00:00:00Z", "updateTime": "2002-01-01T00:00:00Z"})

	// Второй прогон, пока первый ждёт ответа: «work».
	site.mu.Lock()
	site.held, site.release = make(chan struct{}), make(chan struct{})
	site.mu.Unlock()
	site.setPhase("hold")
	done := make(chan map[string]any)
	go func() { done <- megapeerReply(p.Parse(ctx, 1)) }()
	<-site.held
	out["busy"] = megapeerReply(p.Parse(ctx, 1))
	site.setPhase("normal")
	close(site.release)
	out["held"] = <-done
	requests["held"] = site.take()
	pauses["held"] = megapeerDelayIndex - last
	last = megapeerDelayIndex

	disabled := megapeerConfig(srv.URL)
	disabled.DisableTrackers = []string{"rutor", " MegaPeer "}
	run("disabled", "normal", megapeer.New(disabled, db), 1)
	run("conf", "normal", megapeer.New(megapeerConfig("  "), db), 1)
	run("refused", "normal", megapeer.New(megapeerConfig("http://127.0.0.1:1"), db), 1)

	core.FlushParserLogs()
	logRaw, err := os.ReadFile(filepath.Join(work, "log", "megapeer.log"))
	check(err)
	logLines := strings.Split(strings.TrimSpace(strings.ReplaceAll(string(logRaw), srv.URL, "http://HOST")), "\n")
	for i, l := range logLines {
		if _, rest, ok := strings.Cut(l, " | "); ok {
			logLines[i] = rest
		}
	}
	sort.Strings(logLines)
	dumps := map[string]string{}
	entries, _ := os.ReadDir(filepath.Join(work, "Data", "temp"))
	for _, e := range entries {
		b, err := os.ReadFile(filepath.Join(work, "Data", "temp", e.Name()))
		check(err)
		dumps[e.Name()] = string(b)
	}
	out["requests"] = requests
	out["pauses"] = pauses
	out["log"] = logLines
	out["dumps"] = dumps
	out["buckets"], out["index"] = anilibertyDump(db, srv.URL, start)
	raw, err := json.Marshal(out)
	check(err)
	var final map[string]any
	check(json.Unmarshal([]byte(strings.ReplaceAll(string(raw), srv.URL, "http://HOST")), &final))
	return final
}
