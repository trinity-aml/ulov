// Эталоны для тестов крейта ulov-filedb из настоящего кода jacred-go.
//
//	go run . gen <каталог>    — пишет в каталог:
//	    functions.json        — ответы SearchName, NameToHash, PathDb, разбора времени,
//	                            FILETIME и asString/asInt/asStringSlice на наборе входов
//	    fdb/...               — бакеты: часть записана SaveBucket, часть — сырыми байтами
//	                            с крайними случаями (null, суррогаты, не-UTF-8, мусор, порча)
//	    masters/<вариант>.bz  — варианты masterDb.bz
//	    <вариант>.dump.json   — что Go прочитал из fdb/ с этим masterDb.bz (без файла — absent)
//	go run . dump <Data>      — то же чтение для любого каталога Data, в stdout
//	go run . details <файл>   — ответы UpdateFullDetails и MergeTorrent на наборе записей
//	                            (отдельно от gen, чтобы не трогать остальные эталоны)
//	go run . fdblog <файл>    — журнал изменений базы (logFdb): строки после каждого
//	                            сохранения и очистка старых файлов (fdblog.go)
//
// Запуск из корня ulov:
//
//	(cd tools/fdb-golden && GOWORK=off GOPROXY=off go run . gen ../../crates/filedb/tests/golden)
//	(cd tools/fdb-golden && GOWORK=off GOPROXY=off go run . details ../../crates/filedb/tests/golden/details.json)
package main

import (
	"bytes"
	"compress/gzip"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"log"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"time"

	"jacred/app"
	"jacred/core"
	"jacred/filedb"
)

func main() {
	log.SetOutput(io.Discard)
	if len(os.Args) != 3 || (os.Args[1] != "gen" && os.Args[1] != "dump" && os.Args[1] != "details" && os.Args[1] != "urls" && os.Args[1] != "fdblog") {
		fmt.Fprintln(os.Stderr, "использование: go run . gen <каталог> | go run . dump <Data> | go run . details <файл> | go run . urls <файл> | go run . fdblog <файл>")
		os.Exit(2)
	}
	if os.Args[1] == "fdblog" {
		writeJSON(os.Args[2], fdblog())
		return
	}
	if os.Args[1] == "urls" {
		writeJSON(os.Args[2], urls())
		return
	}
	if os.Args[1] == "details" {
		writeJSON(os.Args[2], details())
		return
	}
	if os.Args[1] == "dump" {
		out, err := json.MarshalIndent(dump(os.Args[2]), "", " ")
		check(err)
		os.Stdout.Write(append(out, '\n'))
		return
	}
	gen(os.Args[2])
}

func check(err error) {
	if err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
}

// ---------------------------------------------------------------- dump

func isCorrupt(err error) bool { // копия filedb.isCorruptBucketErr
	if errors.Is(err, io.EOF) || errors.Is(err, io.ErrUnexpectedEOF) ||
		errors.Is(err, gzip.ErrChecksum) || errors.Is(err, gzip.ErrHeader) {
		return true
	}
	var syntax *json.SyntaxError
	return errors.As(err, &syntax)
}

func utc(t time.Time) string { return t.UTC().Format(time.RFC3339Nano) }

// dump читает каталог Data так же, как jacred-go при запуске, и ничего в нём не меняет.
func dump(dataDir string) map[string]any {
	db := filedb.New(app.DefaultConfig(), dataDir)
	if err := db.RebuildIndexes(); err != nil {
		return map[string]any{"rebuildError": err.Error()}
	}
	master := map[string]any{}
	buckets := map[string]any{}
	for key, ti := range db.MasterEntries() {
		master[key] = map[string]any{"updateTime": utc(ti.UpdateTime), "fileTime": ti.FileTime}
		b, err := db.OpenReadNoCache(key)
		switch {
		case err == nil:
			buckets[key] = map[string]any{"bucket": b}
		case errors.Is(err, os.ErrNotExist):
			buckets[key] = map[string]any{"error": "notfound"}
		case isCorrupt(err):
			buckets[key] = map[string]any{"error": "corrupt"}
		default:
			buckets[key] = map[string]any{"error": "other"}
		}
	}
	// После RebuildIndexes в списках бывают повторы (ключ name==original
	// попадает в свой список дважды); наружу они не видны, сравниваем без них.
	fast := map[string][]string{}
	for part, keys := range db.FastDB() {
		sort.Strings(keys)
		uniq := keys[:0]
		for i, k := range keys {
			if i == 0 || k != keys[i-1] {
				uniq = append(uniq, k)
			}
		}
		fast[part] = uniq
	}
	ordered := []string{}
	for _, e := range db.OrderedMasterEntries() {
		ordered = append(ordered, e.Key)
	}
	return map[string]any{
		"master":     master,
		"fast":       fast,
		"ordered":    ordered,
		"lastUpdate": db.LastUpdateDB(),
		"buckets":    buckets,
	}
}

