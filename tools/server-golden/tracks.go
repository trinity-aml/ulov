package main

// Эталон очереди анализа дорожек: настоящий tracks.Manager jacred-go на
// синтетической базе (тест — crates/tracks/tests/manager.rs).
//
//   - collect — CollectCandidates для каждого typetask и нескольких «сейчас»;
//   - process — ProcessOnce с анализатором, который отвечает ошибкой без сети
//     (нулевой NativeAnalyzer): журнал, бакеты и индекс после каждого прохода;
//   - sameBucket — одна раздача двух трекеров в одном бакете: у Go итог случаен,
//     здесь все его варианты;
//   - save — SaveTrackResults на разных выводах ffprobe, файлы Data/tracks.
//
// Пауза между раздачами (2–5 с) обойдена источником случайных чисел, который
// отдаёт −2000: GetRandomDelay прибавляет к нему 2000. Каждый сценарий — в своём
// процессе (кэши filedb глобальные), результат — через файл: stdout занят
// журналом менеджера.
//
//	(cd tools/server-golden && GOWORK=off GOPROXY=off go run . tracksgen ../../crates/tracks/tests/golden)

import (
	"bytes"
	"compress/gzip"
	"context"
	"crypto/sha1"
	"encoding/base32"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"math/rand"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"regexp"
	"sort"
	"strings"
	"sync"
	"time"
	"unsafe"

	"jacred/app"
	"jacred/filedb"
	"jacred/tracks"
)

// tracksRuns сколько раз повторяется каждый сценарий: ответы должны совпасть.
const tracksRuns = 3

type tracksBucket map[string]map[string]any

type tracksSeed struct {
	Buckets map[string]tracksBucket       `json:"buckets"`
	Broken  map[string]string             `json:"broken"` // ключ → содержимое файла, не gzip
	Master  map[string]filedb.TorrentInfo `json:"master"` // все ключи, и без файла
	Tracks  map[string]string             `json:"tracks"` // путь от Data/tracks → содержимое
}

// tracksCandidate — Candidate Go: от прохода к проходу у записи не меняется.
type tracksCandidate struct {
	Key      string `json:"key"`
	Magnet   string `json:"magnet"`
	Infohash string `json:"infohash,omitempty"`
	Error    string `json:"error,omitempty"` // почему в magnet нет infohash
	Attempt  int    `json:"attempt"`
}

type tracksCollect struct {
	Now  string   `json:"now"`
	Task int      `json:"task"`
	URLs []string `json:"urls"`
}

type tracksPass struct {
	Processed int      `json:"processed"`
	Log       []string `json:"log"` // строки, прибавившиеся в Data/log/tracks.log
	// Бакеты, которые отличаются от исходных; updateTime прогона — NOW.
	Buckets map[string]tracksBucket `json:"buckets"`
	// Ключи, время которых в индексе стало «сейчас».
	Touched []string `json:"touched"`
}

type tracksProcess struct {
	Name      string       `json:"name"`
	Task      int          `json:"task"`
	Tracks    bool         `json:"tracks"`
	Log       bool         `json:"trackslog"`
	Evercache bool         `json:"evercache"`
	Cancel    bool         `json:"cancel"` // остановка в паузе перед первой раздачей
	Dirty     string       `json:"dirty"`  // бакет, у записей которого перед проходом сменился sid
	Passes    []tracksPass `json:"passes"`
}

type tracksSave struct {
	Name     string   `json:"name"`
	Infohash string   `json:"infohash"`
	Body     string   `json:"body"` // вывод ffprobe; %BADUTF8% — байты F0 9F 98
	ParseErr bool     `json:"parseError"`
	Error    string   `json:"error"`
	Log      []string `json:"log"`
	File     string   `json:"file"` // путь от Data/tracks
	Content  string   `json:"content"`
}

type tracksGolden struct {
	Attempts    int                        `json:"tracksatempt"`
	CollectSeed tracksSeed                 `json:"collectSeed"`
	Collect     []tracksCollect            `json:"collect"`
	Candidates  map[string]tracksCandidate `json:"candidates"` // по адресу раздачи
	ProcessNow  string                     `json:"processNow"`
	ProcessSeed tracksSeed                 `json:"processSeed"`
	Process     []tracksProcess            `json:"process"`
	SameSeed    tracksSeed                 `json:"sameBucketSeed"`
	SameResults []string                   `json:"sameBucketResults"` // попытки записей a и b
	SaveBlocked string                     `json:"saveBlocked"`       // файл на месте каталога
	Save        []tracksSave               `json:"save"`
	SaveCount   int                        `json:"saveCount"` // Load().Count() после записи
}

const tracksAttempts = 5

func tracksHash(name string) string {
	h := sha1.Sum([]byte(name))
	return hex.EncodeToString(h[:])
}

func tracksMagnet(name, tracker string) string {
	return "magnet:?xt=urn:btih:" + tracksHash(name) + "&dn=" + name + "&tr=http://" + tracker + "/announce?passkey=" + tracker + "KEY"
}

func tracksInfo(at string) filedb.TorrentInfo {
	t, err := time.Parse(time.RFC3339Nano, at)
	check(err)
	return filedb.TorrentInfo{UpdateTime: t, FileTime: filedb.ToFileTimeUTC(t)}
}

