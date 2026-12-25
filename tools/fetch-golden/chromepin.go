package main

// Эталон закрепления Chrome for Testing (core/chrome_pin.go).
//
// unzip — неэкспортируемая core.unzip (go:linkname) на архивах, собранных
// здесь же archive/zip и вручную (ZIP64, испорченные заголовки). После
// каждого — дерево временного каталога (пути, тип, права, содержимое) и текст
// ошибки.
//
// ensure — core.EnsureChromeVersion по сценариям с общим кэшем
// (XDG_CACHE_HOME). http.DefaultClient ходит в поддельный сервер: адрес
// https://<хост>/<путь> становится http://127.0.0.1:<порт>/<хост>/<путь>.
// Сохраняются запросы (исходные адреса), итог и дерево кэша до и после.
//
// umask — 022: Rust-тест ставит тот же.

import (
	"archive/zip"
	"bytes"
	"compress/flate"
	"crypto/sha256"
	"encoding/binary"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"hash/crc32"
	"io/fs"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"runtime"
	"sort"
	"strings"
	"syscall"
	"unicode/utf8"
	_ "unsafe"

	"jacred/core"
)

//go:linkname coreUnzip jacred/core.unzip
func coreUnzip(src, destDir string) error

const (
	sIFREG = 0o100000
	sIFDIR = 0o040000
	sIFLNK = 0o120000
	sIFIFO = 0o010000

	creatorFAT   = 0
	creatorUnix  = 3
	creatorOther = 10
	creatorNTFS  = 11
	creatorVFAT  = 14
	creatorMac   = 19
)

func must(err error) {
	if err != nil {
		panic(err)
	}
}

// zent — запись архива. raw — CreateRaw с полями ниже (без дескриптора
// данных, если в flags нет 0x8), иначе CreateHeader.
type zent struct {
	name    string
	body    string
	creator uint16
	attrs   uint32
	store   bool

	raw    bool
	method uint16
	flags  uint16
	data   []byte  // сжатые байты; nil — body как есть
	crc    *uint32 // nil — настоящий
	usize  *uint64 // nil — длина body
}

func unix(mode uint32) uint32 { return mode << 16 }

func u32(v uint32) *uint32 { return &v }
func u64(v uint64) *uint64 { return &v }

func buildZip(ents []zent, comment string) []byte {
	var buf bytes.Buffer
	w := zip.NewWriter(&buf)
	for _, e := range ents {
		fh := &zip.FileHeader{
			Name:           e.name,
			Method:         zip.Deflate,
			CreatorVersion: e.creator << 8,
			ExternalAttrs:  e.attrs,
		}
		if e.store {
			fh.Method = zip.Store
		}
		if e.raw {
			data := e.data
			if data == nil {
				data = []byte(e.body)
			}
			fh.Method = e.method
			fh.Flags = e.flags
			fh.CompressedSize64 = uint64(len(data))
			fh.UncompressedSize64 = uint64(len(e.body))
			if e.usize != nil {
				fh.UncompressedSize64 = *e.usize
			}
			fh.CRC32 = crc32.ChecksumIEEE([]byte(e.body))
			if e.crc != nil {
				fh.CRC32 = *e.crc
			}
			fw, err := w.CreateRaw(fh)
			must(err)
			_, err = fw.Write(data)
			must(err)
			continue
		}
		fw, err := w.CreateHeader(fh)
		must(err)
		_, err = fw.Write([]byte(e.body))
		must(err)
	}
	if comment != "" {
		must(w.SetComment(comment))
	}
	must(w.Close())
	return buf.Bytes()
}

func deflate(s string) []byte {
	var b bytes.Buffer
	fw, err := flate.NewWriter(&b, flate.BestCompression)
	must(err)
	_, err = fw.Write([]byte(s))
	must(err)
	must(fw.Close())
	return b.Bytes()
}

// patch пишет val со смещения off от n-го (с нуля) вхождения sig.
func patch(b []byte, sig string, n, off int, val []byte) []byte {
	out := append([]byte(nil), b...)
	at := -1
	for i := 0; i <= n; i++ {
		j := bytes.Index(out[at+1:], []byte(sig))
		if j < 0 {
			panic(fmt.Sprintf("нет %q номер %d", sig, n))
		}
		at += 1 + j
	}
	copy(out[at+off:], val)
	return out
}

