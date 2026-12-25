package main

// rutor: page 0 каждого из 11 разделов — неизменённый снимок страницы плюс
// синтетические строки; page 1 — только те же синтетические строки с другими
// URL. Настоящие многотысячные пейджеры в копии ответа убираются и заменяются
// одной контролируемой ссылкой на page 1. Page 1 раздела 15 пуста, а на page 1
// раздела 13 соединение обрывается (ошибка страницы). Тот же сайт —
// `serve_site` в crates/cron/tests/rutor.rs.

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
	"regexp"
	"sort"
	"strconv"
	"strings"
	"sync/atomic"
	"time"

	"jacred/app"
	"jacred/cron/rutor"
	"jacred/filedb"
)

var rutorCategories = []string{"1", "5", "4", "16", "12", "6", "7", "10", "17", "13", "15"}

var rutorRealPager = regexp.MustCompile(`href="/browse/[0-9]+/[0-9]+/0/0"`)

func rutorCategory(cat string) bool {
	for _, c := range rutorCategories {
		if c == cat {
			return true
		}
	}
	return false
}

func rutorSynthetic(template, cat string, page int) string {
	code := cat
	if len(code) == 1 {
		code = "0" + code
	}
	return strings.NewReplacer("@", code, "%PAGE%", strconv.Itoa(page)).Replace(template)
}

// Задача прошлого запуска за пейджером: updatetasksparse её обрезает.
const rutorPlantedTasks = `{"7":[{"updateTime":"0001-01-01T00:00:00","page":5}]}`

// rutorServer считает запросы страниц в *pages. Оборванные не считаются:
// повторы транспорта у Go и у hyper разные, а парсер ни при чём.
func rutorServer(fixtures string, pages *atomic.Int64) *httptest.Server {
	synthetic := readFixture(fixtures, "synthetic_rows.html")
	snapshots := map[string]string{}
	for _, cat := range rutorCategories {
		body := readFixture(fixtures, "browse_0_"+cat+".html")
		snapshots[cat] = rutorRealPager.ReplaceAllString(body, `href="#"`)
	}
	mux := http.NewServeMux()
	mux.HandleFunc("/", func(w http.ResponseWriter, r *http.Request) {
		parts := strings.Split(strings.Trim(r.URL.Path, "/"), "/")
		if len(parts) != 5 || parts[0] != "browse" || parts[3] != "0" || parts[4] != "0" || !rutorCategory(parts[2]) {
			http.NotFound(w, r)
			return
		}
		page, err := strconv.Atoi(parts[1])
		if err != nil || page < 0 || page > 1 {
			http.NotFound(w, r)
			return
		}
		cat := parts[2]
		if page == 1 && cat == "13" {
			panic(http.ErrAbortHandler)
		}
		pages.Add(1)
		rows := rutorSynthetic(synthetic, cat, page)
		var body string
		switch {
		case page == 0:
			body = snapshots[cat] + rows + fmt.Sprintf(`<a href="/browse/1/%s/0/0">page 1</a>`, cat)
		case cat == "15":
			body = "<html></html>"
		default:
			body = "<html>" + rows + "</html>"
		}
		w.Header().Set("Content-Type", "text/html; charset=utf-8")
		_, _ = io.WriteString(w, body)
	})
	return httptest.NewServer(mux)
}

// rutor не имеет динамических дат "сегодня/вчера": createTime оставляем как
// есть. Общий dumpBuckets их маскирует относительно времени запуска, что
// сделало бы снимок от 2026-12-19 зависимым от дня генерации.
func dumpRutorBuckets(db *filedb.DB, srvURL string) map[string]any {
	buckets := map[string]any{}
	for key := range db.MasterEntries() {
		bucket, err := db.OpenReadNoCache(key)
		check(err)
		raw, err := json.Marshal(bucket)
		check(err)
		var rows map[string]map[string]any
		check(json.Unmarshal([]byte(strings.ReplaceAll(string(raw), srvURL, "http://HOST")), &rows))
		for _, row := range rows {
			if update, _ := row["updateTime"].(string); update != "" {
				row["updateTime"] = "<now>"
			}
			sortMapOrdered(row)
		}
		buckets[key] = rows
	}
	return buckets
}

