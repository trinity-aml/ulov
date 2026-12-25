package main

// Эталон lostfilm: настоящий Go-парсер обходит поддельный сайт с синтетикой
// (crates/cron/tests/fixtures/lostfilm) по тем же прогонам, что и
// crates/cron/tests/lostfilm.rs. Пишутся ответы всех пяти маршрутов (как их
// пишет обработчик server.go), запросы (адрес, кука, Referer), журнал, база и
// время бакетов в индексе.

import (
	"context"
	"encoding/json"
	"errors"
	"net/http"
	"net/http/httptest"
	"net/url"
	"os"
	"path/filepath"
	"regexp"
	"sort"
	"strconv"
	"strings"
	"sync"
	"time"

	"jacred/app"
	"jacred/core"
	"jacred/cron/lostfilm"
	"jacred/filedb"
)

type lostfilmSite struct {
	fixtures string
	host     string

	mu       sync.Mutex
	phase    string
	requests []map[string]any
	held     *[2]chan struct{}
}

func (s *lostfilmSite) take() any {
	s.mu.Lock()
	defer s.mu.Unlock()
	r := s.requests
	s.requests = nil
	if len(r) == 0 {
		return nil
	}
	// Порядок страниц раздач у Go — обход карты (dedupeListByURL); тест
	// сравнивает запросы без учёта порядка.
	key := func(m map[string]any) string {
		return m["uri"].(string) + "\x00" + m["cookie"].(string) + "\x00" + m["referer"].(string)
	}
	sort.SliceStable(r, func(i, j int) bool { return key(r[i]) < key(r[j]) })
	return r
}

func (s *lostfilmSite) setPhase(phase string) {
	s.mu.Lock()
	s.phase = phase
	s.mu.Unlock()
}

func lostfilmTorrent(id string) []byte {
	announce := "http://tracker.example/announce"
	name := "lostfilm-" + id + ".mkv"
	return []byte("d8:announce" + strconv.Itoa(len(announce)) + ":" + announce + "4:infod6:lengthi" + id + "000e4:name" +
		strconv.Itoa(len(name)) + ":" + name + "ee")
}

func (s *lostfilmSite) page(w http.ResponseWriter, name string) {
	raw, err := os.ReadFile(filepath.Join(s.fixtures, name))
	if err != nil {
		w.WriteHeader(http.StatusNotFound)
		w.Write([]byte("missing fixture " + name + "\n"))
		return
	}
	authority := strings.TrimPrefix(strings.TrimPrefix(s.host, "http://"), "https://")
	body := strings.ReplaceAll(strings.ReplaceAll(string(raw), "%HOST%", s.host), "%AUTHORITY%", authority)
	lostfilmHTML(w, http.StatusOK, body)
}

func lostfilmHTML(w http.ResponseWriter, status int, body string) {
	w.Header().Set("Content-Type", "text/html; charset=utf-8")
	w.WriteHeader(status)
	w.Write([]byte(body))
}

var lostfilmEpisodes = map[string]string{
	"/series/alpha_show/season_1/episode_1/":   "episode_alpha.html",
	"/series/beta_show/season_2/episode_3/":    "episode_beta.html",
	"/series/gamma_show/season_3/episode_4/":   "episode_gamma.html",
	"/series/delta_show/season_4/episode_5/":   "episode_delta.html",
	"/series/epsilon_show/season_5/episode_6/": "episode_epsilon.html",
	"/series/no_magnet/season_6/episode_7/":    "episode_no_magnet.html",
	"/series/bad_clock/season_9/episode_10/":   "episode_bad_clock.html",
	"/series/new_movie/":                       "episode_new_movie.html",
	"/series/_lead_/":                          "episode_new_movie.html",
	"/series/dup_ru/":                          "episode_new_movie.html",
	"/series/bad_date/":                        "episode_bad_date.html",
	"/series/hor_show/":                        "episode_hor.html",
	"/series/broken/season_1/episode_1/":       "episode_broken.html",
	"/series/pack_show/seasons/":               "season_pack.html",
	"/series/norel_show/seasons/":              "episode_hor.html",
	"/movies/movie_direct/":                    "movie_direct.html",
	"/movies/movie_search/":                    "movie_search.html",
	"/movies/movie_three/":                     "movie_three.html",
	"/movies/movie_short/":                     "movie_short.html",
}

