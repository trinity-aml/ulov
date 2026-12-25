package main

// Эталон загрузки ffprobe (tracks/ffprobe_download.go): настоящий
// tracks.EnsureFFprobe по сценариям. У каждого свой корень ROOT: PATH и каталог
// данных указывают внутрь него; REL — он же относительным путём (столько ../,
// что из любого рабочего каталога он ведёт туда же).
//
// http.DefaultClient ходит в поддельный сервер, как в chromepin.go. В журнал
// запросов идёт то, что сервер получил: метод, исходный адрес и все заголовки,
// кроме Host, — вместе с теми, что добавляет сам net/http.
//
// Генератор работает на linux/amd64. Сценарий другой платформы кладёт её
// запись таблицы ffprobeArtifacts на место linux/amd64 (нет такой записи —
// убирает эту), и EnsureFFprobe идёт по ней. В тексте ошибки и в журнале
// остаётся linux/amd64.

import (
	"archive/tar"
	"bytes"
	"compress/gzip"
	"crypto/md5"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"io"
	"log"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"runtime"
	"sort"
	"strings"
	"syscall"
	_ "unsafe"

	"github.com/ulikunitz/xz"

	"jacred/tracks"
)

// probeArtifact повторяет tracks.ffprobeArtifact.
type probeArtifact struct {
	URL, Format, BinName               string
	PGPSigURL, SidecarURL, SidecarKind string
	PinnedSHA256, Note                 string
}

//go:linkname probeArtifacts jacred/tracks.ffprobeArtifacts
var probeArtifacts map[string]probeArtifact

const (
	probeHere = "linux/amd64"
	probeSite = "johnvansickle.com/ffmpeg/releases/"
)

type probeRoute struct {
	Status   int    `json:"status"`
	Body     string `json:"body,omitempty"`
	File     string `json:"file,omitempty"`
	Location string `json:"location,omitempty"`
	// Gzip — тело с Content-Encoding: gzip.
	Gzip bool `json:"gzip,omitempty"`
	// Cut — Content-Length на 100 байт больше тела, и соединение рвётся.
	Cut bool `json:"cut,omitempty"`
}

type probeCase struct {
	Name     string                `json:"name"`
	Platform string                `json:"platform"`
	Path     string                `json:"path"`
	Data     string                `json:"data"`
	Routes   map[string]probeRoute `json:"routes,omitempty"`
	Setup    []setupEnt            `json:"setup,omitempty"`
	Ffprobe  string                `json:"ffprobe"`
	Error    string                `json:"error"`
	Log      []string              `json:"log"`
	Requests []string              `json:"requests"`
	Before   []treeEnt             `json:"before"`
	After    []treeEnt             `json:"after"`
}

// tent — запись tar: пустой typ — обычный файл.
type tent struct {
	name, body, link string
	typ              byte
	mode             int64
	format           tar.Format
	// patch меняет готовый заголовок так, как archive/tar не пишет; сумма
	// заголовка потом считается заново.
	patch func(h []byte)
}

// oldType — тип `\0`, как до POSIX; slash — `/` в конце имени файла.
func oldType(h []byte) { h[156] = 0 }
func slash(h []byte)   { h[bytes.IndexByte(h, 0)] = '/' }

func buildTar(ents []tent) []byte {
	var out bytes.Buffer
	for _, e := range ents {
		var one bytes.Buffer
		w := tar.NewWriter(&one)
		h := &tar.Header{Name: e.name, Typeflag: e.typ, Mode: e.mode, Linkname: e.link, Format: e.format}
		switch h.Typeflag {
		case 0:
			h.Typeflag = tar.TypeReg
			h.Size = int64(len(e.body))
		case tar.TypeXGlobalHeader:
			h.PAXRecords = map[string]string{"comment": e.body}
		}
		if h.Mode == 0 && h.Typeflag != tar.TypeXGlobalHeader {
			h.Mode = 0o644
		}
		must(w.WriteHeader(h))
		if h.Typeflag == tar.TypeReg {
			_, err := io.WriteString(w, e.body)
			must(err)
		}
		must(w.Flush())
		b := one.Bytes()
		if e.patch != nil {
			e.patch(b[:512])
			sum := 8 * int(' ')
			for i, c := range b[:512] {
				if i < 148 || i >= 156 {
					sum += int(c)
				}
			}
			copy(b[148:156], fmt.Sprintf("%06o\x00 ", sum))
		}
		out.Write(b)
	}
	out.Write(make([]byte, 1024))
	return out.Bytes()
}

