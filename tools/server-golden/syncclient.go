package main

// Эталон клиента синхронизации (background/synccron.go, RunSyncCron): один
// цикл против поддельного удалённого jacred с заготовленными ответами.
//
//	go run . syncgen <файл.json>
//
// Каждый сценарий — в своём процессе (две базы filedb в одном процессе Go не
// изолированы) и в своём каталоге: RunSyncCron пишет в ./Data/temp. Перед
// циклом RunSyncCron ждёт 20 с, поэтому процессы идут параллельно.

import (
	"bufio"
	"context"
	"encoding/json"
	"fmt"
	"io"
	"log"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"sort"
	"strings"
	"sync"
	"time"

	"jacred/app"
	"jacred/background"
	"jacred/filedb"
)

type cannedResp struct {
	Status int    `json:"status"`
	Body   string `json:"body"`
}

type seedBucket struct {
	Name string                           `json:"name"`
	Orig string                           `json:"orig"`
	At   string                           `json:"at"`
	Rows map[string]filedb.TorrentDetails `json:"rows"`
}

type syncScenario struct {
	Name string `json:"name"`
	// Config — init.yaml без syncapi: его генератор дописывает сам, с адресом
	// поддельного сервера (SyncAPIPrefix и SyncAPISuffix — вокруг адреса).
	Config        string                `json:"config"`
	SyncAPIPrefix string                `json:"syncapiPrefix,omitempty"`
	SyncAPISuffix string                `json:"syncapiSuffix,omitempty"`
	LastSync      string                `json:"lastsync,omitempty"`
	StarSync      string                `json:"starsync,omitempty"`
	Seed          []seedBucket          `json:"seed,omitempty"`
	Responses     map[string]cannedResp `json:"responses"`
}

type syncRequest struct {
	URI       string `json:"uri"`
	UserAgent string `json:"userAgent"`
}

type masterRow struct {
	Key        string `json:"key"`
	UpdateTime string `json:"updateTime"`
	FileTime   string `json:"fileTime"`
}

type syncResult struct {
	syncScenario
	Requests []syncRequest                               `json:"requests"`
	Files    map[string]string                           `json:"files"`
	Master   []masterRow                                 `json:"master"`
	Buckets  map[string]map[string]filedb.TorrentDetails `json:"buckets"`
}

const (
	tracker1 = "http://rutor.test/1"
	ftCSharp = int64(133932528000000020) + 504911232000000000
)

func srec(tracker, url, title, name, orig string, types any, updated string, sid, pir any, mag string) filedb.TorrentDetails {
	t := filedb.TorrentDetails{"trackerName": tracker, "url": url, "title": title, "name": name, "originalname": orig,
		"types": types, "createTime": updated, "updateTime": updated, "sid": sid, "pir": pir, "magnet": mag}
	for k, v := range t {
		if v == nil {
			delete(t, k)
		}
	}
	return t
}

func mustJSON(v any) string {
	b, err := json.Marshal(v)
	check(err)
	return string(b)
}

func col(key string, ft int64, tm string, torrents map[string]any) map[string]any {
	return map[string]any{"Key": key, "Value": map[string]any{"time": tm, "fileTime": ft, "torrents": torrents}}
}

func page(next bool, cols ...map[string]any) string {
	if cols == nil {
		cols = []map[string]any{}
	}
	return mustJSON(map[string]any{"nextread": next, "countread": len(cols), "take": 2000, "collections": cols})
}

func ok(body string) cannedResp { return cannedResp{Status: 200, Body: body} }

const confV2 = `{"fbd":true,"spidr":true,"version":2}`

