package main

// Эталон /dev/* (server/admin.go, filedb/admin.go, filedb/restore.go):
//
//	go run . devgen <каталог golden>
//
// Пишет <каталог>/dev/seed — каталог Data: бакеты (записаны SaveBucket, часть —
// сырыми байтами), испорченные и пропавшие бакеты, бакет-каталог, снимки
// backup/fdb-DAYn и masterDb_DAYn.bz (DAYn — сегодня минус n дней, имена
// подставляет тот, кто копирует), — и <каталог>/dev.json: запросы по порядку,
// ответы на них и состояние Data после каждого.
//
// Сценарий идёт в своём процессе (devscenario: две базы filedb в одном процессе
// Go не изолированы), 8 раз. Если ответ у прогонов разный, но одинаковый без
// учёта порядка — "unordered", иначе — "unstable" (выборки при числе находок
// больше размера выборки). Разное состояние Data — ошибка генератора: данные
// подобраны так, чтобы обход карт в Go его не менял.
//
// Маски: каталог Data — DATA, адрес поддельного сайта (/dev/testfetch) — FAKE,
// даты DD-MM-YYYY — DAYn, причина порчи бакета — CORRUPT (тексты gzip и JSON у
// Go свои), ошибка соединения testfetch — ERR, cookiePreview — PREVIEW (здесь
// показываются только имена кук). В состоянии время с годом 2026 и позже — NOW.

import (
	"bytes"
	"compress/gzip"
	"encoding/json"
	"fmt"
	"io"
	"io/fs"
	"net/http"
	"net/http/httptest"
	"net/url"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"sort"
	"strings"
	"sync"
	"time"

	"jacred/app"
	"jacred/cron/bitruapi"
	"jacred/filedb"
	"jacred/tracks"
)

const devRuns = 8

type devStep struct {
	Name   string `json:"name"`
	URL    string `json:"url"`
	Remote string `json:"remote,omitempty"`
}

type devState struct {
	Files   []string             `json:"files"`
	Buckets map[string]any       `json:"buckets"`
	Master  map[string][2]string `json:"master"`
}

// devDelta — что изменилось в Data после шага.
type devDelta struct {
	Files   []string             `json:"files,omitempty"`   // весь список, если он другой
	Buckets map[string]any       `json:"buckets,omitempty"` // другие бакеты; пропавшие — "REMOVED"
	Master  map[string][2]string `json:"master,omitempty"`  // весь индекс, если он другой
}

type devResult struct {
	devStep
	Status    int       `json:"status"`
	Body      string    `json:"body"`
	Unordered bool      `json:"unordered,omitempty"`
	Unstable  bool      `json:"unstable,omitempty"`
	State     *devState `json:"state,omitempty"`
	Delta     *devDelta `json:"delta,omitempty"`
}

type devRun struct {
	Initial devState    `json:"initial"`
	Steps   []devResult `json:"steps"`
}

type devGolden struct {
	Config   string `json:"config"`
	FakeBody string `json:"fakeBody"`
	// CleanTitles — bitruapi.CleanTitleForSearch (её берёт /dev/fixbitrunames).
	CleanTitles [][2]string `json:"cleanTitles"`
	Initial     devState    `json:"initial"`
	Steps       []devResult `json:"steps"`
}

// Конфиг: FAKE — адрес поддельного сайта для /dev/testfetch.
const devConfig = `listenport: 9117
evercache:
  enable: false
Megapeer:
  host: "FAKE"
  cookie: "PHPSESSID=abcdef0123456789abcdef0123456789; cf_clearance=xyz"
Bitru:
  host: "https://bitru.invalid"
  alias: "FAKE/alias//"
  cookie: "a=b"
TorrentBy:
  host: "http://127.0.0.1:1"
  cookie: "x=y"
`

// Ответ поддельного сайта: 403 и 314 байт, 300-й байт — посреди буквы.
var devFakeBody = "<html>&" + strings.Repeat("я", 150) + "</html>"

func devShard(key string) uint32 {
	var h uint32 = 2166136261
	for i := 0; i < len(key); i++ {
		h ^= uint32(key[i])
		h *= 16777619
	}
	return h % 256
}

func dr(tracker, u, name, orig, upd string, kv ...any) filedb.TorrentDetails {
	t := filedb.TorrentDetails{"trackerName": tracker, "url": u, "title": name + " / " + orig, "name": name,
		"originalname": orig, "types": []any{"movie"}, "createTime": upd, "updateTime": upd, "sid": 1, "pir": 0,
		"sizeName": "1.00 GB", "magnet": magnet(hash('a'), "")}
	for i := 0; i+1 < len(kv); i += 2 {
		k := kv[i].(string)
		if kv[i+1] == nil {
			delete(t, k)
		} else {
			t[k] = kv[i+1]
		}
	}
	return t
}

func gzBytes(s string) []byte {
	var b bytes.Buffer
	zw := gzip.NewWriter(&b)
	_, err := zw.Write([]byte(s))
	check(err)
	check(zw.Close())
	return b.Bytes()
}

func writeAtomic(path string, b []byte) {
	check(os.MkdirAll(filepath.Dir(path), 0o755))
	tmp := path + ".gen"
	check(os.WriteFile(tmp, b, 0o644))
	check(os.Rename(tmp, path))
}

func btih(c byte) string { return strings.Repeat(string(c), 40) }

const (
	t1 = "2024-03-01T00:00:00Z"
	t2 = "2024-06-01T00:00:00Z"
	t3 = "2025-01-01T00:00:00Z"
)