// ------------------------------------------------------------ отбор

var tracksNows = []string{
	"2026-03-31T12:00:00Z",           // минус месяц — 31 февраля, то есть 3 марта
	"2024-02-29T23:59:59.5Z",         // минус год — 29 февраля 2023-го, то есть 1 марта
	"2026-01-31T00:00:00Z",           // минус месяц — декабрь прошлого года
	"2026-03-01T01:30:00.123+03:00",  // по UTC ещё 28 февраля
	"2025-05-31T06:07:08.123456789Z", // 31 апреля
	"2024-12-31T10:00:00Z",           // минус год — 366 дней: 2024-й високосный
}

func tracksCollectSeed() tracksSeed {
	s := tracksSeed{Buckets: map[string]tracksBucket{}, Broken: map[string]string{}, Master: map[string]filedb.TorrentInfo{}, Tracks: map[string]string{}}
	n := 0
	// Время обновления у всех записей разное, кроме нарочно равных.
	updated := time.Date(2019, 1, 1, 0, 0, 0, 0, time.UTC)
	add := func(key, name string, fields map[string]any) {
		n++
		updated = updated.Add(time.Hour)
		t := map[string]any{
			"title": name, "sid": 1, "types": []any{"movie"}, "magnet": tracksMagnet(name, "tr"),
			"createTime": "2018-01-01T00:00:00Z", "updateTime": updated.Format(time.RFC3339Nano),
		}
		for k, v := range fields {
			if v == "ABSENT" {
				delete(t, k)
			} else {
				t[k] = v
			}
		}
		if s.Buckets[key] == nil {
			s.Buckets[key] = tracksBucket{}
		}
		s.Buckets[key][fmt.Sprintf("http://t/%03d-%s", n, name)] = t
	}
	f := func(kv ...any) map[string]any {
		m := map[string]any{}
		for i := 0; i < len(kv); i += 2 {
			m[kv[i].(string)] = kv[i+1]
		}
		return m
	}

	// Границы: сутки, месяц и год до каждого «сейчас», и по наносекунде в обе
	// стороны. То же — у updateTime старых раздач (typetask 4 и 5).
	for i, at := range tracksNows {
		now, err := time.Parse(time.RFC3339Nano, at)
		check(err)
		now = now.UTC()
		for _, edge := range []struct {
			name string
			at   time.Time
		}{{"day", now.Add(-24 * time.Hour)}, {"month", now.AddDate(0, -1, 0)}, {"year", now.AddDate(-1, 0, 0)}, {"now", now}} {
			for d, ns := range []time.Duration{-1, 0, 1} {
				key := fmt.Sprintf("edge%d:%s", i, edge.name)
				add(key, fmt.Sprintf("edge%d%s%d", i, edge.name, d), f("createTime", edge.at.Add(ns).Format(time.RFC3339Nano)))
			}
		}
		for d, ns := range []time.Duration{-1, 0, 1} {
			add(fmt.Sprintf("edge%d:updated", i), fmt.Sprintf("edge%dupdated%d", i, d),
				f("updateTime", now.AddDate(0, -1, 0).Add(ns).Format(time.RFC3339Nano)))
		}
		// Без сидов: только для typetask 1 и 2.
		add(fmt.Sprintf("edge%d:nosid", i), fmt.Sprintf("edge%dnosidday", i), f("createTime", now.Add(-time.Hour).Format(time.RFC3339Nano), "sid", 0))
		add(fmt.Sprintf("edge%d:nosid", i), fmt.Sprintf("edge%dnosidmonth", i), f("createTime", now.Add(-48*time.Hour).Format(time.RFC3339Nano), "sid", 0))
		add(fmt.Sprintf("edge%d:nosid", i), fmt.Sprintf("edge%dnosidyear", i), f("createTime", now.AddDate(0, -2, 0).Format(time.RFC3339Nano), "sid", 0))
	}

	// Время: нулевое, без зоны, со смещением, мусор, не строка, нет поля.
	for i, v := range []any{
		"0001-01-01T00:00:00Z", "2026-03-31T11:00:00", "2026-03-31T14:00:00.5+03:00", "2026-03-31T9:00:00Z",
		"2026-03-31T11:00:00,25Z", "мусор", "", " 2026-03-31T11:00:00Z", "2026-03-31 11:00:00", "2026-03-32T11:00:00Z",
		20260331, nil, true, "ABSENT", "9999-12-31T23:59:59Z", "2026-03-31T11:00:00.1234567891Z",
	} {
		add("time:created", fmt.Sprintf("created%02d", i), f("createTime", v))
	}
	for i, v := range []any{"0001-01-01T00:00:00Z", "2026-03-30T11:00:00", "2026-03-30T14:00:00.5+03:00", "9999-12-31T23:59:59Z"} {
		add("time:updated", fmt.Sprintf("updated%02d", i), f("updateTime", v))
	}

	// Типы.
	for i, v := range []any{
		[]any{" Sport "}, []any{"movie", "TVShow"}, []any{"docuserial"}, []any{"serial", " DOCUSERIAL\t"}, []any{}, nil, "ABSENT",
		"movie", []any{nil}, []any{5}, []any{"sports"}, []any{"anime", "documovie"}, map[string]any{"0": "movie"}, []any{[]any{"sport"}},
	} {
		add("types:types", fmt.Sprintf("types%02d", i), f("types", v))
	}
	// Дорожки уже в записи.
	for i, v := range []any{[]any{}, nil, []any{map[string]any{"index": 0}}, "", map[string]any{}, false} {
		add("ffprobe:ffprobe", fmt.Sprintf("ffprobe%d", i), f("ffprobe", v))
	}
	// Попытки: предел — 5.
	for i, v := range []any{0, 4, 5, 6, "4", "5", " 5 ", " 4 ", 4.9, 5.0, -1, "x", true, nil, "99999999999999999999", "+5", "5.0", []any{7}} {
		add("attempt:attempt", fmt.Sprintf("attempt%02d", i), f("ffprobe_tryingdata", v))
	}
	// Сиды: для typetask 3–5 нужны.
	for i, v := range []any{0, 1, "1", "0", 0.9, -3, nil, "ABSENT", "x", 1e30} {
		add("sid:sid", fmt.Sprintf("sid%02d", i), f("sid", v))
	}
	// Magnet.
	raw, err := hex.DecodeString(tracksHash("base32"))
	check(err)
	b32 := base32.StdEncoding.EncodeToString(raw)
	hash := func(name string) string { return tracksHash(name) }
	for i, v := range []any{
		"", "   ", nil, "ABSENT", 5, []any{"magnet:?xt=urn:btih:" + hash("array")},
		"  magnet:?xt=urn:btih:" + strings.ToUpper(hash("upper")) + "&dn=UPPER \t",
		"magnet:?xt=urn:btih:" + b32 + "&dn=base32", "magnet:?dn=second&xt=urn:btih:" + strings.ToLower(b32),
		"magnet:?xt=urn:btih:" + hash("short")[:39], "magnet:?xt=urn:btih:" + hash("long") + "0", "magnet:?xt=urn:btih:" + strings.Repeat("z", 40),
		"magnet:?xt=urn:btih:" + strings.Repeat("1", 32), "magnet:?XT=URN:BTIH:" + hash("scheme"), "magnet:?dn=nohash", "http://site/file.torrent",
		"magnet:?xt=urn:btih: " + hash("space") + " &dn=x", "magnet:?xt=urn:btih:&xt=urn:btih:" + hash("two"),
		"magnet:?xt=urn:btih:" + hash("amp") + "&amp;tr=http://amp/announce", "magnet:?xt=urn:btih:" + strings.Repeat("ы", 20),
		"magnet:?xt=urn:btmh:1220" + hash("v2") + "&xt=urn:btih:" + hash("hybrid"),
	} {
		add("magnet:magnet", fmt.Sprintf("magnet%02d", i), f("magnet", v))
	}

	// Одна раздача на нескольких трекерах: в одном бакете и в разных, с разным
	// возрастом, попытками и сидами.
	for i, tr := range []string{"one", "two", "three"} {
		m := tracksMagnet("shared", tr)
		add("dup:bucket", "dupbucket"+tr, f("magnet", m, "ffprobe_tryingdata", []int{1, 3, 0}[i]))
		add("dup:"+tr, "dupother"+tr, f("magnet", tracksMagnet("spread", tr), "ffprobe_tryingdata", []int{0, 2, 5}[i],
			"createTime", []string{"2026-03-31T11:00:00Z", "2026-03-31T10:00:00Z", "2026-03-31T09:00:00Z"}[i]))
		add("dup:"+tr, "dupage"+tr, f("magnet", tracksMagnet("ages", tr), "sid", []int{1, 0, 2}[i],
			"createTime", []string{"2026-03-31T11:00:00Z", "2026-03-20T10:00:00Z", "2025-12-31T09:00:00Z"}[i]))
	}
	// Равное время обновления: порядок у Go случаен.
	for _, name := range []string{"tieb", "tiea", "tiec"} {
		add("tie:"+name, name, f("updateTime", "2019-06-01T00:00:00Z"))
	}

	s.Buckets["null:record"] = tracksBucket{"http://t/null": nil}
	add("null:record", "nullneighbour", nil)
	s.Buckets["empty:bucket"] = tracksBucket{}
	s.Broken["broken:gzip"] = "not a gzip"
	for k := range s.Buckets {
		s.Master[k] = tracksInfo("2026-03-01T00:00:00Z")
	}
	s.Master["broken:gzip"] = tracksInfo("2026-03-02T00:00:00Z")
	s.Master["missing:file"] = tracksInfo("2026-03-03T00:00:00Z")
	return s
}