func xzip(b []byte, check byte) []byte {
	var out bytes.Buffer
	w, err := xz.WriterConfig{CheckSum: check, NoCheckSum: check == xz.None}.NewWriter(&out)
	must(err)
	_, err = w.Write(b)
	must(err)
	must(w.Close())
	return out.Bytes()
}

func probeArchives() map[string][]byte {
	const top = "ffmpeg-7.0.2-amd64-static/"
	noise := func(n int, seed uint32) string {
		b := make([]byte, n)
		for i := range b {
			seed = seed*1664525 + 1013904223
			b[i] = byte(seed >> 24)
		}
		return string(b)
	}
	ffmpeg := tent{name: top + "ffmpeg", body: noise(20_000, 7), mode: 0o755}
	ffprobe := tent{name: top + "ffprobe", body: noise(30_000, 9) + "ffprobe", mode: 0o755}
	// Настоящий архив: каталоги, документы, ffmpeg, ffprobe. До файла —
	// всё, что им не является: каталог, ссылка, жёсткая ссылка и файл с
	// похожим именем; после — ещё один ffprobe, он уже не нужен.
	full := buildTar([]tent{
		{name: top, typ: tar.TypeDir, mode: 0o755},
		{name: top + "GPLv3.txt", body: strings.Repeat("GNU GENERAL PUBLIC LICENSE\n", 900)},
		{name: top + "ffprobe.txt", body: "документация"},
		{name: top + "manpages/ffprobe/", typ: tar.TypeDir, mode: 0o755},
		{name: top + "links/ffprobe", typ: tar.TypeSymlink, link: "../ffmpeg", mode: 0o777},
		{name: top + "hard/ffprobe", typ: tar.TypeLink, link: top + "GPLv3.txt"},
		ffmpeg,
		ffprobe,
		{name: "later/ffprobe", body: "second"},
	})
	small := buildTar([]tent{{name: "./ffprobe", body: "#!/bin/sh\necho ffprobe\n", mode: 0o600}})
	long := strings.Repeat("d", 150)
	// Обрыв потока xz: у первого — посреди ffmpeg, у второго — посреди ffprobe
	// (данные случайные, так что длины сжатого и исходного почти равны).
	packed := xzip(full, xz.CRC64)
	half := buildTar([]tent{ffmpeg, ffprobe})

	return map[string][]byte{
		"full.tar.xz":        packed,
		"small.tar.xz":       xzip(small, xz.CRC64),
		"crc32.tar.xz":       xzip(small, xz.CRC32),
		"sha256.tar.xz":      xzip(small, xz.SHA256),
		"nocheck.tar.xz":     xzip(small, xz.None),
		"multistream.tar.xz": append(append(xzip(half[:25_000], xz.CRC64), 0, 0, 0, 0), xzip(half[25_000:], xz.CRC64)...),
		// Длинные имена обоих видов и общий заголовок PAX — не файлы.
		"names.tar.xz": xzip(buildTar([]tent{
			{name: "ffprobe", typ: tar.TypeXGlobalHeader, body: "global", format: tar.FormatPAX},
			{name: long + "/ffprobe.gnu", body: "gnu", format: tar.FormatGNU},
			{name: long + "/" + long + "/ffprobe", body: "long name", format: tar.FormatPAX},
			{name: "ffprobe", body: "short name"},
		}), xz.CRC64),
		// Старые записи: `/` в конце — каталог, без него — файл.
		"oldtype.tar.xz": xzip(buildTar([]tent{
			{name: "old/ffprobe", patch: func(h []byte) { oldType(h); slash(h) }},
			{name: "old/ffprobe", body: "old type", patch: oldType},
			{name: "ffprobe", body: "short name"},
		}), xz.CRC64),
		// У записи с типом `0` косая черта в конце ничего не значит.
		"slash.tar.xz": xzip(buildTar([]tent{
			{name: "x/ffprobe", body: "with a slash", patch: slash},
			{name: "ffprobe", body: "short name"},
		}), xz.CRC64),
		"nobinary.tar.xz": xzip(buildTar([]tent{
			ffmpeg,
			{name: top + "ffprobe/", typ: tar.TypeDir, mode: 0o755},
			{name: top + "Ffprobe", body: "case"},
			{name: top + "ffprobe.exe", body: "exe"},
		}), xz.CRC64),
		"empty.tar.xz":      xzip(nil, xz.CRC64),
		"not-xz":            []byte("<!DOCTYPE html><html><body>not an archive</body></html>\n"),
		"tiny":              []byte("\xfd7zXZ\x00"),
		"not-tar.xz":        xzip([]byte(strings.Repeat("not a tar at all\n", 200)), xz.CRC64),
		"short.xz":          xzip([]byte("shorter than a tar block"), xz.CRC64),
		"cut-before.tar.xz": packed[:10_000],
		"cut-inside.tar.xz": packed[:40_000],
		"cut-tar.tar.xz":    xzip(half[:40_000], xz.CRC64),
		// 64 МиБ нулей: распаковка длится заметное время (тест отмены).
		"big.tar.xz": xzip(buildTar([]tent{{name: top + "ffprobe", body: strings.Repeat("\x00", 64<<20)}}), xz.CRC64),
	}
}

