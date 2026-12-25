// Эталоны для тестов крейта ulov-server из настоящего кода jacred-go.
//
//	go run . sample <Data> <n>          — n запросов по ключам настоящего индекса, в stdout
//	go run . run <Data> <requests.json> — ответы на них (формат responses.json), в stdout;
//	                                      сверка с Rust: cargo run -p ulov-server --example replay
//	go run . gen <каталог>  — пишет в каталог:
//	    data/                 — каталог Data: бакеты (записаны SaveBucket), masterDb.bz, tracks/
//	    <вариант>.init.yaml   — конфиг варианта
//	    responses.json        — запросы по порядку и ответы на них настоящего s.Handler()
//
// Каждый запрос дополнительно прогоняется до 64 раз на втором сервере со сброшенным
// кэшем. Если ответы различаются, у Go порядок в ответе случайный (обход карты),
// и запрос помечается "unordered": тест сравнивает такие ответы без учёта порядка.
//
// Запуск из корня ulov:
//
//	(cd tools/server-golden && GOWORK=off GOPROXY=off go run . gen ../../crates/server/tests/golden)
//
// Эталон клиента синхронизации (syncclient.go):
//
//	(cd tools/server-golden && GOWORK=off GOPROXY=off go run . syncgen ../../crates/server/tests/golden/syncclient.json)
//
// Эталон /dev/* (dev.go):
//
//	(cd tools/server-golden && GOWORK=off GOPROXY=off go run . devgen ../../crates/server/tests/golden)
//
// Эталон команды `jacred maintain` на том же сиде (maintain.go):
//
//	(cd tools/server-golden && GOWORK=off GOPROXY=off go run . maintaingen ../../crates/server/tests/golden)
//
// Эталон /health/background-jobs, /stats/parsers и /cron/maintenance/parseallstatus (jobs.go):
//
//	(cd tools/server-golden && GOWORK=off GOPROXY=off go run . jobsgen ../../crates/server/tests/golden/jobs.json)
//
// Эталон встроенного планировщика и счётчиков /admin/scheduler (sched.go):
//
//	(cd tools/server-golden && GOWORK=off GOPROXY=off go run . schedgen ../../crates/server/tests/golden/scheduler.json)
//
// Эталон Data/trackers.txt (RunTrackersCronOnce, trackers.go):
//
//	(cd tools/server-golden && GOWORK=off GOPROXY=off go run . trackersgen ../../crates/server/tests/golden/trackerscron.json)
//
// Эталон очереди анализа дорожек (tracks.Manager, tracks.go):
//
//	(cd tools/server-golden && GOWORK=off GOPROXY=off go run . tracksgen ../../crates/tracks/tests/golden)
package main

import (
	"bytes"
	"crypto/sha256"
	"encoding/base32"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"io"
	"log"
	"net/http"
	"net/http/httptest"
	"net/url"
	"os"
	"path/filepath"
	"regexp"
	"sort"
	"strconv"
	"strings"
	"time"

	"jacred/app"
	"jacred/core"
	"jacred/filedb"
	"jacred/server"
	"jacred/tracks"
)

func check(err error) {
	if err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
}

func main() {
	log.SetOutput(io.Discard)
	switch {
	case len(os.Args) == 3 && os.Args[1] == "gen":
		gen(os.Args[2])
	case len(os.Args) == 3 && os.Args[1] == "syncgen":
		syncGen(os.Args[2])
	case len(os.Args) == 3 && os.Args[1] == "devgen":
		devGen(os.Args[2])
	case len(os.Args) == 3 && os.Args[1] == "maintaingen":
		maintainGen(os.Args[2])
	case len(os.Args) == 4 && os.Args[1] == "devscenario":
		devScenarioRun(os.Args[2], os.Args[3])
	case len(os.Args) == 3 && os.Args[1] == "jobsgen":
		jobsGen(os.Args[2])
	case len(os.Args) == 3 && os.Args[1] == "jobsscenario":
		jobsScenarioRun(os.Args[2])
	case len(os.Args) == 3 && os.Args[1] == "schedgen":
		schedGen(os.Args[2])
	case len(os.Args) == 3 && os.Args[1] == "schedscenario":
		schedScenarioRun(os.Args[2])
	case len(os.Args) == 3 && os.Args[1] == "trackersgen":
		trackersGen(os.Args[2])
	case len(os.Args) == 3 && os.Args[1] == "trackersscenario":
		trackersScenarioRun(os.Args[2])
	case len(os.Args) == 3 && os.Args[1] == "tracksgen":
		tracksGen(os.Args[2])
	case len(os.Args) == 4 && os.Args[1] == "tracksscenario":
		tracksScenarioRun(os.Args[2], os.Args[3])
	case len(os.Args) == 3 && os.Args[1] == "syncscenario":
		syncScenarioRun(os.Args[2])
	case len(os.Args) == 4 && os.Args[1] == "sample":
		var n int
		_, err := fmt.Sscan(os.Args[3], &n)
		check(err)
		writeJSON(sample(os.Args[2], n))
	case len(os.Args) == 4 && os.Args[1] == "run":
		var reqs []request
		b, err := os.ReadFile(os.Args[3])
		check(err)
		check(json.Unmarshal(b, &reqs))
		dataDir, err := filepath.Abs(os.Args[2])
		check(err)
		work, err := os.MkdirTemp("", "server-golden-")
		check(err)
		defer os.RemoveAll(work)
		check(os.Chdir(work)) // ./Data конструкторов парсеров — не в каталоге генератора
		cfg := app.DefaultConfig()
		writeJSON(replay(reqs, map[string]app.Config{"default": cfg}, dataDir))
	default:
		fmt.Fprintln(os.Stderr, "использование: go run . gen <каталог> | sample <Data> <n> | run <Data> <requests.json>")
		os.Exit(2)
	}
}

func writeJSON(v any) {
	var buf bytes.Buffer
	enc := json.NewEncoder(&buf)
	enc.SetEscapeHTML(false)
	enc.SetIndent("", " ")
	check(enc.Encode(v))
	os.Stdout.Write(buf.Bytes())
}