// ------------------------------------------------------------ проходы

const tracksProcessNow = "2026-03-31T12:00:00Z"

func tracksProcessSeed() tracksSeed {
	s := tracksSeed{Buckets: map[string]tracksBucket{}, Broken: map[string]string{}, Master: map[string]filedb.TorrentInfo{}, Tracks: map[string]string{}}
	created := []string{1: "2026-03-31T10:00:00Z", 2: "2026-03-20T10:00:00Z", 3: "2025-10-01T10:00:00Z", 4: "2020-01-01T00:00:00Z", 5: "2020-01-01T00:00:00Z"}
	base := []string{1: "2026-03-31T10:00:00Z", 2: "2026-03-21T10:00:00Z", 3: "2025-11-01T10:00:00Z", 4: "2021-01-01T00:00:00Z", 5: "2026-03-25T00:00:00Z"}
	tracksFile := func(name, content string) {
		h := tracksHash(name)
		s.Tracks[filepath.Join(h[:2], h[2:3], h[3:])] = content
	}
	for task := 1; task <= 5; task++ {
		at, err := time.Parse(time.RFC3339, base[task])
		check(err)
		p := fmt.Sprintf("task%d", task)
		add := func(bucket, url, magnet string, attempt any) {
			at = at.Add(-time.Minute) // чем раньше добавлена, тем раньше в очереди
			key := p + ":" + bucket
			if s.Buckets[key] == nil {
				s.Buckets[key] = tracksBucket{}
			}
			t := map[string]any{
				"title": url, "sid": 3, "types": []any{"serial"}, "magnet": magnet, "url": "http://" + url,
				"createTime": created[task], "updateTime": at.Format(time.RFC3339Nano), "x_unknown": map[string]any{"b": 1.5, "a": "<&>"},
			}
			if attempt != nil {
				t["ffprobe_tryingdata"] = attempt
			}
			s.Buckets[key]["http://"+url] = t
		}
		add("plain", p+"/new", tracksMagnet(p+"new", "a"), nil)
		// Одна раздача в трёх бакетах: попытки у записей разные.
		add("one", p+"/shared1", tracksMagnet(p+"shared", "a"), 0)
		add("plain", p+"/nohash", "magnet:?dn="+p, 2)
		add("two", p+"/shared2", tracksMagnet(p+"shared", "b"), 3)
		add("plain", p+"/last", tracksMagnet(p+"last", "a"), 4)
		add("plain", p+"/string", "  "+strings.ToUpper(tracksMagnet(p+"string", "a")[:60])+" ", "1")
		add("plain", p+"/badhash", "magnet:?xt=urn:btih:zz", nil)
		add("three", p+"/shared3", tracksMagnet(p+"shared", "c"), "1")
		add("plain", p+"/limit", tracksMagnet(p+"limit", "a"), 5)
		// Файлы в Data/tracks: годный, без дорожек, не того типа, короче 16 байт.
		add("files", p+"/done", tracksMagnet(p+"done", "a"), 1)
		add("files", p+"/empty", tracksMagnet(p+"empty", "a"), 1)
		add("files", p+"/wrong", tracksMagnet(p+"wrong", "a"), 1)
		add("files", p+"/short", tracksMagnet(p+"short", "a"), 1)
		tracksFile(p+"done", `{"streams":[{"index":0,"codec_name":"h264","codec_long_name":"","codec_type":"video"}]}`)
		tracksFile(p+"empty", `{"streams":[],"pad":"1234567890"}`)
		tracksFile(p+"wrong", `{"streams":[{"index":"zero"}]}`)
		tracksFile(p+"short", `{"streams":[{}]`)
	}
	// Верхний "xt=urn:btih" в верхнем регистре Go не узнаёт: у записи string
	// возвращается строчная приставка.
	for _, b := range s.Buckets {
		for _, t := range b {
			m := t["magnet"].(string)
			t["magnet"] = strings.Replace(m, "MAGNET:?XT=URN:BTIH:", "magnet:?xt=urn:btih:", 1)
		}
	}
	for k := range s.Buckets {
		s.Master[k] = tracksInfo("2026-03-01T00:00:00Z")
	}
	return s
}