// dirSize — размер центрального каталога из конца каталога (архив без комментария).
func dirSize(z []byte) uint32 { return binary.LittleEndian.Uint32(z[len(z)-22+12:]) }

func le32(v uint32) []byte { return binary.LittleEndian.AppendUint32(nil, v) }
func le16(v uint16) []byte { return binary.LittleEndian.AppendUint16(nil, v) }

// z64 — как испортить архив ZIP64.
type z64 struct {
	extra      int    // сколько полей ZIP64 у центрального заголовка (из трёх)
	disks      uint32 // дисков в локаторе (годен 1)
	badEnd     bool   // испорченная сигнатура конца каталога ZIP64
	hugeOffset bool   // смещение каталога больше MaxInt64
}

// zip64Archive — одна запись stored, размеры и смещение в ZIP64.
func zip64Archive(o z64) []byte {
	body := []byte("zip64 body\n")
	name := []byte("z64/file")
	crc := crc32.ChecksumIEEE(body)
	var b bytes.Buffer
	le := func(v any) { must(binary.Write(&b, binary.LittleEndian, v)) }
	le(uint32(0x04034b50))
	le(uint16(45))
	le(uint16(0))
	le(uint16(0))
	le(uint16(0))
	le(uint16(0))
	le(crc)
	le(uint32(0xffffffff))
	le(uint32(0xffffffff))
	le(uint16(len(name)))
	le(uint16(20))
	b.Write(name)
	le(uint16(1))
	le(uint16(16))
	le(uint64(len(body)))
	le(uint64(len(body)))
	b.Write(body)
	dirOff := b.Len()
	le(uint32(0x02014b50))
	le(uint16(creatorUnix<<8 | 45))
	le(uint16(45))
	le(uint16(0))
	le(uint16(0))
	le(uint16(0))
	le(uint16(0))
	le(crc)
	le(uint32(0xffffffff))
	le(uint32(0xffffffff))
	le(uint16(len(name)))
	if o.extra > 0 {
		le(uint16(4 + 8*o.extra))
	} else {
		le(uint16(0))
	}
	le(uint16(0))
	le(uint16(0))
	le(uint16(0))
	le(uint32(sIFREG|0o640) << 16)
	le(uint32(0xffffffff))
	b.Write(name)
	if o.extra > 0 {
		le(uint16(1))
		le(uint16(8 * o.extra))
		for _, v := range []uint64{uint64(len(body)), uint64(len(body)), 0}[:o.extra] {
			le(v)
		}
	}
	dirSize := b.Len() - dirOff
	end64 := b.Len()
	if o.badEnd {
		le(uint32(0x06064b51))
	} else {
		le(uint32(0x06064b50))
	}
	le(uint64(44))
	le(uint16(45))
	le(uint16(45))
	le(uint32(0))
	le(uint32(0))
	le(uint64(1))
	le(uint64(1))
	le(uint64(dirSize))
	if o.hugeOffset {
		le(uint64(1)<<63 + uint64(dirOff))
	} else {
		le(uint64(dirOff))
	}
	le(uint32(0x07064b50))
	le(uint32(0))
	le(uint64(end64))
	le(uint32(o.disks))
	le(uint32(0x06054b50))
	le(uint16(0))
	le(uint16(0))
	le(uint16(0xffff))
	le(uint16(0xffff))
	le(uint32(0xffffffff))
	le(uint32(0xffffffff))
	le(uint16(0))
	return b.Bytes()
}

// hugeUsizeArchive — размер 0xFFFFFFFF без ZIP64 (как у 42.zip): Go его
// принимает, и чтение кончается «unexpected EOF».
func hugeUsizeArchive() []byte {
	z := buildZip([]zent{{name: "huge", body: "small body", creator: creatorUnix,
		attrs: unix(sIFREG | 0o644), raw: true, method: zip.Store}}, "")
	return patch(z, "PK\x01\x02", 0, 24, le32(0xffffffff))
}