// sample строит запросы разных видов по n ключам индекса, взятым через равные
// промежутки: имя и оригинальное имя — из первой записи бакета.
func sample(dataDir string, n int) []request {
	db := filedb.New(app.DefaultConfig(), dataDir)
	check(db.RebuildIndexes())
	var keys []string
	for k := range db.MasterEntries() {
		keys = append(keys, k)
	}
	sort.Strings(keys)
	var out []request
	add := func(path string) {
		out = append(out, request{Variant: "default", Method: "GET", URL: base + path, Remote: external})
	}
	esc := func(s string) string { return strings.ReplaceAll(url.QueryEscape(s), "%2B", "+") }
	for i := 0; i < n && len(keys) > 0; i++ {
		key := keys[i*len(keys)/n]
		bucket, err := db.OpenRead(key)
		if err != nil || len(bucket) == 0 {
			continue
		}
		var urls []string
		for u := range bucket {
			urls = append(urls, u)
		}
		sort.Strings(urls)
		t := bucket[urls[0]]
		name, _ := t["name"].(string)
		orig, _ := t["originalname"].(string)
		year := fmt.Sprint(t["relased"])
		if name == "" {
			name = orig
		}
		if orig == "" {
			orig = name
		}
		switch i % 9 {
		case 0:
			add("/api/v2.0/indexers/all/results?q=" + esc(name))
		case 1:
			add("/api/v2.0/indexers/all/results?title=" + esc(name) + "&title_original=" + esc(orig) + "&year=" + esc(year) + "&is_serial=" + fmt.Sprint(i%3))
		case 2:
			add("/api/v2.0/indexers/all/results/torznab/api?t=search&q=" + esc(orig))
		case 3:
			add("/api/v1/search?query=" + esc(name) + "&type=movie")
		case 4:
			add("/api/v1.0/torrents?search=" + esc(name))
		case 5:
			add("/api/v1.0/torrents?search=" + esc(orig) + "&exact=true&sort=sid")
		case 6:
			add("/api/v1.0/qualitys?name=" + esc(name) + "&originalname=" + esc(orig))
		case 7:
			add("/api/v2.0/indexers/all/results?q=" + esc(name+" S01E02"))
		case 8:
			add("/torznab/api?t=tvsearch&q=" + esc(orig+" "+year) + "&cat=5000")
		}
	}
	return out
}

type request struct {
	Variant string            `json:"variant"`
	Method  string            `json:"method"`
	URL     string            `json:"url"`
	Headers map[string]string `json:"headers,omitempty"`
	Remote  string            `json:"remote"`
	// SkipBody — тело зависит от времени сборки (/version).
	SkipBody bool `json:"skipBody,omitempty"`
	// HashBody — вместо тела его SHA-256 и длина (статика).
	HashBody bool `json:"hashBody,omitempty"`
	// NoProbe — без повторов: у запроса есть последствия (/stats/refresh).
	NoProbe bool `json:"noProbe,omitempty"`
	// WaitFile — после запроса дождаться файла в Data (его пишет фоновая задача).
	WaitFile string `json:"waitFile,omitempty"`
	// ForceUnordered — порядок случаен, но повтор этого не покажет: ответ —
	// файл, записанный один раз (stats.json).
	ForceUnordered bool `json:"-"`
	// ReqBody, ReqBodyHex — тело запроса (текст или байты в hex).
	ReqBody    string `json:"reqBody,omitempty"`
	ReqBodyHex []byte `json:"-"`
	ReqHex     string `json:"reqBodyHex,omitempty"`
	// Files — файлы (от рабочего каталога), содержимое которых после запроса
	// записывается в эталон.
	Files []string `json:"files,omitempty"`
	// Archive — тело ответа — tar.gz: в эталоне оно в hex.
	Archive bool `json:"archive,omitempty"`
}

type response struct {
	request
	Status    int               `json:"status"`
	Out       map[string]string `json:"outHeaders"`
	Body      string            `json:"body"`
	Unordered bool              `json:"unordered,omitempty"`
	// Unstable — от прогона к прогону меняется не только порядок, но и состав
	// ответа: частичный поиск с лимитом чтения берёт ключи в порядке обхода карты.
	Unstable bool `json:"unstable,omitempty"`
	// FilesOut — содержимое Files после запроса (null — файла нет).
	FilesOut map[string]*string `json:"filesOut,omitempty"`
}

// Заголовки ответа, которые сверяются.
var comparedHeaders = []string{
	"Content-Type", "X-Cache", "Allow", "X-Content-Type-Options",
	"Access-Control-Allow-Origin", "Access-Control-Allow-Headers",
	"Access-Control-Allow-Methods", "Access-Control-Allow-Private-Network",
	"Cache-Control", "Pragma", "Expires", "Vary", "Last-Modified", "Content-Length",
	"Accept-Ranges", "Content-Range", "Location", "Content-Disposition",
}

const (
	local    = "127.0.0.1:40000"
	external = "203.0.113.7:40000"
	rqnumUA  = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/106.0.0.0 Safari/537.36"
	base     = "http://jacred.test:9117"
)

var variants = map[string]string{
	"default": "listenport: 9117\n",
	"apikey":  "apikey: \"secret\"\ndevkey: \"dk\"\n",
	"nomerge": "mergeduplicates: false\nmergenumduplicates: false\ntorznab:\n  enable: true\n  enrichTitles: false\n",
	"off":     "torznab:\n  enable: false\n  enrichTitles: true\ndisable_trackers:\n  - selezen\n  - Toloka\n",
	"sync":    "opensync_v1: true\ndisable_trackers:\n  - \" Kinozal \"\n  - ANIDUB\n",
	"nosync":  "opensync: false\nopensync_v1: true\n",
	"nostats": "openstats: false\ntimeStatsUpdate: -1\n",
	"admin":   adminConfig,
}

func hash(c byte) string { return strings.Repeat(string(c), 39) + "1" }