// ---------------------------------------------------------------- gen

func gzipBytes(b []byte) []byte {
	var buf bytes.Buffer
	zw := gzip.NewWriter(&buf)
	_, err := zw.Write(b)
	check(err)
	check(zw.Close())
	return buf.Bytes()
}

func writeFile(path string, b []byte) {
	check(os.MkdirAll(filepath.Dir(path), 0o755))
	check(os.WriteFile(path, b, 0o644))
}

func gen(out string) {
	check(os.MkdirAll(out, 0o755))
	writeJSON(filepath.Join(out, "functions.json"), functions())

	work, err := os.MkdirTemp("", "fdb-golden-")
	check(err)
	defer os.RemoveAll(work)
	db := filedb.New(app.DefaultConfig(), work)
	check(os.MkdirAll(filepath.Join(work, "fdb"), 0o755))

	// 1. Обычные бакеты — настоящей записью jacred-go (SaveBucket → flush → masterDb.bz).
	at := time.Date(2026, 11, 14, 21, 5, 0, 123456789, time.UTC)
	save := func(name, orig string, rows map[string]filedb.TorrentDetails, at time.Time) {
		check(db.SaveBucket(db.KeyDb(name, orig), rows, at))
	}
	save("Матрица", "The Matrix", map[string]filedb.TorrentDetails{
		"http://rutor.test/1": {"trackerName": "rutor", "url": "http://rutor.test/1", "title": "Матрица / The Matrix (1999) BDRip 1080p <HDR> & Co",
			"name": "Матрица", "originalname": "The Matrix", "relased": 1999, "types": []string{"movie"}, "sid": 12, "pir": 3,
			"sizeName": "7.39 GB", "magnet": "magnet:?xt=urn:btih:28a88bc1dab1f7e6d09716794e92a45c2843896a&dn=Matrix&tr=http%3A%2F%2Fx",
			"createTime": "2015-10-02T01:00:00Z", "updateTime": "2026-11-14T21:05:00.123456789Z"},
		"http://kinozal.test/2": {"trackerName": "kinozal", "url": "http://kinozal.test/2", "title": "Матрица (1999) WEB-DL 720p",
			"name": "Матрица", "originalname": "The Matrix", "relased": 1999, "types": []string{"movie"},
			"sizeName": "1.5 GB", "createTime": "2016-01-01T00:00:00.5Z", "updateTime": "2026-11-13T00:00:00Z"},
	}, at)
	save("Кошмары на кухне", "Kitchen Nightmares", map[string]filedb.TorrentDetails{
		"http://x.test/k": {"trackerName": "viruseproject", "url": "http://x.test/k", "title": "Кошмары на кухне (Kitchen Nightmares) (2014) [PDTVRip] [400p] 1-2 сезон",
			"name": "Кошмары на кухне", "originalname": "Kitchen Nightmares", "relased": 2014, "types": []string{"tvshow"},
			"createTime": "2014-03-03T03:03:03Z", "updateTime": "2014-03-03T03:03:03Z"},
	}, at.Add(-time.Hour))
	save("Ёлки", "Ёлки", map[string]filedb.TorrentDetails{
		"http://x.test/e": {"trackerName": "rutor", "url": "http://x.test/e", "title": "Ёлки (2010)", "name": "Ёлки", "originalname": "Ёлки",
			"relased": 2010, "types": []string{"movie"}, "updateTime": "2020-12-31T23:59:59.9999999+03:00"},
	}, at.Add(-2*time.Hour))
	save("F1", "F1: The Movie", map[string]filedb.TorrentDetails{
		"http://x.test/f": {"trackerName": "rutor", "url": "http://x.test/f", "title": "F1 (2025)", "name": "F1", "originalname": "F1: The Movie",
			"types": []string{"movie"}},
	}, at.Add(-3*time.Hour))
	check(db.SaveChangesToFileNow())
	goSaved, err := os.ReadFile(filepath.Join(work, "masterDb.bz"))
	check(err)

	// 2. Сырые бакеты с крайними случаями. Ключ записи совпадает с ключом бакета,
	//    кроме "misfiled", чтобы пересборка индекса по бакетам их различала.
	raw := func(key string, b []byte) string {
		p := db.PathDb(key)
		writeFile(p, b)
		return p
	}
	rec := func(name, extra string) string {
		return fmt.Sprintf(`{"trackerName":"rutor","url":"http://x.test/%s","title":"%s","name":"%s","originalname":"%s"%s}`, name, name, name, name, extra)
	}
	raw("nullentry:nullentry", gzipBytes([]byte(`{"http://x.test/null":null,"http://x.test/nullentry":`+rec("nullentry", `,"updateTime":"2020-01-01T00:00:00Z"`)+"}\n")))
	raw("surrogate:surrogate", gzipBytes([]byte(`{"http://x.test/surrogate":{"trackerName":"rutor","url":"http://x.test/surrogate","name":"surrogate","originalname":"surrogate",`+
		`"title":"a\ud800b\udc00c\ud83d\ude00d\\ud800e\u0041","updateTime":"2021-05-05T05:05:05.5+03:00"}}`+"\n")))
	raw("badutf:badutf", gzipBytes([]byte("{\"http://x.test/badutf\":{\"trackerName\":\"rutor\",\"url\":\"http://x.test/badutf\",\"name\":\"badutf\",\"originalname\":\"badutf\",\"title\":\"x\xffy\xc3z\"}}\n")))
	raw("trailing:trailing", gzipBytes([]byte(`{"http://x.test/trailing":`+rec("trailing", "")+"}\n{\"garbage")))
	raw("topnull:topnull", gzipBytes([]byte("null\n")))
	raw("emptyobj:emptyobj", gzipBytes([]byte("{}\n")))
	raw("wrongtype:wrongtype", gzipBytes([]byte(`{"http://x.test/w":"string"}`)))
	raw("notgzip:notgzip", []byte("not gzip at all"))
	raw("empty:empty", []byte{})
	raw("badjson:badjson", gzipBytes([]byte(`{"a": "b": "c"}`)))
	full := gzipBytes([]byte(`{"http://x.test/truncated":` + rec("truncated", `,"padding":"`+strings.Repeat("абвгд", 40)+`"`) + "}\n"))
	raw("truncated:truncated", full[:len(full)/2])
	badflate := gzipBytes([]byte(`{"http://x.test/badflate":` + rec("badflate", "") + "}\n"))
	badflate[10] = 0x07 // BFINAL=1, BTYPE=11 — зарезервированный тип блока
	raw("badflate:badflate", badflate)
	badcrc := gzipBytes([]byte(`{"http://x.test/badcrc":` + rec("badcrc", "") + "}\n"))
	badcrc[len(badcrc)-8] ^= 0xff
	raw("badcrc:badcrc", badcrc)
	raw("dupkeys:dupkeys", gzipBytes([]byte(`{"u":{"title":"first","name":"dupkeys","url":"u"},"u":{"title":"second","name":"dupkeys","url":"u","updateTime":"2019-01-01T00:00:00Z"},`+
		`"misfiled":{"name":"Где-то ещё","originalname":"Elsewhere","url":"misfiled","updateTime":"2018-06-06T06:06:06.000000600Z"}}`)))
	raw("numbers:numbers", gzipBytes([]byte(`{"u":{"url":"u","name":"numbers","size":7934952079,"f":1.5,"big":123456789012345678901,"neg":-0,"e":1e3,"t":true,"arr":[1,"a",null,{"k":2}],"updateTime":"bad"}}`)))
	raw("notimes:notimes", gzipBytes([]byte(`{"u":{"url":"u","name":"notimes","updateTime":12345}}`)))
	// Недописанный бакет и бакет в карантине рядом с живым: пересборка их не читает
	// (.tmp пропускается по суффиксу, .corrupt не читается как gzip).
	matrix := db.PathDb(db.KeyDb("Матрица", "The Matrix"))
	writeFile(matrix+".tmp", gzipBytes([]byte(`{"g":`+rec("ghost", `,"updateTime":"2030-01-01T00:00:00Z"`)+"}\n")))
	writeFile(matrix+".corrupt", []byte("garbage"))

	// 3. Варианты masterDb.bz.
	crafted := map[string]any{}
	for _, k := range []string{"nullentry:nullentry", "surrogate:surrogate", "badutf:badutf", "trailing:trailing", "topnull:topnull",
		"emptyobj:emptyobj", "wrongtype:wrongtype", "notgzip:notgzip", "empty:empty", "badjson:badjson", "truncated:truncated",
		"badflate:badflate", "badcrc:badcrc", "dupkeys:dupkeys", "numbers:numbers", "notimes:notimes", "missing:missing"} {
		crafted[k] = map[string]any{"updateTime": "2025-01-02T03:04:05Z", "fileTime": 133800000000000000}
	}
	var saved map[string]any
	r, err := gzip.NewReader(bytes.NewReader(goSaved))
	check(err)
	check(json.NewDecoder(r).Decode(&saved))
	for k, v := range saved {
		crafted[k] = v
	}
	crafted["nullentry:nullentry"] = map[string]any{"updateTime": "2026-04-22T10:22:34.686609375Z", "fileTime": 134213269546866093}
	crafted["surrogate:surrogate"] = map[string]any{"updateTime": "2026-04-22T13:22:34.6866+03:00", "fileTime": 639000000000000000} // тики C#
	crafted["badutf:badutf"] = map[string]any{"UpdateTime": "2024-02-29T12:00:00.1Z", "FILETIME": 133535520001000000}               // регистр ключей
	crafted["trailing:trailing"] = map[string]any{"updateTime": nil, "fileTime": nil, "extra": 1}
	crafted["topnull:topnull"] = map[string]any{"updateTime": "2023-03-03T03:03:03,5Z", "fileTime": 200000000000000001}
	craftedJSON, err := json.Marshal(crafted)
	check(err)
	badtime := bytes.Replace(craftedJSON, []byte(`"2025-01-02T03:04:05Z"`), []byte(`"2025-01-02T03:04:05"`), 1)

	masters := map[string][]byte{
		"gosaved": goSaved,
		"crafted": gzipBytes(append(craftedJSON, '\n')),
		"plain":   append(craftedJSON, '\n'),
		"badtime": gzipBytes(badtime),
		"empty":   gzipBytes([]byte("{}\n")),
		"absent":  nil,
	}

	// fdb/ в эталон — как есть, без индексов, резервных копий и снимков.
	check(os.RemoveAll(filepath.Join(out, "fdb")))
	check(os.RemoveAll(filepath.Join(out, "masters")))
	check(filepath.Walk(filepath.Join(work, "fdb"), func(p string, info os.FileInfo, err error) error {
		if err != nil || info.IsDir() {
			return err
		}
		rel, _ := filepath.Rel(work, p)
		b, err := os.ReadFile(p)
		check(err)
		writeFile(filepath.Join(out, rel), b)
		return nil
	}))
	for name, b := range masters {
		if b != nil {
			writeFile(filepath.Join(out, "masters", name+".bz"), b)
		}
		dir, err := os.MkdirTemp("", "fdb-golden-case-")
		check(err)
		check(os.CopyFS(filepath.Join(dir, "fdb"), os.DirFS(filepath.Join(out, "fdb"))))
		if b != nil {
			writeFile(filepath.Join(dir, "masterDb.bz"), b)
		}
		writeJSON(filepath.Join(out, name+".dump.json"), dump(dir))
		os.RemoveAll(dir)
	}
}