func bigText() string {
	var b strings.Builder
	for i := 0; b.Len() < 100<<10; i++ {
		fmt.Fprintf(&b, "line %d of the big file, %x\n", i, i*i*31)
	}
	return b.String()
}

// unzipArchives — архивы для core.unzip по порядку.
func unzipArchives() [][2]any {
	ok := zent{name: "ok", body: "ok\n", creator: creatorUnix, attrs: unix(sIFREG | 0o644)}
	modes := []zent{
		{name: "dir/", creator: creatorUnix, attrs: unix(sIFDIR | 0o700)},
		{name: "dir/a", body: "first a", creator: creatorUnix, attrs: unix(sIFREG | 0o600)},
		{name: "dir/b", body: "b", creator: creatorUnix, attrs: unix(sIFREG | 0o755)},
		{name: "dir/suid", body: "suid", creator: creatorUnix, attrs: unix(sIFREG | 0o4755)},
		{name: "dir/sticky", body: "sticky", creator: creatorUnix, attrs: unix(sIFREG | 0o1644)},
		{name: "dir/zero", body: "zero", creator: creatorUnix, attrs: unix(sIFREG)},
		{name: "dir/typezero", body: "typezero", creator: creatorUnix, attrs: 0},
		{name: "dir/link", body: "target", creator: creatorUnix, attrs: unix(sIFLNK | 0o777)},
		{name: "dir/link0", body: "target0", creator: creatorUnix, attrs: unix(sIFLNK)},
		{name: "dir/fifo", body: "fifo", creator: creatorUnix, attrs: unix(sIFIFO | 0o640)},
		{name: "dir/a", body: "second a", creator: creatorUnix, attrs: unix(sIFREG | 0o777)},
		{name: "fat/ro", body: "fat ro", creator: creatorFAT, attrs: 0x01},
		{name: "fat/rw", body: "fat rw", creator: creatorFAT, attrs: 0x20},
		{name: "fat/sub", creator: creatorFAT, attrs: 0x10},
		{name: "ntfs/x", body: "ntfs", creator: creatorNTFS, attrs: 0},
		{name: "vfat/x", body: "vfat", creator: creatorVFAT, attrs: 0x01},
		{name: "mac/x", body: "mac", creator: creatorMac, attrs: unix(sIFREG | 0o700)},
		{name: "other/x", body: "other", creator: creatorOther, attrs: unix(sIFREG | 0o755)},
		{name: "other/d/", creator: creatorOther},
		{name: "unixdir", creator: creatorUnix, attrs: unix(sIFDIR | 0o700)},
		{name: "deep/er/file", body: "deep", creator: creatorUnix, attrs: unix(sIFREG | 0o644)},
		{name: "store/s", body: "stored body", creator: creatorUnix, attrs: unix(sIFREG | 0o644), store: true},
		{name: "big/deflated", body: bigText(), creator: creatorUnix, attrs: unix(sIFREG | 0o644)},
	}
	named := func(names ...string) []zent {
		var out []zent
		for _, n := range names {
			e := zent{name: n, body: "name " + n, creator: creatorUnix, attrs: unix(sIFREG | 0o644)}
			if strings.HasSuffix(n, "/") {
				e.body = ""
			}
			out = append(out, e)
		}
		return out
	}
	body50 := strings.Repeat("0123456789", 5)
	full := buildZip(modes, "")
	pair := buildZip([]zent{ok, {name: "badsig/x", body: "x", creator: creatorUnix, attrs: unix(sIFREG | 0o644)}}, "")
	fakeBad := "comment PK\x05\x06" + strings.Repeat("\x00", 16) + "\xff\xff tail"
	fakeEmpty := "comment PK\x05\x06" + strings.Repeat("\x00", 18)
	trunc := deflate(bigText()[:1000])
	return [][2]any{
		{"modes", full},
		{"names", buildZip(named("/abs/x", "./dot/./y", "a//b", "c/../d", "e\\f", "g/h/..", "./", "../dest/back"), "")},
		{"escape_parent", buildZip(append([]zent{ok}, named("../evil")...), "")},
		{"escape_sibling", buildZip(append([]zent{ok}, named("../destx/no")...), "")},
		{"escape_deep", buildZip(named("a/../../evil2"), "")},
		{"empty_name", buildZip(append([]zent{ok}, named("")...), "")},
		{"not_dir", buildZip(named("f", "f/g"), "")},
		{"bad_crc", buildZip([]zent{ok, {name: "crc", body: "crc body", creator: creatorUnix,
			attrs: unix(sIFREG | 0o644), raw: true, method: zip.Store, crc: u32(12345)}}, "")},
		{"bad_crc_zero", buildZip([]zent{{name: "crc0", body: "crc zero body", creator: creatorUnix,
			attrs: unix(sIFREG | 0o644), raw: true, method: zip.Store, crc: u32(0)}}, "")},
		// CRC неверен и в каталоге, и в дескрипторе: они совпадают, а данные — нет.
		{"bad_crc_both", patch(patch(buildZip([]zent{{name: "both", body: "both body", creator: creatorUnix,
			attrs: unix(sIFREG | 0o644), store: true}}, ""), "PK\x01\x02", 0, 16, le32(4242)), "PK\x07\x08", 0, 4, le32(4242))},
		{"bad_descriptor", patch(buildZip([]zent{{name: "desc", body: "descriptor body", creator: creatorUnix,
			attrs: unix(sIFREG | 0o644), store: true}}, ""), "PK\x07\x08", 0, 4, le32(777))},
		// Дескриптор без сигнатуры: на её месте — CRC, а за ним (где был CRC) — мусор.
		{"descriptor_no_sig", patch(patch(buildZip([]zent{{name: "nosig", body: "no signature", creator: creatorUnix,
			attrs: unix(sIFREG | 0o644), store: true}}, ""), "PK\x07\x08", 0, 4, le32(0xdeadbeef)), "PK\x07\x08", 0, 0,
			le32(crc32.ChecksumIEEE([]byte("no signature"))))},
		{"short", buildZip([]zent{{name: "short", body: body50, creator: creatorUnix, attrs: unix(sIFREG | 0o644),
			raw: true, method: zip.Store, usize: u64(100)}}, "")},
		{"long", buildZip([]zent{{name: "long", body: body50, creator: creatorUnix, attrs: unix(sIFREG | 0o644),
			raw: true, method: zip.Store, usize: u64(10)}}, "")},
		{"method99", buildZip([]zent{ok, {name: "m99/x", body: "m99", creator: creatorUnix, attrs: unix(sIFREG | 0o644),
			raw: true, method: 99}}, "")},
		{"corrupt_deflate", buildZip([]zent{{name: "corrupt", body: "0123456789", creator: creatorUnix,
			attrs: unix(sIFREG | 0o644), raw: true, method: zip.Deflate, data: []byte{0x07, 0x00, 0x00}}}, "")},
		{"truncated_deflate", buildZip([]zent{{name: "trunc", body: bigText()[:1000], creator: creatorUnix,
			attrs: unix(sIFREG | 0o644), raw: true, method: zip.Deflate, data: trunc[:len(trunc)/2]}}, "")},
		{"local_sig", patch(pair, "PK\x03\x04", 1, 0, []byte("XX"))},
		{"offset_past_end", patch(pair, "PK\x01\x02", 1, 42, le32(0x7fffff00))},
		{"count_mismatch", patch(pair, "PK\x05\x06", 0, 10, le16(3))},
		{"comment_long", buildZip([]zent{ok}, strings.Repeat("c", 2000))},
		{"comment_fake_eocd", buildZip([]zent{ok}, fakeBad)},
		{"comment_fake_eocd_empty", buildZip([]zent{ok}, fakeEmpty)},
		{"prefixed", append(bytes.Repeat([]byte("J"), 100), buildZip([]zent{ok}, "")...)},
		{"zip64", zip64Archive(z64{extra: 3, disks: 1})},
		{"zip64_no_extra", zip64Archive(z64{disks: 1})},
		{"zip64_short_extra", zip64Archive(z64{extra: 1, disks: 1})},
		{"zip64_two_disks", zip64Archive(z64{extra: 3, disks: 2})},
		{"zip64_bad_end", zip64Archive(z64{extra: 3, disks: 1, badEnd: true})},
		{"zip64_huge_offset", zip64Archive(z64{extra: 3, disks: 1, hugeOffset: true})},
		{"dir_size_huge", patch(pair, "PK\x05\x06", 0, 12, le32(0x7fffffff))},
		// Размер каталога меньше настоящего: baseOffset выходит больше нуля,
		// но по смещению из конца каталога лежит годный заголовок — он и берётся.
		{"dir_size_short", patch(pair, "PK\x05\x06", 0, 12, le32(dirSize(pair)-10))},
		{"usize_ff", hugeUsizeArchive()},
		{"not_zip", []byte("<!DOCTYPE html><html><body>not a zip</body></html>\n")},
		{"empty", []byte{}},
		{"tiny", []byte("PK\x05\x06tiny")},
		{"missing", nil},
	}
}

