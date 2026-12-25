package main

// ultradox: настроенный хост на всё отвечает 307 на «зеркало», как
// ultradox.vip. Зеркало отдаёт списки разделов и страницы раздач.
//
// Списки: корень serial-hd — снимок (настоящий пейджер в нём выключен) и
// свой пейджер на страницы 2 и 3, вторая — синтетические строки, третья —
// таблица без строк. hd — синтетика и пейджер на 2, а страница 2 — 503.
// rufilm — синтетика без пейджера. camrip — 503 на всё. webrips — 200, но
// не список (техработы) с пейджером на 7: задачи не обрезаются. anime —
// синтетика, страница 2 без единой разборчивой даты. Страница 1 любого
// раздела — тот же корень. Блоки синтетики — в synthetic_rows.html.
//
// Страница раздачи выбирается словом в адресе (ultradoxDetail): x-404,
// x-503, x-nomagnet, x-escaped, x-dup, x-noyear, x-cut, x-tiny, x-ts,
// x-noorig; 54741 — снимок; остальные — два варианта, построенных из номера
// и адреса. Тот же сайт — в crates/cron/tests/ultradox.rs.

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
	"strconv"
	"strings"
	"sync"
	"time"

	"jacred/app"
	"jacred/cron/ultradox"
	"jacred/filedb"
)

var (
	ultradoxRealPager = regexp.MustCompile(`/page/[0-9]+/`)
	ultradoxDetailRe  = regexp.MustCompile(`^/(serial-hd|hd|rufilm|anime)/([0-9]+)-([^/]+)\.html$`)
	ultradoxFirstPage = regexp.MustCompile(`^/([a-z-]+)/page/1/$`)
)

// Задачи прошлого запуска: страница 5 serial-hd — за пейджером (обрезается),
// 9 у webrips — тоже, но корень webrips не список, и обрезки нет; nerufilm —
// раздела нет, его задача обходом пропускается.
const ultradoxPlantedTasks = `{"nerufilm":[{"updateTime":"0001-01-01T00:00:00","page":1}],` +
	`"serial-hd":[{"updateTime":"0001-01-01T00:00:00","page":5}],` +
	`"webrips":[{"updateTime":"0001-01-01T00:00:00","page":9}]}`

// Заголовки, которые сверяются у первого запроса к хосту и к зеркалу.
var ultradoxHeaderNames = []string{
	"Accept", "Accept-Language", "Cache-Control", "Pragma", "Referer",
	"Sec-Fetch-Dest", "Sec-Fetch-Mode", "Sec-Fetch-Site", "Sec-Fetch-User",
	"Upgrade-Insecure-Requests", "User-Agent",
}

func ultradoxBlocks(text string) map[string]string {
	out := map[string]string{}
	for _, part := range strings.Split(text, "<!-- section: ")[1:] {
		name, rows, _ := strings.Cut(part, " -->\n")
		out[name] = rows
	}
	return out
}

func ultradoxWrap(rows, pager string) string {
	return `<html><head><title>Ultradox</title></head><body><table class="torrent-table"><tbody>` +
		rows + `</tbody></table>` + pager + `</body></html>`
}

func ultradoxMagnet(hash string, xl int64, dn, tail string) string {
	return fmt.Sprintf(`magnet:?xt=urn:btih:%s&xl=%d&dn=%s%s`, hash, xl, dn, tail)
}

const ultradoxTracker = `&tr=http%3A%2F%2Fultradox.studio%3A2710%2Fannounce`