func magnet(h, dn string, tr ...string) string {
	m := "magnet:?xt=urn:btih:" + h
	if dn != "" {
		m += "&dn=" + dn
	}
	for _, t := range tr {
		m += "&tr=" + t
	}
	return m
}

// Запись с quality и _sn: UpdateFullDetails её не переписывает (кроме size по sizeName).
func rec(tracker, url, title, name, orig string, types []any, relased any, created string, sid, pir any, mag string, extra map[string]any) filedb.TorrentDetails {
	t := filedb.TorrentDetails{
		"trackerName": tracker, "url": url, "title": title, "name": name, "originalname": orig,
		"types": types, "relased": relased, "createTime": created, "updateTime": created,
		"sid": sid, "pir": pir, "magnet": mag, "quality": 1080, "videotype": "sdr",
		"_sn": searchName(name), "_so": searchName(orig), "size": 1.5e9, "sizeName": "",
	}
	for k, v := range extra {
		if v == nil {
			delete(t, k)
		} else {
			t[k] = v
		}
	}
	return t
}

func searchName(s string) string { return core.SearchName(s) }

// Не-ASCII в адресе — %XX, как его пошлёт настоящий клиент.
func escapeNonASCII(s string) string {
	var b strings.Builder
	for i := 0; i < len(s); i++ {
		if c := s[i]; c >= 0x80 {
			fmt.Fprintf(&b, "%%%02X", c)
		} else {
			b.WriteByte(c)
		}
	}
	return b.String()
}