func syncScenarios() []syncScenario {
	movie := []any{"movie"}
	mag := func(c byte) string { return magnet(hash(c), "") }
	full := srec("rutor", tracker1, "Матрица / The Matrix (1999)", "Матрица", "The Matrix", movie, "2024-01-10T10:00:00Z", 10, 2, mag('a'))
	kz := srec("kinozal", "http://kinozal.test/1", "Матрица (The Matrix) 1999", "Матрица", "The Matrix", movie, "2024-02-01T00:00:00Z", 15, 1, mag('b'))

	ft1 := int64(133932528000000020)
	first := page(true,
		col("матрица:thematrix", ft1, "2025-06-01T12:00:00Z", map[string]any{
			tracker1:                full,
			"http://kinozal.test/1": srec("KINOZAL", "http://kinozal.test/1", "Матрица (The Matrix) 1999", "Матрица", "The Matrix", movie, "2024-02-01T00:00:00Z", 15, 1, mag('b')),
			"http://nnmclub.test/1": srec("nnmclub", "http://nnmclub.test/1", "Матрица nnm", "Матрица", "The Matrix", movie, "2024-01-10T10:00:00Z", 1, 1, mag('c')),
			"http://rutor.test/sp":  srec("rutor", "http://rutor.test/sp", "Матрица спорт", "Матрица", "The Matrix", []any{"Sport"}, "2024-01-10T10:00:00Z", 1, 1, mag('d')),
			"http://rutor.test/sp2": srec("rutor", "http://rutor.test/sp2", "Матрица спорт строкой", "Матрица", "The Matrix", "sport", "2024-01-10T10:00:00Z", 1, 1, mag('e')),
			"http://x.test/notr":    srec("", "http://x.test/notr", "Матрица без трекера", "Матрица", "The Matrix", movie, "2024-01-10T10:00:00Z", 1, 1, mag('f')),
			"":                      srec("rutor", "http://rutor.test/byurl", "Матрица по url", "Матрица", "The Matrix", movie, "2024-01-10T10:00:00Z", 1, 1, mag('1')),
			"http://rutor.test/nil": nil,
		}),
		col("", ft1+40, "2025-06-01T12:00:01Z", map[string]any{
			"http://rutor.test/b1": srec("rutor", "http://rutor.test/b1", "Пацаны / The Boys", "Пацаны", "The Boys", []any{"serial"}, "2019-08-01T00:00:00Z", 30, 4, mag('2')),
			"http://rutor.test/t1": srec("rutor", "http://rutor.test/t1", "Только название", "", "", movie, "", 3, 0, mag('3')),
			"http://rutor.test/x":  srec("rutor", "", "", "", "", movie, "2020-01-01T00:00:00Z", 1, 1, ""),
		}),
		col(":", ft1+80, "2025-06-01T12:00:02Z", map[string]any{
			"http://rutor.test/d1": srec("rutor", "http://rutor.test/d1", "Дюна", "Дюна", "Dune", movie, "2021-11-01T00:00:00+03:00", 50, 7, mag('4')),
			// Время записи — время индекса: все макеты asTime и мимо них.
			"http://rutor.test/tz0": srec("rutor", "http://rutor.test/tz0", "Безвремя", "Безвремя", "NoZone", movie, "2021-11-02T05:06:07", int64(9007199254740993), 1, mag('a')),
			"http://rutor.test/tzf": srec("rutor", "http://rutor.test/tzf", "Дробь", "Дробь", "Frac", movie, "2021-11-03T05:06:07.25", 1, 1, mag('b')),
			"http://rutor.test/tzs": srec("rutor", "http://rutor.test/tzs", "Пробел", "Пробел", "Space", movie, "2021-11-04 05:06:07", 1, 1, mag('c')),
			"http://rutor.test/tzd": srec("rutor", "http://rutor.test/tzd", "Дата", "Дата", "DateOnly", movie, "2021-11-05", 1, 1, mag('d')),
			"http://rutor.test/tzn": srec("rutor", "http://rutor.test/tzn", "Гибрид", "Гибрид", "NanoZone", movie, "2021-11-06T05:06:07.123456789+03:00", 1, 1, mag('e')),
			"http://rutor.test/tzx": srec("rutor", "http://rutor.test/tzx", "Плохо", "Плохо", "Bad", movie, "2021-13-01", 1, 1, mag('f')),
			"http://rutor.test/tzw": srec("rutor", "http://rutor.test/tzw", "Пробелы", "Пробелы", "Spaces", movie, " 2021-11-07", 1, 1, mag('1')),
			"http://rutor.test/tzi": map[string]any{"trackerName": "rutor", "url": "http://rutor.test/tzi", "title": "Числом", "name": "Числом", "originalname": "Num",
				"types": movie, "updateTime": 5, "sid": 1, "pir": 1, "magnet": mag('2')},
			"http://rutor.test/num": map[string]any{"trackerName": "rutor", "title": "Имя числом", "name": 5, "types": movie, "sid": 1, "pir": 1, "magnet": mag('3'),
				"updateTime": "2021-11-08T00:00:00Z"},
		}),
		col("число:num", ft1+100, "2025-06-01T12:00:02Z", map[string]any{
			"http://x.test/7": map[string]any{"trackerName": 7, "url": "http://x.test/7", "title": "Трекер числом", "name": "Число", "originalname": "Num",
				"types": movie, "updateTime": "2021-11-09T00:00:00Z", "sid": 1, "pir": 1, "magnet": mag('4')},
		}),
		col("кошмары:kitchen", ft1+120, "2025-06-01T12:00:03Z", map[string]any{
			"http://nnmclub.test/k": srec("nnmclub", "http://nnmclub.test/k", "Кошмары", "Кошмары", "Kitchen", movie, "2020-01-01T00:00:00Z", 1, 1, mag('5')),
		}),
		col("наруто:naruto", ftCSharp, "2025-06-01T12:00:04Z", map[string]any{
			"http://anidub.test/n": srec("rutor", "http://anidub.test/n", "Наруто", "Наруто", "Naruto", []any{"anime"}, "2018-01-01T00:00:00Z", 7, 1, mag('6')),
			"":                     srec("rutor", "", "Наруто без адреса", "Наруто", "Naruto", []any{"anime"}, "2018-01-01T00:00:00Z", 7, 1, mag('7')),
		}),
	)
	ft2 := ftCSharp - 504911232000000000
	second := page(false,
		col("бегущий:blade", ft2+40, "2025-06-01T12:00:05Z", map[string]any{
			"http://rutor.test/br": srec("rutor", "http://rutor.test/br", "Бегущий", "Бегущий", "Blade", movie, "2018-03-01T00:00:00Z", 11, 1, mag('7')),
		}),
	)

	stubs := page(false,
		col("матрица:thematrix", ft1, "2025-06-01T12:00:00Z", map[string]any{
			tracker1:                map[string]any{"sid": 20, "pir": 3, "url": tracker1},
			"http://kinozal.test/1": map[string]any{"sid": 15, "pir": 1, "url": "http://kinozal.test/1"},
			"http://rutor.test/new": map[string]any{"sid": 5, "pir": 5, "url": "http://rutor.test/new"},
			"http://rutor.test/m2":  srec("rutor", "http://rutor.test/m2", "Матрица 2", "Матрица", "The Matrix", movie, "2025-05-01T00:00:00Z", 9, 9, mag('8')),
		}),
		col("нет:none", ft1+40, "2025-06-01T12:00:01Z", map[string]any{
			"http://rutor.test/z": map[string]any{"sid": 1, "pir": 1, "url": "http://rutor.test/z"},
		}),
	)
	seed := []seedBucket{{Name: "Матрица", Orig: "The Matrix", At: "2025-01-01T00:00:00Z",
		Rows: map[string]filedb.TorrentDetails{tracker1: full, "http://kinozal.test/1": kz}}}

	v1first := mustJSON(map[string]any{"take": 2, "torrents": []any{
		map[string]any{"key": tracker1, "value": full},
		map[string]any{"key": "http://rutor.test/v1sp", "value": srec("rutor", "http://rutor.test/v1sp", "Спорт", "Спорт", "Sport", []any{"sport"}, "2024-03-01T00:00:00Z", 1, 1, mag('9'))},
	}})
	v1ft := filedb.ToFileTimeUTC(time.Date(2024, 3, 1, 0, 0, 0, 0, time.UTC))
	v1second := mustJSON(map[string]any{"take": 2, "torrents": []any{
		map[string]any{"key": "http://nnmclub.test/v1", "value": srec("nnmclub", "http://nnmclub.test/v1", "Пацаны", "Пацаны", "The Boys", []any{"serial"}, "2024-04-01T00:00:00Z", 1, 1, mag('0'))},
	}})

	cfgFilters := "synctrackers:\n  - rutor\n  - Kinozal\nsyncsport: false\n"
	return []syncScenario{
		{Name: "v2", Config: cfgFilters, SyncAPIPrefix: "  ", SyncAPISuffix: "//  ", Responses: map[string]cannedResp{
			"/sync/conf":                          ok(confV2),
			"/sync/fdb/torrents?time=-1&start=-1": ok(first),
			fmt.Sprintf("/sync/fdb/torrents?time=%d&start=-1", ft2): ok(second),
		}},
		{Name: "v2_nofilters", Responses: map[string]cannedResp{
			"/sync/conf":                          ok(confV2),
			"/sync/fdb/torrents?time=-1&start=-1": ok(first),
			fmt.Sprintf("/sync/fdb/torrents?time=%d&start=-1", ft2): ok(second),
		}},
		{Name: "stubs", LastSync: "777", StarSync: " 555\n", Seed: seed, Responses: map[string]cannedResp{
			"/sync/conf":                            ok(confV2),
			"/sync/fdb/torrents?time=777&start=555": ok(stubs),
		}},
		{Name: "empty", LastSync: "111", StarSync: "5", Responses: map[string]cannedResp{
			"/sync/conf":                          ok(confV2),
			"/sync/fdb/torrents?time=111&start=5": ok(`{"collections":[]}`),
		}},
		{Name: "conf_type", LastSync: "111", StarSync: "5", Responses: map[string]cannedResp{
			"/sync/conf": ok(`{"fbd":1,"spidr":true}`),
		}},
		{Name: "conf_case_null_collections", LastSync: "111", StarSync: "5", Responses: map[string]cannedResp{
			"/sync/conf":                          ok(`{"FBD":true}`),
			"/sync/fdb/torrents?time=111&start=5": ok(`{"collections":null,"nextread":true}`),
		}},
		{Name: "page_error", LastSync: "abc", Responses: map[string]cannedResp{
			"/sync/conf":                          ok(confV2),
			"/sync/fdb/torrents?time=-1&start=-1": ok(first),
			fmt.Sprintf("/sync/fdb/torrents?time=%d&start=-1", ft2): {Status: 500, Body: page(false)},
		}},
		{Name: "bad_json", Responses: map[string]cannedResp{
			"/sync/conf":                          ok(confV2),
			"/sync/fdb/torrents?time=-1&start=-1": ok(`{"nextread":"yes","collections":[]}`),
		}},
		{Name: "bad_time", Responses: map[string]cannedResp{
			"/sync/conf":                          ok(confV2),
			"/sync/fdb/torrents?time=-1&start=-1": ok(`{"collections":[{"Key":"a:b","Value":{"time":"2025-06-01 12:00:00","fileTime":5,"torrents":{}}}]}`),
		}},
		// Time.UnmarshalJSON в Go 1.26 строгую проверку RFC 3339 не делает:
		// час из одной цифры и запятая перед дробью проходят.
		{Name: "loose_time", Responses: map[string]cannedResp{
			"/sync/conf": ok(confV2),
			"/sync/fdb/torrents?time=-1&start=-1": ok(`{"collections":[` +
				`{"Key":"вольное:loose","Value":{"time":"2025-06-01T1:00:00,5Z","fileTime":7,"torrents":{"http://l/1":{"title":"Вольное","trackerName":"rutor","sid":1}}}},` +
				`{"Key":"вольное2:loose2","Value":{"time":"2025-06-01T12:00:00+23:59","fileTime":8,"torrents":{"http://l/2":{"title":"Вольное 2","trackerName":"rutor","sid":2}}}}]}`),
		}},
		{Name: "float_filetime", Responses: map[string]cannedResp{
			"/sync/conf":                          ok(confV2),
			"/sync/fdb/torrents?time=-1&start=-1": ok(`{"collections":[{"Key":"a:b","Value":{"time":"2025-06-01T12:00:00Z","fileTime":1.5e17,"torrents":{}}}]}`),
		}},
		{Name: "trailing_garbage", Responses: map[string]cannedResp{
			"/sync/conf":                          ok(confV2 + ` garbage`),
			"/sync/fdb/torrents?time=-1&start=-1": ok(`{"collections":[]} {"x":`),
		}},
		{Name: "conf_error", LastSync: " 9\n", Responses: map[string]cannedResp{
			"/sync/conf": {Status: 503, Body: confV2},
		}},
		{Name: "status_201", Responses: map[string]cannedResp{
			"/sync/conf":                          ok(confV2),
			"/sync/fdb/torrents?time=-1&start=-1": {Status: 201, Body: first},
		}},
		// Повторы ключей и null: nextread=null не меняет true, повтор torrents
		// дописывает записи, torrents=null их стирает, повтор адреса заменяет
		// запись целиком, повтор поля записи — значение.
		{Name: "duplicates", Responses: map[string]cannedResp{
			"/sync/conf": ok(confV2),
			"/sync/fdb/torrents?time=-1&start=-1": ok(`{"nextread":true,"nextread":null,"countread":3,"collections":[` +
				`{"Key":"дубль:dup","Value":{"time":null,"fileTime":10,` +
				`"torrents":{"http://d/1":{"name":"Дубль","originalname":"Dup","title":"Дубль","trackerName":"rutor","types":["movie"],"sid":1,"title":"Дубль 1"}},` +
				`"torrents":{"http://d/2":{"name":"Дубль","originalname":"Dup","title":"Дубль 2","trackerName":"rutor","types":["movie"],"sid":2}}}},` +
				`{"Key":"нуль:nil","Value":{"time":"2025-06-01T12:00:00Z","fileTime":20,"torrents":{"http://n/1":{"title":"x","trackerName":"rutor"}},"torrents":null}},` +
				`{"Key":"повтор:rep","Value":{"time":"2025-06-01T12:00:00Z","fileTime":30,` +
				`"torrents":{"http://r/1":{"title":"первый","trackerName":"rutor","sid":1},"http://r/1":{"title":"второй","trackerName":"rutor"}}}}]}`),
			"/sync/fdb/torrents?time=30&start=-1": ok(`{"collections":[]}`),
		}},
		{Name: "v1_duplicates", Responses: map[string]cannedResp{
			"/sync/conf": ok(`{"fbd":false}`),
			"/sync/torrents?time=-1": ok(`{"take":1,"torrents":[{"key":"http://v/1","value":{"name":"Слияние","sid":1},` +
				`"value":{"originalname":"Merge","pir":2,"updateTime":"2024-05-01T00:00:00Z"}}]}`),
			fmt.Sprintf("/sync/torrents?time=%d", filedb.ToFileTimeUTC(time.Date(2024, 5, 1, 0, 0, 0, 0, time.UTC))): ok(
				`{"take":4,"torrents":[{"key":"","value":{"name":"По адресу","url":"http://v/3","updateTime":"2024-06-01T00:00:00Z"}},` +
					`{"key":"","value":{"name":"Без адреса"}},{"key":"http://v/2","value":{"name":"Ноль"},"value":null},null]}`),
			fmt.Sprintf("/sync/torrents?time=%d", filedb.ToFileTimeUTC(time.Time{})): ok(`{"take":5,"torrents":[]}`),
		}},
		{Name: "v1", Config: cfgFilters, Responses: map[string]cannedResp{
			"/sync/conf":             ok(`{"fbd":false}`),
			"/sync/torrents?time=-1": ok(v1first),
			fmt.Sprintf("/sync/torrents?time=%d", v1ft): ok(v1second),
		}},
		{Name: "v1_empty", LastSync: "42", Responses: map[string]cannedResp{
			"/sync/conf":             ok(`{"spidr":true}`),
			"/sync/torrents?time=42": ok(`{"take":0,"torrents":[]}`),
		}},
	}
}