type treeEnt struct {
	Path string `json:"path"`
	Type string `json:"type"`
	Mode string `json:"mode"`
	Body string `json:"body,omitempty"`
	Link string `json:"link,omitempty"`
}

// tree — всё под root, по пути. Файл без права чтения читается после
// временного chmod.
func tree(root string) []treeEnt {
	var out []treeEnt
	if _, err := os.Lstat(root); err != nil {
		return out
	}
	must(filepath.WalkDir(root, func(p string, d fs.DirEntry, err error) error {
		must(err)
		if p == root {
			return nil
		}
		rel, _ := filepath.Rel(root, p)
		var st syscall.Stat_t
		must(syscall.Lstat(p, &st))
		e := treeEnt{Path: rel, Mode: fmt.Sprintf("%04o", st.Mode&0o7777)}
		switch {
		case d.Type()&fs.ModeSymlink != 0:
			e.Type = "symlink"
			e.Link, err = os.Readlink(p)
			must(err)
		case d.IsDir():
			e.Type = "dir"
		default:
			e.Type = "file"
			if st.Mode&0o400 == 0 {
				must(os.Chmod(p, fs.FileMode(st.Mode&0o777|0o400)))
			}
			b, err := os.ReadFile(p)
			must(err)
			if st.Mode&0o400 == 0 {
				must(syscall.Chmod(p, st.Mode&0o7777))
			}
			e.Body = bodyText(b)
		}
		out = append(out, e)
		return nil
	}))
	sort.Slice(out, func(i, j int) bool { return out[i].Path < out[j].Path })
	return out
}