// ultradoxDetail — страница раздачи: код и тело.
func ultradoxDetail(path, fixture string) (int, string) {
	if path == "/serial-hd/54741-jejforija-3-sezon.html" {
		return http.StatusOK, fixture
	}
	switch {
	case strings.Contains(path, "x-404"):
		return http.StatusNotFound, "<html><body>404</body></html>"
	case strings.Contains(path, "x-503"):
		return http.StatusServiceUnavailable, "<html><body>503 Service Temporarily Unavailable</body></html>"
	}
	m := ultradoxDetailRe.FindStringSubmatch(path)
	id, _ := strconv.ParseInt(m[2], 10, 64)
	name := strings.ReplaceAll(m[3], "-", ".")
	hash := func(k int) string { return fmt.Sprintf("%04d%036x", k, id) }
	year := `<ul class="info"><li itemprop="copyrightYear"><span>Год:</span> 2025</li></ul>`
	link := func(magnet string) string {
		return `<li class="release__torrents-item"><a href="` + magnet + `">magnet</a></li>`
	}
	var links []string
	switch {
	case strings.Contains(path, "x-nomagnet"):
		links = []string{`<li>Раздача удалена</li>`}
	case strings.Contains(path, "x-escaped"):
		links = []string{link(strings.ReplaceAll(ultradoxMagnet(hash(1), 123, "Escaped.2023.WEB-DL.avi.torrent", ""), "&", "&amp;"))}
	case strings.Contains(path, "x-dup"):
		upper := strings.ToUpper(hash(1))
		tail := `&amp;tr=http%3A%2F%2Fultradox.studio%3A2710%2Fannounce&amp;tr=udp%3A%2F%2Fexplodie.org%3A6969%2Fannounce`
		links = []string{
			link(ultradoxMagnet(upper, 21648023723, "Trassa.more.more.2026O.TELECINE.1O8Op.mkv.torrent", tail)),
			`<li>` + ultradoxMagnet(hash(1), 1, "Copy.torrent", "") + `</li>`,
			link(ultradoxMagnet(hash(2), 1073741824+5368709, "Trassa.more.more.2026O.TELECINE.avi.torrent", ultradoxTracker)),
		}
	case strings.Contains(path, "x-cut"):
		links = []string{`<p>` + ultradoxMagnet(hash(1), 5, "Cut.Film.2023.WEB-DL.avi.torrent", "") + `<br></p>`}
	case strings.Contains(path, "x-tiny"):
		links = []string{
			link(ultradoxMagnet("abc", 0, "Tiny.2022.WEB-DL.avi.torrent", "")),
			link(ultradoxMagnet("ABCDEF0123", 512, "Tiny.2022.WEB-DL.1O8Op.mkv.torrent", "")),
			link(ultradoxMagnet("fedcba98", 1536, "Tiny.US.S01.720p.torrent", "")),
			link(ultradoxMagnet("0123456789", 1288490188, "Tiny.UK.S01E02.400p.torrent", "")),
		}
	case strings.Contains(path, "x-ts"):
		links = []string{link(ultradoxMagnet(hash(1), 734003200, "Body.PARTS.2024.avi.torrent", ultradoxTracker))}
	case strings.Contains(path, "x-noorig"):
		links = []string{
			link(ultradoxMagnet(hash(1), 1181116006, "S01.1080p.Ru.Ultradox.torrent", ultradoxTracker)),
			link(ultradoxMagnet(hash(2), 1207959552, "S01.720p.Ru.Ultradox.torrent", ultradoxTracker)),
		}
	default:
		serial := strings.HasPrefix(path, "/serial-hd/") || strings.HasPrefix(path, "/anime/")
		dn1, dn2 := name+".2025.D.BDRip.1O8Op.mkv.torrent", name+".2025.D.BDRip.avi.torrent"
		if serial {
			dn1, dn2 = name+".S01.1080p.Ru.Ultradox.torrent", name+".S01.720p.Ru.Ultradox.torrent"
		}
		links = []string{
			link(ultradoxMagnet(hash(1), id*1000003, dn1, ultradoxTracker)),
			link(ultradoxMagnet(hash(2), id*7, dn2, ultradoxTracker)),
		}
	}
	if strings.Contains(path, "x-noyear") {
		year = ""
	}
	return http.StatusOK, `<html><head><title>` + m[3] + `</title></head><body>` + year +
		`<ul class="release__torrents">` + strings.Join(links, "\n") + `</ul></body></html>`
}

type ultradoxSite struct {
	mu      sync.Mutex
	front   int
	listing int
	detail  int
	log     []string
	headers map[string]map[string]string
}

func (s *ultradoxSite) note(side string, r *http.Request) {
	if s.headers[side] != nil {
		return
	}
	h := map[string]string{}
	for _, name := range ultradoxHeaderNames {
		h[name] = r.Header.Get(name)
	}
	s.headers[side] = h
}

func (s *ultradoxSite) take() map[string]int {
	s.mu.Lock()
	defer s.mu.Unlock()
	out := map[string]int{"front": s.front, "listing": s.listing, "detail": s.detail}
	s.front, s.listing, s.detail = 0, 0, 0
	return out
}