func syncGen(outFile string) {
	exe, err := os.Executable()
	check(err)
	work, err := os.MkdirTemp("", "sync-golden-")
	check(err)
	defer os.RemoveAll(work)
	scenarios := syncScenarios()
	results := make([]syncResult, len(scenarios))
	var wg sync.WaitGroup
	for i, sc := range scenarios {
		dir := filepath.Join(work, sc.Name)
		check(os.MkdirAll(dir, 0o755))
		check(os.WriteFile(filepath.Join(dir, "scenario.json"), []byte(mustJSON(sc)), 0o644))
		wg.Add(1)
		go func(i int, dir string) {
			defer wg.Done()
			cmd := exec.Command(exe, "syncscenario", dir)
			cmd.Stderr = os.Stderr
			out, err := cmd.Output()
			check(err)
			check(json.Unmarshal(out, &results[i]))
		}(i, dir)
	}
	wg.Wait()
	f, err := os.Create(outFile)
	check(err)
	defer f.Close()
	enc := json.NewEncoder(f)
	enc.SetEscapeHTML(false)
	enc.SetIndent("", " ")
	check(enc.Encode(results))
	fmt.Printf("%d сценариев синхронизации\n", len(results))
}

// lineWriter отдаёт строки лога в канал.
type lineWriter struct {
	mu   sync.Mutex
	buf  []byte
	line chan string
}

