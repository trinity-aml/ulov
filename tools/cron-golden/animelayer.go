package main

// animelayer: каталог по HTTPS (парсер всегда переводит хост на https),
// открыт гостям; участник отличается только шапкой. Страница 1 — снимок
// listing_anime_anon.html, 2 — синтетика (блок p2), 3 — каталог без строк,
// остальные — 404. Для участника два блока <!-- noindex --> шапки заменяются
// меню профиля, как в animelayer_test.go.
//
// Участник — кука с layer_hash последней выданной сессии (или "cfg" при
// флаге cfgCookie). .torrent (/torrent/<id>/download/) участнику — по номеру:
// b01 — 404, b02 — не торрент, b03 и b04 — без длины, b05 — много файлов,
// b06 — пустое тело, b07 — отрицательная длина; остальные — торрент с
// длиной от номера. Гостю — 302 на страницу раздачи (topic). Флаги: gate —
// HTML вместо .torrent и участнику, anonPage2 — страница 2 гостевая для
// всех, outage — 503 на странице 2, maint — страница с этим номером не
// каталог (техработы, ответ 200), rename — новое название первой строки
// снимка, extra — сиды первых двух строк снимка и новая строка между ними
// (отказ скачивания на ней делит страницу на записанное и нет). Вход
// (POST /auth/login/): "ok" — 302 с layer_hash, layer_id и PHPSESSID,
// "folded" — layer_hash без атрибутов и layer_id одной строкой Set-Cookie
// через «, », "partial" — только layer_hash, иначе — 200 без кук. Тот же сайт — в
// crates/cron/tests/animelayer.rs.

import (
	"context"
	"crypto/tls"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"regexp"
	"strconv"
	"strings"
	"sync"
	"time"

	"jacred/app"
	"jacred/core"
	"jacred/cron/animelayer"
	"jacred/filedb"
)

var animelayerHeaderNames = []string{"Accept", "Content-Type", "Cookie", "Referer", "User-Agent"}

var animelayerAnonBlock = regexp.MustCompile(`(?s)<!-- noindex -->.*?<!--/noindex-->`)

const animelayerMember = `<div class="profile-menu"><a rel="nofollow" href="/auth/logout/">Выход</a></div>`

const animelayerRow = `<li class="torrent-item torrent-item-medium panel">`

var animelayerDownload = regexp.MustCompile(`^/torrent/([a-zA-Z0-9]+)/download/$`)

// animelayerTorrent — .torrent раздачи: длина — сумма байтов номера, в МиБ.
func animelayerTorrent(id string) []byte {
	sum := 0
	for _, b := range []byte(id) {
		sum += int(b)
	}
	ann := "http://tracker.example.org:2710/announce"
	name := "animelayer-" + id
	info := func(body string) []byte {
		return []byte(fmt.Sprintf("d8:announce%d:%s4:infod%s4:name%d:%see", len(ann), ann, body, len(name), name))
	}
	switch id {
	case "b03", "b04":
		return info("")
	case "b05":
		return info("5:filesld6:lengthi1048576e4:pathl1:aeed6:lengthi1048576e4:pathl1:beee")
	case "b07":
		return info("6:lengthi-5e")
	}
	return info(fmt.Sprintf("6:lengthi%de", sum*1048576))
}

type animelayerSite struct {
	mu                                      sync.Mutex
	login                                   string
	session                                 string
	issued                                  int
	maint                                   string
	cfgCookie, gate, anonPage2, outage      bool
	rename, extra                           bool
	listing, download, topic, logins, other int
	log                                     []string
	headers                                 map[string]map[string]string
	forms                                   []map[string]string
}

func (s *animelayerSite) note(kind string, r *http.Request) {
	if s.headers == nil {
		s.headers = map[string]map[string]string{}
	}
	if _, ok := s.headers[kind]; ok {
		return
	}
	h := map[string]string{}
	for _, n := range animelayerHeaderNames {
		h[n] = r.Header.Get(n)
	}
	s.headers[kind] = h
}

func (s *animelayerSite) take() map[string]any {
	s.mu.Lock()
	defer s.mu.Unlock()
	out := map[string]any{"listing": s.listing, "download": s.download, "topic": s.topic, "login": s.logins, "other": s.other}
	s.listing, s.download, s.topic, s.logins, s.other = 0, 0, 0, 0, 0
	return out
}

func (s *animelayerSite) member(r *http.Request) bool {
	c := r.Header.Get("Cookie")
	if s.session != "" && strings.Contains(c, "layer_hash="+s.session) {
		return true
	}
	return s.cfgCookie && strings.Contains(c, "layer_hash=cfg")
}

