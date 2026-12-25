package main

// Эталон журнала изменений базы (logFdb, filedb/fdblog.go).
//
// Часть "steps": настоящий filedb.DB с logFdb: true. Шаги по порядку —
// сохранение бакета из JSON, слияние записей (TorrentRecord.ToMap и
// MergeTorrent, как у парсеров), запись несохранённых бакетов на диск, порча
// файла бакета. После каждого шага — новые строки журнала: время записи
// ("ts") и время «сейчас» в полях записи заменены на NOW, строки
// отсортированы (у Go порядок — обход карты).
//
// Часть "cleanup": NewFdbLogger и CleanupLogs на каталоге с файлами разного
// имени, размера и возраста; что осталось и куда легла следующая строка.

import (
	"encoding/json"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"time"

	"jacred/app"
	"jacred/filedb"
)

type fdbStep struct {
	Op    string          `json:"op"`
	Key   string          `json:"key,omitempty"`
	Input json.RawMessage `json:"input,omitempty"`
	Lines []string        `json:"lines"`
}

type cleanupFile struct {
	Name    string  `json:"name"`
	Size    int     `json:"size,omitempty"`
	AgeDays float64 `json:"ageDays,omitempty"`
	Dir     bool    `json:"dir,omitempty"`
	Symlink bool    `json:"symlink,omitempty"`
}

type cleanupCase struct {
	Name          string        `json:"name"`
	Files         []cleanupFile `json:"files"`
	RetentionDays int           `json:"retentionDays"`
	MaxSizeMb     int           `json:"maxSizeMb"`
	MaxFiles      int           `json:"maxFiles"`
	// Перед очисткой журнал пишет строку: сегодняшний файл открыт.
	Current bool `json:"current"`
	// Что осталось (сегодняшний файл — TODAY).
	Remaining []string `json:"remaining"`
	// Строк в сегодняшнем файле после ещё одной строки.
	TodayLines int `json:"todayLines"`
}

// maskTimes заменяет на NOW время в полях ts, createTime, updateTime и
// checkTime, если оно между from и to; ts обязано там быть.
func maskTimes(line string, from, to time.Time) string {
	for _, key := range []string{"ts", "createTime", "updateTime", "checkTime"} {
		marker := `"` + key + `":"`
		var out strings.Builder
		rest := line
		for {
			i := strings.Index(rest, marker)
			if i < 0 {
				out.WriteString(rest)
				break
			}
			out.WriteString(rest[:i+len(marker)])
			rest = rest[i+len(marker):]
			j := strings.IndexByte(rest, '"')
			val := rest[:j]
			t, err := time.Parse(time.RFC3339Nano, val)
			if err == nil && !t.Before(from) && !t.After(to) {
				out.WriteString("NOW")
			} else {
				if key == "ts" {
					panic("ts вне прогона: " + val)
				}
				out.WriteString(val)
			}
			rest = rest[j:]
		}
		line = out.String()
	}
	return line
}

func fdblog() map[string]any {
	work, err := os.MkdirTemp("", "fdblog-golden-")
	check(err)
	defer os.RemoveAll(work)
	return map[string]any{
		"steps":   fdblogSteps(filepath.Join(work, "Data")),
		"cleanup": fdblogCleanup(filepath.Join(work, "cleanup")),
	}
}