func tracksProcessRuns() []tracksProcess {
	var out []tracksProcess
	for task := 1; task <= 5; task++ {
		out = append(out, tracksProcess{Name: fmt.Sprintf("task%d", task), Task: task, Tracks: true, Log: true, Passes: make([]tracksPass, 2)})
	}
	return append(out,
		tracksProcess{Name: "off", Task: 2, Log: true, Passes: make([]tracksPass, 1)},
		tracksProcess{Name: "nolog", Task: 2, Tracks: true, Passes: make([]tracksPass, 1)},
		tracksProcess{Name: "cancel", Task: 2, Tracks: true, Log: true, Cancel: true, Passes: make([]tracksPass, 1)},
		tracksProcess{Name: "evercache", Task: 2, Tracks: true, Log: true, Evercache: true, Passes: make([]tracksPass, 2)},
		tracksProcess{Name: "dirty", Task: 2, Tracks: true, Log: true, Dirty: "task2:plain", Passes: make([]tracksPass, 1)},
	)
}

func tracksSameSeed() tracksSeed {
	b := tracksBucket{}
	for i, u := range []string{"a", "b"} {
		b["http://"+u] = map[string]any{
			"title": u, "sid": 1, "types": []any{"movie"}, "magnet": tracksMagnet("same", u),
			"createTime": "2026-03-20T10:00:00Z", "updateTime": fmt.Sprintf("2026-03-2%dT10:00:00Z", 2-i), "ffprobe_tryingdata": 1,
		}
	}
	return tracksSeed{Buckets: map[string]tracksBucket{"same:bucket": b}, Master: map[string]filedb.TorrentInfo{"same:bucket": tracksInfo("2026-03-01T00:00:00Z")}}
}

// ------------------------------------------------------------ запись

const tracksSaveBlocked = "bb"