func (s *animelayerSite) handler(fixtures string) http.Handler {
	blocks := pageBlocks(readFixture(fixtures, "synthetic_rows.html"))
	snapshot := readFixture(fixtures, "listing_anime_anon.html")
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		s.mu.Lock()
		defer s.mu.Unlock()
		member := s.member(r)
		s.log = append(s.log, fmt.Sprintf("%s %s member=%v", r.Method, r.URL.RequestURI(), member))
		switch {
		case r.URL.Path == "/torrents/anime/":
			s.listing++
			s.note("listing", r)
			page := r.URL.Query().Get("page")
			if page == "" {
				page = "1"
			}
			if page == s.maint {
				_, _ = io.WriteString(w, "<html><body>Технические работы</body></html>")
				return
			}
			var body string
			switch page {
			case "1":
				body = snapshot
				if s.rename {
					body = strings.Replace(body, "Старик из деревни становится Святым мечом 2 (1—8)", "Старик из деревни становится Святым мечом 2 (1—9)", 1)
				}
				if s.extra {
					body = strings.Replace(body, "</i>&nbsp;8\t\t<span", "</i>&nbsp;9\t\t<span", 1)
					body = strings.Replace(body, "</i>&nbsp;27\t\t<span", "</i>&nbsp;28\t\t<span", 1)
					parts := strings.SplitN(body, animelayerRow, 3)
					body = parts[0] + animelayerRow + parts[1] + blocks["extra"] + animelayerRow + parts[2]
				}
			case "2":
				if s.outage {
					w.WriteHeader(http.StatusServiceUnavailable)
					_, _ = io.WriteString(w, "<html><body>503</body></html>")
					return
				}
				body = blocks["p2"]
				if s.anonPage2 {
					member = false
				}
			case "3":
				body = blocks["p3"]
			default:
				w.WriteHeader(http.StatusNotFound)
				_, _ = io.WriteString(w, "<html><body>404</body></html>")
				return
			}
			if member {
				body = animelayerAnonBlock.ReplaceAllString(body, animelayerMember)
			}
			w.Header().Set("Content-Type", "text/html; charset=utf-8")
			_, _ = io.WriteString(w, body)
		case animelayerDownload.MatchString(r.URL.Path):
			s.download++
			s.note("download", r)
			id := animelayerDownload.FindStringSubmatch(r.URL.Path)[1]
			switch {
			case !member:
				http.Redirect(w, r, "/torrent/"+id+"/", http.StatusFound)
			case s.gate:
				_, _ = io.WriteString(w, "<!DOCTYPE html><html><body>Раздача</body></html>")
			case id == "b01":
				w.WriteHeader(http.StatusNotFound)
			case id == "b02":
				_, _ = io.WriteString(w, "Error: file not found")
			case id == "b06":
			default:
				w.Header().Set("Content-Type", "application/x-bittorrent")
				_, _ = w.Write(animelayerTorrent(id))
			}
		case strings.HasPrefix(r.URL.Path, "/torrent/"):
			s.topic++
			_, _ = io.WriteString(w, "<!DOCTYPE html><html><body>Раздача</body></html>")
		case r.URL.Path == "/auth/login/":
			s.logins++
			s.note("login", r)
			_ = r.ParseForm()
			form := map[string]string{"method": r.Method}
			for k := range r.PostForm {
				form[k] = r.PostForm.Get(k)
			}
			s.forms = append(s.forms, form)
			s.issued++
			n := strconv.Itoa(s.issued)
			switch s.login {
			case "ok", "partial":
				s.session = "h" + n
				w.Header().Add("Set-Cookie", "layer_hash=h"+n+"; path=/; HttpOnly")
				if s.login == "ok" {
					w.Header().Add("Set-Cookie", "layer_id=7; path=/")
					w.Header().Add("Set-Cookie", "PHPSESSID=s"+n+"; path=/")
				}
			case "folded":
				s.session = "h" + n
				w.Header().Add("Set-Cookie", "layer_hash=h"+n+", layer_id=7; path=/")
			default:
				w.Header().Add("Set-Cookie", "PHPSESSID=guest; path=/")
				_, _ = io.WriteString(w, "<html><body>Неверный пароль</body></html>")
				return
			}
			w.Header().Set("Location", "/")
			w.WriteHeader(http.StatusFound)
		default:
			s.other++
			_, _ = io.WriteString(w, "<html><body>index</body></html>")
		}
	})
}

func animelayerConfig(host string) app.Config {
	cfg := app.DefaultConfig()
	cfg.Animelayer.Host = host
	cfg.Animelayer.Alias = ""
	cfg.Animelayer.ParseDelay = 0
	cfg.Animelayer.InsecureSkipVerify = true
	cfg.Animelayer.Cookie = ""
	cfg.Animelayer.Login.U = ""
	cfg.Animelayer.Login.P = ""
	return cfg
}