func bodyText(b []byte) string {
	if len(b) <= 256 && utf8.Valid(b) {
		return string(b)
	}
	sum := sha256.Sum256(b)
	return fmt.Sprintf("sha256:%s:%d", hex.EncodeToString(sum[:]), len(b))
}

type unzipCase struct {
	Name  string    `json:"name"`
	Zip   string    `json:"zip"`
	Error string    `json:"error"`
	Tree  []treeEnt `json:"tree"`
}

type route struct {
	Status   int    `json:"status"`
	Body     string `json:"body,omitempty"`
	Zip      string `json:"zip,omitempty"`
	Location string `json:"location,omitempty"`
}

type setupEnt struct {
	Path string `json:"path"`
	Type string `json:"type"`
	Mode string `json:"mode,omitempty"`
	Body string `json:"body,omitempty"`
	Link string `json:"link,omitempty"`
}

type ensureCase struct {
	Name     string           `json:"name"`
	Version  string           `json:"version"`
	Routes   map[string]route `json:"routes"`
	Setup    []setupEnt       `json:"setup,omitempty"`
	Browser  string           `json:"browser"`
	Driver   string           `json:"driver"`
	Error    string           `json:"error"`
	Requests []string         `json:"requests"`
	Before   []treeEnt        `json:"before"`
	After    []treeEnt        `json:"after"`
}

// rewriter отправляет https://<хост>/<путь> на поддельный сервер.
type rewriter struct {
	host string
	log  *[]string
}