var lostfilmSearches = map[string]string{
	"101001001": "search_absolute_path.html",
	"202002003": "search_relative_path.html",
	"303003004": "search_scheme_relative.html",
	"404004005": "search_query_only.html",
	"505005006": "search_absolute_http.html",
	"606006007": "v_no_magnet.html",
	"707007008": "v_bad_date.html",
	"808008009": "v_new_movie.html",
	"909009010": "v_bad_date.html",
	"111011012": "v_hor.html",
	"121012013": "v_broken.html",
	"88":        "search_movie.html",
	"880088":    "search_movie.html",
	"8000088":   "search_movie.html",
}

var lostfilmVPages = map[string]string{
	"absolute_path":   "v_absolute_path.html",
	"relative_path":   "v_relative_path.html",
	"scheme_relative": "v_scheme_relative.html",
	"query_only":      "v_query_only.html",
	"absolute_http":   "v_absolute_http.html",
	"no_magnet":       "v_no_magnet.html",
	"new_movie":       "v_new_movie.html",
	"bad_date":        "v_bad_date.html",
	"hor":             "v_hor.html",
	"broken":          "v_broken.html",
	"movie_direct":    "v_movie_direct.html",
	"movie_search":    "v_movie_search.html",
	"season_one":      "v_season_one.html",
	"season_two":      "v_season_two.html",
}

func (s *lostfilmSite) handler() http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		s.mu.Lock()
		s.requests = append(s.requests, map[string]any{
			"uri":     r.RequestURI,
			"cookie":  r.Header.Get("Cookie"),
			"referer": r.Header.Get("Referer"),
		})
		phase, held := s.phase, s.held
		s.held = nil
		s.mu.Unlock()
		if held != nil {
			held[0] <- struct{}{}
			<-held[1]
		}

		q := r.URL.Query()
		path := r.URL.Path
		if path == "/" && q.Get("id") == "query_only" {
			s.page(w, "v_query_only.html")
			return
		}
		switch path {
		case "/":
			if phase == "probe503" {
				lostfilmHTML(w, http.StatusServiceUnavailable, "probe unavailable")
				return
			}
			if r.Header.Get("Cookie") == "lf_session=live" {
				s.page(w, "home_member.html")
			} else {
				s.page(w, "home_guest.html")
			}
			return
		case "/new/":
			switch phase {
			case "nomark":
				lostfilmHTML(w, http.StatusOK, "<html><head><title>Техработы</title></head><body>maintenance</body></html>")
			case "changed":
				s.page(w, "changed_episode.html")
			case "broken":
				s.page(w, "broken_episode.html")
			default:
				s.page(w, "list_episode.html")
			}
			return
		case "/new/page_2":
			if phase == "status" {
				lostfilmHTML(w, http.StatusServiceUnavailable, "listing unavailable")
				return
			}
			s.page(w, "list_new_movie.html")
			return
		case "/new/page_3":
			s.page(w, "list_hor_breaker.html")
			return
		case "/new/page_4":
			s.page(w, "list_empty.html")
			return
		}
		if path == "/series/pack_show/seasons/" && phase == "nomark" {
			lostfilmHTML(w, http.StatusOK, "<html><body>no mark</body></html>")
			return
		}
		if name, ok := lostfilmEpisodes[path]; ok {
			s.page(w, name)
			return
		}
		if path == "/v_search.php" {
			if name, ok := lostfilmSearches[q.Get("a")]; ok {
				s.page(w, name)
				return
			}
		}
		if path == "/V/" {
			if name, ok := lostfilmVPages[q.Get("id")]; ok {
				s.page(w, name)
				return
			}
		}
		if path == "/torrent/status.torrent" {
			w.WriteHeader(http.StatusServiceUnavailable)
			w.Write(lostfilmTorrent("999"))
			return
		}
		if rest, ok := strings.CutPrefix(path, "/torrent/"); ok {
			if id, ok := strings.CutSuffix(rest, ".torrent"); ok && id != "" && strings.Trim(id, "0123456789") == "" {
				w.Header().Set("Content-Type", "application/x-bittorrent")
				w.Write(lostfilmTorrent(id))
				return
			}
		}
		w.WriteHeader(http.StatusNotFound)
		w.Write([]byte("not found: " + s.host + r.RequestURI + "\n"))
	})
}

func lostfilmConfig(host, cookie string) app.Config {
	cfg := app.DefaultConfig()
	cfg.Lostfilm.Host = host
	cfg.Lostfilm.Cookie = cookie
	cfg.Lostfilm.ParseDelay = 0
	cfg.Lostfilm.Log = true
	cfg.LogParsers = true
	return cfg
}

// lostfilmErrStatus — cronErrorStatus из server.go.
func lostfilmErrStatus(err error, status string) string {
	if errors.Is(err, core.ErrNotAuthorized) {
		return core.StatusWorkLogin
	}
	switch strings.TrimSpace(status) {
	case "", "ok":
		return "error"
	}
	return status
}