func animelayerLogin(host string) app.Config {
	cfg := animelayerConfig(host)
	cfg.Animelayer.Login.U = "user"
	cfg.Animelayer.Login.P = "pa ss&wörd"
	return cfg
}

var animelayerCooldown = regexp.MustCompile(`retry in [0-9ms]+`)

// animelayerReply — ответ маршрута /cron/animelayer/parse.
func animelayerReply(res animelayer.ParseResult, err error) map[string]any {
	if err != nil {
		status := res.Status
		switch {
		case errors.Is(err, core.ErrNotAuthorized):
			status = core.StatusWorkLogin
		case strings.TrimSpace(status) == "" || status == "ok":
			status = "error"
		}
		msg := animelayerCooldown.ReplaceAllString(err.Error(), "retry in <d>")
		return map[string]any{"code": 500, "body": map[string]any{"error": msg, "status": status}}
	}
	return map[string]any{"code": 200, "body": map[string]any{
		"status": res.Status, "parsed": res.Parsed, "added": res.Added, "updated": res.Updated,
		"skipped": res.Skipped, "failed": res.Failed,
		"text": fmt.Sprintf("parsed=%d +%d ~%d =%d failed=%d", res.Parsed, res.Added, res.Updated, res.Skipped, res.Failed),
	}}
}