// devSeed строит каталог Data и возвращает ключи бакетов по коротким именам.
func devSeed(dataDir string) map[string]string {
	check(os.RemoveAll(dataDir))
	check(os.MkdirAll(dataDir, 0o755))
	cfg := app.Config{}
	db := filedb.New(cfg, dataDir)
	keys := map[string]string{}
	at, err := time.Parse(time.RFC3339, t3)
	check(err)
	put := func(short, name, orig string, rows map[string]filedb.TorrentDetails) {
		k := db.KeyDb(name, orig)
		keys[short] = k
		check(db.SaveBucket(k, rows, at))
	}

	// fixknabennames: название с « | трекер» и без, у обоих новое имя; запись
	// другого трекера; уже верная запись в другом бакете.
	kn := "Old Film 2019 1080P"
	put("knaben", kn, kn, map[string]filedb.TorrentDetails{
		"https://knaben.test/1": dr("knaben", "https://knaben.test/1", kn, kn, t1, "title", kn+" | rutracker"),
		"https://knaben.test/2": dr("knaben", "https://knaben.test/2", kn, kn, t1, "title", kn),
		"https://rutor.test/k3": dr("rutor", "https://rutor.test/k3", kn, kn, t1, "title", kn),
	})
	put("knaben2", "Good Film", "Good Film", map[string]filedb.TorrentDetails{
		"https://knaben.test/5": dr("knaben", "https://knaben.test/5", "Good Film", "Good Film", t1, "title", "Good Film 2018", "relased", 2018),
		"https://knaben.test/6": dr("knaben", "https://knaben.test/6", "Good Film", "Good Film", t1, "title", "Good Film 2018", "relased", 2017),
		"https://knaben.test/7": dr("knaben", "https://knaben.test/7", "Good Film", "Good Film", t1, "title", "Good Film 2018 720P", "relased", 2018),
	})
	put("knaben3", "Blank Title", "Blank Title", map[string]filedb.TorrentDetails{
		"https://knaben.test/8": dr("knaben", "https://knaben.test/8", "Blank Title 2016", "Blank Title", t1, "title", "   "),
	})
	// fixbitrunames: имя с годом и качеством; без оригинала (то же ключ); уже чистое.
	bn, bo := "Фильм (2020) WEB-DL 1080p", "Film (2020) WEB-DL"
	put("bitru", bn, bo, map[string]filedb.TorrentDetails{
		"https://bitru.test/details.php?id=1": dr("bitru", "https://bitru.test/details.php?id=1", bn, bo, t1),
	})
	put("bitru2", "Чистое", "", map[string]filedb.TorrentDetails{
		"https://bitru.test/details.php?id=2": dr("bitru", "https://bitru.test/details.php?id=2", "Чистое", "", t1),
	})
	put("bitru3", "Чистый", "Clean", map[string]filedb.TorrentDetails{
		"https://bitru.test/details.php?id=3": dr("bitru", "https://bitru.test/details.php?id=3", "Чистый", "Clean", t1),
	})
	// fixemptysearchfields и findemptysearchfields.
	put("empty", "Пустые", "Empty", map[string]filedb.TorrentDetails{
		"https://rutor.test/e1": dr("rutor", "https://rutor.test/e1", "Пустые", "Empty", t1),
		"https://rutor.test/e2": dr("rutor", "https://rutor.test/e2", "Пустые", "Empty", t1, "_sn", "пустые", "_so", " "),
		"https://rutor.test/e3": dr("rutor", "https://rutor.test/e3", "Другое", "Other", t2, "_sn", "x", "_so", "y"),
		"https://rutor.test/e4": dr("rutor", "https://rutor.test/e4", "", "", t2, "title", ""),
	})
	// updatesearchname: пустые имена, имя с пробелами, имя-число, всё уже верно,
	// оригинал из названия, а не из имени.
	put("names", "Имена", "Names", map[string]filedb.TorrentDetails{
		"https://rutor.test/n1": dr("rutor", "https://rutor.test/n1", "", "", t1, "title", "Заголовок"),
		"https://rutor.test/n2": dr("rutor", "https://rutor.test/n2", " Имена ", "", t1, "title", ""),
		"https://rutor.test/n3": dr("rutor", "https://rutor.test/n3", "Имена", "Names", t1, "_sn", "имена", "_so", "names"),
		"https://rutor.test/n4": dr("rutor", "https://rutor.test/n4", "x", "Names", t1, "name", 5, "title", "Пять"),
		"https://rutor.test/n5": dr("rutor", "https://rutor.test/n5", "Имена", "", t1, "title", "Names"),
	})
	// Записи null.
	put("nulls", "Нули", "Nulls", map[string]filedb.TorrentDetails{
		"https://rutor.test/null": nil,
		"https://rutor.test/z1":   dr("rutor", "https://rutor.test/z1", "Нули", "Nulls", t1),
	})
	// removebucket.
	put("rm", "Удалить", "Remove", map[string]filedb.TorrentDetails{
		"https://rutor.test/rm0": nil,
		"https://rutor.test/rm1": dr("rutor", "https://rutor.test/rm1", "Удалить", "Remove", t1),
		"https://rutor.test/rm2": dr("rutor", "https://rutor.test/rm2", "Удалить", "Remove", t2),
	})
	put("mv", "Перенос", "Move", map[string]filedb.TorrentDetails{
		"https://rutor.test/mv0": nil,
		"https://rutor.test/mv1": dr("rutor", "https://rutor.test/mv1", "Перенос", "Move", t2),
		"https://rutor.test/mv2": dr("kinozal", "https://kinozal.test/mv2", "Перенос", "Move", t2),
	})
	put("mv2", "Перенос2", "Move2", map[string]filedb.TorrentDetails{
		"https://rutor.test/mv3": dr("rutor", "https://rutor.test/mv3", "Перенос2", "Move2", t1),
	})
	// findduplicatekeys.
	put("matrix", "Матрица", "Матрица", map[string]filedb.TorrentDetails{
		"https://rutor.test/m1": dr("rutor", "https://rutor.test/m1", "Матрица", "Матрица", t1),
	})
	put("1917", "1917", "1917", map[string]filedb.TorrentDetails{
		"https://rutor.test/1917": dr("rutor", "https://rutor.test/1917", "1917", "1917", t1),
	})
	put("dune", "Дюна", "Дюна", map[string]filedb.TorrentDetails{
		"https://nnmclub.test/d1": dr("nnmclub", "https://nnmclub.test/d1", "Дюна", "Дюна", t1),
		"https://nnmclub.test/d2": dr("NNMClub", "https://nnmclub.test/d2", "Дюна", "Дюна", t1),
	})
	// migrateanilibertyurls и removeduplicateaniliberty.
	al := "https://aniliberty.top/anime/releases/release/"
	B := strings.ToUpper(btih('b'))
	put("anilib", "Наруто", "Naruto", map[string]filedb.TorrentDetails{
		al + "naruto?hash=" + btih('a'): dr("aniliberty", al+"naruto?hash="+btih('a'), "Наруто", "Naruto", t1, "magnet", magnet(btih('a'), "")),
		al + "bleach":                   dr("aniliberty", al+"bleach", "Наруто", "Naruto", t2, "magnet", "magnet:?xt=urn:BTIH:"+B),
		"https://aniliberty.top/api/v1/x?y=1": dr("aniliberty", "https://aniliberty.top/api/v1/x?y=1", "Наруто", "Naruto", t2,
			"magnet", magnet(btih('c'), "")),
		al + "nomagnet":  dr("aniliberty", al+"nomagnet", "Наруто", "Naruto", t1, "magnet", "magnet:?xt=urn:btih:short"),
		al + "nomagnet2": dr("aniliberty", al+"nomagnet2", "Наруто", "Naruto", t1, "magnet", nil),
		al + "null":      nil,
	})
	put("anilib2", "Блич", "Bleach", map[string]filedb.TorrentDetails{
		al + "bleach-old?hash=" + btih('b'): dr("aniliberty", al+"bleach-old?hash="+btih('b'), "Блич", "Bleach", t1, "magnet", magnet(btih('b'), "")),
		al + "bleach-new?hash=" + btih('b'): dr("aniliberty", al+"bleach-new?hash="+btih('b'), "Блич", "Bleach", t3, "magnet", magnet(btih('b'), "")),
		al + "bleach2?hash=" + btih('c'):    dr("aniliberty", al+"bleach2?hash="+btih('c'), "Блич", "Bleach", t2, "magnet", magnet(btih('c'), "")),
		"https://rutor.test/notal":          dr("rutor", "https://rutor.test/notal", "Блич", "Bleach", t1, "magnet", magnet(btih('b'), "")),
	})
	// fixanimelayerduplicates: http → https, два адреса одного номера, без номера.
	ly := "https://animelayer.ru/torrent/"
	put("animelayer", "Ванпанчмен", "One Punch Man", map[string]filedb.TorrentDetails{
		"http://animelayer.ru/torrent/abc123/": dr("animelayer", "http://animelayer.ru/torrent/abc123/", "Ванпанчмен", "One Punch Man", t1),
		ly + "def456/":                         dr("animelayer", ly+"def456/", "Ванпанчмен", "One Punch Man", t1),
		ly + "DEF456/?x=1":                     dr("animelayer", ly+"DEF456/?x=1", "Ванпанчмен", "One Punch Man", t2),
		ly + "zzz":                             dr("animelayer", ly+"zzz", "Ванпанчмен", "One Punch Man", t1),
		ly + "null":                            nil,
	})
	// fixkinozalurls.
	put("kinozal", "Кинозал", "Kinozal", map[string]filedb.TorrentDetails{
		"http://kinozal.tv/details.php?id=100":    dr("kinozal", "http://kinozal.tv/details.php?id=100", "Кинозал", "Kinozal", t1),
		"http://kinozal.tv/details.php?id=101":    dr("kinozal", "http://kinozal.tv/details.php?id=101", "Кинозал", "Kinozal", t1),
		"https://kinozal.tv/details.php?id=101":   dr("kinozal", "https://kinozal.tv/details.php?id=101", "Кинозал", "Kinozal", t2),
		"https://kinozal.tv/details.php?id=102":   dr("kinozal", "https://kinozal.tv/details.php?id=102", "Кинозал", "Kinozal", t1),
		"https://kinozal.guru/details.php?ID=102": dr("kinozal", "https://kinozal.guru/details.php?ID=102", "Кинозал", "Kinozal", t2),
		"https://kinozal.tv/browse.php":           dr("kinozal", "https://kinozal.tv/browse.php", "Кинозал", "Kinozal", t1),
		"https://kinozal.tv/null":                 nil,
	})
	// fixselezenurls: чужой хост, тот же хост по http, путь с %-кодами, запросом и
	// якорем, относительный адрес, учётная запись и порт, адрес, который не
	// разбирается, схема и хост заглавными, порт у своего хоста.
	sz := "/relizy-ot-selezen/"
	put("selezen", "Селезень", "Selezen", map[string]filedb.TorrentDetails{
		"http://selezen.top" + sz + "123-film.html":    dr("selezen", "http://selezen.top"+sz+"123-film.html", "Селезень", "Selezen", t1),
		"https://use.selezen.club" + sz + "124-x.html": dr("selezen", "https://use.selezen.club"+sz+"124-x.html", "Селезень", "Selezen", t1),
		"http://use.selezen.club" + sz + "125-y.html":  dr("selezen", "http://use.selezen.club"+sz+"125-y.html", "Селезень", "Selezen", t1),
		"http://selezen.top" + sz + "126-%D1%84%D0%B8%D0%BB%D1%8C%D0%BC.html?a=1&b=%20#frag%20x": dr("selezen",
			"http://selezen.top"+sz+"126-%D1%84%D0%B8%D0%BB%D1%8C%D0%BC.html?a=1&b=%20#frag%20x", "Селезень", "Selezen", t1),
		sz + "127-z.html": dr("selezen", sz+"127-z.html", "Селезень", "Selezen", t1),
		"http://user:pw@selezen.top:8080" + sz + "128-q.html": dr("selezen", "http://user:pw@selezen.top:8080"+sz+"128-q.html", "Селезень", "Selezen", t1),
		"http://selezen.top/%zz" + sz + "129-bad.html":        dr("selezen", "http://selezen.top/%zz"+sz+"129-bad.html", "Селезень", "Selezen", t1),
		"http://use.selezen.club" + sz + "130-фильм.html":     dr("selezen", "http://use.selezen.club"+sz+"130-фильм.html", "Селезень", "Selezen", t1),
	})
	put("selezen2", "Селезень2", "Selezen2", map[string]filedb.TorrentDetails{
		"http://selezen.top" + sz + "140-a.html":           dr("selezen", "http://selezen.top"+sz+"140-a.html", "Селезень2", "Selezen2", t1, "url", "same"),
		"http://selezen.net" + sz + "140-a.html":           dr("selezen", "http://selezen.net"+sz+"140-a.html", "Селезень2", "Selezen2", t1, "url", "same"),
		"https://use.selezen.club" + sz + "150-a.html":     dr("selezen", "https://use.selezen.club"+sz+"150-a.html", "Селезень2", "Selezen2", t1),
		"https://use.selezen.club" + sz + "150-b.html":     dr("selezen", "https://use.selezen.club"+sz+"150-b.html", "Селезень2", "Selezen2", t2),
		"HTTP://SELEZEN.TOP" + sz + "160-c.html":           dr("selezen", "HTTP://SELEZEN.TOP"+sz+"160-c.html", "Селезень2", "Selezen2", t1),
		"https://use.selezen.club:443" + sz + "170-d.html": dr("selezen", "https://use.selezen.club:443"+sz+"170-d.html", "Селезень2", "Selezen2", t1),
	})
	// migrateviruseprojecturls.
	vp := "https://viruseproject.tv/film/"
	put("viruse", "Вирус", "Virus", map[string]filedb.TorrentDetails{
		vp + "x?q=1080&id=5": dr("viruseproject", vp+"x?q=1080&id=5", "Вирус", "Virus", t1),
		vp + "y?q=720&id=6":  dr("viruseproject", vp+"y?q=720&id=6", "Вирус", "Virus", t1),
		vp + "y#q=720&id=6":  dr("viruseproject", vp+"y#q=720&id=6", "Вирус", "Virus", t2),
		vp + "z":             dr("viruseproject", vp+"z", "Вирус", "Virus", t1),
	})
	// Бакеты, которые станут испорченными, каталогом и пропавшим.
	for _, s := range []string{"c1", "c2", "c3", "c4", "dir", "missing"} {
		put(s, "Порча "+s, "Broken "+s, map[string]filedb.TorrentDetails{
			"https://rutor.test/" + s: dr("rutor", "https://rutor.test/"+s, "Порча "+s, "Broken "+s, t1),
		})
	}
	check(db.SaveChangesToFileNow())

	// Сырые бакеты: размеры, которых SaveBucket не оставил бы.
	sizes := map[string]any{}
	for i, kv := range [][2]any{{"1,5 GB", 0}, {"700 MB", 734003200}, {"100 KB", 5}, {"700 MB", "734003200"},
		{"abc", 1.5}, {"", true}, {"2 ТБ", 1}, {"1.5\u00a0GB", 7}} {
		u := fmt.Sprintf("https://rutor.test/s%d", i+1)
		r := dr("rutor", u, "Размеры", "Sizes", t1, "sizeName", kv[0], "size", kv[1])
		sizes[u] = r
	}
	k := db.KeyDb("Размеры", "Sizes")
	keys["sizes"] = k
	// Сначала обычная запись (ключ попадает в индекс), затем подмена файла.
	check(db.SaveBucket(k, map[string]filedb.TorrentDetails{"https://rutor.test/s1": dr("rutor", "https://rutor.test/s1", "Размеры", "Sizes", t1)}, at))
	check(db.SaveChangesToFileNow())
	raw, err := json.Marshal(sizes)
	check(err)
	writeAtomic(db.PathDb(k), gzBytes(string(raw)))

	// Ещё сырые бакеты: сначала обычная запись (ключ — в индексе), затем подмена файла.
	rawPut := func(short, key string, rows map[string]any) {
		keys[short] = key
		check(db.SaveBucket(key, map[string]filedb.TorrentDetails{"https://rutor.test/placeholder": dr("rutor", "https://rutor.test/placeholder", "x", "x", t1)}, at))
		check(db.SaveChangesToFileNow())
		raw, err := json.Marshal(rows)
		check(err)
		writeAtomic(db.PathDb(key), gzBytes(string(raw)))
	}
	sizes2 := map[string]any{}
	for i, kv := range [][2]any{{"3 ГБ", 0}, {"10 мб", 0}, {"700", 5}, {"1 Тб", 0}, {"5 Гб", 1}} {
		u := fmt.Sprintf("https://rutor.test/z%d", i+1)
		sizes2[u] = dr("rutor", u, "Размеры2", "Sizes2", t1, "sizeName", kv[0], "size", kv[1])
	}
	rawPut("sizes2", db.KeyDb("Размеры2", "Sizes2"), sizes2)
	// fixemptysearchfields: имя или оригинал из одних знаков — пустые _sn или _so
	// переживают updatesearchname, а ключ не меняется.
	rawPut("emptysn", db.KeyDb("!!!", "Raw"), map[string]any{
		"https://rutor.test/r1": dr("rutor", "https://rutor.test/r1", "!!!", "Raw", t1, "title", "Название", "_sn", "", "_so", "raw"),
	})
	rawPut("emptyso", db.KeyDb("Имя", "???"), map[string]any{
		"https://rutor.test/r2": dr("rutor", "https://rutor.test/r2", "Имя", "???", t1, "title", "Название", "_sn", "имя", "_so", ""),
	})
	// fixbitrunames: оригинал пуст (SaveBucket заполнил бы его именем).
	rawPut("bitruraw", db.KeyDb("Сырое", ""), map[string]any{
		"https://bitru.test/details.php?id=4": dr("bitru", "https://bitru.test/details.php?id=4", "Сырое", "", t1),
	})
	// findduplicatekeys: ключ не из NameToHash, имя и оригинал различаются регистром.
	rawPut("mixedcase", "Matrix:MATRIX", map[string]any{
		"https://rutor.test/mc": dr("rutor", "https://rutor.test/mc", "Matrix", "MATRIX", t1),
	})
	// updatedetails: озвучки из названий аудиодорожек в Data/tracks. Без quality
	// (иначе UpdateFullDetails считает запись обработанной), а size, _sn и _so
	// верны, чтобы до updatedetails бакет никто не переписал: SaveBucket
	// заполнил бы quality без дорожек.
	rawPut("tracks", db.KeyDb("Дорожки", "Tracks"), map[string]any{
		"https://rutor.test/tr": dr("rutor", "https://rutor.test/tr", "Дорожки", "Tracks", t1, "magnet", magnet(hash('e'), ""),
			"size", 1073741824, "_sn", "дорожки", "_so", "tracks"),
	})
	he := hash('e')
	tdir := filepath.Join(dataDir, "tracks", he[:2], he[2:3])
	check(os.MkdirAll(tdir, 0o755))
	check(os.WriteFile(filepath.Join(tdir, he[3:]), []byte(`{"streams":[{"index":0,"codec_name":"hevc","codec_type":"video","width":1920,"height":1080},`+
		`{"index":1,"codec_name":"aac","codec_type":"audio","tags":{"language":"ukr","title":"LostFilm 5.1"}},`+
		`{"index":2,"codec_name":"ac3","codec_type":"audio","tags":{"language":"rus","title":"Дублированный"}},`+
		`{"index":3,"codec_name":"ac3","codec_type":"subtitle","tags":{"title":"Кубик в Кубе"}}]}`), 0o644))
	// Ключ не из NameToHash со знаками, которые json.Encoder экранирует; файл испорчен.
	keys["amp"] = "x&y:<z>"
	check(db.SaveBucket(keys["amp"], map[string]filedb.TorrentDetails{"https://rutor.test/amp": dr("rutor", "https://rutor.test/amp", "x", "x", t1)}, at))
	check(db.SaveChangesToFileNow())
	writeAtomic(db.PathDb(keys["amp"]), []byte("not gzip"))

	path := func(short string) string { return db.PathDb(keys[short]) }
	rel := func(short string) string {
		r, err := filepath.Rel(filepath.Join(dataDir, "fdb"), path(short))
		check(err)
		return r
	}
	bucketJSON := func(short string, n int) []byte {
		m := map[string]any{}
		for i := 0; i < n; i++ {
			u := fmt.Sprintf("https://rutor.test/%s-%d", short, i)
			m[u] = dr("rutor", u, "Порча "+short, "Broken "+short, t1)
		}
		b, err := json.Marshal(m)
		check(err)
		return gzBytes(string(b))
	}
	writeAtomic(path("c1"), []byte("not a gzip file"))
	writeAtomic(path("c2"), gzBytes(`{"https://rutor.test/c2": {"title": `))
	full := bucketJSON("c3", 2)
	writeAtomic(path("c3"), full[:len(full)/2])
	writeAtomic(path("c4"), nil)
	check(os.Remove(path("dir")))
	check(os.Mkdir(path("dir"), 0o755))
	check(os.Remove(path("missing")))

	// Снимки: сегодняшний (его сделал SaveChangesToFileNow) убирается, вместо
	// него — дни с метками.
	backup := filepath.Join(dataDir, "backup")
	check(os.RemoveAll(backup))
	ents, err := os.ReadDir(dataDir)
	check(err)
	for _, e := range ents {
		if strings.HasPrefix(e.Name(), "masterDb_") {
			check(os.Remove(filepath.Join(dataDir, e.Name())))
		}
	}
	snap := func(day, short string, b []byte) {
		writeAtomic(filepath.Join(backup, "fdb-"+day, rel(short)), b)
	}
	snap("DAY1", "c1", bucketJSON("c1", 3))
	snap("DAY2", "c1", bucketJSON("c1", 2))
	snap("DAY2", "c2", []byte("garbage"))
	snap("DAY2", "c4", bucketJSON("c4", 1))
	snap("DAY1", "dir", bucketJSON("dir", 1))
	snap("DAY5", "c3", bucketJSON("c3", 1))
	writeAtomic(filepath.Join(backup, "fdb-DAY1.partial", rel("c3")), bucketJSON("c3", 1))
	writeAtomic(filepath.Join(backup, "fdb-31-02-2020", rel("c3")), bucketJSON("c3", 1))
	writeAtomic(filepath.Join(backup, "notfdb", "x"), []byte("x"))
	master, err := os.ReadFile(filepath.Join(dataDir, "masterDb.bz"))
	check(err)
	writeAtomic(filepath.Join(dataDir, "masterDb_DAY1.bz"), master)
	writeAtomic(filepath.Join(dataDir, "masterDb_DAY5.bz"), master)
	writeAtomic(filepath.Join(backup, "fdb-DAY1", "masterDb.bz"), master)
	return keys
}