// lostfilmJSON — тело ответа как у writeJSON, плюс код.
func lostfilmJSON(code int, v any) map[string]any {
	raw, err := json.Marshal(v)
	check(err)
	var out map[string]any
	check(json.Unmarshal(raw, &out))
	out["code"] = code
	return out
}

func lostfilmParseReply(res lostfilm.ParseResult, err error) map[string]any {
	if err != nil {
		return lostfilmJSON(500, map[string]any{"error": err.Error(), "status": lostfilmErrStatus(err, res.Status)})
	}
	return lostfilmJSON(200, res)
}

func lostfilmTextReply(text string, err error) map[string]any {
	if err != nil {
		return lostfilmJSON(500, map[string]any{"error": err.Error(), "status": lostfilmErrStatus(err, "")})
	}
	return lostfilmJSON(200, map[string]any{"status": text})
}

func lostfilmVerifyReply(items []lostfilm.VerifyItem, status string, err error) map[string]any {
	if err != nil {
		return lostfilmJSON(500, map[string]any{"error": err.Error(), "status": lostfilmErrStatus(err, "")})
	}
	if status != "ok" {
		return lostfilmJSON(200, map[string]any{"error": status})
	}
	// Порядок у Go — обход карты (dedupeListByURL), у Rust-порта — по адресу.
	sort.SliceStable(items, func(i, j int) bool { return items[i].URL < items[j].URL })
	return lostfilmJSON(200, map[string]any{"ok": true, "count": len(items), "items": items})
}

func lostfilmMaskTime(v string, start time.Time) string {
	if t, err := time.Parse(time.RFC3339Nano, v); err == nil && !t.Before(start) {
		return "<now>"
	}
	return v
}

func lostfilmDump(db *filedb.DB, start time.Time) (map[string]any, map[string]string) {
	check(db.SaveChangesToFileNow())
	buckets := map[string]any{}
	index := map[string]string{}
	for key, info := range db.MasterEntries() {
		index[key] = lostfilmMaskTime(info.UpdateTime.UTC().Format(time.RFC3339Nano), start)
		b, err := db.OpenReadNoCache(key)
		check(err)
		raw, err := json.Marshal(b)
		check(err)
		var rows map[string]map[string]any
		check(json.Unmarshal(raw, &rows))
		for _, row := range rows {
			for _, k := range []string{"createTime", "updateTime"} {
				if v, ok := row[k].(string); ok {
					row[k] = lostfilmMaskTime(v, start)
				}
			}
			sortMapOrdered(row)
		}
		buckets[key] = rows
	}
	return buckets, index
}

// lostfilmMaskToday прячет сегодняшнюю дату и текущий год: неверная дата
// в списке («31.02.2020») у Go — «сейчас», и год попадает в название, relased
// и dateStr. В синтетике текущего года нет. Та же маска — в lostfilm.rs.
func lostfilmMaskToday(text string, now time.Time) string {
	year := strconv.Itoa(now.Year())
	text = strings.ReplaceAll(text, now.Format("02.01.2006"), "<today>")
	text = regexp.MustCompile(`:`+year+`([,}\]])`).ReplaceAllString(text, `:"<year>"$1`)
	return regexp.MustCompile(`\b`+year+`\b`).ReplaceAllString(text, "<year>")
}

// lostfilmAbsURL — absURL из cron/lostfilm (функция не экспортирована):
// url.Parse + ResolveReference. Неразборчивая ссылка или хост — nil, и Go
// падает на ResolveReference; в таблице это «<panic>».
func lostfilmAbsURL(host, ref string) (out string) {
	defer func() {
		if recover() != nil {
			out = "<panic>"
		}
	}()
	ref = strings.TrimSpace(ref)
	if ref == "" {
		return ""
	}
	if strings.HasPrefix(ref, "http://") || strings.HasPrefix(ref, "https://") {
		return ref
	}
	base, _ := url.Parse(strings.TrimRight(host, "/") + "/")
	rel, _ := url.Parse(ref)
	return base.ResolveReference(rel).String()
}

var lostfilmAbsHosts = []string{
	"http://h.test", "http://h.test/", "http://h.test//", "https://H.Test:8443", "http://h.test/base",
	"http://h.test/base/", "http://h.test?q=1", " http://h.test", "h.test", "",
	"http://h.test/a b", "http://user@h.test", "http://[::1]:80",
}