func animelayerGolden(fixtures string) map[string]any {
	// Даты списка — полночь в time.Local; эталон не должен зависеть от машины.
	saved := time.Local
	time.Local = time.FixedZone("golden", 3*3600)
	defer func() { time.Local = saved }()
	// Вход у Go — отдельный http.Client с транспортом по умолчанию: ему
	// нужен тот же самоподписанный сертификат.
	defaultTLS := http.DefaultTransport.(*http.Transport).TLSClientConfig
	http.DefaultTransport.(*http.Transport).TLSClientConfig = &tls.Config{InsecureSkipVerify: true}
	defer func() { http.DefaultTransport.(*http.Transport).TLSClientConfig = defaultTLS }()

	site := &animelayerSite{}
	srv := httptest.NewTLSServer(site.handler(fixtures))
	defer srv.Close()
	alias := httptest.NewTLSServer(site.handler(fixtures))
	defer alias.Close()
	work := workDir()
	defer os.RemoveAll(work)

	db := filedb.New(animelayerConfig(srv.URL), work)
	ctx := context.Background()
	start := time.Now().Truncate(time.Second)
	domain := core.DomainFromHost(srv.URL)

	replies := map[string]any{}
	requests := map[string]any{}
	run := func(name string, p *animelayer.Parser, maxpage int) {
		replies[name] = animelayerReply(p.Parse(ctx, maxpage))
		requests[name] = site.take()
	}
	flag := func(f func()) {
		site.mu.Lock()
		f()
		site.mu.Unlock()
	}
	takeHeaders := func() map[string]map[string]string {
		site.mu.Lock()
		defer site.mu.Unlock()
		h := site.headers
		site.headers = nil
		return h
	}
	savedCookie := func() string {
		c, _ := core.DefaultSessionStore().LoadAuth(domain)
		return c
	}

	run("missing", animelayer.New(animelayerConfig(srv.URL), db), 1)
	nopass := animelayerConfig(srv.URL)
	nopass.Animelayer.Login.U = "user"
	run("nopass", animelayer.New(nopass, db), 1)
	disabled := animelayerLogin(srv.URL)
	disabled.DisableTrackers = []string{" AnimeLayer "}
	run("disabled", animelayer.New(disabled, db), 1)

	workDir()
	flag(func() { site.login = "reject" })
	rejected := animelayer.New(animelayerLogin(srv.URL), db)
	run("login_reject", rejected, 1)
	// Пауза входа — от любой попытки.
	run("cooldown", rejected, 1)
	rejectSaved := savedCookie()

	workDir()
	flag(func() { site.login = "ok" })
	takeHeaders()
	p := animelayer.New(animelayerLogin(srv.URL), db)
	run("first", p, 1)
	site.mu.Lock()
	firstLog := append([]string(nil), site.log...)
	site.mu.Unlock()
	headers := takeHeaders()
	run("second", p, 5)
	flag(func() { site.rename = true })
	run("renamed", p, 1)
	firstSaved := savedCookie()

	// Сохранённая сессия читается при запуске: входа нет.
	reloaded := animelayer.New(animelayerLogin(srv.URL), db)
	run("saved", reloaded, 0)
	savedHeaders := takeHeaders()
	// Сайт забыл сессию: проверка, сброс, вход, проверка.
	flag(func() { site.session = "" })
	run("expired", reloaded, 1)
	// Гостевая страница посреди обхода: вход и ещё попытка, потом отказ.
	flag(func() { site.anonPage2 = true })
	run("anon_mid", reloaded, 2)
	// Скачивание закрыто: обход обрывается, записанное до него остаётся.
	flag(func() {
		site.anonPage2 = false
		site.extra = true
		site.gate = true
	})
	run("gated", reloaded, 1)
	gatedSaved := savedCookie()
	flag(func() { site.gate = false })
	run("after_gate", reloaded, 1)
	flag(func() { site.outage = true })
	run("outage", reloaded, 2)
	// Ответ 200, но не каталог: на странице 2 — ошибка страницы, на
	// странице 1 — проверка куки не проходит и после нового входа.
	flag(func() {
		site.outage = false
		site.maint = "2"
	})
	run("maint_p2", reloaded, 2)
	flag(func() { site.maint = "1" })
	run("maint_p1", reloaded, 1)
	flag(func() { site.maint = "" })

	workDir()
	flag(func() { site.login = "folded" })
	run("folded", animelayer.New(animelayerLogin(srv.URL), db), 1)
	foldedSaved := savedCookie()
	workDir()
	flag(func() { site.login = "partial" })
	run("partial", animelayer.New(animelayerLogin(srv.URL), db), 1)

	// Кука из конфига: входа нет, обновить её нельзя.
	workDir()
	flag(func() {
		site.login = "ok"
		site.cfgCookie = true
	})
	takeHeaders()
	withCookie := animelayerLogin(srv.URL)
	withCookie.Animelayer.Cookie = " layer_hash=cfg;layer_id=1 "
	configured := animelayer.New(withCookie, db)
	run("config_cookie", configured, 1)
	cookieHeaders := takeHeaders()
	flag(func() { site.anonPage2 = true })
	run("config_anon_mid", configured, 2)
	flag(func() {
		site.anonPage2 = false
		site.cfgCookie = false
	})
	run("config_dead", configured, 1)
	noHost := animelayerConfig("")
	noHost.Animelayer.Cookie = "layer_hash=cfg"
	run("no_host", animelayer.New(noHost, db), 1)
	// Хост без схемы: парсер сам ставит https.
	flag(func() { site.cfgCookie = true })
	bare := animelayerConfig(strings.TrimPrefix(srv.URL, "https://"))
	bare.Animelayer.Cookie = "layer_hash=cfg"
	run("bare_host", animelayer.New(bare, db), 1)
	flag(func() { site.cfgCookie = false })

	// alias: каталог и .torrent — с него, вход — на host.
	workDir()
	withAlias := animelayerLogin(srv.URL)
	withAlias.Animelayer.Alias = alias.URL
	run("alias", animelayer.New(withAlias, db), 1)

	site.mu.Lock()
	forms := site.forms
	site.mu.Unlock()
	check(db.SaveChangesToFileNow())

	srvHost := strings.TrimPrefix(srv.URL, "https://")
	aliasHost := strings.TrimPrefix(alias.URL, "https://")
	mask := func(s string) string {
		return strings.ReplaceAll(strings.ReplaceAll(s, aliasHost, "ALIAS"), srvHost, "HOST")
	}
	maskHeaders := func(v map[string]map[string]string) map[string]map[string]string {
		for _, h := range v {
			for k, val := range h {
				h[k] = mask(val)
			}
		}
		return v
	}
	for _, r := range replies {
		body := r.(map[string]any)["body"].(map[string]any)
		if e, ok := body["error"].(string); ok {
			body["error"] = mask(e)
		}
	}
	buckets := dumpBuckets(db, srv.URL, start)
	// Даты строк без года — в текущем году: от года прогона эталон не зависит.
	year := strconv.Itoa(time.Now().Year()) + "-"
	for key, b := range buckets {
		rows := b.(map[string]map[string]any)
		out := map[string]map[string]any{}
		for url, row := range rows {
			if c, _ := row["createTime"].(string); strings.HasPrefix(c, year) {
				row["createTime"] = "YEAR-" + strings.TrimPrefix(c, year)
			}
			if m, _ := row["magnet"].(string); m != "" {
				row["magnet"] = mask(m)
			}
			out[strings.ReplaceAll(url, alias.URL, "http://ALIAS")] = row
			if u, _ := row["url"].(string); u != "" {
				row["url"] = strings.ReplaceAll(u, alias.URL, "http://ALIAS")
			}
		}
		buckets[key] = out
	}
	return map[string]any{
		"replies":       replies,
		"requests":      requests,
		"firstLog":      firstLog,
		"headers":       maskHeaders(headers),
		"savedHeaders":  maskHeaders(savedHeaders),
		"cookieHeaders": maskHeaders(cookieHeaders),
		"forms":         forms,
		"saved": map[string]string{
			"reject": rejectSaved, "first": firstSaved, "gated": gatedSaved, "folded": foldedSaved,
		},
		"buckets": buckets,
	}
}