func devSteps(keys map[string]string) []devStep {
	q := url.QueryEscape
	var out []devStep
	add := func(name, u string) { out = append(out, devStep{Name: name, URL: u}) }
	readOnly := func(prefix string) {
		add(prefix+"findcorrupt", "/dev/findcorrupt")
		add(prefix+"findemptysearchfields", "/dev/findemptysearchfields")
		add(prefix+"findduplicatekeys", "/dev/findduplicatekeys")
		add(prefix+"restorebucket", "/dev/restorebucket")
	}
	readOnly("")
	add("findcorrupt sample=1", "/dev/findcorrupt?sample=1")
	add("findcorrupt limit=-5", "/dev/findcorrupt?limit=-5")
	add("findcorrupt sampleSize=x", "/dev/findcorrupt?sampleSize=x&sample=2")
	add("findcorrupt sampleSize spaces", "/dev/findcorrupt?sampleSize=%20&limit=%201%20")
	add("findemptysearchfields limit=2", "/dev/findemptysearchfields?limit=2")
	add("findduplicatekeys excludeNumeric=false", "/dev/findduplicatekeys?excludeNumeric=false")
	add("findduplicatekeys excludeNumeric=garbage", "/dev/findduplicatekeys?excludeNumeric=garbage")
	add("findduplicatekeys excludeNumeric=%20T%20", "/dev/findduplicatekeys?excludeNumeric=%20T%20")
	add("findduplicatekeys tracker", "/dev/findduplicatekeys?tracker=%20nnmclub%20&excludeNumeric=0")
	add("findduplicatekeys trackerName", "/dev/findduplicatekeys?tracker=%20&trackerName=RUTOR")

	add("restorebucket all dry", "/dev/restorebucket?all=1&dry=1")
	add("restorebucket all=garbage", "/dev/restorebucket?all=yes")
	add("restorebucket key without colon", "/dev/restorebucket?key=nocolon")
	add("restorebucket key dry", "/dev/restorebucket?key="+q(keys["c1"])+"&dry=true")
	add("restorebucket key date", "/dev/restorebucket?key="+q(keys["c1"])+"&date=DAY2")
	add("restorebucket key unknown date", "/dev/restorebucket?key="+q(keys["c1"])+"&date=01-01-2000")
	add("restorebucket key newest", "/dev/restorebucket?key=%20"+q(keys["c1"])+"%20")
	add("restorebucket key without snapshots", "/dev/restorebucket?key=nothing:here")
	add("restorebucket all", "/dev/restorebucket?all=1")
	add("restorebucket after all", "/dev/restorebucket")

	add("removebucket no key", "/dev/removebucket")
	add("removebucket key without colon", "/dev/removebucket?key=nocolon")
	add("removebucket directory", "/dev/removebucket?key="+q(keys["dir"]))
	add("removebucket", "/dev/removebucket?key="+q(keys["rm"]))
	add("removebucket migrate", "/dev/removebucket?key="+q(keys["mv"])+"&migrateName=%20Новое%20&migrateOriginalname=New")
	add("removebucket half migrate", "/dev/removebucket?key="+q(keys["mv2"])+"&migrateName=Только")
	add("removebucket missing", "/dev/removebucket?key=nothing:here")

	add("migrateanilibertyurls", "/dev/migrateanilibertyurls")
	add("migrateanilibertyurls again", "/dev/migrateanilibertyurls")
	add("removeduplicateaniliberty", "/dev/removeduplicateaniliberty")
	add("fixanimelayerduplicates", "/dev/fixanimelayerduplicates")
	add("fixkinozalurls", "/dev/fixkinozalurls")
	add("fixselezenurls", "/dev/fixselezenurls")
	add("migrateviruseprojecturls", "/dev/migrateviruseprojecturls")
	add("removenullvalues", "/dev/removenullvalues")
	add("removenullvalues again", "/dev/removenullvalues")

	// fixbitrunames — до updatesearchname: та заполнила бы пустой оригинал.
	add("updatesize", "/dev/updatesize")
	add("fixbitrunames", "/dev/fixbitrunames")
	add("updatesearchname", "/dev/updatesearchname")
	add("fixemptysearchfields", "/dev/fixemptysearchfields")
	add("fixknabennames", "/dev/fixknabennames")
	add("updatedetails", "/dev/updatedetails")
	add("resetchecktime", "/dev/resetchecktime")
	readOnly("final ")

	add("testfetch no tracker", "/dev/testfetch?tracker=%20")
	add("testfetch unknown tracker", "/dev/testfetch?tracker=%20NOPE%3C%3E")
	add("testfetch without cookie", "/dev/testfetch?tracker=rutor")
	add("testfetch", "/dev/testfetch?tracker=MEGAPEER")
	add("testfetch nocookie", "/dev/testfetch?tracker=megapeer&nocookie=true&ua=")
	add("testfetch alias and ua", "/dev/testfetch?tracker=bitru&ua=Custom%20UA%3C")
	add("testfetch connection refused", "/dev/testfetch?tracker=torrentby&nocookie=1")
	add("testfetch connection refused with cookie", "/dev/testfetch?tracker=torrentby")
	out = append(out, devStep{Name: "not local", URL: "/dev/findcorrupt", Remote: "8.8.8.8:1234"})
	return out
}