var lostfilmAbsRefs = []string{
	"/V/?id=1&s=2", "/V/?id=x&amp;s=1", "V/?a=1", "./V/?a", "../V/?a", "../../x", "/a/../b", "/a/./b/",
	"/a//b", "///x", "//", "//other.test", "//other.test/V/?a=1", "//other.test?x=1", "//OTHER.test:81/p",
	"?id=query_only&amp;s=4", "?", "#frag", "/x#", "/x?y#z", "/x?y#z w", "  /x  ", "", "http://abs.test/p",
	"https://abs.test/p", "HTTP://UP.test/p", "Https://mixed.test", "javascript:void(0)", "mailto:a@b",
	"a:b", "/a b", "/ж", "/%41", "/%zz", "%", "/a%2Fb", "/V/?q=a b", "/V/?q=ж", "/V/?q=%zz", "/x\\y",
	"\\\\x", "/a;b=c", "/a@b", "/~u/", "/[x]", "/V/?id=1#a#b", ".", "..", "/.", "/..", "x/..",
	"x/.", "/a/b/../../..", "//[::1]/x", "//h.test:bad/x", ":x", "/\t",
	"a:/b", "HTTP:/x/../y", "HTTP://UP.test", "HTTP://UP.test/a/../b?", "HTTP://UP.test/p?q#f g", "x+y.z-1:o?q",
	"1a:b", "a_b:c", "mailto:a?", "news:a?b?c", "HTTP://UP.test?", "javascript:a#b", "Http://h ost/",
}

func lostfilmAbsTable() [][3]string {
	var out [][3]string
	for _, h := range lostfilmAbsHosts {
		for _, r := range lostfilmAbsRefs {
			out = append(out, [3]string{h, r, lostfilmAbsURL(h, r)})
		}
	}
	return out
}

