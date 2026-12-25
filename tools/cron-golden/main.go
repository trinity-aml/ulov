// Эталоны для тестов крейта ulov-cron: настоящий парсер jacred-go обходит
// поддельный сайт со снимками страниц, и то, что он ответил и записал в базу,
// выгружается в JSON — по файлу на трекер.
//
//	go run . <каталог снимков> <каталог эталонов> [трекер]
//
// Запуск из корня ulov:
//
//	(cd tools/cron-golden && GOWORK=off GOPROXY=off go run . ../../crates/cron/tests/fixtures ../../crates/cron/tests/golden)
//
// Поддельный сайт каждого трекера повторён в его тесте в crates/cron/tests.
package main

import (
	"encoding/json"
	"fmt"
	"io"
	"log"
	"os"
	"os/exec"
	"path/filepath"
	"sort"
	"strings"
	"time"

	"jacred/core"
	"jacred/filedb"
)

func check(err error) {
	if err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
}

// Трекеры по порядку. Каждый строится в своём процессе: filedb в jacred-go
// кэширует пути бакетов (pathCache) и сами бакеты (evercache) на весь
// процесс, и бакет с тем же ключом у следующего трекера читался бы из
// каталога предыдущего — вместе с его раздачами.
var goldens = []struct {
	name string
	run  func(fixtures string) map[string]any
}{
	{"anibelka", anibelkaGolden},
	{"mazepa", mazepaGolden},
	{"torrentby", torrentbyGolden},
	{"nnmclub", nnmclubGolden},
	{"rutor", rutorGolden},
	{"rutracker", rutrackerGolden},
	{"kinozal", kinozalGolden},
	{"toloka", tolokaGolden},
	{"ultradox", ultradoxGolden},
	{"animelayer", animelayerGolden},
	{"selezen", selezenGolden},
	{"subsplease", subspleaseGolden},
	{"aniliberty", anilibertyGolden},
	{"knaben", knabenGolden},
	{"anistar", anistarGolden},
	{"anidub", anidubGolden},
	{"leproduction", leproductionGolden},
	{"megapeer", megapeerGolden},
	{"korsars", korsarsGolden},
	{"anifilm", anifilmGolden},
	{"lostfilm", lostfilmGolden},
}

func main() {
	log.SetOutput(io.Discard)
	switch len(os.Args) {
	case 3:
		exe, err := os.Executable()
		check(err)
		for _, g := range goldens {
			cmd := exec.Command(exe, os.Args[1], os.Args[2], g.name)
			cmd.Stdout, cmd.Stderr = os.Stdout, os.Stderr
			check(cmd.Run())
		}
	case 4:
		fixtures, out, name := os.Args[1], os.Args[2], os.Args[3]
		for _, g := range goldens {
			if g.name == name {
				write(filepath.Join(out, name+".json"), g.run(filepath.Join(fixtures, name)))
				return
			}
		}
		check(fmt.Errorf("неизвестный трекер %q", name))
	default:
		fmt.Fprintln(os.Stderr, "использование: go run . <каталог снимков> <каталог эталонов> [трекер]")
		os.Exit(2)
	}
}

func write(path string, v any) {
	b, err := json.MarshalIndent(v, "", " ")
	check(err)
	check(os.WriteFile(path, append(b, '\n'), 0o644))
}

func readFixture(dir, name string) string {
	b, err := os.ReadFile(filepath.Join(dir, name))
	check(err)
	return string(b)
}

// workDir — свой каталог Data на один прогон; хранилище кук и реестр
// Cloudflare в jacred-go глобальные и переводятся туда же.
func workDir() string {
	work, err := os.MkdirTemp("", "cron-golden-")
	check(err)
	core.SetSessionStoreDir(filepath.Join(work, "cookie"))
	core.SetCFAutoPersistFile(filepath.Join(work, "temp", "cf_auto.json"))
	return work
}

// dumpBuckets — все бакеты базы. Адрес сервера случаен и заменяется на
// http://HOST; updateTime — «сейчас», как и createTime не раньше start (у
// раздачи без разборчивой даты), а createTime ровно на сутки раньше —
// «вчера» (torrentby).
func dumpBuckets(db *filedb.DB, srvURL string, start time.Time) map[string]any {
	buckets := map[string]any{}
	for key := range db.MasterEntries() {
		b, err := db.OpenReadNoCache(key)
		check(err)
		raw, err := json.Marshal(b)
		check(err)
		var rows map[string]map[string]any
		check(json.Unmarshal([]byte(strings.ReplaceAll(string(raw), srvURL, "http://HOST")), &rows))
		for _, row := range rows {
			if u, _ := row["updateTime"].(string); u != "" {
				row["updateTime"] = "<now>"
			}
			if c, _ := row["createTime"].(string); c != "" {
				if t, err := time.Parse(time.RFC3339Nano, c); err == nil {
					switch day := start.Add(-24 * time.Hour); {
					case !t.Before(start):
						row["createTime"] = "<now>"
					case !t.Before(day) && t.Before(day.Add(time.Hour)):
						row["createTime"] = "<yesterday>"
					}
				}
			}
			sortMapOrdered(row)
		}
		buckets[key] = rows
	}
	return buckets
}

// sortMapOrdered сортирует поля, которые Go собирает обходом карты, и порядок
// их от прогона к прогону разный: voices, languages, seasons. Rust пишет их
// по порядку (DEVIATIONS в crates/filedb/tests/golden.rs).
func sortMapOrdered(row map[string]any) {
	for _, k := range []string{"voices", "languages"} {
		if arr, ok := row[k].([]any); ok {
			sort.Slice(arr, func(i, j int) bool { return arr[i].(string) < arr[j].(string) })
		}
	}
	if arr, ok := row["seasons"].([]any); ok {
		sort.Slice(arr, func(i, j int) bool { return arr[i].(float64) < arr[j].(float64) })
	}
}

// pageBlocks — синтетика по страницам: блоки «<!-- page: имя -->».
func pageBlocks(text string) map[string]string {
	out := map[string]string{}
	for _, part := range strings.Split(text, "<!-- page: ")[1:] {
		name, rows, ok := strings.Cut(part, " -->\n")
		if ok {
			out[name] = rows
		}
	}
	return out
}