func writeJSON(path string, v any) {
	b, err := json.MarshalIndent(v, "", " ")
	check(err)
	writeFile(path, append(b, '\n'))
}

// ---------------------------------------------------------------- functions

func functions() map[string]any {
	names := []string{"", "   ", "Кошмары на кухне 07", "Kitchen Nightmares 07", "Ёлки-Палки!", "ЩИ да каша", "İstanbul", "\u212Aelvin",
		"Straße ẞ", "Æon Flux", "F1: The Movie", "Ⅷ", "ＡＢＣ１２３", "a\tb\u00a0c", "ǄǅǆDž", "ΣΊΣΥΦΟΣ", "Ўўїєі", "x\u0307y", "100%",
		"Ёё ЁЁ ёё", "ОДИН", "Mötley Crüe", "\u2028 \u3000"}
	var sn [][]string
	for _, n := range names {
		sn = append(sn, []string{n, core.SearchName(n)})
	}
	var nh [][]string
	for _, p := range [][2]string{{"", ""}, {"Матрица", ""}, {"", "The Matrix"}, {"Матрица", "The Matrix"}, {"!!!", "Matrix"}, {"Ёлки", "Ёлки"}} {
		nh = append(nh, []string{p[0], p[1], core.NameToHash(p[0], p[1])})
	}
	var paths []any
	for _, levels := range []int{0, 1, 2, 3} {
		cfg := app.DefaultConfig()
		cfg.FDBPathLevels = levels
		db := filedb.New(cfg, "D")
		// PathDb кэширует путь по ключу и не знает об уровнях — у каждого уровня свои ключи.
		for _, key := range []string{"", "матрица:thematrix", "a:b", "nba20242025:nba20242025"} {
			key = fmt.Sprintf("%s#%d", key, levels)
			paths = append(paths, []any{levels, key, filepath.ToSlash(db.PathDb(key))})
		}
	}
	times := []any{"", "2015-10-02T01:00:00Z", "2026-04-22T10:22:34.686609375Z", "2026-04-22T10:22:34.6866093Z",
		"2026-04-22T13:22:34.6866093+03:00", "2026-04-22T10:22:34", "2026-04-22T10:22:34.123", "2026-04-22T10:22:34,5Z",
		"2026-04-22T1:22:34Z", "2026-04-22T10:22:34.1234567891234Z", "2026-02-30T00:00:00Z", "2024-02-29T00:00:00Z",
		"2026-13-01T00:00:00Z", "2026-04-22T24:00:00Z", "2026-04-22T23:59:60Z", "2026-04-22 10:22:34Z", "2026-04-22t10:22:34z",
		"2026-04-22T10:22:34+0300", "2026-04-22T10:22:34+03", "2026-04-22T10:22:34-00:00", "2026-04-22T10:22:34+24:00",
		"2026-04-22T10:22:34+23:59", "2026-04-22T10:22:34+23:60", "2026-04-22T10:22:34+25:00", "2026-04-22T10:22:34.Z",
		"0001-01-01T00:00:00Z", "0000-01-01T00:00:00Z", "1600-01-01T00:00:00Z", "1969-12-31T23:59:59.9999999Z",
		"9999-12-31T23:59:59.999999999Z", "2026-04-22T10:22:34Zjunk", "26-04-22T10:22:34Z", "2026-4-22T10:22:34Z",
		"2026-04-22T10:2:34Z", " 2026-04-22T10:22:34Z", 123.0, nil, true}
	var tt []any
	for _, in := range times {
		t := filedb.TorrentTime(filedb.TorrentDetails{"updateTime": in}, "updateTime")
		tt = append(tt, []any{in, utc(t), filedb.ToFileTimeUTC(t)})
	}
	var mt []any
	for _, in := range []string{`"2026-04-22T10:22:34.686609375Z"`, `"2026-04-22T13:22:34+03:00"`, `"2026-04-22T10:22:34"`, `null`, `""`,
		`"2026-04-22T1:22:34Z"`, `"2026-04-22T10:22:34.Z"`, `"2026-04-22T10:22:34,5Z"`, `"2026-04-22T10:22:34+24:00"`,
		`"2026-04-22T10:22:34+23:60"`, `"2026-04-22T10:22:34.1234567891234Z"`, `"0001-01-01T00:00:00Z"`, `12`} {
		var t time.Time
		err := json.Unmarshal([]byte(in), &t)
		mt = append(mt, []any{in, err == nil, utc(t)})
	}
	var sync, norm [][]int64
	for _, ft := range []int64{0, 1, 134213269546866093, 134213269546866096, 134348731352891817, 639000000000000000, 500000000000000000, 500000000000000001, -5} {
		sync = append(sync, []int64{ft, filedb.SyncFileTime(ft)})
		norm = append(norm, []int64{ft, filedb.NormalizeFileTime(ft)})
	}
	var values []any
	for _, in := range []string{`"s"`, `7934952079`, `1e20`, `1e21`, `123456789012345678901`, `0.0001`, `0.00001`, `1.5`, `-0`, `100`, `1e6`,
		`123456.7`, `-2.5`, `true`, `false`, `null`, `["a",1,{"b":2},null,[]]`, `{"b":"x","a":[1,2],"c":null}`, `[]`, `{}`,
		`" 42 "`, `"+7"`, `"-3"`, `"1e3"`, `"99999999999999999999"`, `"x"`, `2.9`, `-2.9`, `["x","y"]`} {
		var v any
		check(json.Unmarshal([]byte(in), &v))
		r := filedb.RecordFromMap(filedb.TorrentDetails{"title": v, "sid": v, "types": v})
		values = append(values, []any{json.RawMessage(in), r.Title, r.Sid, r.Types})
	}
	return map[string]any{
		"searchName":        sn,
		"nameToHash":        nh,
		"pathDb":            paths,
		"torrentTime":       tt,
		"masterTime":        mt,
		"syncFileTime":      sync,
		"normalizeFileTime": norm,
		"values":            values,
	}
}