func lostfilmGolden(fixtures string) map[string]any {
	site := &lostfilmSite{fixtures: fixtures, phase: "normal"}
	srv := httptest.NewServer(site.handler())
	defer srv.Close()
	site.host = srv.URL
	work := workDir()
	defer os.RemoveAll(work)
	ctx := context.Background()

	cfg := lostfilmConfig(srv.URL, "lf_session=live")
	db := filedb.New(cfg, work)
	start := time.Now()
	out := map[string]any{}
	requests := map[string]any{}
	run := func(name string, reply map[string]any) {
		out[name] = reply
		requests[name] = site.take()
	}

	run("conf", lostfilmParseReply(lostfilm.New(lostfilmConfig("", "lf_session=live"), db).Parse(ctx)))
	run("no_cookie", lostfilmParseReply(lostfilm.New(lostfilmConfig(srv.URL, ""), db).Parse(ctx)))
	run("dead_cookie", lostfilmParseReply(lostfilm.New(lostfilmConfig(srv.URL, "lf_session=dead"), db).Parse(ctx)))

	p := lostfilm.New(cfg, db)
	run("first", lostfilmParseReply(p.Parse(ctx)))
	run("second", lostfilmParseReply(p.Parse(ctx)))

	// Правки базы: у «Гамма Шоу» и «Дельта» свой updateTime (у «Дельта» — без
	// зоны) и sid 0. Следующий прогон берёт их из кэша, меняет только sid, и
	// время бакета — fileTime: updateTime, а у «Дельта» — createTime.
	for _, row := range []struct{ name, original, url, update string }{
		{"Гамма Шоу", "Gamma Show", "/series/gamma_show/season_3/episode_4/", "2019-05-05T00:00:00Z"},
		{"Дельта", "Delta Show", "/series/delta_show/season_4/episode_5/", "2019-06-06T00:00:00"},
	} {
		key := db.KeyDb(row.name, row.original)
		b, err := db.OpenRead(key)
		check(err)
		b[srv.URL+row.url]["updateTime"] = row.update
		b[srv.URL+row.url]["sid"] = 0
		check(db.SaveBucket(key, b, time.Now()))
	}
	// parsepages?pageFrom=0&pageTo=2: parseOptionalInt даёт 0 и 2.
	run("pages", lostfilmParseReply(p.ParsePages(ctx, 0, 2)))
	// pageTo больше числа страниц — до последней.
	run("pages_past", lostfilmParseReply(p.ParsePages(ctx, 3, 9)))

	site.setPhase("changed")
	run("changed", lostfilmParseReply(p.Parse(ctx)))

	// Ключ до этого не открывался: каталог на месте bz-файла делает бакет
	// нечитаемым.
	check(os.MkdirAll(db.PathDb(db.KeyDb("Сломанный", "Broken")), 0o755))
	site.setPhase("broken")
	run("broken", lostfilmParseReply(p.Parse(ctx)))
	site.setPhase("normal")

	run("season_required", lostfilmTextReply(p.ParseSeasonPacks(ctx, "")))
	run("season", lostfilmTextReply(p.ParseSeasonPacks(ctx, "pack_show")))
	run("verify_all", lostfilmVerifyReply(p.VerifyPage(ctx, "")))
	run("verify_filtered", lostfilmVerifyReply(p.VerifyPage(ctx, "alpha show")))
	// Только по названию: «без_магнита» нет ни в адресе, ни в названии, «без магнита» — есть.
	run("verify_words", lostfilmVerifyReply(p.VerifyPage(ctx, " Без Магнита ")))
	// Stats в Go перечитывает индекс с диска (RebuildIndexes). Без записи
	// перед ним индекс потерял бы всё, что сохранено после последней записи
	// masterDb.bz; Rust-порт индекс не трогает (осознанное отличие), и это
	// отличие эталон не проверяет.
	check(db.SaveChangesToFileNow())
	run("stats", lostfilmJSON(200, p.Stats()))

	// parse и parseseasonpacks делят один флаг; первый прогон держится на
	// пробе сессии, и второй отвечает work, не обращаясь к сайту.
	held := [2]chan struct{}{make(chan struct{}), make(chan struct{})}
	site.mu.Lock()
	site.held = &held
	site.mu.Unlock()
	first := make(chan map[string]any)
	go func() { first <- lostfilmParseReply(p.Parse(ctx)) }()
	<-held[0]
	run("busy", lostfilmParseReply(p.Parse(ctx)))
	held[1] <- struct{}{}
	out["held"] = <-first
	requests["held"] = site.take()

	// Проба, которая не прошла, — не отказ куки: обход идёт дальше. Ошибка
	// следующей страницы обрывает parse.
	site.setPhase("probe503")
	run("probe_status", lostfilmParseReply(p.Parse(ctx)))
	site.setPhase("status")
	run("page_status", lostfilmParseReply(p.Parse(ctx)))
	site.setPhase("normal")

	run("down", lostfilmParseReply(lostfilm.New(lostfilmConfig("http://127.0.0.1:1", "lf_session=live"), db).Parse(ctx)))

	// Без метки LostFilm.TV, трекер отключён, хост не настроен, полные сезоны
	// без даты и без страницы.
	site.setPhase("nomark")
	run("nomark", lostfilmParseReply(p.Parse(ctx)))
	run("nomark_verify", lostfilmVerifyReply(p.VerifyPage(ctx, "")))
	run("nomark_season", lostfilmTextReply(p.ParseSeasonPacks(ctx, "pack_show")))
	site.setPhase("normal")
	off := lostfilmConfig(srv.URL, "lf_session=live")
	off.DisableTrackers = []string{" LostFilm "}
	run("disabled", lostfilmParseReply(lostfilm.New(off, db).Parse(ctx)))
	noHost := lostfilm.New(lostfilmConfig(" ", "lf_session=live"), db)
	run("conf_verify", lostfilmVerifyReply(noHost.VerifyPage(ctx, "")))
	run("conf_season", lostfilmTextReply(noHost.ParseSeasonPacks(ctx, "pack_show")))
	run("season_norel", lostfilmTextReply(p.ParseSeasonPacks(ctx, "/norel_show/")))
	run("season_missing", lostfilmTextReply(p.ParseSeasonPacks(ctx, "missing_show")))
	run("season_dead", lostfilmTextReply(lostfilm.New(lostfilmConfig(srv.URL, "lf_session=dead"), db).ParseSeasonPacks(ctx, "pack_show")))

	core.FlushParserLogs()
	logRaw, err := os.ReadFile(filepath.Join(work, "log", "lostfilm.log"))
	check(err)
	var lines []string
	for _, line := range strings.Split(strings.TrimSpace(string(logRaw)), "\n") {
		if _, rest, ok := strings.Cut(line, " | "); ok {
			line = rest
		}
		lines = append(lines, line)
	}
	sort.Strings(lines)
	out["requests"] = requests
	out["absurl"] = lostfilmAbsTable()
	out["log"] = lines
	out["buckets"], out["index"] = lostfilmDump(db, start)

	raw, err := json.Marshal(out)
	check(err)
	text := strings.ReplaceAll(string(raw), work, "WORK")
	text = strings.ReplaceAll(text, srv.URL, "http://HOST")
	text = lostfilmMaskToday(text, time.Now().UTC())
	var masked map[string]any
	check(json.Unmarshal([]byte(text), &masked))
	return masked
}