func buildData(dataDir string) {
	cfg := app.DefaultConfig()
	db := filedb.New(cfg, dataDir)
	at := time.Date(2025, 6, 1, 12, 0, 0, 0, time.UTC)
	save := func(name, orig string, rows map[string]filedb.TorrentDetails) {
		check(db.SaveBucket(db.KeyDb(name, orig), rows, at))
		at = at.Add(time.Hour)
	}
	movie := []any{"movie"}
	hA := hash('a')
	save("Матрица", "The Matrix", map[string]filedb.TorrentDetails{
		"http://rutor.test/1": rec("rutor", "http://rutor.test/1", "Матрица / The Matrix (1999) BDRip 1080p <HDR> & \"Co\"", "Матрица", "The Matrix", movie, 1999,
			"2024-01-10T10:00:00Z", 10, 2, magnet(hA, "Matrix", "udp%3A%2F%2Ft1"), map[string]any{"voices": []any{"Дубляж"}, "languages": []any{"rus"}}),
		"http://kinozal.test/1": rec("kinozal", "http://kinozal.test/1", "Матрица (The Matrix) 1999 BDRip", "Матрица", "The Matrix", movie, 1999,
			"2024-02-01T00:00:00.5+03:00", 15, 1, magnet(strings.ToUpper(hA), "", "udp%3A%2F%2Ft2", "udp%3A%2F%2Ft1"), map[string]any{"voices": []any{"Гоблин", "Дубляж"}}),
		"http://selezen.test/1": rec("selezen", "http://selezen.test/1", "Матрица (1999)", "Матрица", "The Matrix", movie, "1999",
			"2023-05-05T05:05:05Z", 100, 50, magnet(hA, "M%FFx"), nil),
		"http://nnmclub.test/1": rec("nnmclub", "http://nnmclub.test/1", "Матрица 2000 remaster", "Матрица", "The Matrix", movie, 2000,
			"2024-01-10T10:00:00Z", "5", 3.7, magnet(hash('b'), "X"), map[string]any{"languages": []any{"eng", ""}, "seasons": []any{}}),
		"http://anidub.test/1": rec("anidub", "http://anidub.test/1", "Матрица 2000 copy", "Матрица", "The Matrix", movie, 2000,
			"2024-01-10T10:00:00Z", 1, 0, magnet(hash('c'), ""), nil),
		"http://rutracker.test/1": rec("rutracker", "http://rutracker.test/1", "Матрица без magnet", "Матрица", "The Matrix", movie, 1999,
			"2022-01-01T00:00:00Z", 3, 3, "", nil),
		"https://toloka.test/1": rec("toloka", "https://toloka.test/1", "Матриця (1999) українською", "Матрица", "The Matrix", movie, 1999,
			"2021-01-01T00:00:00Z", 2, 2, magnet(hash('d'), "T"), map[string]any{"languages": []any{"ukr"}}),
		"http://rutor.test/kpk": rec("rutor", "http://rutor.test/kpk", "Матрица КПК версия", "Матрица", "The Matrix", movie, 1999,
			"2021-02-01T00:00:00Z", 1, 1, magnet(hash('e'), ""), nil),
		"http://rutor.test/notypes": rec("rutor", "http://rutor.test/notypes", "Матрица без типов", "Матрица", "The Matrix", []any{}, 1999,
			"2021-03-01T00:00:00Z", 1, 1, magnet(hash('f'), ""), nil),
		"rutor.test/relative": rec("rutor", "rutor.test/relative", "The Matrix relative url", "Матрица", "The Matrix", movie, 1998,
			"1999-12-31T23:00:00-02:00", 1e21, -4, magnet(hash('9'), "R"), map[string]any{"size": 1.25e-7, "voices": []any{"A", 5, "A"}}),
		"http://megapeer.test/null": nil,
	})
	save("Пацаны", "The Boys", map[string]filedb.TorrentDetails{
		"http://rutor.test/b1": rec("rutor", "http://rutor.test/b1", "Пацаны / The Boys [S01] (2019) WEB-DL", "Пацаны", "The Boys", []any{"serial"}, 2019,
			"2019-08-01T00:00:00Z", 30, 4, magnet(hash('1'), "B1"), map[string]any{"seasons": []any{1}, "voices": []any{"LostFilm"}}),
		"http://rutor.test/b2": rec("rutor", "http://rutor.test/b2", "Пацаны / The Boys [S02] (2020) WEB-DL", "Пацаны", "The Boys", []any{"serial"}, 2020,
			"2020-09-01T00:00:00Z", 40, 5, magnet(hash('2'), "B2"), map[string]any{"seasons": []any{2}}),
		"http://kinozal.test/b12": rec("kinozal", "http://kinozal.test/b12", "Пацаны (1-2 сезон)", "Пацаны", "The Boys", []any{"serial"}, 2019,
			"2020-10-01T00:00:00Z", 20, 0, magnet(hash('3'), "B12"), map[string]any{"seasons": []any{1, 2}, "languages": []any{"rus"}}),
	})
	save("Кошмары на кухне", "Kitchen Nightmares", map[string]filedb.TorrentDetails{
		"http://rutor.test/k1": rec("rutor", "http://rutor.test/k1", "Кошмары на кухне (2007)", "Кошмары на кухне", "Kitchen Nightmares", []any{"tvshow"}, 2007,
			"2020-01-01T00:00:00Z", 2, 2, magnet(hash('4'), "K"), nil),
		"http://rutor.test/k2": rec("rutor", "http://rutor.test/k2", "Кошмары на кухне (2008)", "Кошмары на кухне", "Kitchen Nightmares", []any{"tvshow"}, 2008,
			"2020-02-01T00:00:00Z", 3, 2, magnet(hash('5'), "K2"), nil),
	})
	save("Наруто", "Naruto", map[string]filedb.TorrentDetails{
		"http://anidub.test/n1": rec("anidub", "http://anidub.test/n1", "Наруто / Naruto [TV]", "Наруто", "Naruto", []any{"anime", "serial"}, 2002,
			"2018-01-01T00:00:00Z", 7, 1, magnet(hash('6'), "N"), nil),
	})
	save("Планета Земля", "Planet Earth", map[string]filedb.TorrentDetails{
		"http://rutor.test/p1": rec("rutor", "http://rutor.test/p1", "Planet Earth (2006) BBC", "Планета Земля", "Planet Earth", []any{"docuserial", "documovie"}, 2006,
			"2017-01-01T00:00:00Z", 9, 9, magnet(hash('7'), "P"), map[string]any{"languages": []any{"eng"}}),
		"http://rutor.test/s1": rec("rutor", "http://rutor.test/s1", "Планета Земля спорт", "Планета Земля", "Planet Earth", []any{"sport"}, 2006,
			"2017-02-01T00:00:00Z", 9, 9, magnet(hash('8'), "S"), nil),
	})
	save("Бегущий по лезвию 2049", "Blade Runner 2049", map[string]filedb.TorrentDetails{
		"http://rutor.test/br": rec("rutor", "http://rutor.test/br", "Бегущий по лезвию 2049 / Blade Runner 2049 (2017)", "Бегущий по лезвию 2049", "Blade Runner 2049", movie, 2017,
			"2018-03-01T00:00:00Z", 11, 1, magnet(hash('0'), "BR"), nil),
	})
	// Раздача с base32-ссылкой и дорожками в Data/tracks; без _sn — пусть
	// UpdateFullDetails заполнит её сам.
	raw, _ := hex.DecodeString("0123456789abcdef0123456789abcdef01234567")
	b32 := base32.StdEncoding.WithPadding(base32.NoPadding).EncodeToString(raw)
	save("Дюна", "Dune", map[string]filedb.TorrentDetails{
		"http://rutor.test/dune": {"trackerName": "rutor", "url": "http://rutor.test/dune", "title": "Дюна / Dune (2021) WEB-DL 2160p HDR | Пифагор",
			"name": "Дюна", "originalname": "Dune", "types": []any{"movie"}, "relased": 2021, "sizeName": "20.5 GB",
			"createTime": "2021-11-01T00:00:00Z", "updateTime": "2021-11-01T00:00:00Z", "sid": 50, "pir": 7,
			"magnet": "magnet:?xt=urn:btih:" + b32 + "&dn=Dune"},
	})
	// Крайние случаи /sync/*: размер вне int64 и дробный, languages null и с
	// повторами, без trackerName, трекер из disable_trackers другим регистром
	// и с пробелами, updateTime без зоны и без него, запись без sid.
	edge := func(url string, extra map[string]any) filedb.TorrentDetails {
		t := filedb.TorrentDetails{"trackerName": "rutor", "url": url, "title": "Синк " + url, "name": "Синк", "originalname": "Sync Edge",
			"types": []any{"movie"}, "relased": 2010, "createTime": "2010-01-01T00:00:00Z", "updateTime": "2010-01-01T00:00:00Z",
			"sid": 1, "pir": 1, "magnet": magnet(hash('s'), "S"), "quality": 1080, "videotype": "sdr",
			"_sn": searchName("Синк"), "_so": searchName("Sync Edge"), "sizeName": ""}
		for k, v := range extra {
			if v == nil {
				delete(t, k)
			} else {
				t[k] = v
			}
		}
		return t
	}
	save("Синк", "Sync Edge", map[string]filedb.TorrentDetails{
		"http://rutor.test/e1": edge("http://rutor.test/e1", map[string]any{"size": 1e21, "languages": []any{" rus ", "eng", "rus", 5, ""}}),
		"http://rutor.test/e2": edge("http://rutor.test/e2", map[string]any{"size": -4.7, "languages": "ukr"}),
		"http://rutor.test/e3": edge("http://rutor.test/e3", map[string]any{"size": "12", "updateTime": "2024-06-01T00:00:00", "sid": nil}),
		"http://rutor.test/e4": edge("http://rutor.test/e4", map[string]any{"trackerName": nil, "size": -1e21, "updateTime": nil}),
		"http://rutor.test/e5": edge("http://rutor.test/e5", map[string]any{"trackerName": " kinozal ", "size": 9.3e18}),
		"http://rutor.test/e7": edge("http://rutor.test/e7", map[string]any{"updateTime": "1000-01-01T00:00:00Z"}),
		"http://rutor.test/e6": edge("http://rutor.test/e6", map[string]any{"trackerName": 7, "updateTime": "2024-06-01T03:00:00+03:00"}),
	})
	// /stats: даты 2099 года всегда «сегодня или позже». Трекер с пробелами,
	// заглавной и пустой, время в зоне, без зоны и с пробелом, ffprobe в
	// записи, исчерпанные попытки ffprobe, плохие типы, без magnet, checkTime.
	stat := func(tracker, url, created string, extra map[string]any) filedb.TorrentDetails {
		t := rec(tracker, url, "Статистика "+url, "Статистика", "Stats Future", movie, 2099, created, 3, 1, magnet(hash('t'), "T"), extra)
		t["sizeName"] = "1.5 GB"
		return t
	}
	// rec выкидывает поля со значением nil; здесь null нужен в бакете.
	withNull := func(t filedb.TorrentDetails, key string) filedb.TorrentDetails {
		t[key] = nil
		return t
	}
	save("Статистика", "Stats Future", map[string]filedb.TorrentDetails{
		"http://rutor.test/s1":   stat("rutor", "http://rutor.test/s1", "2099-01-01T01:00:00+03:00", map[string]any{"checkTime": "2099-01-02T00:00:00Z"}),
		"http://rutor.test/s2":   stat(" rutor ", "http://rutor.test/s2", "2099-02-01T00:00:00Z", map[string]any{"ffprobe_tryingdata": 3}),
		"http://kinozal.test/s3": stat("kinozal", "http://kinozal.test/s3", "2099-03-01T00:00:00Z", map[string]any{"ffprobe": []any{map[string]any{"codec_type": "video"}}, "updateTime": "2020-01-01T00:00:00Z"}),
		"http://x.test/s4":       stat("", "http://x.test/s4", "2099-03-02T00:00:00Z", nil),
		"http://kinozal.test/s5": stat("kinozal", "http://kinozal.test/s5", "2099-04-01T00:00:00", map[string]any{"magnet": nil, "checkTime": "garbage", "sizeName": nil}),
		"http://kinozal.test/s6": stat("kinozal", "http://kinozal.test/s6", "2099-05-01 00:00:00", map[string]any{"ffprobe_tryingdata": 2}),
		"http://rutor.test/s7":   stat("rutor", "http://rutor.test/s7", "2099-06-01T00:00:00Z", map[string]any{"types": []any{"sport"}, "relased": nil}),
		"http://rutor.test/s8":   stat("Rutor", "http://rutor.test/s8", "2099-07-01T00:00:00.123Z", map[string]any{"types": nil}),
		"http://rutor.test/s9":   stat("rutor", "http://rutor.test/s9", "2098-01-01T00:00:00Z", map[string]any{"magnet": "   "}),
		"http://rutor.test/s10":  withNull(stat("rutor", "http://rutor.test/s10", "2098-02-01T00:00:00Z", nil), "ffprobe"),
	})
	check(db.SaveChangesToFileNow())
	check(os.WriteFile(filepath.Join(dataDir, "trackers.txt"), []byte("udp://tracker.example:80/announce\nhttp://t2.example/announce\n"), 0o644))

	tdir := filepath.Join(dataDir, "tracks", "01", "2")
	check(os.MkdirAll(tdir, 0o755))
	ff := `{"streams":[{"index":0,"codec_name":"hevc","codec_long_name":"H.265","codec_type":"video","width":3840,"height":1600,"tags":{"title":"<main>"}},` +
		`{"index":1,"codec_name":"eac3","codec_long_name":"E-AC-3","codec_type":"audio","channels":6,"channel_layout":"5.1","sample_rate":"48000","tags":{"language":"ENG","BPS":"768000"}},` +
		`{"index":2,"codec_name":"ac3","codec_long_name":"AC-3","codec_type":"audio","tags":{"language":"rus"}}]}`
	check(os.WriteFile(filepath.Join(tdir, "3456789abcdef0123456789abcdef01234567"), []byte(ff), 0o644))
}