func rutorGolden(fixtures string) map[string]any {
	// И список, и отметки задач rutor читаются в time.Local.
	savedLocal := time.Local
	time.Local = time.FixedZone("golden", 3*3600)
	defer func() { time.Local = savedLocal }()

	var pages atomic.Int64
	srv := rutorServer(fixtures, &pages)
	defer srv.Close()
	// Обрыв соединения сервер пишет в лог; он здесь нарочно.
	srv.Config.ErrorLog = log.New(io.Discard, "", 0)
	work := workDir()
	defer os.RemoveAll(work)
	check(os.MkdirAll(filepath.Join(work, "temp"), 0o755))
	check(os.WriteFile(filepath.Join(work, "temp", "rutor_taskParse.json"), []byte(rutorPlantedTasks), 0o644))
	cfg := app.DefaultConfig()
	cfg.Rutor.Host = srv.URL
	cfg.Rutor.Alias = ""
	cfg.Rutor.ParseDelay = 0
	db := filedb.New(cfg, work)
	p := rutor.New(cfg, db, work)
	ctx := context.Background()

	result := func(res rutor.ParseResult, err error) map[string]any {
		check(err)
		return map[string]any{
			"status": res.Status, "fetched": res.Fetched, "added": res.Added,
			"updated": res.Updated, "skipped": res.Skipped, "failed": res.Failed,
			"by_category": res.PerCategory,
		}
	}

	// Запросы страниц по операциям.
	counts := map[string]int64{}
	count := func(op string) { counts[op] = pages.Swap(0) }

	first := result(p.Parse(ctx, 0))
	second := result(p.Parse(ctx, 0))
	count("parse")
	tasks, err := p.UpdateTasksParse(ctx)
	check(err)
	count("updatetasksparse")
	// Две страницы: пустая 15/1 и оборванная 13/1 в ответ не попадают, а
	// отмеченные сегодняшним днём первый цикл parsealltask принимает пройденными.
	latest, err := p.ParseLatest(ctx, 2)
	check(err)
	count("parselatest")
	if latest != "ok" {
		lines := strings.Split(strings.TrimSuffix(latest, "\n"), "\n")
		sort.Strings(lines)
		latest = strings.Join(lines, "\n") + "\n"
	}
	all, err := p.ParseAllTask(ctx, false)
	check(err)
	count("parsealltask")
	forced, err := p.ParseAllTask(ctx, true)
	check(err)
	count("forced")
	check(db.SaveChangesToFileNow())

	return map[string]any{
		"first":            first,
		"second":           second,
		"updatetasksparse": encoderLine(map[string]any{"status": "ok", "tasks": tasks}),
		"parselatest":      latest,
		"parsealltask":     all,
		"forced":           forced,
		"pages":            counts,
		"tasks":            rutorTasksAfter(work),
		"buckets":          dumpRutorBuckets(db, srv.URL),
	}
}

// rutorTasksAfter — файл задач после всех операций; «сегодня» и номер цикла
// от прогона зависят и маскируются.
func rutorTasksAfter(work string) map[string]any {
	raw, err := os.ReadFile(filepath.Join(work, "temp", "rutor_taskParse.json"))
	check(err)
	var tasks map[string][]map[string]any
	check(json.Unmarshal(raw, &tasks))
	out := map[string]any{}
	for cat, list := range tasks {
		for _, t := range list {
			if t["updateTime"] != "0001-01-01T00:00:00" {
				t["updateTime"] = "<today>"
			}
			if _, ok := t["parseAllCycleId"]; ok {
				t["parseAllCycleId"] = "<cycle>"
			}
		}
		out[cat] = list
	}
	return out
}