func (s *ultradoxSite) servers(fixtures string) (front, mirror *httptest.Server) {
	blocks := ultradoxBlocks(readFixture(fixtures, "synthetic_rows.html"))
	snapshot := ultradoxRealPager.ReplaceAllString(readFixture(fixtures, "listing_serial-hd.html"), "/page/x/")
	detail := readFixture(fixtures, "detail_serial.html")
	s.headers = map[string]map[string]string{}

	var mirrorURL string
	var listings map[string]string
	mirror = httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		s.mu.Lock()
		s.note("mirror", r)
		s.log = append(s.log, r.URL.Path)
		path := r.URL.Path
		if m := ultradoxFirstPage.FindStringSubmatch(path); m != nil {
			path = "/" + m[1] + "/"
		}
		status, body := http.StatusNotFound, "<html><body>404</body></html>"
		switch {
		case ultradoxDetailRe.MatchString(path):
			s.detail++
			status, body = ultradoxDetail(path, detail)
		case strings.HasPrefix(path, "/camrip/"), path == "/hd/page/2/":
			s.listing++
			status, body = http.StatusServiceUnavailable, "<html><body>503 Service Temporarily Unavailable</body></html>"
		default:
			s.listing++
			if b, ok := listings[path]; ok {
				status, body = http.StatusOK, b
			}
		}
		s.mu.Unlock()
		w.Header().Set("Content-Type", "text/html; charset=utf-8")
		w.WriteHeader(status)
		_, _ = io.WriteString(w, body)
	}))
	mirrorURL = mirror.URL
	pager := func(links ...string) string {
		var b strings.Builder
		b.WriteString(`<div class="navigation">`)
		for _, l := range links {
			fmt.Fprintf(&b, `<a href="%s">%s</a> `, l, l)
		}
		b.WriteString(`</div>`)
		return b.String()
	}
	rows := func(name string) string { return strings.ReplaceAll(blocks[name], "%MIRROR%", mirrorURL) }
	listings = map[string]string{
		"/serial-hd/": snapshot + pager("/serial-hd/page/2/", "https://021.ultadox.space/serial-hd/page/3/"),
		"/serial-hd/page/2/": ultradoxWrap(rows("serial-hd-2"),
			pager("/serial-hd/page/2/", "https://021.ultadox.space/serial-hd/page/3/")),
		"/serial-hd/page/3/": ultradoxWrap("", ""),
		"/hd/":               ultradoxWrap(rows("hd"), pager("/hd/page/2/")),
		"/rufilm/":           ultradoxWrap(rows("rufilm"), ""),
		"/webrips/":          `<html><body><h1>Технические работы</h1>` + pager("/webrips/page/7/") + `</body></html>`,
		"/anime/":            ultradoxWrap(rows("anime"), pager("/anime/page/2/")),
		"/anime/page/2/":     ultradoxWrap(rows("anime-2"), ""),
	}
	front = httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		s.mu.Lock()
		s.front++
		s.note("front", r)
		s.mu.Unlock()
		http.Redirect(w, r, mirrorURL+r.URL.RequestURI(), http.StatusTemporaryRedirect)
	}))
	return front, mirror
}

// ultradoxDump — бакеты базы: адреса серверов заменены, updateTime — «сейчас»,
// а createTime строк «Сегодня» и «Вчера» — день относительно start по Москве
// и время строки.
func ultradoxDump(db *filedb.DB, frontURL, mirrorURL string, start time.Time) map[string]any {
	moscow, err := time.LoadLocation("Europe/Moscow")
	check(err)
	today := start.In(moscow).Format("2006-01-02")
	yesterday := start.In(moscow).AddDate(0, 0, -1).Format("2006-01-02")
	buckets := map[string]any{}
	for key := range db.MasterEntries() {
		b, err := db.OpenReadNoCache(key)
		check(err)
		raw, err := json.Marshal(b)
		check(err)
		text := strings.ReplaceAll(strings.ReplaceAll(string(raw), mirrorURL, "http://MIRROR"), frontURL, "http://HOST")
		var rows map[string]map[string]any
		check(json.Unmarshal([]byte(text), &rows))
		for _, row := range rows {
			if u, _ := row["updateTime"].(string); u != "" {
				row["updateTime"] = "<now>"
			}
			if c, _ := row["createTime"].(string); c != "" {
				if t, err := time.Parse(time.RFC3339Nano, c); err == nil {
					local := t.In(moscow)
					switch local.Format("2006-01-02") {
					case today:
						row["createTime"] = "<today " + local.Format("15:04") + ">"
					case yesterday:
						row["createTime"] = "<yesterday " + local.Format("15:04") + ">"
					}
				}
			}
			sortMapOrdered(row)
		}
		buckets[key] = rows
	}
	return buckets
}