func probeCases(archives map[string][]byte) []probeCase {
	exe := func(p string) setupEnt {
		return setupEnt{Path: p, Type: "file", Mode: "0755", Body: "#!/bin/sh\necho " + p + "\n"}
	}
	file := func(p, mode string) setupEnt { return setupEnt{Path: p, Type: "file", Mode: mode, Body: p} }
	link := func(p, to string) setupEnt { return setupEnt{Path: p, Type: "symlink", Link: to} }
	dir := func(p string) setupEnt { return setupEnt{Path: p, Type: "dir", Mode: "0755"} }

	amd64 := probeSite + "ffmpeg-release-amd64-static.tar.xz"
	sum := func(name string) string {
		b, ok := archives[name]
		if !ok {
			panic(name)
		}
		s := md5.Sum(b)
		return hex.EncodeToString(s[:])
	}
	named := func(name string) string { return sum(name) + "  ffmpeg-release-amd64-static.tar.xz\n" }
	// Архив name с верной суммой; extra — ответы поверх.
	with := func(name string, extra map[string]probeRoute) map[string]probeRoute {
		m := map[string]probeRoute{
			amd64 + ".md5": {Status: 200, Body: named(name)},
			amd64:          {Status: 200, File: name},
		}
		for k, v := range extra {
			m[k] = v
		}
		return m
	}
	sumIs := func(body string) map[string]probeRoute {
		return with("small.tar.xz", map[string]probeRoute{amd64 + ".md5": {Status: 200, Body: body}})
	}
	small := sum("small.tar.xz")

	cases := []probeCase{
		{Name: "path_first", Path: "ROOT/empty:ROOT//bin/", Setup: []setupEnt{
			exe("bin/ffprobe"), exe("data/bin/ffprobe")}},
		{Name: "path_not_executable", Path: "ROOT/a:ROOT/b", Setup: []setupEnt{
			file("a/ffprobe", "0644"), exe("b/ffprobe")}},
		{Name: "path_dir_and_symlink", Path: "ROOT/a:ROOT/b", Setup: []setupEnt{
			file("a/ffprobe/inner", "0755"), link("b/ffprobe", "../real/ffprobe"), exe("real/ffprobe")}},
		// Относительный каталог PATH, где ffprobe есть: LookPath отвечает ErrDot
		// и дальше не ищет. Пустой каталог («.») — без ffprobe.
		{Name: "path_dot", Path: ":REL/a:ROOT/b", Setup: []setupEnt{
			exe("a/ffprobe"), exe("b/ffprobe"), file("data/bin/ffprobe", "0600")}},
		{Name: "path_dot_missing", Path: "REL/a:ROOT/b", Setup: []setupEnt{
			exe("a/other"), exe("b/ffprobe"), exe("data/bin/ffprobe")}},
		{Name: "path_dangling", Path: "ROOT/a", Setup: []setupEnt{
			link("a/ffprobe", "missing"), exe("data/bin/ffprobe")}},
		// Готовый файл — без проверки прав; каталог данных чистится, как у
		// filepath.Join.
		{Name: "bin_ready", Data: "ROOT/x/..//data/", Setup: []setupEnt{file("data/bin/ffprobe", "0600")}},
		{Name: "bin_symlink", Setup: []setupEnt{
			link("data/bin/ffprobe", "../../real/ffprobe"), file("real/ffprobe", "0755")}},
		{Name: "bin_relative", Data: "REL/data", Setup: []setupEnt{exe("data/bin/ffprobe")}},

		{Name: "download", Routes: with("full.tar.xz", nil), Setup: []setupEnt{
			file("data/bin/other", "0644"), dir("path")}, Path: "ROOT/path"},
		{Name: "download_relative", Data: "REL/data", Routes: with("small.tar.xz", nil)},
		{Name: "download_arm64", Platform: "linux/arm64", Routes: map[string]probeRoute{
			probeSite + "ffmpeg-release-arm64-static.tar.xz.md5": {Status: 200, Body: small},
			probeSite + "ffmpeg-release-arm64-static.tar.xz":     {Status: 200, File: "small.tar.xz"}}},
		{Name: "download_arm", Platform: "linux/arm", Routes: map[string]probeRoute{
			probeSite + "ffmpeg-release-armhf-static.tar.xz.md5": {Status: 200, Body: small},
			probeSite + "ffmpeg-release-armhf-static.tar.xz":     {Status: 200, File: "small.tar.xz"}}},
		{Name: "download_386", Platform: "linux/386", Routes: map[string]probeRoute{
			probeSite + "ffmpeg-release-i686-static.tar.xz.md5": {Status: 200, Body: small},
			probeSite + "ffmpeg-release-i686-static.tar.xz":     {Status: 200, File: "small.tar.xz"}}},
		{Name: "unsupported", Platform: "linux/riscv64"},
		// До таблицы платформ — поиск.
		{Name: "unsupported_ready", Platform: "linux/riscv64", Setup: []setupEnt{exe("data/bin/ffprobe")}},

		// Ссылка в никуда: Go пишет сквозь неё, а если каталога цели нет —
		// ошибка, и ссылка удаляется.
		{Name: "bin_dangling", Routes: with("small.tar.xz", nil), Setup: []setupEnt{
			link("data/bin/ffprobe", "missing")}},
		{Name: "bin_dangling_far", Routes: with("small.tar.xz", nil), Setup: []setupEnt{
			link("data/bin/ffprobe", "gone/ffprobe")}},
		// Каталог на месте файла: ошибка, и os.Remove убирает его, если он пуст.
		{Name: "bin_empty_dir", Routes: with("small.tar.xz", nil), Setup: []setupEnt{dir("data/bin/ffprobe")}},
		{Name: "bin_full_dir", Routes: with("small.tar.xz", nil), Setup: []setupEnt{
			file("data/bin/ffprobe/inner", "0644")}},
		{Name: "bin_empty_dir_404", Setup: []setupEnt{dir("data/bin/ffprobe")}},
		{Name: "bin_is_a_file", Data: "ROOT/x/..//data/", Routes: with("small.tar.xz", nil), Setup: []setupEnt{file("data/bin", "0644")}},
		{Name: "data_is_a_file", Routes: with("small.tar.xz", nil), Setup: []setupEnt{file("data", "0644")}},

		{Name: "md5_bare", Routes: sumIs(small)},
		{Name: "md5_upper", Routes: sumIs(strings.ToUpper(small) + "  FILE\n")},
		// Поля — по пробелам Unicode, строка — первая, CR в конце — пробел.
		{Name: "md5_spaces", Routes: sumIs(" \t\u00a0" + small + "\u2003*file.tar.xz\r\nsecond line")},
		{Name: "md5_crlf", Routes: sumIs(small + "\r\n")},
		{Name: "md5_empty", Routes: sumIs("")},
		{Name: "md5_blank_first_line", Routes: sumIs(" \r\n" + named("small.tar.xz"))},
		{Name: "md5_not_hex", Routes: sumIs("<!DOCTYPE HTML PUBLIC>\n" + small)},
		{Name: "md5_letter_g", Routes: sumIs("0123456789abcdefg  x\n")},
		{Name: "md5_strange", Routes: sumIs("ABЖ\"\\\x01\x7f\ufeff\U0001f600\xff\xd0 x")},
		// Читается 4096 байт: в первом сумма не поместилась, во втором — вся, в
		// третьем — без последнего знака.
		{Name: "md5_too_far", Routes: sumIs(strings.Repeat(" ", 4096) + small)},
		{Name: "md5_at_the_limit", Routes: sumIs(strings.Repeat(" ", 4096-32) + small + " x")},
		{Name: "md5_over_the_limit", Routes: sumIs(strings.Repeat(" ", 4096-31) + small + " x")},
		{Name: "md5_404", Routes: with("small.tar.xz", map[string]probeRoute{amd64 + ".md5": {Status: 404, Body: small}})},
		{Name: "md5_203_redirected", Routes: with("small.tar.xz", map[string]probeRoute{
			amd64 + ".md5":               {Status: 302, Location: "https://" + probeSite + "sums/amd64.md5"},
			probeSite + "sums/amd64.md5": {Status: 203, Body: small}})},
		{Name: "gzip_encoding", Routes: with("small.tar.xz", map[string]probeRoute{
			amd64 + ".md5": {Status: 200, Body: small, Gzip: true},
			amd64:          {Status: 200, File: "small.tar.xz", Gzip: true}})},

		{Name: "archive_404", Routes: with("small.tar.xz", map[string]probeRoute{amd64: {Status: 404, Body: "Not Found"}})},
		{Name: "archive_500", Routes: with("small.tar.xz", map[string]probeRoute{amd64: {Status: 500, File: "small.tar.xz"}})},
		{Name: "archive_300", Routes: with("small.tar.xz", map[string]probeRoute{amd64: {Status: 300, File: "small.tar.xz"}})},
		{Name: "archive_203", Routes: with("small.tar.xz", map[string]probeRoute{amd64: {Status: 203, File: "small.tar.xz"}})},
		{Name: "archive_redirect", Routes: with("small.tar.xz", map[string]probeRoute{
			amd64: {Status: 301, Location: "https://www.johnvansickle.com/ffmpeg/releases/moved.tar.xz?v=7.0.2"},
			"www.johnvansickle.com/ffmpeg/releases/moved.tar.xz": {Status: 200, File: "small.tar.xz"}})},
		{Name: "archive_mismatch", Routes: with("small.tar.xz", map[string]probeRoute{amd64: {Status: 200, File: "crc32.tar.xz"}})},
		{Name: "archive_mismatch_short_sum", Routes: sumIs("ABC")},
		{Name: "archive_cut", Routes: with("small.tar.xz", map[string]probeRoute{amd64: {Status: 200, File: "small.tar.xz", Cut: true}})},
	}
	for _, name := range []string{"crc32.tar.xz", "sha256.tar.xz", "nocheck.tar.xz", "multistream.tar.xz", "names.tar.xz",
		"oldtype.tar.xz", "slash.tar.xz", "nobinary.tar.xz", "empty.tar.xz", "not-xz", "tiny", "not-tar.xz", "short.xz",
		"cut-before.tar.xz", "cut-inside.tar.xz", "cut-tar.tar.xz"} {
		cases = append(cases, probeCase{Name: "archive " + name, Routes: with(name, nil)})
	}
	return cases
}