func tracksSaves() []tracksSave {
	h := tracksHash
	full := `{
    "streams": [
        {"index": 0, "codec_name": "hevc", "codec_long_name": "H.265 / HEVC (High Efficiency Video Coding)", "profile": "Main 10", "codec_type": "video",
         "codec_tag": "0x0000", "width": 3840, "height": 2160, "coded_width": 3840, "coded_height": 2160, "disposition": {"default": 1, "dub": 0},
         "tags": {"BPS": "18063231", "DURATION": "01:58:24.180000000", "NUMBER_OF_FRAMES": "170331"}},
        {"index": 1, "codec_name": "ac3", "codec_long_name": "ATSC A/52A (AC-3)", "codec_type": "audio", "sample_fmt": "fltp", "sample_rate": "48000",
         "channels": 6, "channel_layout": "5.1(side)", "bit_rate": "640000", "tags": {"language": "rus", "title": "DUB, <Невафильм> & Co"}},
        {"index": 2, "codec_name": "eac3", "codec_long_name": "E-AC-3", "codec_type": "audio", "channels": 6, "tags": {"language": "eng"}},
        {"index": 3, "codec_name": "subrip", "codec_long_name": "SubRip subtitle", "codec_type": "subtitle", "tags": {"language": "ukr", "title": "Повні"}}
    ]
}
`
	out := []tracksSave{
		{Name: "full", Infohash: h("full"), Body: full},
		{Name: "upper hash", Infohash: "  " + strings.ToUpper(h("upper")) + "\n", Body: `{"streams":[{"index":1}]}`},
		{Name: "names in any case", Body: `{"Streams":[{"INDEX":1,"Codec_Name":"h264","CODEC_long_name":"L","Tags":{"Language":"rus","bps":"1","duration":"2","TITLE":"t"},"codec_type":"audio"}]}`},
		{Name: "folded names", Body: `{"ſtreams":[{"index":7,"Kind":1,"ſample_rate":"48000","tagſ":{"title":"T"}}]}`},
		{Name: "nulls", Body: `{"streams":[{"index":null,"codec_name":null,"codec_long_name":null,"codec_type":null,"width":null,"channels":null,"bit_rate":null,"tags":null},null,{"tags":{"language":null,"title":null}}]}`},
		{Name: "zeros stay", Body: `{"streams":[{"index":-0,"width":0,"height":0,"coded_width":0,"coded_height":0,"channels":0,"sample_fmt":"","tags":{}},{"index":-3,"width":-1,"tags":{"language":"","title":""}}]}`},
		{Name: "repeated keys", Body: `{"streams":[{"index":1,"codec_name":"a","width":5,"tags":{"language":"rus","title":"x"}},{"index":2}],"streams":[{"codec_name":"b","tags":{"title":"y"},"tags":{"BPS":"3"}}]}`},
		{Name: "null after value", Body: `{"streams":[{"index":1,"index":null,"width":5,"width":null,"tags":{"title":"x"},"tags":null,"tags":{"BPS":"3"}}],"streams":[null]}`},
		{Name: "streams null after value", Body: `{"streams":[{"index":1}],"streams":null}`},
		{Name: "escapes", Body: `{"streams":[{"codec_name":"<a>&'\"\\\/\b\f\n\r\t\u0001\u001f\u007f\u2028\u2029\u00e9é😀\ud83d\ude00","tags":{"title":"&amp; </script>"}}]}`},
		{Name: "bad utf8", Body: `{"streams":[{"codec_name":"x%BADUTF8%y","tags":{"title":"%BADUTF8%"}}]}`},
		{Name: "unknown fields", Body: `{"format":{"streams":5},"streams":[{"index":1,"side_data_list":[{"index":"x"}],"tags":{"language-eng":"x","handler_name":5}}],"x":[1e400]}`},
		{Name: "languages", Body: `{"streams":[{"codec_type":"audio","tags":{"language":" RUS "}},{"codec_type":"audio","tags":{"language":"eng"}},{"codec_type":"audio","tags":{"language":"rus"}},{"codec_type":"audio"},{"codec_type":"audio","tags":{"title":"x"}},{"codec_type":"audio","tags":{"language":"  "}},{"codec_type":"Audio","tags":{"language":"fre"}},{"codec_type":"video","tags":{"language":"jpn"}},{"codec_type":"audio","tags":{"language":"УКР"}}]}`},
		{Name: "overwrite", Infohash: h("full"), Body: `{"streams":[{"index":9,"codec_name":"short"}]}`},
		{Name: "trailing space", Body: " \n{\"streams\":[{\"index\":1}]} \r\n\t"},
		{Name: "no streams", Body: `{}`},
		{Name: "empty streams", Body: `{"streams":[]}`},
		{Name: "null streams", Body: `{"streams":null}`},
		{Name: "null", Body: `null`},
		{Name: "short hash", Infohash: h("short")[:39], Body: `{"streams":[{"index":1}]}`},
		{Name: "no hash", Infohash: "  ", Body: `{"streams":[{"index":1}]}`},
		{Name: "blocked directory", Infohash: tracksSaveBlocked + h("blocked")[2:], Body: `{"streams":[{"index":1,"codec_type":"audio","tags":{"language":"rus"}}]}`},
	}
	for i, body := range []string{
		``, `   `, `{`, `{"streams":[{"index":1}]`, `{"streams":[{"index":1}]}x`, `{"streams":[{"index":1}]}{}`, `[]`, `"x"`, `5`, `{"streams":{}}`, `{"streams":"x"}`,
		`{"streams":[1]}`, `{"streams":[[]]}`, `{"streams":[{"index":"1"}]}`, `{"streams":[{"index":1.0}]}`, `{"streams":[{"index":1e2}]}`, `{"streams":[{"index":9223372036854775808}]}`,
		`{"streams":[{"index":true}]}`, `{"streams":[{"width":1.5}]}`, `{"streams":[{"channels":"6"}]}`, `{"streams":[{"codec_name":5}]}`, `{"streams":[{"bit_rate":640000}]}`,
		`{"streams":[{"tags":[]}]}`, `{"streams":[{"tags":"x"}]}`, `{"streams":[{"tags":{"language":5}}]}`, `{"streams":[{"tags":{"title":{}}}]}`, `{'streams':[]}`, `{"streams":[{"index":01}]}`,
	} {
		out = append(out, tracksSave{Name: fmt.Sprintf("bad %02d", i), Body: body})
	}
	for i := range out {
		if out[i].Infohash == "" {
			out[i].Infohash = h("save " + out[i].Name)
		}
	}
	return out
}