var devCleanTitleInputs = []string{
	"", "   ", "Фильм (2020) WEB-DL 1080p", "Film (2020) WEB-DL", "(2020) Фильм", "Film (20201)", "[2020] Film",
	"Film [2019] BluRay", "Film (2020", "Film (2020) (2021)", "Ёлки (2010) [HDRip]",
	"Сериал S01E05 WEB-DLRip", "Сериал S01 WEB-DL", "Show S1E2 720p x264-GROUP", "Show.2x05.HDTV", "S01E01",
	"Film E01", "Film 1x1", "Film 10x100", "Film S1E", "Film s01e01 web dl", "Film S01E01x",
	"Сериал 1-2 сезон 1080p", "Сериал 3 Сезон", "Сериал Сезон 2 серии 1-5", "Series Season 2 Episode 1",
	"Фильм 1Сезон 2", "Фильм сезон", "Фильм 2 сезон", "Фильм 123 сезон", "Фильм 12-345 сезон",
	"Film | BDRip | AC3", "Film - Group", "Film -Group", "Film.-Group", "Film 2019 - SuperGroup.HD", "Film-GROUP",
	"Film - ", "Только-Тире-", "1080p", "WEB-DL", "x264", "Name / Orig / ", "Name ||", "Фильм  с   пробелами",
	"Film\tTab", "Film\u00a0NBSP 1080p", "Film\u00a0- Group", "Film h.264 h265 HEVC AVC AAC DTS",
	"Film WEB Rip WEBRip WEB-Rip BRRip DVDRip BDRemux", "Film1080p", "Film_1080p", "Фильм1080p", "Film - Группа",
	"Film - .Group", "Film -- Group", "  Film (2020)  ", "Film / (2020)", "Film |", "-Film", "Film [S01]",
}