func ffprobe(out string) error {
	if runtime.GOOS+"/"+runtime.GOARCH != probeHere {
		return fmt.Errorf("эталон снимается на %s, а здесь %s/%s", probeHere, runtime.GOOS, runtime.GOARCH)
	}
	syscall.Umask(0o022)
	files := filepath.Join(out, "ffprobe")
	must(os.RemoveAll(files))
	must(os.MkdirAll(files, 0o755))
	archives := probeArchives()
	for name, b := range archives {
		must(os.WriteFile(filepath.Join(files, name), b, 0o644))
	}

	var routes map[string]probeRoute
	requests := []string{}
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		key := strings.TrimPrefix(r.URL.Path, "/")
		line := r.Method + " https://" + key
		if r.URL.RawQuery != "" {
			line += "?" + r.URL.RawQuery
		}
		var names []string
		for k := range r.Header {
			names = append(names, k)
		}
		sort.Strings(names)
		for _, k := range names {
			line += " | " + strings.ToLower(k) + ": " + strings.Join(r.Header[k], ", ")
		}
		requests = append(requests, line)
		rt, ok := routes[key]
		if !ok {
			http.NotFound(w, r)
			return
		}
		if rt.Location != "" {
			w.Header().Set("Location", rt.Location)
		}
		body := []byte(rt.Body)
		if rt.File != "" {
			body = archives[rt.File]
		}
		if rt.Gzip {
			var b bytes.Buffer
			gz := gzip.NewWriter(&b)
			_, err := gz.Write(body)
			must(err)
			must(gz.Close())
			body = b.Bytes()
			w.Header().Set("Content-Encoding", "gzip")
		}
		// Тип — явно: иначе net/http угадывает его, а здесь он не важен.
		w.Header().Set("Content-Type", "application/octet-stream")
		if rt.Cut {
			w.Header().Set("Content-Length", fmt.Sprint(len(body)+100))
		}
		w.WriteHeader(rt.Status)
		_, _ = w.Write(body)
	}))
	defer srv.Close()
	http.DefaultClient.Transport = &rewriter{host: strings.TrimPrefix(srv.URL, "http://"), log: new([]string)}

	base, err := os.MkdirTemp("", "ffprobe-golden-")
	must(err)
	defer os.RemoveAll(base)
	var logged bytes.Buffer
	log.SetOutput(&logged)
	defer log.SetOutput(os.Stderr)
	hereArtifact := probeArtifacts[probeHere]

	var cases []probeCase
	for i, c := range probeCases(archives) {
		root := filepath.Join(base, fmt.Sprint(i))
		must(os.MkdirAll(root, 0o755))
		rel := strings.Repeat("../", 40) + strings.TrimPrefix(root, "/")
		expand := func(s string) string {
			return strings.ReplaceAll(strings.ReplaceAll(s, "REL", rel), "ROOT", root)
		}
		mask := func(s string) string {
			return strings.ReplaceAll(strings.ReplaceAll(s, rel, "REL"), root, "ROOT")
		}
		if c.Data == "" {
			c.Data = "ROOT/data"
		}
		if c.Platform == "" {
			c.Platform = probeHere
		}
		if art, ok := probeArtifacts[c.Platform]; ok {
			probeArtifacts[probeHere] = art
		} else {
			delete(probeArtifacts, probeHere)
		}
		must(os.Setenv("PATH", expand(c.Path)))
		routes = c.Routes
		requests = []string{}
		logged.Reset()
		applySetup(root, c.Setup)
		c.Before = tree(root)
		p, err := tracks.EnsureFFprobe(expand(c.Data))
		if err != nil {
			c.Error = mask(err.Error())
		}
		c.Ffprobe = mask(p)
		c.Requests = requests
		c.Log = []string{}
		for _, l := range strings.Split(strings.TrimSuffix(logged.String(), "\n"), "\n") {
			if l != "" {
				c.Log = append(c.Log, mask(l))
			}
		}
		c.After = tree(root)
		probeArtifacts[probeHere] = hereArtifact
		cases = append(cases, c)
	}

	data, err := json.MarshalIndent(cases, "", "  ")
	must(err)
	return os.WriteFile(filepath.Join(out, "ffprobe.json"), append(data, '\n'), 0o644)
}