func requests() []request {
	var out []request
	add := func(variant, method, path string, headers map[string]string, remote string) {
		out = append(out, request{Variant: variant, Method: method, URL: base + escapeNonASCII(path), Headers: headers, Remote: remote})
	}
	get := func(variant, path string) { add(variant, "GET", path, nil, external) }

	for _, v := range []string{"default", "nomerge", "off"} {
		j := "/api/v2.0/indexers/all/results"
		get(v, j+"?Query=матрица")
		get(v, j+"?q=matrix")
		get(v, j+"?q=matrix")
		get(v, j+"?query=The+Matrix&apikey=rus")
		get(v, "/api/v2.0/indexers/rutor/results?q=матрица")
		get(v, "/api/v2.0/indexers/KINOZAL/results?q=матрица")
		get(v, "/api/v2.0/indexers/jacred/results?title=Матрица&title_original=The+Matrix&year=1999&is_serial=1")
		get(v, j+"?title=Матрица&year=2000")
		get(v, j+"?title=Матрица&is_serial=2")
		get(v, j+"?title_original=the+boys&is_serial=2&year=2020")
		get(v, j+"?q=Пацаны+S02E03")
		get(v, j+"?q=Пацаны+2+сезон")
		get(v, j+"?q=The+Matrix+1999")
		get(v, j+"?q=Blade+Runner+2049")
		get(v, j+"?q=кошмары")
		get(v, j+"?q=наруто&category=5070")
		get(v, j+"?q=земля&category=5080")
		get(v, j+"?q=земля&apikey=rus")
		get(v, j+"?q=дюна")
		get(v, j+"?q=x")
		get(v, j)
		get(v, "/API/V2.0/Indexers/All/Results?q=matrix&x=1")
		get(v, j+"x?q=matrix")
		add(v, "GET", j+"?query=Матрица+The+Matrix+1999", map[string]string{"User-Agent": rqnumUA}, external)
		add(v, "GET", j+"?query=Матрица+1999", map[string]string{"User-Agent": rqnumUA}, external)
		add(v, "GET", j+"?query=Пацаны+The+Boys", map[string]string{"User-Agent": rqnumUA}, external)

		t := "/api/v2.0/indexers/all/results/torznab/api"
		get(v, t+"?t=caps")
		get(v, "/torznab/api?t=indexers")
		get(v, "/torznab/api?t=indexers&configured=false")
		get(v, "/torznab/api?t=search")
		get(v, "/torznab/api?t=search&q=matrix")
		get(v, "/torznab/api?t=search&q=matrix")
		if v == "nomerge" {
			// Окно — только там, где порядок выдачи у Go не случаен.
			get(v, "/api/v1/indexer/all/newznab?t=movie&q=матрица&limit=2&offset=1")
		}
		get(v, "/api/v1/indexer/all/newznab?t=movie&q=матрица&offset=99")
		// Осознанное отличие: id 1 у Go — имя трекера, и выдача пуста (DEVIATIONS в тесте).
		get(v, "/api/v1/indexer/1/newznab?t=movie&q=матрица&offset=99")
		get(v, "/api/v2.0/indexers/toloka/results/torznab/api?t=search&q=матрица")
		get(v, "/torznab/api?t=tvsearch&q=пацаны+S01E01&cat=5000,5070")
		get(v, "/torznab/api?t=search&q=дюна")
		get(v, "/torznab/api?t=search&q=кошмары&cat=+5020,2000")
		add(v, "HEAD", t+"?t=caps", nil, external)
		add(v, "POST", "/torznab/api?t=caps", nil, external)
		add(v, "GET", t+"?t=caps", map[string]string{"X-Forwarded-Proto": "https, http", "X-Forwarded-Host": " proxy.example , other"}, external)

		get(v, "/api/v1/indexer")
		get(v, "/api/v1/indexer/1")
		get(v, "/api/v1/indexer/2")
		add(v, "POST", "/api/v1/indexer", nil, external)
		get(v, "/api/v1/search?query=matrix&type=movie")
		get(v, "/api/v1/search?query=matrix&indexerIds=5")
		get(v, "/api/v1/search?query=matrix&indexerIds=5,-2")
		get(v, "/api/v1/search?query=пацаны&categories=5000")
		get(v, "/api/v1/search?query=дюна")
		get(v, "/api/v1/search")

		tr := "/api/v1.0/torrents"
		get(v, tr+"?search=матрица")
		get(v, tr+"?search=матрица&exact=true")
		get(v, tr+"?search=матрица&sort=sid")
		get(v, tr+"?search=матрица&sort=size&tracker=rutor")
		get(v, tr+"?search=пацаны&season=2")
		get(v, tr+"?search=Пацаны+2+сезон")
		get(v, tr+"?q=the+matrix&altname=пацаны&exact=1&type=serial")
		get(v, tr+"?search=a")
		get(v, tr+"?search=матрица&relased=2000&quality=1080&videotype=sdr")
		get(v, tr+"?search=пацаны&voice=LostFilm")

		q := "/api/v1.0/qualitys"
		get(v, q+"?name=матрица")
		get(v, q+"?name=матрица&originalname=the+boys")
		get(v, q+"?originalname=the+boys&take=1&page=2")
		get(v, q+"?name=земля&type=docuserial&take=-1")
		get(v, q)

		get(v, "/health")
		out = append(out, request{Variant: v, Method: "GET", URL: base + "/version", Remote: external, SkipBody: true})
		get(v, "/lastupdatedb")
		get(v, "/api/v1.0/conf?apikey=x")
		add(v, "GET", "/jsondb/save", nil, local)
		add(v, "GET", "/jsondb/save", nil, external)
		add(v, "OPTIONS", "/api/v2.0/indexers/all/results", nil, external)
		add(v, "OPTIONS", "/dev/anything", nil, external)
	}

	syncRequests(get)
	staticRequests(&out)
	statsRequests(&out)

	k := "/api/v2.0/indexers/all/results?q=matrix"
	get("apikey", k)
	get("apikey", k+"&apikey=secret")
	get("apikey", k+"&apikey=wrong")
	add("apikey", "GET", k, map[string]string{"X-Api-Key": " secret "}, external)
	add("apikey", "GET", k, map[string]string{"Authorization": "BEARER secret"}, external)
	add("apikey", "GET", k, map[string]string{"Authorization": "Basic secret"}, external)
	get("apikey", "/health")
	get("apikey", "/api/v1.0/conf?apikey=secret")
	get("apikey", "/api/v1.0/conf?apiKey=secret")
	get("apikey", "/api/v1.0/conf?apikey=bad")
	add("apikey", "GET", "/jsondb/save?apikey=secret", nil, local)
	add("apikey", "GET", "/jsondb/save?apikey=secret&devkey=dk", nil, local)
	add("apikey", "GET", "/jsondb/save?apikey=secret", map[string]string{"X-Dev-Key": "dk"}, local)
	add("apikey", "GET", "/jsondb/save?apikey=secret", map[string]string{"X-Dev-Key": "dk"}, external)
	add("apikey", "OPTIONS", k, nil, external)
	add("apikey", "GET", k+"&apikey=secret", nil, "[::ffff:192.168.1.9]:5000")
	add("apikey", "GET", "/torznab/api?t=caps&apikey=secret", nil, "[fe80::1]:5000")
	// Последними: эти запросы меняют конфиг и файлы.
	adminRequests(&out)
	return out
}