// ------------------------------------------------------------ прогон

// tracksSource — источник с одним значением: Intn(3001) у него всегда v.
type tracksSource int64

func (s tracksSource) Int63() int64 { return int64(s) << 32 }
func (tracksSource) Seed(int64)     {}

func tracksManager(cfg app.Config, dataDir string, delay time.Duration) (*tracks.Manager, *filedb.DB, *tracks.DB) {
	db := filedb.New(cfg, dataDir)
	check(db.RebuildIndexes())
	td := tracks.New(dataDir)
	check(td.Load())
	m := tracks.NewManager(cfg, db, td, dataDir, &tracks.NativeAnalyzer{})
	f := reflect.ValueOf(m).Elem().FieldByName("rnd")
	reflect.NewAt(f.Type(), unsafe.Pointer(f.UnsafeAddr())).Elem().Set(reflect.ValueOf(rand.New(tracksSource(delay.Milliseconds() - 2000))))
	if got := m.GetRandomDelay(); got != delay {
		check(fmt.Errorf("пауза %v, а не %v", got, delay))
	}
	return m, db, td
}

func tracksWriteSeed(s tracksSeed, dataDir string) {
	db := filedb.New(app.DefaultConfig(), dataDir)
	write := func(path string, body []byte) {
		check(os.MkdirAll(filepath.Dir(path), 0o755))
		check(os.WriteFile(path, body, 0o644))
	}
	zip := func(v any) []byte {
		var buf bytes.Buffer
		gz := gzip.NewWriter(&buf)
		check(json.NewEncoder(gz).Encode(v))
		check(gz.Close())
		return buf.Bytes()
	}
	for k, b := range s.Buckets {
		write(db.PathDb(k), zip(b))
	}
	for k, b := range s.Broken {
		write(db.PathDb(k), []byte(b))
	}
	write(filepath.Join(dataDir, "masterDb.bz"), zip(s.Master))
	for p, body := range s.Tracks {
		write(filepath.Join(dataDir, "tracks", p), []byte(body))
	}
}

func tracksCollectRun(dataDir string) (out []tracksCollect, all map[string]tracksCandidate) {
	seed := tracksCollectSeed()
	tracksWriteSeed(seed, dataDir)
	cfg := app.DefaultConfig()
	cfg.TracksAttempt = tracksAttempts
	m, _, _ := tracksManager(cfg, dataDir, 0)

	type place struct {
		url, updated string
	}
	places := map[string]place{}
	for k, b := range seed.Buckets {
		for u, t := range b {
			if magnet := strings.TrimSpace(fmt.Sprint(t["magnet"])); t != nil && t["magnet"] != nil && magnet != "" {
				if _, dup := places[k+"\n"+magnet]; dup {
					check(fmt.Errorf("magnet в бакете %s повторяется: %s", k, magnet))
				}
				places[k+"\n"+magnet] = place{u, fmt.Sprint(t["updateTime"])}
			}
		}
	}
	parse := func(s string) time.Time {
		for _, l := range []string{time.RFC3339Nano, "2006-01-02T15:04:05"} {
			if t, err := time.Parse(l, s); err == nil {
				return t
			}
		}
		return time.Time{}
	}
	all = map[string]tracksCandidate{}
	for _, at := range tracksNows {
		now, err := time.Parse(time.RFC3339Nano, at)
		check(err)
		for task := 0; task <= 6; task++ {
			c := tracksCollect{Now: at, Task: task, URLs: []string{}}
			type row struct {
				key, url string
				updated  time.Time
			}
			var rows []row
			for _, g := range m.CollectCandidates(task, now) {
				p, ok := places[g.Key+"\n"+g.Magnet]
				if !ok {
					check(fmt.Errorf("нет записи %s %s", g.Key, g.Magnet))
				}
				r := row{g.Key, p.url, parse(p.updated)}
				if len(rows) > 0 && r.updated.After(rows[len(rows)-1].updated) {
					check(fmt.Errorf("порядок не по updateTime: %s", g.Magnet))
				}
				rows = append(rows, r)
				one := tracksCandidate{Key: g.Key, Magnet: g.Magnet, Attempt: g.Attempt}
				if h, err := tracks.InfoHashFromMagnet(g.Magnet); err != nil {
					one.Error = err.Error()
				} else {
					one.Infohash = h
				}
				if was, ok := all[p.url]; ok && was != one {
					check(fmt.Errorf("кандидат %s меняется", p.url))
				}
				all[p.url] = one
			}
			// Порядок равных у Go случаен: здесь — по ключу и адресу.
			sort.Slice(rows, func(i, j int) bool {
				a, b := rows[i], rows[j]
				if !a.updated.Equal(b.updated) {
					return a.updated.After(b.updated)
				}
				return a.key < b.key || a.key == b.key && a.url < b.url
			})
			for _, r := range rows {
				c.URLs = append(c.URLs, r.url)
			}
			out = append(out, c)
		}
	}
	return out, all
}