func devDate(n int) string { return time.Now().AddDate(0, 0, -n).Format("02-01-2006") }

func devTokens(s string) string {
	for n := 9; n >= 0; n-- {
		s = strings.ReplaceAll(s, "DAY"+fmt.Sprint(n), devDate(n))
	}
	return s
}

func devUntokens(s string) string {
	for n := 0; n <= 9; n++ {
		s = strings.ReplaceAll(s, devDate(n), "DAY"+fmt.Sprint(n))
	}
	return s
}

// devCopy копирует сид, подставляя даты вместо меток в именах.
func devCopy(src, dst string) {
	check(filepath.WalkDir(src, func(p string, d fs.DirEntry, err error) error {
		check(err)
		r, err := filepath.Rel(src, p)
		check(err)
		target := filepath.Join(dst, devTokens(r))
		if d.IsDir() {
			return os.MkdirAll(target, 0o755)
		}
		b, err := os.ReadFile(p)
		check(err)
		return os.WriteFile(target, b, 0o644)
	}))
}

var (
	reDevCorrupt = regexp.MustCompile(`filedb: (DATA\S*) (?:is not readable as gzip|holds invalid JSON): (?:[^"\\]|\\.)*`)
	reDevErr     = regexp.MustCompile(`"stdClient":\{"error":"(?:[^"\\]|\\.)+"\}`)
	reDevPreview = regexp.MustCompile(`"cookiePreview":"(?:[^"\\]|\\.)*"`)
)