func newServer(cfg app.Config, dataDir string) *server.Server {
	db := filedb.New(cfg, dataDir)
	check(db.RebuildIndexes())
	td := tracks.New(dataDir)
	check(td.Load())
	return server.New(cfg, db, td, "")
}

func do(h http.Handler, r request) (int, http.Header, string) {
	var body io.Reader
	switch {
	case r.ReqBodyHex != nil:
		body = bytes.NewReader(r.ReqBodyHex)
	case r.ReqBody != "":
		body = strings.NewReader(r.ReqBody)
	}
	req := httptest.NewRequest(r.Method, r.URL, body)
	for k, v := range r.Headers {
		if k == "Host" {
			req.Host = v
			continue
		}
		req.Header.Set(k, v)
	}
	req.RemoteAddr = r.Remote
	rec := httptest.NewRecorder()
	h.ServeHTTP(rec, req)
	hdr := rec.Header()
	// Как на проводе: net/http снимает их у ответа 304 (suppressedHeaders304).
	if rec.Code == http.StatusNotModified {
		for _, k := range []string{"Content-Type", "Content-Length", "Transfer-Encoding"} {
			hdr.Del(k)
		}
	}
	out := rec.Body.String()
	// Граница multipart/byteranges случайна: в эталоне — BOUNDARY (той же длины
	// нет, но Content-Length остаётся настоящим).
	const multipart = "multipart/byteranges; boundary="
	if ct := hdr.Get("Content-Type"); strings.HasPrefix(ct, multipart) {
		out = strings.ReplaceAll(out, ct[len(multipart):], "BOUNDARY")
		hdr.Set("Content-Type", multipart+"BOUNDARY")
	}
	return rec.Code, hdr, out
}