func fdblogSteps(dataDir string) []fdbStep {
	cfg := app.DefaultConfig()
	cfg.LogFdb = true
	cfg.LogFdbRetentionDays = 0
	db := filedb.New(cfg, dataDir)
	from := time.Now().Add(-time.Minute)
	logPath := filepath.Join(dataDir, "log", "fdb."+time.Now().Format("2006-01-02")+".log")
	seen := 0

	var steps []fdbStep
	record := func(st fdbStep) {
		db.FlushFdbLog()
		data, _ := os.ReadFile(logPath)
		text := string(data)
		if text != "" && !strings.HasSuffix(text, "\n") {
			panic("строка журнала без перевода строки")
		}
		all := strings.SplitAfter(text, "\n")
		all = all[:len(all)-1]
		var fresh []string
		to := time.Now().Add(time.Minute)
		for _, l := range all[seen:] {
			fresh = append(fresh, maskTimes(strings.TrimSuffix(l, "\n"), from, to))
		}
		seen = len(all)
		sort.Strings(fresh)
		if fresh == nil {
			fresh = []string{}
		}
		st.Lines = fresh
		steps = append(steps, st)
	}
	at := time.Date(2021, 3, 4, 5, 6, 7, 0, time.UTC)
	save := func(key, input string) {
		var b map[string]filedb.TorrentDetails
		check(json.Unmarshal([]byte(input), &b))
		check(db.SaveBucket(key, b, at))
		record(fdbStep{Op: "save", Key: key, Input: json.RawMessage(input)})
	}
	// Слияние, как у парсеров: записи — TorrentRecord.ToMap, в Rust уходит
	// JSON карты.
	merge := func(key, input string) {
		var recs []filedb.TorrentRecord
		check(json.Unmarshal([]byte(input), &recs))
		bucket, err := db.OpenReadOrEmpty(key)
		check(err)
		var maps []filedb.TorrentDetails
		changed := false
		for _, r := range recs {
			inc := r.ToMap()
			maps = append(maps, inc)
			url, _ := inc["url"].(string)
			res := filedb.MergeTorrent(bucket[url], inc, 0)
			if !res.Changed {
				continue
			}
			bucket[url] = res.Torrent
			changed = true
		}
		if changed {
			check(db.SaveBucket(key, bucket, at))
		}
		raw, err := json.Marshal(maps)
		check(err)
		record(fdbStep{Op: "merge", Key: key, Input: raw})
	}
	flush := func() {
		db.FlushDirtyBuckets()
		record(fdbStep{Op: "flush"})
	}

	const film = `"trackerName":"rutor","types":["movie"],"name":"Фильм","originalname":"Film","relased":2020,"magnet":"magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567","createTime":"2020-01-02T03:04:05Z","updateTime":"2020-01-02T03:04:05Z"`
	base := `{
 "http://t/1": {` + film + `,"url":"http://t/1","title":"Фильм / Film (2020) WEB-DL 1080p","sizeName":"1.5 GB","sid":5,"pir":1},
 "http://t/2": {` + film + `,"url":"http://t/2","title":"Фильм / Film (2020) 720p","sizeName":"500 KB","sid":2},
 "http://t/null": null,
 "http://t/<&>` + "\u2028" + `": {"title":"a <b> & c","sid":1e21,"pir":1.25e-7,"x":-0,"y":12345678901234567890,"z":[1,"a",null,{"k":true}],"e":{}}
}`
	key := "фильм:film"
	// Новый бакет: все записи — без existing; у null — только адрес.
	save(key, base)
	// Тот же бакет ещё раз: прежняя версия — несохранённая, из памяти.
	save(key, base)
	// На диск, и снова тот же бакет: прежняя версия — с диска.
	flush()
	save(key, base)
	// Слияние: у t/1 сменились сиды, t/3 — новая.
	merge(key, `[
 {"trackerName":"rutor","types":["movie"],"url":"http://t/1","title":"Фильм / Film (2020) WEB-DL 1080p","sid":7,"pir":1,"sizeName":"1.5 GB","magnet":"magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567","createTime":"2020-01-02T03:04:05Z","name":"Фильм","originalname":"Film","relased":2020},
 {"trackerName":"rutor","types":["movie"],"url":"http://t/3","title":"Фильм / Film (2020) 2160p","sid":3,"sizeName":"40 GB","magnet":"magnet:?xt=urn:btih:1123456789abcdef0123456789abcdef01234567","createTime":"2020-01-02T03:04:05Z","name":"Фильм","originalname":"Film","relased":2020}
]`)
	// С диска: у t/2 сменилось название, t/1 тот же.
	flush()
	merge(key, `[
 {"trackerName":"rutor","types":["movie"],"url":"http://t/2","title":"Фильм / Film (2020) 720p HDR","sid":2,"sizeName":"500 KB","magnet":"magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567","createTime":"2020-01-02T03:04:05Z","name":"Фильм","originalname":"Film","relased":2020},
 {"trackerName":"rutor","types":["movie"],"url":"http://t/1","title":"Фильм / Film (2020) WEB-DL 1080p","sid":7,"pir":1,"sizeName":"1.5 GB","magnet":"magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567","createTime":"2020-01-02T03:04:05Z","name":"Фильм","originalname":"Film","relased":2020}
]`)
	// Поля одного %v разных типов (число и строка, true и "true", массив и
	// строка, null и "<nil>"), пустая карта на месте null и наоборот; t/2 убрана.
	flush()
	save("типы:types", `{"u": {"title":"T","sid":5,"b":true,"a":[1,"x"],"n":null,"m":{"b":1,"a":2},"f":1.5}, "v": null, "w": {}, "z": {"title":"Z"}}`)
	save("типы:types", `{"u": {"title":"T","sid":"5","b":"true","a":"[1 x]","n":"<nil>","m":"map[a:2 b:1]","f":"1.5"}, "v": {}, "w": null, "z": {"title":"Z","sid":5}}`)
	flush()
	save("типы:types", `{"u": {"sid":5,"b":true,"a":[1,"x"],"n":null,"m":{"b":1,"a":2},"f":1.5,"title":"T"}, "v": null, "z": {"title":"Z","sid":5}}`)
	// Убрана запись {}: existing — пустой объект, а не пропуск.
	save("пусто:empty", `{"e": {}, "f": {"title":"F"}}`)
	save("пусто:empty", `{"f": {"title":"F"}}`)
	// Пустой бакет: все записи убраны.
	save(key, `{}`)
	// Файл бакета не читается: все записи — новые.
	check(os.MkdirAll(filepath.Dir(db.PathDb("порча:broken")), 0o755))
	check(os.WriteFile(db.PathDb("порча:broken"), []byte("not gzip"), 0o644))
	record(fdbStep{Op: "corrupt", Key: "порча:broken"})
	save("порча:broken", `{"k": {"title":"K"}}`)
	// Ключ из пробелов — ничего.
	save("  ", `{"k": {"title":"K"}}`)
	db.CloseFdbLog()
	return steps
}