// ultradoxTasksAfter — файл задач; «сегодня» и номер цикла замаскированы.
func ultradoxTasksAfter(dir string) map[string]any {
	raw, err := os.ReadFile(filepath.Join(dir, "temp", "ultradox_taskParse.json"))
	check(err)
	var tasks map[string][]map[string]any
	check(json.Unmarshal(raw, &tasks))
	out := map[string]any{}
	for sec, list := range tasks {
		for _, t := range list {
			if t["updateTime"] != "0001-01-01T00:00:00" {
				t["updateTime"] = "<today>"
			}
			if _, ok := t["parseAllCycleId"]; ok {
				t["parseAllCycleId"] = "<cycle>"
			}
		}
		out[sec] = list
	}
	return out
}

func sortedLines(text string) string {
	if text == "ok" || text == "work" {
		return text
	}
	lines := strings.Split(strings.TrimSuffix(text, "\n"), "\n")
	sort.Strings(lines)
	return strings.Join(lines, "\n") + "\n"
}

func ultradoxGolden(fixtures string) map[string]any {
	// Отметки задач — в time.Local; даты списка — в Europe/Moscow.
	savedLocal := time.Local
	time.Local = time.FixedZone("golden", 3*3600)
	defer func() { time.Local = savedLocal }()

	site := &ultradoxSite{}
	front, mirror := site.servers(fixtures)
	defer front.Close()
	defer mirror.Close()
	work := workDir()
	defer os.RemoveAll(work)
	check(os.MkdirAll(filepath.Join(work, "temp"), 0o755))
	check(os.WriteFile(filepath.Join(work, "temp", "ultradox_taskParse.json"), []byte(ultradoxPlantedTasks), 0o644))

	cfg := app.DefaultConfig()
	cfg.Ultradox.Host = front.URL + "/"
	cfg.Ultradox.ParseDelay = 0
	db := filedb.New(cfg, work)
	p := ultradox.New(cfg, db, work)
	ctx := context.Background()
	start := time.Now()

	result := func(res ultradox.ParseResult, err error) map[string]any {
		check(err)
		return map[string]any{
			"status": res.Status, "fetched": res.Fetched, "added": res.Added,
			"updated": res.Updated, "skipped": res.Skipped, "failed": res.Failed,
			"by_category": res.PerCategory,
		}
	}
	requests := map[string]any{}
	count := func(op string) { requests[op] = site.take() }

	first := result(p.Parse(ctx, 0))
	site.mu.Lock()
	firstLog := append([]string(nil), site.log...)
	site.mu.Unlock()
	count("first")
	second := result(p.Parse(ctx, 0))
	count("second")
	pageTwo := result(p.Parse(ctx, 2))
	count("page2")
	tasks, err := p.UpdateTasksParse(ctx)
	check(err)
	count("updatetasksparse")
	latest, err := p.ParseLatest(ctx, 2)
	check(err)
	count("parselatest")
	all, err := p.ParseAllTask(ctx, false)
	check(err)
	count("parsealltask")
	forced, err := p.ParseAllTask(ctx, true)
	check(err)
	count("forced")
	tasksAfter := ultradoxTasksAfter(work)

	// Без задач: parselatest с нулём страниц (по умолчанию 5) и parsealltask
	// сначала заполняют карту. Своя Data/temp, база та же: две базы в одном
	// Go-процессе не изолированы.
	fresh, err := os.MkdirTemp("", "cron-golden-ultradox-")
	check(err)
	defer os.RemoveAll(fresh)
	q := ultradox.New(cfg, db, fresh)
	freshLatest, err := q.ParseLatest(ctx, 0)
	check(err)
	count("freshLatest")
	r := ultradox.New(cfg, db, filepath.Join(fresh, "all"))
	freshAll, err := r.ParseAllTask(ctx, false)
	check(err)
	count("freshAll")
	check(db.SaveChangesToFileNow())

	cfgMissing := cfg
	cfgMissing.Ultradox.Host = "  "
	missing := result(ultradox.New(cfgMissing, db, fresh).Parse(ctx, 0))

	return map[string]any{
		"first":            first,
		"second":           second,
		"page2":            pageTwo,
		"missing":          missing,
		"firstLog":         firstLog,
		"headers":          site.headers,
		"updatetasksparse": encoderLine(map[string]any{"status": "ok", "tasks": tasks}),
		"parselatest":      sortedLines(latest),
		"parsealltask":     all,
		"forced":           forced,
		"freshLatest":      sortedLines(freshLatest),
		"freshAll":         freshAll,
		"freshTasks":       ultradoxTasksAfter(filepath.Join(fresh, "all")),
		"requests":         requests,
		"tasks":            tasksAfter,
		"buckets":          ultradoxDump(db, front.URL, mirror.URL, start),
	}
}