var tracksClockRe = regexp.MustCompile(`^tracks: \[\d\d:\d\d:\d\d\]`)

func tracksReadBucket(path string) tracksBucket {
	f, err := os.Open(path)
	check(err)
	defer f.Close()
	gz, err := gzip.NewReader(f)
	check(err)
	var b tracksBucket
	check(json.NewDecoder(gz).Decode(&b))
	return b
}

// tracksLog — строки журнала после первых skip, время — под маской.
func tracksLog(dataDir string, skip int) []string {
	body, err := os.ReadFile(filepath.Join(dataDir, "log", "tracks.log"))
	if os.IsNotExist(err) {
		return []string{}
	}
	check(err)
	lines := strings.SplitAfter(string(body), "\n")
	lines = lines[skip : len(lines)-1]
	for i, l := range lines {
		if !tracksClockRe.MatchString(l) {
			check(fmt.Errorf("строка журнала без времени: %q", l))
		}
		lines[i] = tracksClockRe.ReplaceAllString(l, "tracks: [TIME]")
	}
	return lines
}

func tracksProcessRun(r tracksProcess, dataDir string) tracksProcess {
	seed := tracksProcessSeed()
	tracksWriteSeed(seed, dataDir)
	cfg := app.DefaultConfig()
	cfg.TracksAttempt = tracksAttempts
	cfg.Tracks, cfg.TracksLog, cfg.Evercache.Enable = r.Tracks, r.Log, r.Evercache
	delay := time.Duration(0)
	if r.Cancel {
		delay = 5 * time.Second
	}
	m, db, _ := tracksManager(cfg, dataDir, delay)
	now, err := time.Parse(time.RFC3339, tracksProcessNow)
	check(err)
	if r.Dirty != "" {
		b, err := db.OpenRead(r.Dirty)
		check(err)
		for _, t := range b {
			t["sid"] = 77
		}
		check(db.SaveBucket(r.Dirty, b, tracksInfo("2026-03-01T00:00:00Z").UpdateTime))
	}
	logged := 0
	for i := range r.Passes {
		start := time.Now()
		ctx, cancel := context.WithCancel(context.Background())
		if r.Cancel {
			time.AfterFunc(300*time.Millisecond, cancel)
		}
		p := tracksPass{Buckets: map[string]tracksBucket{}, Touched: []string{}}
		p.Processed, err = m.ProcessOnce(ctx, r.Task, now)
		cancel()
		if (err != nil) != r.Cancel {
			check(fmt.Errorf("%s: %v", r.Name, err))
		}
		p.Log = tracksLog(dataDir, logged)
		logged += len(p.Log)
		for k, before := range seed.Buckets {
			after := tracksReadBucket(db.PathDb(k))
			a, err := json.Marshal(after)
			check(err)
			b, err := json.Marshal(before)
			check(err)
			if bytes.Equal(a, b) {
				continue
			}
			for _, t := range after {
				if at, err := time.Parse(time.RFC3339Nano, t["updateTime"].(string)); err == nil && at.Year() >= start.Year() && !at.Before(start.Add(-time.Hour)) {
					t["updateTime"] = "NOW"
				}
			}
			p.Buckets[k] = after
		}
		for _, e := range db.UnorderedMasterEntries() {
			if !e.Value.UpdateTime.Before(start) {
				p.Touched = append(p.Touched, e.Key)
			}
		}
		sort.Strings(p.Touched)
		r.Passes[i] = p
	}
	return r
}

// tracksSameRun: какие попытки остаются после прохода у двух записей одной
// раздачи (сначала у обеих — 1). Проходы идут по одному и тому же бакету, пока
// не встретятся все три возможных итога: редкий — примерно один из 64.
func tracksSameRun(dataDir string) []string {
	now, err := time.Parse(time.RFC3339, tracksProcessNow)
	check(err)
	seen := map[string]bool{}
	for i := 0; i < 2000 && len(seen) < 3; i++ {
		tracksWriteSeed(tracksSameSeed(), dataDir)
		cfg := app.DefaultConfig()
		cfg.TracksAttempt, cfg.Tracks, cfg.Evercache.Enable = tracksAttempts, true, false
		m, db, _ := tracksManager(cfg, dataDir, 0)
		_, err := m.ProcessOnce(context.Background(), 2, now)
		check(err)
		b := tracksReadBucket(db.PathDb("same:bucket"))
		seen[fmt.Sprintf("%v %v", b["http://a"]["ffprobe_tryingdata"], b["http://b"]["ffprobe_tryingdata"])] = true
	}
	var out []string
	for s := range seen {
		out = append(out, s)
	}
	sort.Strings(out)
	return out
}