func (t *rewriter) RoundTrip(r *http.Request) (*http.Response, error) {
	*t.log = append(*t.log, r.URL.String())
	c := r.Clone(r.Context())
	u := *r.URL
	u.Scheme = "http"
	u.Path = "/" + r.URL.Host + r.URL.Path
	u.RawPath = ""
	u.Host = t.host
	c.URL = &u
	c.Host = t.host
	return http.DefaultTransport.RoundTrip(c)
}

const (
	latest  = "googlechromelabs.github.io/chrome-for-testing/LATEST_RELEASE_"
	storage = "storage.googleapis.com/chrome-for-testing-public/"
)

func chromeRoute(full string) string { return storage + full + "/linux64/chrome-linux64.zip" }
func driverRoute(full string) string { return storage + full + "/linux64/chromedriver-linux64.zip" }

func ensureCases() []ensureCase {
	zipOK := route{Status: 200, Zip: "chrome-linux64.zip"}
	drvOK := route{Status: 200, Zip: "chromedriver-linux64.zip"}
	both := func(full string, extra map[string]route) map[string]route {
		m := map[string]route{chromeRoute(full): zipOK, driverRoute(full): drvOK}
		for k, v := range extra {
			m[k] = v
		}
		return m
	}
	inst := func(full string) string { return "jacred/chrome-for-testing/" + full + "/" }
	return []ensureCase{
		{Name: "empty", Version: ""},
		{Name: "blank", Version: " \t "},
		{Name: "major_first", Version: "146", Routes: both("146.0.7103.92", map[string]route{
			latest + "146": {Status: 200, Body: "146.0.7103.92\n"}})},
		{Name: "major_cached", Version: "146", Routes: map[string]route{
			latest + "146": {Status: 200, Body: "146.0.7103.92"}}},
		{Name: "full_cached", Version: "146.0.7103.92"},
		{Name: "full_trimmed", Version: " 146.0.7103.92\t"},
		{Name: "two_dots", Version: "146.0.7103", Routes: map[string]route{
			latest + "146": {Status: 200, Body: "146.0.7103.92"}}},
		{Name: "latest_404", Version: "147"},
		{Name: "latest_blank", Version: "148", Routes: map[string]route{
			latest + "148": {Status: 200, Body: " \r\n\t "}}},
		{Name: "latest_long", Version: "149", Routes: both("149.0.1.2", map[string]route{
			latest + "149": {Status: 200, Body: "149.0.1.2" + strings.Repeat(" ", 200) + "tail"}})},
		{Name: "latest_redirect", Version: "158", Routes: both("158.0.0.9", map[string]route{
			latest + "158": {Status: 302, Location: "https://googlechromelabs.github.io/elsewhere/158"},
			"googlechromelabs.github.io/elsewhere/158": {Status: 200, Body: "158.0.0.9"}})},
		{Name: "no_major", Version: ".7"},
		{Name: "chrome_404", Version: "150.1.2.3"},
		{Name: "driver_500", Version: "151.0.0.1", Routes: map[string]route{
			chromeRoute("151.0.0.1"): zipOK, driverRoute("151.0.0.1"): {Status: 500, Body: "oops"}}},
		{Name: "driver_retry", Version: "151.0.0.1", Routes: both("151.0.0.1", nil)},
		{Name: "no_binary", Version: "152.0.0.1", Routes: map[string]route{
			chromeRoute("152.0.0.1"): {Status: 200, Zip: "nobinary.zip"}}},
		{Name: "escape", Version: "153.0.0.1", Routes: map[string]route{
			chromeRoute("153.0.0.1"): {Status: 200, Zip: "escape-chrome.zip"}}},
		{Name: "not_zip", Version: "154.0.0.1", Routes: map[string]route{
			chromeRoute("154.0.0.1"): {Status: 200, Body: "<html>not a zip</html>"}}},
		{Name: "status_203", Version: "155.0.0.1", Routes: map[string]route{
			chromeRoute("155.0.0.1"): {Status: 203, Zip: "chrome-linux64.zip"}}},
		{Name: "binary_is_a_dir", Version: "156.0.0.1", Routes: both("156.0.0.1", nil), Setup: []setupEnt{
			{Path: inst("156.0.0.1") + "chrome-linux64/chrome/inner", Type: "file", Mode: "0644", Body: "inner"},
			{Path: inst("156.0.0.1") + "chrome-linux64/stale", Type: "file", Mode: "0644", Body: "stale"},
			{Path: inst("156.0.0.1") + "chromedriver-linux64/chromedriver", Type: "file", Mode: "0755", Body: "old driver"},
		}},
		{Name: "driver_only", Version: "157.0.0.1", Routes: both("157.0.0.1", nil), Setup: []setupEnt{
			{Path: inst("157.0.0.1") + "chrome-linux64/chrome", Type: "file", Mode: "0600", Body: "old chrome"},
			{Path: inst("157.0.0.1") + "notes.txt", Type: "file", Mode: "0644", Body: "notes"},
		}},
		{Name: "symlinked", Version: "159.0.0.1", Setup: []setupEnt{
			{Path: "real/chrome", Type: "file", Mode: "0755", Body: "real chrome"},
			{Path: "real/chromedriver", Type: "file", Mode: "0755", Body: "real driver"},
			{Path: inst("159.0.0.1") + "chrome-linux64/chrome", Type: "symlink", Link: "../../../../real/chrome"},
			{Path: inst("159.0.0.1") + "chromedriver-linux64/chromedriver", Type: "symlink", Link: "../../../../real/chromedriver"},
		}},
		{Name: "latest_203", Version: "161", Routes: map[string]route{
			latest + "161": {Status: 203, Body: "161.0.0.1"}}},
		// Висячая ссылка на месте браузера — браузера нет.
		{Name: "dangling_symlink", Version: "162.0.0.1", Setup: []setupEnt{
			{Path: inst("162.0.0.1") + "chrome-linux64/chrome", Type: "symlink", Link: "missing-target"},
			{Path: inst("162.0.0.1") + "chromedriver-linux64/chromedriver", Type: "file", Mode: "0755", Body: "driver"},
		}},
		{Name: "mkdir_fails", Version: "160.0.0.1", Setup: []setupEnt{
			{Path: "jacred/chrome-for-testing/160.0.0.1", Type: "file", Mode: "0644", Body: "not a dir"},
		}},
	}
}