func gen(outDir string) {
	outDir, err := filepath.Abs(outDir)
	check(err)
	// Только свои файлы: syncclient.json рядом пишет syncgen.
	check(os.RemoveAll(filepath.Join(outDir, "data")))
	check(os.RemoveAll(filepath.Join(outDir, "responses.json")))
	olds, err := filepath.Glob(filepath.Join(outDir, "*.init.yaml"))
	check(err)
	for _, f := range olds {
		check(os.Remove(f))
	}
	work, err := os.MkdirTemp("", "server-golden-")
	check(err)
	defer os.RemoveAll(work)
	// Конструкторы парсеров в server.New работают с ./Data — пусть это будет
	// временный каталог, а не каталог генератора.
	check(os.Chdir(work))
	dataDir := filepath.Join(work, "Data")
	buildData(dataDir)
	adminVariantFiles(work, dataDir, outDir)
	// Как cmd/main.go: реестр Cloudflare — глобальный, читается один раз.
	core.SetCFAutoPersistFile(filepath.Join(dataDir, "temp", "cf_auto.json"))
	nextRunTable(filepath.Join(outDir, "nextrun.json"))

	// Как cmd/main.go: Data/temp есть с запуска (туда пишется stats.json).
	check(os.MkdirAll(filepath.Join(dataDir, "temp"), 0o755))
	check(os.MkdirAll(filepath.Join(outDir, "data"), 0o755))
	for _, name := range []string{"fdb", "tracks", "masterDb.bz", "trackers.txt", "temp", "cookie"} {
		copyTree(filepath.Join(dataDir, name), filepath.Join(outDir, "data", name))
	}

	cfgs := map[string]app.Config{}
	for name, text := range variants {
		path := filepath.Join(outDir, name+".init.yaml")
		check(os.WriteFile(path, []byte(text), 0o644))
		cfg, err := app.LoadConfig(path)
		check(err)
		cfgs[name] = cfg
	}

	out := replay(requests(), cfgs, dataDir)
	var buf bytes.Buffer
	enc := json.NewEncoder(&buf)
	enc.SetEscapeHTML(false)
	enc.SetIndent("", " ")
	check(enc.Encode(out))
	check(os.WriteFile(filepath.Join(outDir, "responses.json"), buf.Bytes(), 0o644))

	n, u := 0, 0
	for _, r := range out {
		if r.Unordered {
			n++
		}
		if r.Unstable {
			u++
		}
	}
	keys := make([]string, 0, len(variants))
	for k := range variants {
		keys = append(keys, k)
	}
	sort.Strings(keys)
	fmt.Printf("%d запросов (%d с порядком и %d с составом, зависящими от обхода карт), варианты %v\n", len(out), n, u, keys)
}

// replay прогоняет запросы по порядку через s.Handler() своего варианта и
// проверяет на втором сервере, не случаен ли порядок в ответе.
func replay(reqs []request, cfgs map[string]app.Config, dataDir string) []response {
	servers := map[string]http.Handler{}
	probes := map[string]*server.Server{}
	var out []response
	for _, r := range reqs {
		cfg := cfgs[r.Variant]
		h, ok := servers[r.Variant]
		if !ok {
			h = newServer(cfg, dataDir).Handler()
			servers[r.Variant] = h
			probes[r.Variant] = newServer(cfg, dataDir)
		}
		status, hdr, body := do(h, r)
		if r.WaitFile != "" {
			waitFile(filepath.Join(dataDir, r.WaitFile))
		}
		if r.ReqBodyHex != nil {
			r.ReqHex = hex.EncodeToString(r.ReqBodyHex)
		}
		resp := response{request: r, Status: status, Out: map[string]string{}, Body: body, Unordered: r.ForceUnordered}
		if r.Archive {
			resp.Body = hex.EncodeToString([]byte(body))
		}
		if len(r.Files) > 0 {
			resp.FilesOut = map[string]*string{}
			for _, f := range r.Files {
				if b, err := os.ReadFile(f); err == nil {
					s := string(b)
					resp.FilesOut[f] = &s
				} else {
					resp.FilesOut[f] = nil
				}
			}
		}
		for _, k := range comparedHeaders {
			if v := hdr.Get(k); v != "" {
				resp.Out[k] = v
			}
		}
		if r.HashBody {
			body = fmt.Sprintf("sha256:%x len=%d", sha256.Sum256([]byte(body)), len(body))
			resp.Body = body
		}
		if r.SkipBody {
			resp.Body = ""
		} else if !r.NoProbe {
			p := probes[r.Variant]
			sorted := normalize(body)
			for i := 0; i < 64 && !resp.Unstable; i++ {
				p.UpdateConfig(cfg) // сбрасывает кэш ответов
				_, _, again := do(p.Handler(), r)
				if r.HashBody {
					again = fmt.Sprintf("sha256:%x len=%d", sha256.Sum256([]byte(again)), len(again))
				}
				if clockless(again) != clockless(body) {
					resp.Unordered = true
					resp.Unstable = normalize(again) != sorted
				}
				if resp.Unordered && i >= 16 {
					break
				}
			}
		}
		out = append(out, resp)
	}
	return out
}