func tracksSaveRun(dataDir string) (runs []tracksSave, count int) {
	check(os.MkdirAll(filepath.Join(dataDir, "fdb"), 0o755))
	check(os.MkdirAll(filepath.Join(dataDir, "tracks"), 0o755))
	check(os.WriteFile(filepath.Join(dataDir, "tracks", tracksSaveBlocked), []byte("a file, not a directory"), 0o644))
	cfg := app.DefaultConfig()
	cfg.TracksLog = true
	m, _, td := tracksManager(cfg, dataDir, 0)
	logged := 0
	for i, s := range tracksSaves() {
		s.Log = []string{}
		var model tracks.FFProbeModel
		if err := json.Unmarshal([]byte(strings.ReplaceAll(s.Body, "%BADUTF8%", "\xf0\x9f\x98")), &model); err != nil {
			s.ParseErr = true
			runs = append(runs, s)
			continue
		}
		if err := m.SaveTrackResults(&model, s.Infohash, i%5+1); err != nil {
			s.Error = err.Error()
		}
		s.Log = tracksLog(dataDir, logged)
		logged += len(s.Log)
		if p, err := td.Path(s.Infohash, false); err == nil {
			if b, err := os.ReadFile(p); err == nil {
				rel, err := filepath.Rel(filepath.Join(dataDir, "tracks"), p)
				check(err)
				s.File, s.Content = rel, string(b)
			}
		}
		runs = append(runs, s)
	}
	fresh := tracks.New(dataDir)
	check(fresh.Load())
	if td.Count() != fresh.Count() {
		check(fmt.Errorf("в наборе %d раздач, на диске %d", td.Count(), fresh.Count()))
	}
	return runs, fresh.Count()
}

// ------------------------------------------------------------ сборка

// tracksPart — что вернул один процесс.
type tracksPart struct {
	Collect    []tracksCollect
	Candidates map[string]tracksCandidate
	Process    tracksProcess
	Same       []string
	Save       []tracksSave
	Count      int
}

func tracksScenarioRun(work, name string) {
	check(os.Chdir(work))
	const dataDir = "Data"
	var p tracksPart
	switch name {
	case "collect":
		p.Collect, p.Candidates = tracksCollectRun(dataDir)
	case "same":
		p.Same = tracksSameRun(dataDir)
	case "save":
		p.Save, p.Count = tracksSaveRun(dataDir)
	default:
		for _, r := range tracksProcessRuns() {
			if r.Name == name {
				p.Process = tracksProcessRun(r, dataDir)
			}
		}
	}
	b, err := json.Marshal(p)
	check(err)
	check(os.WriteFile("result.json", b, 0o644))
}

func tracksGen(dir string) {
	exe, err := os.Executable()
	check(err)
	g := tracksGolden{
		Attempts: tracksAttempts, CollectSeed: tracksCollectSeed(), ProcessNow: tracksProcessNow, ProcessSeed: tracksProcessSeed(),
		SameSeed: tracksSameSeed(), SaveBlocked: tracksSaveBlocked,
	}
	names := []string{"collect", "same", "save"}
	for _, r := range tracksProcessRuns() {
		names = append(names, r.Name)
	}
	parts := make([]tracksPart, len(names))
	var wg sync.WaitGroup
	for i, name := range names {
		wg.Add(1)
		go func() {
			defer wg.Done()
			var first []byte
			for n := 0; n < tracksRuns; n++ {
				work, err := os.MkdirTemp("", "tracks-golden-")
				check(err)
				cmd := exec.Command(exe, "tracksscenario", work, name)
				cmd.Stderr = os.Stderr
				check(cmd.Run())
				got, err := os.ReadFile(filepath.Join(work, "result.json"))
				check(err)
				os.RemoveAll(work)
				if n == 0 {
					first = got
				} else if !bytes.Equal(got, first) {
					check(fmt.Errorf("%s: прогон %d отличается от первого", name, n))
				}
			}
			check(json.Unmarshal(first, &parts[i]))
		}()
	}
	wg.Wait()
	g.Collect, g.Candidates, g.SameResults = parts[0].Collect, parts[0].Candidates, parts[1].Same
	g.Save, g.SaveCount = parts[2].Save, parts[2].Count
	for _, p := range parts[3:] {
		g.Process = append(g.Process, p.Process)
	}
	check(os.MkdirAll(dir, 0o755))
	var buf bytes.Buffer
	enc := json.NewEncoder(&buf)
	enc.SetEscapeHTML(false)
	enc.SetIndent("", " ")
	check(enc.Encode(g))
	check(os.WriteFile(filepath.Join(dir, "manager.json"), buf.Bytes(), 0o644))
	fmt.Fprintf(os.Stderr, "tracks: %d сценариев, %d прогона каждого совпали\n", len(names), tracksRuns)
}