func devMaskBody(body, dataDir, fake string) string {
	body = strings.ReplaceAll(body, dataDir, "DATA")
	body = strings.ReplaceAll(body, fake, "FAKE")
	body = devUntokens(body)
	body = reDevCorrupt.ReplaceAllString(body, "filedb: $1 CORRUPT")
	body = reDevErr.ReplaceAllString(body, `"stdClient":{"error":"ERR"}`)
	return reDevPreview.ReplaceAllString(body, `"cookiePreview":"PREVIEW"`)
}

func devMaskValue(v any) any {
	switch x := v.(type) {
	case map[string]any:
		for k := range x {
			x[k] = devMaskValue(x[k])
		}
	case []any:
		for i := range x {
			x[i] = devMaskValue(x[i])
		}
	case string:
		if t, err := time.Parse(time.RFC3339Nano, x); err == nil {
			if m := devMaskTime(t); m != "" {
				return m
			}
		}
	}
	return v
}

// devMaskTime: время прогона — NOW, сутки назад (resetchecktime) — DAYAGO;
// время данных (до 2026 года) не маскируется.
func devMaskTime(t time.Time) string {
	switch age := time.Since(t); {
	case t.Year() < 2026:
		return ""
	case age < 12*time.Hour:
		return "NOW"
	case age < 36*time.Hour:
		return "DAYAGO"
	}
	return "OLD"
}