func fdblogCleanup(root string) []cleanupCase {
	mb := 1 << 20
	cases := []cleanupCase{
		{Name: "по возрасту", RetentionDays: 7, Files: []cleanupFile{
			{Name: "fdb.a.log", AgeDays: 8}, {Name: "fdb.b.log", AgeDays: 6}, {Name: "fdb.c.log", AgeDays: 30},
			{Name: "fdb.c.log.gz", AgeDays: 30}, {Name: "FDB.x.log", AgeDays: 30}, {Name: "fdb.dir.log", Dir: true, AgeDays: 30},
			{Name: "fdb.log", AgeDays: 30}, {Name: "other.log", AgeDays: 30}, {Name: "fdbx.log", AgeDays: 30}, {Name: "fdb.link.log", Symlink: true, AgeDays: 30},
		}, Current: true},
		{Name: "по числу", MaxFiles: 2, Files: []cleanupFile{
			{Name: "fdb.2026-01-01.log"}, {Name: "fdb.2026-01-03.log"}, {Name: "fdb.2026-01-02.log"},
			{Name: "fdb.zz.log", Dir: true}, {Name: "fdb.link.log", Symlink: true}, {Name: "fdb.9999-01-01.log"},
		}},
		{Name: "по размеру", MaxSizeMb: 1, Files: []cleanupFile{
			{Name: "fdb.a.log", Size: 600 << 10}, {Name: "fdb.b.log", Size: 600 << 10}, {Name: "fdb.c.log", Size: 300 << 10},
		}},
		{Name: "ровно предел", MaxSizeMb: 1, Files: []cleanupFile{
			{Name: "fdb.a.log", Size: 512 << 10}, {Name: "fdb.b.log", Size: 512 << 10},
		}},
		{Name: "всё вместе", RetentionDays: 3, MaxFiles: 3, MaxSizeMb: 2, Files: []cleanupFile{
			{Name: "fdb.1.log", AgeDays: 5, Size: mb}, {Name: "fdb.2.log", AgeDays: 2, Size: mb}, {Name: "fdb.3.log", Size: mb},
			{Name: "fdb.4.log", Size: mb / 2}, {Name: "fdb.5.log", Size: mb / 2},
		}},
		{Name: "открытый файл по числу", MaxFiles: 1, Current: true, Files: []cleanupFile{
			{Name: "fdb.9999-12-31.log", Size: 10},
		}},
		{Name: "открытый файл по размеру", MaxSizeMb: 1, Current: true, Files: []cleanupFile{
			{Name: "fdb.9999-12-31.log", Size: 2 * mb},
		}},
		{Name: "открытый файл остаётся", MaxFiles: 1, Current: true, Files: []cleanupFile{
			{Name: "fdb.0000-01-01.log", Size: 10},
		}},
		{Name: "без пределов", RetentionDays: -1, MaxFiles: -1, MaxSizeMb: -1, Current: true, Files: []cleanupFile{
			{Name: "fdb.a.log", AgeDays: 400, Size: 3 * mb},
		}},
	}
	today := "fdb." + time.Now().Format("2006-01-02") + ".log"
	now := time.Now()
	for i := range cases {
		c := &cases[i]
		dir := filepath.Join(root, c.Name)
		check(os.MkdirAll(dir, 0o755))
		for _, f := range c.Files {
			p := filepath.Join(dir, f.Name)
			switch {
			case f.Dir:
				check(os.Mkdir(p, 0o755))
			case f.Symlink:
				target := filepath.Join(root, c.Name+".target")
				check(os.WriteFile(target, make([]byte, 3*mb), 0o644))
				check(os.Symlink(target, p))
				continue
			default:
				check(os.WriteFile(p, make([]byte, f.Size), 0o644))
			}
			mt := now.Add(-time.Duration(f.AgeDays * 24 * float64(time.Hour)))
			check(os.Chtimes(p, mt, mt))
		}
		l := filedb.NewFdbLogger(dir, c.RetentionDays, c.MaxSizeMb, c.MaxFiles)
		if c.Current {
			l.LogBucketChanges("k", nil, map[string]filedb.TorrentDetails{"u1": {"t": "v"}})
			l.Flush()
		}
		l.CleanupLogs()
		entries, err := os.ReadDir(dir)
		check(err)
		c.Remaining = []string{}
		for _, e := range entries {
			name := e.Name()
			if name == today {
				name = "TODAY"
			}
			c.Remaining = append(c.Remaining, name)
		}
		sort.Strings(c.Remaining)
		l.LogBucketChanges("k", nil, map[string]filedb.TorrentDetails{"u2": {"t": "v"}})
		l.Close()
		data, _ := os.ReadFile(filepath.Join(dir, today))
		c.TodayLines = strings.Count(string(data), "\n")
	}
	return cases
}