func applySetup(root string, s []setupEnt) {
	for _, e := range s {
		p := filepath.Join(root, e.Path)
		must(os.MkdirAll(filepath.Dir(p), 0o755))
		switch e.Type {
		case "file":
			var mode uint32
			_, err := fmt.Sscanf(e.Mode, "%o", &mode)
			must(err)
			must(os.WriteFile(p, []byte(e.Body), fs.FileMode(mode)))
			must(os.Chmod(p, fs.FileMode(mode)))
		case "symlink":
			must(os.Symlink(e.Link, p))
		case "dir":
			var mode uint32
			_, err := fmt.Sscanf(e.Mode, "%o", &mode)
			must(err)
			must(os.MkdirAll(p, fs.FileMode(mode)))
		default:
			panic(e.Type)
		}
	}
}

type golden struct {
	Unzip  []unzipCase  `json:"unzip"`
	Ensure []ensureCase `json:"ensure"`
}

func chromePin(out string) error {
	if runtime.GOOS != "linux" || runtime.GOARCH != "amd64" {
		return fmt.Errorf("эталон снимается на linux/amd64 (каталог linux64), а здесь %s/%s", runtime.GOOS, runtime.GOARCH)
	}
	syscall.Umask(0o022)
	zipDir := filepath.Join(out, "chromepin")
	must(os.RemoveAll(zipDir))
	must(os.MkdirAll(zipDir, 0o755))
	var g golden

	for _, c := range unzipArchives() {
		name := c[0].(string)
		uc := unzipCase{Name: name}
		src := filepath.Join(zipDir, "missing.zip")
		if c[1] != nil {
			uc.Zip = "unzip-" + name + ".zip"
			src = filepath.Join(zipDir, uc.Zip)
			must(os.WriteFile(src, c[1].([]byte), 0o644))
		}
		tmp, err := os.MkdirTemp("", "unzip-golden-")
		must(err)
		if err := coreUnzip(src, filepath.Join(tmp, "dest")); err != nil {
			uc.Error = strings.ReplaceAll(strings.ReplaceAll(err.Error(), tmp, "TMP"), src, "SRC")
		}
		uc.Tree = tree(tmp)
		must(os.RemoveAll(tmp))
		g.Unzip = append(g.Unzip, uc)
	}

	archives := map[string][]byte{
		"chrome-linux64.zip": buildZip([]zent{
			{name: "chrome-linux64/", creator: creatorUnix, attrs: unix(sIFDIR | 0o755)},
			{name: "chrome-linux64/chrome", body: "#!/bin/sh\necho chrome\n", creator: creatorUnix, attrs: unix(sIFREG | 0o644)},
			{name: "chrome-linux64/locales/en-US.pak", body: "locale", creator: creatorUnix, attrs: unix(sIFREG | 0o600)},
			{name: "chrome-linux64/libEGL.so", body: strings.Repeat("egl ", 500), creator: creatorUnix, attrs: unix(sIFREG | 0o755)},
		}, ""),
		"chromedriver-linux64.zip": buildZip([]zent{
			{name: "chromedriver-linux64/", creator: creatorUnix, attrs: unix(sIFDIR | 0o755)},
			{name: "chromedriver-linux64/chromedriver", body: "#!/bin/sh\necho driver\n", creator: creatorUnix, attrs: unix(sIFREG | 0o755)},
			{name: "chromedriver-linux64/LICENSE.chromedriver", body: "license", creator: creatorUnix, attrs: unix(sIFREG | 0o644)},
		}, ""),
		"nobinary.zip": buildZip([]zent{
			{name: "chrome-linux64/readme", body: "no binary here", creator: creatorUnix, attrs: unix(sIFREG | 0o644)},
		}, ""),
		"escape-chrome.zip": buildZip([]zent{
			{name: "chrome-linux64/first", body: "first", creator: creatorUnix, attrs: unix(sIFREG | 0o644)},
			{name: "../evil", body: "evil", creator: creatorUnix, attrs: unix(sIFREG | 0o644)},
		}, ""),
	}
	for name, b := range archives {
		must(os.WriteFile(filepath.Join(zipDir, name), b, 0o644))
	}

	var routes map[string]route
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		rt, ok := routes[strings.TrimPrefix(r.URL.Path, "/")]
		if !ok {
			http.NotFound(w, r)
			return
		}
		if rt.Location != "" {
			w.Header().Set("Location", rt.Location)
		}
		body := []byte(rt.Body)
		if rt.Zip != "" {
			var err error
			body, err = os.ReadFile(filepath.Join(zipDir, rt.Zip))
			must(err)
		}
		w.WriteHeader(rt.Status)
		_, _ = w.Write(body)
	}))
	defer srv.Close()
	var requests []string
	http.DefaultClient.Transport = &rewriter{host: strings.TrimPrefix(srv.URL, "http://"), log: &requests}

	home, err := os.MkdirTemp("", "chromepin-golden-")
	must(err)
	defer os.RemoveAll(home)
	cache := filepath.Join(home, "cache")
	must(os.MkdirAll(cache, 0o755))
	must(os.Setenv("XDG_CACHE_HOME", cache))
	mask := func(s string) string { return strings.ReplaceAll(s, cache, "CACHE") }
	for _, c := range ensureCases() {
		routes = c.Routes
		requests = []string{}
		applySetup(cache, c.Setup)
		c.Before = tree(cache)
		b, d, err := core.EnsureChromeVersion(c.Version)
		if err != nil {
			c.Error = mask(err.Error())
		}
		c.Browser, c.Driver = mask(b), mask(d)
		c.Requests = requests
		c.After = tree(cache)
		g.Ensure = append(g.Ensure, c)
	}

	data, err := json.MarshalIndent(g, "", "  ")
	must(err)
	return os.WriteFile(filepath.Join(out, "chromepin.json"), append(data, '\n'), 0o644)
}