func (w *lineWriter) Write(p []byte) (int, error) {
	w.mu.Lock()
	defer w.mu.Unlock()
	w.buf = append(w.buf, p...)
	for {
		i := strings.IndexByte(string(w.buf), '\n')
		if i < 0 {
			break
		}
		w.line <- string(w.buf[:i])
		w.buf = w.buf[i+1:]
	}
	return len(p), nil
}

func syncScenarioRun(dir string) {
	var sc syncScenario
	b, err := os.ReadFile(filepath.Join(dir, "scenario.json"))
	check(err)
	check(json.Unmarshal(b, &sc))
	check(os.Chdir(dir))

	var mu sync.Mutex
	var reqs []syncRequest
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		mu.Lock()
		reqs = append(reqs, syncRequest{URI: r.URL.RequestURI(), UserAgent: r.Header.Get("User-Agent")})
		mu.Unlock()
		resp, ok := sc.Responses[r.URL.RequestURI()]
		if !ok {
			http.NotFound(w, r)
			return
		}
		w.Header().Set("Content-Type", "application/json")
		w.WriteHeader(resp.Status)
		io.WriteString(w, resp.Body)
	}))
	defer srv.Close()

	yaml := sc.Config + "syncapi: \"" + sc.SyncAPIPrefix + srv.URL + sc.SyncAPISuffix + "\"\n"
	check(os.WriteFile("init.yaml", []byte(yaml), 0o644))
	cfg, err := app.LoadConfig("init.yaml")
	check(err)
	db := filedb.New(cfg, "Data")
	check(os.MkdirAll(filepath.Join("Data", "temp"), 0o755))
	for _, s := range sc.Seed {
		at, err := time.Parse(time.RFC3339, s.At)
		check(err)
		check(db.SaveBucket(db.KeyDb(s.Name, s.Orig), s.Rows, at))
	}
	check(db.SaveChangesToFileNow())
	if sc.LastSync != "" {
		check(os.WriteFile("Data/temp/lastsync.txt", []byte(sc.LastSync), 0o644))
	}
	if sc.StarSync != "" {
		check(os.WriteFile("Data/temp/starsync.txt", []byte(sc.StarSync), 0o644))
	}

	lw := &lineWriter{line: make(chan string, 1024)}
	log.SetOutput(lw)
	log.SetFlags(0)
	ctx, cancel := context.WithCancel(context.Background())
	done := make(chan struct{})
	start := time.Now()
	go func() {
		background.RunSyncCron(ctx, cfg, db)
		close(done)
	}()
	timeout := time.After(90 * time.Second)