var (
	pubDateNow     = regexp.MustCompile(`<pubDate>[^<]* 20(2[6-9]|[3-9][0-9]) [^<]*</pubDate>`)
	publishDateNow = regexp.MustCompile(`"publishDate":"20(2[6-9]|[3-9][0-9])-[^"]*"`)
	ageField       = regexp.MustCompile(`"(age|ageHours|ageMinutes)":[-0-9.e+]+`)
	metaTime       = regexp.MustCompile(`"(now|modifiedAt)":"[^"]*"`)
	metaAge        = regexp.MustCompile(`,"ageSeconds":[0-9-]+`)
)

// clockless — тело без того, что зависит от часов (/stats/meta): так повтор
// не примет разницу во времени за случайный порядок. Те же маски — в
// crates/server/tests/support.
func clockless(body string) string {
	body = metaTime.ReplaceAllString(body, `"$1":"NOW"`)
	return metaAge.ReplaceAllString(body, "")
}

// normalize — тело без порядка и без того, что зависит от часов: в JSON
// массивы отсортированы, в XML — блоки <item>. Те же правила, что в
// crates/server/tests/support.
func normalize(body string) string {
	body = clockless(body)
	body = pubDateNow.ReplaceAllString(body, "<pubDate>NOW</pubDate>")
	body = publishDateNow.ReplaceAllString(body, `"publishDate":"NOW"`)
	body = ageField.ReplaceAllString(body, `"$1":0`)
	var v any
	dec := json.NewDecoder(strings.NewReader(body))
	dec.UseNumber()
	if dec.Decode(&v) == nil {
		b, err := json.Marshal(sortArrays(v))
		check(err)
		return string(b)
	}
	const open, end = "    <item>", "    </item>\n"
	start := strings.Index(body, open)
	if start < 0 {
		return body
	}
	stop := strings.LastIndex(body, end) + len(end)
	items := strings.SplitAfter(body[start:stop], end)
	sort.Strings(items)
	return body[:start] + strings.Join(items, "") + body[stop:]
}

func sortArrays(v any) any {
	switch x := v.(type) {
	case []any:
		keys := make([]string, len(x))
		for i := range x {
			x[i] = sortArrays(x[i])
			b, err := json.Marshal(x[i])
			check(err)
			keys[i] = string(b)
		}
		sort.Sort(byKey{keys, x})
	case map[string]any:
		for k := range x {
			x[k] = sortArrays(x[k])
		}
	}
	return v
}

type byKey struct {
	keys []string
	vals []any
}

func (b byKey) Len() int           { return len(b.keys) }
func (b byKey) Less(i, j int) bool { return b.keys[i] < b.keys[j] }
func (b byKey) Swap(i, j int) {
	b.keys[i], b.keys[j] = b.keys[j], b.keys[i]
	b.vals[i], b.vals[j] = b.vals[j], b.vals[i]
}

func copyTree(src, dst string) {
	info, err := os.Stat(src)
	check(err)
	if !info.IsDir() {
		b, err := os.ReadFile(src)
		check(err)
		check(os.MkdirAll(filepath.Dir(dst), 0o755))
		check(os.WriteFile(dst, b, 0o644))
		return
	}
	entries, err := os.ReadDir(src)
	check(err)
	for _, e := range entries {
		if strings.HasSuffix(e.Name(), ".tmp") {
			continue
		}
		copyTree(filepath.Join(src, e.Name()), filepath.Join(dst, e.Name()))
	}
}

// syncRequests — /sync/*. Пороги FILETIME — по времени записей: индекс
// пересобирается по самому позднему updateTime бакета.
func syncRequests(get func(variant, path string)) {
	ft := func(y int, m time.Month, d, h, min int) string {
		return strconv.FormatInt(filedb.ToFileTimeUTC(time.Date(y, m, d, h, min, 0, 0, time.UTC)), 10)
	}
	// Бакеты записаны с 2025-06-01 12:00 через час (buildData); start — по
	// updateTime записей: у трёх «Матриц» он раньше, у kinozal позже.
	mid, boys, start := ft(2025, 6, 1, 14, 30), ft(2025, 6, 1, 13, 0), ft(2024, 1, 15, 0, 0)
	for _, v := range []string{"default", "sync", "nosync"} {
		get(v, "/sync/conf")
		get(v, "/sync/tracks")
		get(v, "/SYNC/Tracks/Check?x=1")
		f := "/sync/fdb"
		for _, q := range []string{"", "?limit=2", "?key=матрица", "?key=:t&limit=3", "?take=3", "?take=3&limit=2",
			"?q=x", "?Key=x", "?key=%20матрица%20&limit=5", "?limit=0", "?limit=-5", "?limit=abc", "?limit=+1", "?limit=99999999999999999999", "?key=нет"} {
			get(v, f+q)
		}
		t := "/sync/fdb/torrents"
		for _, q := range []string{"", "?time=1", "?time=1&take=3&limit=9", "?time=1&limit=2", "?time=" + mid, "?time=" + boys,
			"?time=1&spidr=true", "?time=1&spidr=1", "?time=1&spidr=yes", "?time=1&start=" + start, "?time=1&start=0",
			"?time=1&start=99999999999999999999", "?time=1&start=-1", "?fileTime=1", "?time=1&startTime=1", "?time=1&spider=1",
			"?time=-1", "?time=abc", "?time=600000000000000000", "?time=1&take=0&limit=0", "?time=99999999999999999999",
			"?time=+1&limit=1", "?time=%201%20", "?time=1&take=10&limit=1", "?time=1&take=8&limit=1"} {
			get(v, t+q)
		}
		s := "/sync/torrents"
		for _, q := range []string{"", "?time=1", "?time=1&take=2&limit=1", "?time=1&limit=3", "?time=1&trackerName=RUTOR",
			"?time=1&tracker=kinozal", "?time=1&trackerName=%20&tracker=anidub", "?time=" + mid, "?fileTime=1&take=-1", "?time=0"} {
			get(v, s+q)
		}
	}
	get("apikey", "/sync/conf")
	get("apikey", "/sync/fdb?limit=1")
	get("off", "/sync/fdb/torrents?time=1")
}