func devDecodeGz(b []byte) (any, bool) {
	zr, err := gzip.NewReader(bytes.NewReader(b))
	if err != nil {
		return nil, false
	}
	raw, err := io.ReadAll(zr)
	if err != nil {
		return nil, false
	}
	dec := json.NewDecoder(bytes.NewReader(raw))
	dec.UseNumber()
	var v any
	if dec.Decode(&v) != nil {
		return nil, false
	}
	return v, true
}

func devDump(dataDir string) devState {
	st := devState{Files: []string{}, Buckets: map[string]any{}, Master: map[string][2]string{}}
	check(filepath.WalkDir(dataDir, func(p string, d fs.DirEntry, err error) error {
		check(err)
		r, err := filepath.Rel(dataDir, p)
		check(err)
		r = filepath.ToSlash(r)
		top := strings.SplitN(r, "/", 2)[0]
		if r == "." || !(top == "fdb" || top == "backup" || strings.HasPrefix(top, "masterDb")) {
			if d.IsDir() && r != "." {
				return filepath.SkipDir
			}
			return nil
		}
		if d.IsDir() {
			if ents, err := os.ReadDir(p); err == nil && len(ents) == 0 {
				st.Files = append(st.Files, devUntokens(r)+"/")
			}
			return nil
		}
		st.Files = append(st.Files, devUntokens(r))
		if strings.HasPrefix(r, "fdb/") && !strings.HasSuffix(r, ".corrupt") {
			b, err := os.ReadFile(p)
			check(err)
			if v, ok := devDecodeGz(b); ok {
				st.Buckets[r] = devMaskValue(v)
			} else {
				st.Buckets[r] = "UNREADABLE"
			}
		}
		return nil
	}))
	sort.Strings(st.Files)
	b, err := os.ReadFile(filepath.Join(dataDir, "masterDb.bz"))
	check(err)
	zr, err := gzip.NewReader(bytes.NewReader(b))
	check(err)
	var master map[string]filedb.TorrentInfo
	check(json.NewDecoder(zr).Decode(&master))
	for k, v := range master {
		ut, ft := v.UpdateTime.UTC().Format(time.RFC3339Nano), fmt.Sprint(v.FileTime)
		if m := devMaskTime(v.UpdateTime); m != "" {
			ut, ft = m, m
		}
		st.Master[k] = [2]string{ut, ft}
	}
	return st
}

func devScenarioRun(seed, dir string) {
	var keys map[string]string
	b, err := os.ReadFile(filepath.Join(seed, "..", "keys.json"))
	check(err)
	check(json.Unmarshal(b, &keys))
	dataDir := filepath.Join(dir, "Data")
	devCopy(seed, dataDir)

	fake := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.WriteHeader(http.StatusForbidden)
		io.WriteString(w, devFakeBody)
	}))
	defer fake.Close()
	yaml := strings.ReplaceAll(devConfig, "FAKE", fake.URL)
	check(os.WriteFile(filepath.Join(dir, "init.yaml"), []byte(yaml), 0o644))
	cfg, err := app.LoadConfig(filepath.Join(dir, "init.yaml"))
	check(err)
	// Как cmd/main.go: дорожки нужны и UpdateFullDetails внутри SaveBucket.
	td := tracks.New(dataDir)
	check(td.Load())
	filedb.SetFFProbeLookup(func(magnet string, types []string) []filedb.FFStreamLite {
		streams, ok := td.GetByMagnet(magnet, types, true)
		if !ok || len(streams) == 0 {
			return nil
		}
		out := make([]filedb.FFStreamLite, 0, len(streams))
		for _, s := range streams {
			lite := filedb.FFStreamLite{CodecType: s.CodecType}
			if s.Tags != nil {
				lite.TagsTitle = s.Tags.Title
			}
			out = append(out, lite)
		}
		return out
	})
	h := newServer(cfg, dataDir).Handler()

	run := devRun{Initial: devDump(dataDir)}
	for _, st := range devSteps(keys) {
		remote := st.Remote
		if remote == "" {
			remote = "127.0.0.1:1234"
		}
		code, _, body := do(h, request{Method: "GET", URL: devTokens(st.URL), Remote: remote})
		state := devDump(dataDir)
		run.Steps = append(run.Steps, devResult{devStep: st, Status: code, Body: devMaskBody(body, dataDir, fake.URL), State: &state})
	}
	writeJSON(run)
}