wait:
	for {
		select {
		case l := <-lw.line:
			if strings.HasPrefix(l, "sync: end /") || strings.HasPrefix(l, "sync: conf error") {
				break wait
			}
		case <-timeout:
			check(fmt.Errorf("%s: цикл не закончился", sc.Name))
		}
	}
	cancel()
	<-done

	res := syncResult{syncScenario: sc, Requests: reqs, Files: map[string]string{}, Buckets: map[string]map[string]filedb.TorrentDetails{}}
	for _, name := range []string{"lastsync.txt", "starsync.txt"} {
		b, err := os.ReadFile(filepath.Join("Data", "temp", name))
		if err != nil {
			res.Files[name] = "<none>"
		} else {
			res.Files[name] = string(b)
		}
	}
	entries := db.UnorderedMasterEntries()
	sort.Slice(entries, func(i, j int) bool { return entries[i].Key < entries[j].Key })
	for _, e := range entries {
		ut, ft := e.Value.UpdateTime.UTC().Format(time.RFC3339Nano), fmt.Sprint(e.Value.FileTime)
		if !e.Value.UpdateTime.Before(start) {
			ut, ft = "NOW", "NOW"
		}
		res.Master = append(res.Master, masterRow{Key: e.Key, UpdateTime: ut, FileTime: ft})
		bucket, err := db.OpenRead(e.Key)
		check(err)
		res.Buckets[e.Key] = bucket
	}
	w := bufio.NewWriter(os.Stdout)
	enc := json.NewEncoder(w)
	enc.SetEscapeHTML(false)
	check(enc.Encode(res))
	check(w.Flush())
}