func devCanon(v any) string {
	b, err := json.Marshal(v)
	check(err)
	return string(b)
}

func devDiff(a, b devState) *devDelta {
	d := &devDelta{}
	if devCanon(a.Files) != devCanon(b.Files) {
		d.Files = b.Files
	}
	if devCanon(a.Master) != devCanon(b.Master) {
		d.Master = b.Master
	}
	d.Buckets = map[string]any{}
	for p, v := range b.Buckets {
		if old, ok := a.Buckets[p]; !ok || devCanon(old) != devCanon(v) {
			d.Buckets[p] = v
		}
	}
	for p := range a.Buckets {
		if _, ok := b.Buckets[p]; !ok {
			d.Buckets[p] = "REMOVED"
		}
	}
	return d
}

func devGen(outDir string) {
	outDir, err := filepath.Abs(outDir)
	check(err)
	seed := filepath.Join(outDir, "dev", "seed")
	keys := devSeed(seed)

	// Перенос записи под замком ключа: если оба ключа в одной группе замков, Go
	// зависает (сценарий бы не кончился).
	db := filedb.New(app.Config{}, seed)
	bn, bo := bitruapi.CleanTitleForSearch("Фильм (2020) WEB-DL 1080p"), bitruapi.CleanTitleForSearch("Film (2020) WEB-DL")
	for _, p := range [][2]string{
		{keys["knaben"], db.KeyDb("Old Film", "Old Film")},
		{keys["bitru"], db.KeyDb(bn, bo)},
		{keys["empty"], db.KeyDb("Другое", "Other")},
		{keys["empty"], ":"},
		{keys["names"], db.KeyDb("Заголовок", "Заголовок")},
		{keys["names"], db.KeyDb("Имена", "Имена")},
		{keys["names"], db.KeyDb("Пять", "Names")},
		{keys["mv"], db.KeyDb("Новое", "New")},
		{keys["mixedcase"], db.KeyDb("Matrix", "MATRIX")},
	} {
		if devShard(p[0]) == devShard(p[1]) {
			check(fmt.Errorf("%q и %q в одной группе замков: Go зависнет", p[0], p[1]))
		}
	}
	kb, err := json.Marshal(keys)
	check(err)
	check(os.WriteFile(filepath.Join(outDir, "dev", "keys.json"), kb, 0o644))

	exe, err := os.Executable()
	check(err)
	work, err := os.MkdirTemp("", "dev-golden-")
	check(err)
	defer os.RemoveAll(work)
	runs := make([]devRun, devRuns)
	var wg sync.WaitGroup
	for i := range runs {
		dir := filepath.Join(work, fmt.Sprint(i))
		check(os.MkdirAll(dir, 0o755))
		wg.Add(1)
		go func(i int, dir string) {
			defer wg.Done()
			cmd := exec.Command(exe, "devscenario", seed, dir)
			cmd.Stderr = os.Stderr
			done := make(chan struct{})
			var out []byte
			var err error
			go func() { out, err = cmd.Output(); close(done) }()
			select {
			case <-done:
			case <-time.After(2 * time.Minute):
				_ = cmd.Process.Kill()
				check(fmt.Errorf("прогон %d не кончился: Go завис?", i))
			}
			check(err)
			check(json.Unmarshal(out, &runs[i]))
		}(i, dir)
	}
	wg.Wait()

	g := devGolden{Config: devConfig, FakeBody: devFakeBody, Initial: runs[0].Initial}
	for _, t := range devCleanTitleInputs {
		g.CleanTitles = append(g.CleanTitles, [2]string{t, bitruapi.CleanTitleForSearch(t)})
	}
	prev, prevState := devCanon(runs[0].Initial), runs[0].Initial
	for _, r := range runs[1:] {
		if devCanon(r.Initial) != prev {
			check(fmt.Errorf("начальное состояние у прогонов разное"))
		}
	}
	for i, st := range runs[0].Steps {
		res := st
		for _, r := range runs[1:] {
			o := r.Steps[i]
			if devCanon(o.State) != devCanon(st.State) {
				check(fmt.Errorf("шаг %q: состояние Data у прогонов разное", st.Name))
			}
			if o.Status != st.Status {
				check(fmt.Errorf("шаг %q: код у прогонов разный", st.Name))
			}
			if o.Body != st.Body {
				var a, b any
				if json.Unmarshal([]byte(o.Body), &a) == nil && json.Unmarshal([]byte(st.Body), &b) == nil &&
					devCanon(sortArrays(a)) == devCanon(sortArrays(b)) {
					res.Unordered = true
				} else {
					res.Unstable = true
				}
			}
		}
		res.State = nil
		if c := devCanon(st.State); c != prev {
			res.Delta = devDiff(prevState, *st.State)
			prev, prevState = c, *st.State
		}
		g.Steps = append(g.Steps, res)
	}
	f, err := os.Create(filepath.Join(outDir, "dev.json"))
	check(err)
	defer f.Close()
	enc := json.NewEncoder(f)
	enc.SetEscapeHTML(false)
	enc.SetIndent("", " ")
	check(enc.Encode(g))
	n, u := 0, 0
	for _, s := range g.Steps {
		if s.Unordered {
			n++
		}
		if s.Unstable {
			u++
		}
	}
	fmt.Printf("%d запросов /dev (%d без учёта порядка, %d неустойчивых), %d прогонов\n", len(g.Steps), n, u, devRuns)
}
