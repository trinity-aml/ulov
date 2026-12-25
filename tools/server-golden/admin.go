package main

import (
	"archive/tar"
	"bytes"
	"compress/gzip"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"time"
	"unicode/utf8"

	"jacred/background"
)

// Вариант admin: /admin/config, /admin/scheduler, /admin/backup,
// /admin/backup/restore и /admin/cf-domains. Запросы меняют конфиг и файлы,
// поэтому идут последними и без повторов (NoProbe), а файлы после запроса
// записываются в эталон (Files).

const adminConfig = `apikey: "adminkey"
devkey: "dk-live"
scheduler: true
trackscategory: "a&b <c>"
globalproxy:
  - pattern: \.onion
    useAuth: true
    username: puser
    password: ppass
    list:
      - socks5://127.0.0.1:9050
Rutor:
  cookie: "rutor_sid=live"
Kinozal:
  login:
    u: kuser
    p: kpass
Toloka:
  login:
    u: tuser
    p: tpass
`

// Расписание в рабочем каталоге: комментарии, выровненные задания, флаги curl,
// отключённые задания и строки, которые не задания.
const adminCrontab = "# jacred — замеренные паузы\n" +
	"# m h dom mon dow command\n" +
	"\n" +
	"*/15 *  * * *     curl -s \"http://127.0.0.1:9117/cron/rutor/parse\"\n" +
	"0    3  * * 1-5   curl -fsS 'http://127.0.0.1:9117/cron/kinozal/parsealltask'\n" +
	"# 30 4 * * * curl \"http://127.0.0.1:9117/cron/rutracker/parse\"\n" +
	"#5 5 1 1 * curl -s \"http://127.0.0.1:9117/cron/toloka/parse\"\n" +
	"0 0 1 1 * wget http://example.invalid/not-a-curl-job\n" +
	"@daily curl \"http://127.0.0.1:9117/cron/bitru/parse\"\n" +
	"\t \n" +
	"5 4 1 * 0\tcurl\t\"http://127.0.0.1:9117/cron/korsars/parse?page=1&x=<y>\"   \r\n" +
	"# хвост без перевода строки"

func adminVariantFiles(work, dataDir, outDir string) {
	check(os.WriteFile(filepath.Join(work, "crontab"), []byte(adminCrontab), 0o644))
	check(os.WriteFile(filepath.Join(outDir, "admin.crontab"), []byte(adminCrontab), 0o644))

	temp := filepath.Join(dataDir, "temp")
	cookie := filepath.Join(dataDir, "cookie")
	check(os.MkdirAll(temp, 0o755))
	check(os.MkdirAll(cookie, 0o755))
	write := func(dir, name, body string) {
		check(os.WriteFile(filepath.Join(dir, name), []byte(body), 0o644))
	}
	// Реестр Cloudflare: запись 2001 года при загрузке отбрасывается (старше
	// 30 дней), записи из будущего остаются — так эталон не зависит от дня прогона.
	write(temp, "cf_auto.json", `{"old.example":978307200,"a.example":4102444800,"b.example":4133980800,"c.example":4165516800}`)
	write(temp, "tracker_runs.json", `[{"tracker":"rutor","op":"parse","status":"ok"}]`)
	write(temp, "subsplease_shows.json", `{"cursor":3}`)
	write(temp, "rutor_taskParse.json", `{"1":[{"page":1}]}`)
	write(temp, "kinozal_parseAllCycle.json", `{"cycle":2}`)
	write(temp, "_taskParse.json", `{}`)
	write(temp, "rutor_taskParse.json.bak", `nope`)
	write(temp, "lastsync.txt", `0`)
	write(temp, "a&b_taskParse.json", `{"amp":true}`)
	// Каталоги с именем нужного файла пропускаются; файл внутри — чтобы
	// каталог дожил до эталона (пустой не копируется).
	check(os.MkdirAll(filepath.Join(temp, "dir_taskParse.json"), 0o755))
	write(filepath.Join(temp, "dir_taskParse.json"), "inner", `x`)
	write(cookie, "rutracker.org.json", `{"cookie":"bb_session=synthetic"}`)
	write(cookie, "notes.txt", `not a session`)
	write(cookie, "кука.json", `{"cookie":"pax=1"}`)
	write(cookie, strings.Repeat("u", 95)+".json", `{"cookie":"ustar-prefix"}`)
	write(cookie, strings.Repeat("p", 110)+".json", `{"cookie":"pax-long"}`)
	check(os.MkdirAll(filepath.Join(cookie, "sub.json"), 0o755))
	write(filepath.Join(cookie, "sub.json"), "inner.json", `{}`)
}

type tarMember struct {
	name   string
	body   string
	typ    byte
	link   string
	format tar.Format
}

// tgz — архив с постоянным временем, как его собрал бы кто угодно.
func tgz(members ...tarMember) []byte {
	var raw bytes.Buffer
	tw := tar.NewWriter(&raw)
	for _, m := range members {
		typ := m.typ
		if typ == 0 {
			typ = tar.TypeReg
		}
		h := &tar.Header{Name: m.name, Mode: 0o644, Typeflag: typ, Linkname: m.link, ModTime: time.Date(2026, 1, 2, 3, 4, 5, 0, time.UTC), Format: m.format}
		if typ == tar.TypeReg {
			h.Size = int64(len(m.body))
		}
		check(tw.WriteHeader(h))
		if typ == tar.TypeReg {
			_, err := tw.Write([]byte(m.body))
			check(err)
		}
	}
	check(tw.Close())
	return gzipBytes(raw.Bytes())
}

func gzipBytes(b []byte) []byte {
	var out bytes.Buffer
	gz := gzip.NewWriter(&out)
	_, err := gz.Write(b)
	check(err)
	check(gz.Close())
	return out.Bytes()
}

func file(name, body string) tarMember { return tarMember{name: name, body: body} }

// Тело multipart/form-data: части по порядку, каждая — заголовки и тело.
func multipartBody(nl, boundary string, parts ...[2]string) string {
	var b strings.Builder
	b.WriteString("preamble" + nl)
	for _, p := range parts {
		b.WriteString("--" + boundary + nl + p[0] + nl + nl + p[1] + nl)
	}
	b.WriteString("--" + boundary + "--" + nl)
	return b.String()
}

const restoredYAML = `listenport: 9400
scheduler: true
globalproxy:
  - pattern: \.onion
    useAuth: true
    list:
      - socks5://127.0.0.1:9050
Rutor:
  host: https://rutor.restored
Toloka:
  login:
    u: tnew
`

const restoredCrontab = "# восстановлено\n*/30 * * * * curl -s \"http://127.0.0.1:9117/cron/rutor/parse\"\n"

func adminRequests(out *[]request) {
	key := map[string]string{"X-Api-Key": "adminkey", "X-Dev-Key": "dk-live"}
	with := func(extra map[string]string) map[string]string {
		h := map[string]string{"X-Api-Key": "adminkey", "X-Dev-Key": "dk-live"}
		for k, v := range extra {
			h[k] = v
		}
		return h
	}
	r := func(method, path string, h map[string]string, body string, files ...string) {
		req := request{Variant: "admin", Method: method, URL: base + escapeNonASCII(path), Headers: h, Remote: local, NoProbe: true, ReqBody: body, Files: files}
		// Байты не UTF-8 (архив внутри multipart) JSON эталона испортил бы.
		if !utf8.ValidString(body) {
			req.ReqBody, req.ReqBodyHex = "", []byte(body)
		}
		*out = append(*out, req)
	}
	bin := func(method, path string, h map[string]string, body []byte, files ...string) {
		*out = append(*out, request{Variant: "admin", Method: method, URL: base + escapeNonASCII(path), Headers: h, Remote: local, NoProbe: true, ReqBodyHex: body, Files: files})
	}

	// /admin/config
	r("GET", "/admin/config", key, "")
	r("PUT", "/admin/config", key, "{}")
	r("GET", "/admin/config", nil, "")
	r("POST", "/admin/config", key, `{"listenport":`)
	r("POST", "/admin/config", key, `{"listenport":"9300"}`)
	r("POST", "/admin/config", key, "[1]")
	r("POST", "/admin/config", key, "null", "init.yaml")
	r("POST", "/admin/config", key, `{"LISTENPORT":9300,"rutor":{"HOST":"https://rutor.admin"},"apikey":null,"schedulerfile":"cron.d/jobs","Toloka":{"login":{"u":"tuser2"}},"evercache":{"enable":true}}`, "init.yaml")
	r("GET", "/admin/config", key, "")

	// /admin/scheduler: файла нет, затем он появляется в новом каталоге.
	r("GET", "/admin/scheduler", key, "")
	r("POST", "/admin/scheduler", key, `{"entries":[{"kind":"text","text":"# новый файл"},{"kind":"job","spec":"0 */2 * * *","url":"http://127.0.0.1:9117/cron/rutor/parse","flags":"-s "}]}`, "cron.d/jobs")
	r("GET", "/admin/scheduler", key, "")
	r("POST", "/admin/config", key, `{"schedulerfile":" crontab "}`, "init.yaml")
	r("GET", "/admin/scheduler", key, "")
	r("DELETE", "/admin/scheduler", key, "")
	r("POST", "/admin/scheduler", key, `{"entries":`)
	r("POST", "/admin/scheduler", key, `{"entries":[]}`)
	r("POST", "/admin/scheduler", key, `{"entries":null}`)
	r("POST", "/admin/scheduler", key, `{"Entries":[{"kind":"job","spec":"61 * * * *","url":"http://x/a"},{"kind":"job","spec":"* * *","url":"http://x/b"},`+
		`{"kind":"job","spec":"*/0 * * * *","url":"http://x/c"},{"kind":"job","spec":"5-1 * * * *","url":"http://x/d"},{"kind":"job","spec":"a * * * *","url":"http://x/e"},`+
		`{"kind":"job","spec":"* * 0 * *","url":"http://x/f"},{"kind":"job","spec":"* * * 13 *","url":"http://x/g"},{"kind":"job","spec":"* * * * 7","url":"http://x/h"},`+
		`{"kind":"job","spec":"1,,2 * * * *","url":"http://x/i"},{"kind":"job","spec":"* * * * *","url":""},{"kind":"job","spec":"* * * * *","url":"http://x/\"q\""},`+
		`{"kind":"job","spec":"* * * * *","url":"ftp://x/j"},{"kind":"job","spec":"* * * * *","url":"http://x/k","flags":"--bad"},{"kind":"text","text":"line\nbreak"},{"kind":"other"},`+
		`{"kind":"job","spec":"* * * * *","url":"http://x/l","flags":"-s -H\"x\""},{"kind":"text","text":"cr\ronly"}]}`)
	r("POST", "/admin/scheduler", key, `{"entries":[{"kind":"text","text":"# заголовок"},{"kind":"text","text":""},`+
		`{"line":7,"kind":"job","spec":"*/10  *  * * *","url":"http://127.0.0.1:9117/cron/rutor/parse","flags":"-s ","disabled":false},`+
		`{"kind":"job","spec":"0 4 * * 0,6","url":"http://127.0.0.1:9117/cron/kinozal/parse?page=2&a=<b>","flags":"-fsS ","disabled":true},`+
		`{"kind":"job","spec":"15 3 1-7 * 1","url":"http://127.0.0.1:9117/cron/toloka/parse","flags":""},`+
		`{"KIND":"text","TEXT":"# конец"},{"kind":"text","text":"0 0 * * * wget http://x"}]}`, "crontab")
	r("GET", "/admin/scheduler", key, "")
	// Записанное снова: следующий тест восстановления заменит его, а
	// .before-restore сохранит.
	r("POST", "/admin/scheduler", key, `{"entries":[{"kind":"job","spec":"*/15 * * * *","url":"http://127.0.0.1:9117/cron/rutor/parse","flags":"-s "}]}`, "crontab")

	// /admin/backup/restore: отказы.
	restore := "/admin/backup/restore"
	gz := with(map[string]string{"Content-Type": "application/gzip"})
	r("GET", restore, key, "")
	r("POST", restore, gz, "")
	r("POST", restore, gz, "plain text, not gzip")
	bin("POST", restore, gz, []byte{0x1f, 0x8b, 0x08, 0, 0})
	bin("POST", restore, gz, gzipBytes([]byte("hello, not a tar")))
	bin("POST", restore, gz, []byte{0x1f, 0x8b, 0x07, 0, 0, 0, 0, 0, 0, 0xff, 3, 0})
	bin("POST", restore, gz, gzipBytes(make([]byte, 1024)))
	bin("POST", restore, gz, gzipBytes(nil))
	bin("POST", restore, gz, tgz(
		tarMember{name: "temp/", typ: tar.TypeDir},
		tarMember{name: "crontab", typ: tar.TypeSymlink, link: "/etc/passwd"},
		file("../init.yaml", "x"), file("/etc/passwd", "x"), file("temp/stats.json", "{}"),
		file("cookie/sub/a.json", "{}"), file("cookie/..", "x"), file("cookie/a.txt", "x"), file("other/a.json", "x"),
	))
	bin("POST", restore, gz, tgz(file("MANIFEST.json", `{"kind":"other-thing"}`)))
	bin("POST", restore, gz, tgz(file("MANIFEST.json", `{"kind":`)))
	bin("POST", restore, gz, tgz(file("MANIFEST.json", `{"kind":"jacred-settings","credentials":"yes"}`)))
	bin("POST", restore, gz, tgz(file("MANIFEST.json", `{"kind":"jacred-settings","created":"2026-12-01 10:00:00"}`)))
	bin("POST", restore, gz, tgz(file("crontab", "61 * * * * curl \"http://x/a\"\n# ok\n")))
	bin("POST", restore, gz, tgz(file("crontab", "# только комментарии\nwget http://x\n")))
	bin("POST", restore, gz, tgz(file("crontab", "*/5 * * * * curl \"ftp://x/a\"\n0 * * * * curl -s \"http://x/b c\"\n")))
	bin("POST", restore, gz, tgz(file("MANIFEST.json", `{"kind":"jacred-settings","created":"2026-12-01T1:00:00Z"}`)))
	bin("POST", restore, gz, tgz(file("MANIFEST.json", `{"kind":"jacred-settings","created":"2026-12-01T10:00:00,5Z"}`)))
	// Оборванный tar внутри целого gzip: файл короче заявленного.
	full := tgzRaw(file("temp/rutor_taskParse.json", strings.Repeat("x", 2000)))
	bin("POST", restore, gz, gzipBytes(full[:1200]))

	// Восстановление без учётных данных: они берутся из живого конфига.
	bin("POST", restore, gz, tgz(
		file("MANIFEST.json", `{"KIND":"jacred-settings","version":"0.9 <beta>","gitSha":"abc","created":"2026-12-01T10:00:00.123456789+03:00","credentials":false,"files":null,"extra":{"x":1}}`),
		file("init.yaml", "listenport: 1\n"),
		file("./init.yaml", restoredYAML),
		file("temp/../crontab", "*/5 * * * * curl \"http://x/overridden\"\n"),
		file("crontab", restoredCrontab),
		tarMember{name: "cookie/", typ: tar.TypeDir},
		file("temp/rutor_taskParse.json", `{"restored":true}`),
		file("temp/new_parseAllCycle.json", `{"cycle":9}`),
		file("temp/stats.json", `[]`),
		file("cookie/new.json", `{"cookie":"new=1"}`),
		file("cookie/кука2.json", `{"cookie":"pax=2"}`),
		tarMember{name: "temp/" + strings.Repeat("g", 100) + "_taskParse.json", body: `{"gnu":true}`, format: tar.FormatGNU},
	), "init.yaml", "init.yaml.before-restore", "crontab", "crontab.before-restore",
		"Data/temp/rutor_taskParse.json", "Data/temp/rutor_taskParse.json.before-restore", "Data/temp/new_parseAllCycle.json",
		"Data/cookie/new.json", "Data/cookie/кука2.json",
		"Data/temp/"+strings.Repeat("g", 100)+"_taskParse.json")
	r("GET", "/admin/config", key, "")

	// С учётными данными: значения архива главнее, прокси другой длины не сливаются.
	bin("POST", restore, gz, tgz(
		file("MANIFEST.json", `{"kind":"jacred-settings","credentials":true}`),
		file("init.yaml", "apikey: adminkey\nglobalproxy:\n  - pattern: a\n    username: au\n    password: ap\n  - pattern: b\nRutor:\n  cookie: rutor_sid=restored\n"),
	), "init.yaml", "init.yaml.before-restore")
	r("GET", "/admin/config", key, "")

	// TypeRegA (флаг \0): обычный файл, а с «/» в конце — каталог.
	bin("POST", restore, gz, gzipBytes(regA(tgzRaw(
		file("MANIFEST.json", `{"kind":"jacred-settings","created":null}`),
		file("temp/rega_taskParse.json", `{"regA":true}`),
		file("temp/regadir_taskParse.json/", ""),
	))), "Data/temp/rega_taskParse.json")

	// multipart/form-data.
	small := string(tgz(file("cookie/form.json", `{"cookie":"form=1"}`)))
	mp := func(ct, body string, files ...string) {
		r("POST", restore, with(map[string]string{"Content-Type": ct}), body, files...)
	}
	mp("multipart/form-data; boundary=XyZ", multipartBody("\r\n", "XyZ",
		[2]string{`Content-Disposition: form-data; name="note"`, "hello\r\n--XyZz"},
		[2]string{"Content-Disposition: form-data; name=\"archive\"; filename=\"C:\\\\backup.tar.gz\"\r\nContent-Type: application/gzip", small},
	), "Data/cookie/form.json")
	mp(`multipart/form-data; boundary="lf b"`, multipartBody("\n", "lf b",
		[2]string{"Content-Disposition: form-data;\n  name=\"f\"; filename=x.tgz", small},
	))
	mp("multipart/form-data; boundary=b", multipartBody("\r\n", "b",
		[2]string{`Content-Disposition: form-data; name="archive"`, small},
		[2]string{`Content-Disposition: attachment; name="x"; filename="y"`, small},
	))
	mp("multipart/form-data", "--b--\r\n")
	mp("multipart/form-data; boundary=", "--\r\n")
	mp("multipart/form-data; boundary=b; boundary=c", "")
	mp("multipart/form-data; boundary=b", "")
	mp("multipart/form-data; boundary=b", "--b\r\nContent-Disposition: form-data; name=f; filename=a\r\n\r\nno closing boundary")
	mp("multipart/form-data; boundary=b", "--b\r\nContent-Disposition: form-data; name=f; filename=a\r\n\r\n"+small+"\r\n--b\r\nbogus header\r\n\r\nx\r\n--b--\r\n")
	mp("multipart/form-data; boundary=b", "--b\r\nContent-Disposition: form-data; name=f; filename=a\r\n\r\n"+small+"\r\n--b junk\r\n")
	mp("multipart/form-data; boundary=b", "--b\r\n Content-Disposition: form-data; name=f; filename=a\r\n\r\nx\r\n--b--\r\n")
	mp("multipart/form-data; boundary=b", "--b\r\nContent-Disposition: form-data; name=f; filename=a\r\n")
	mp("multipart/form-data; boundary=b", "--b\r\nContent-Disposition: form-data; name=f; filename=a\r\n\r\n--b--\r\n")
	mp("multipart/form-data; boundary=b", "--b\r\n\r\n"+small+"\r\n--b--")
	mp("multipart/form-data; boundary=b", "--b\r\nContent-Disposition: form-data; name=f; filename=a\r\n\r\n"+small+"\r\n--b--garbage\r\n")
	mp(`multipart/form-data; boundary=""`, "--\r\n")
	mp("multipart/form-data; boundary=b", "--b\r\nContent-Disposition: form-data; name=n\r\n\r\nv\r\n--b\nContent-Disposition: form-data; name=f; filename=a\r\n\r\n"+small+"\r\n--b--\r\n")
	mp("multipart/form-data; boundary=b", "--b\r\n "+strings.Repeat("h", 79)+"\r\n\r\nx\r\n--b--\r\n")
	mp("multipart/form-data; boundary=b", "--b\r\n "+strings.Repeat("h", 80)+"\r\n\r\nx\r\n--b--\r\n")
	mp("multipart/form-data; boundary=b", "--b\r\nContent-Disposition : form-data; name=f; filename=a\r\n\r\n"+small+"\r\n--b--\r\n")
	mp("multipart/form-data; boundary=b", "--b\r\nContent-Disposition: form-data; name=f; filename=a\x01\r\n\r\nx\r\n--b--\r\n")
	mp("multipart/form-data; boundary=b", "--b\r\nX-Note: a\x7fb\r\n\r\nx\r\n--b--\r\n")
	mp("multipart/form-data; boundary=b", "--b\r\nbogus \xff\xfe \\ \"header\"\r\n\r\nx\r\n--b--\r\n")
	mp("multipart/form-data; boundary=b", "--b\r\nX-\xff\xfe: v\r\n\r\nx\r\n--b--\r\n")
	mp("multipart/form-data; boundary=b", "--b\r\nContent-Disposition: form-data; name=f; filename=a\r\n\r\n"+small+"\r\n--b\r\n\r\nx\r\n--b--\r\nepilogue \xff\r\n")
	mp("multipart/form-data; boundary=b", strings.Repeat("p", 4094)+"\r\n--b\r\nContent-Disposition: form-data; name=f; filename=a\r\n\r\n"+small+"\r\n--b--\r\n")
	mp("multipart/form-data; boundary=b", strings.Repeat("p", 4095)+"\r\n--b\r\nContent-Disposition: form-data; name=f; filename=a\r\n\r\n"+small+"\r\n--b--\r\n")
	mp("multipart/form-data; boundary=b", strings.Repeat("p", 4095))
	mp("multipart/form-data; boundary=b", strings.Repeat("p", 4096))
	mp("multipart/form-data; boundary=b", "--b\r\nContent-Disposition: form-data\r\n\r\nno end")
	mp("multipart/form-data; boundary=b", "--b\r\nContent-Disposition: form-data; name=v\r\n\r\nno end")
	manyParts := func(n int) string {
		var b strings.Builder
		b.WriteString("--b\r\nContent-Disposition: form-data; name=f; filename=a\r\n\r\n" + small + "\r\n")
		for i := 1; i < n; i++ {
			b.WriteString("--b\r\nContent-Disposition: form-data; name=v\r\n\r\nx\r\n")
		}
		b.WriteString("--b--\r\n")
		return b.String()
	}
	mp("multipart/form-data; boundary=b", manyParts(1000))
	mp("multipart/form-data; boundary=b", manyParts(1001))
	manyHeaders := func(counts ...int) string {
		var b strings.Builder
		for _, n := range counts {
			b.WriteString("--b\r\nContent-Disposition: form-data; name=f; filename=a\r\n")
			b.WriteString(strings.Repeat("X-A: b\r\n", n-1))
			b.WriteString("\r\n" + small + "\r\n")
		}
		b.WriteString("--b--\r\n")
		return b.String()
	}
	mp("multipart/form-data; boundary=b", manyHeaders(10000))
	mp("multipart/form-data; boundary=b", manyHeaders(10001))
	mp("multipart/form-data; boundary=b", manyHeaders(6000, 4000))
	mp("multipart/form-data; boundary=b", manyHeaders(6000, 4001))
	mp("multipart/mixed; boundary=b", "--b--\r\n")
	mp("Multipart/Form-Data; boundary=b", "--b--\r\n")

	// /admin/backup. Без учётных данных — последним: Go-шный
	// stripConfigCredentials стирает логин и пароль прокси в живом конфиге
	// (срез globalproxy общий с копией), и ответы после него это показали бы.
	r("POST", "/admin/backup", key, "")
	r("GET", "/admin/backup?credentials=1", key, "")
	(*out)[len(*out)-1].Archive = true
	r("GET", "/admin/backup?credentials=TRUE", key, "")
	(*out)[len(*out)-1].Archive = true
	r("GET", "/admin/backup?credentials=nope", key, "")
	(*out)[len(*out)-1].Archive = true

	// /admin/cf-domains: порядок у Go случаен (обход карты).
	cf := "/admin/cf-domains"
	*out = append(*out, request{Variant: "admin", Method: "GET", URL: base + cf, Headers: key, Remote: local, NoProbe: true, ForceUnordered: true})
	r("POST", cf, key, "")
	r("DELETE", cf+"?domain=%20b.example%20", key, "")
	r("DELETE", cf+"?domain=missing.example", key, "")
	*out = append(*out, request{Variant: "admin", Method: "GET", URL: base + cf, Headers: key, Remote: local, NoProbe: true, ForceUnordered: true})
	r("DELETE", cf, key, "")
	r("GET", cf, key, "")
}

// regA — tar с флагом типа \0 (TypeRegA) у всех членов: tar.Writer Go сам
// его не пишет.
func regA(raw []byte) []byte {
	for off := 0; off+512 <= len(raw); {
		h := raw[off : off+512]
		if bytes.Equal(h, make([]byte, 512)) {
			break
		}
		h[156] = 0
		for i := 148; i < 156; i++ {
			h[i] = ' '
		}
		sum := 0
		for _, c := range h {
			sum += int(c)
		}
		copy(h[148:], fmt.Sprintf("%06o\x00 ", sum))
		size, err := strconv.ParseInt(strings.TrimRight(string(h[124:135]), "\x00 "), 8, 64)
		check(err)
		off += 512 + int((size+511)/512*512)
	}
	return raw
}

// tgzRaw — tar без сжатия.
func tgzRaw(members ...tarMember) []byte {
	var raw bytes.Buffer
	tw := tar.NewWriter(&raw)
	for _, m := range members {
		check(tw.WriteHeader(&tar.Header{Name: m.name, Mode: 0o644, Size: int64(len(m.body)), ModTime: time.Date(2026, 1, 2, 3, 4, 5, 0, time.UTC)}))
		_, err := tw.Write([]byte(m.body))
		check(err)
	}
	check(tw.Close())
	return raw.Bytes()
}

// nextRunTable — NextRun на расписаниях и моментах в двух зонах (с переходом
// на летнее время и обратно). Rust сверяет с ней crontab::next_run.
func nextRunTable(path string) {
	jer, err := time.LoadLocation("Asia/Jerusalem")
	check(err)
	specs := []string{
		"*/15 * * * *", "0 3 * * 1-5", "30 2 * * *", "0 1 * * *", "59 1 * * *", "0 0 29 2 *", "0 0 31 4 *",
		"5 4 1 * 0", "0 12 * 1,6 */2", "0-59/7 8-10 * * *", "0 0 * * 7", "@daily", "bad", "* * * * *",
		"0 0 1 1 *", "  0   5  *  *  *  ", "0 0 * * 0-6/3", "0 0 13 * 5",
		"5/20 * * * *", "10/15 3 * * *", "50/5 23 * * *",
	}
	froms := []time.Time{
		time.Date(2026, 3, 27, 1, 59, 30, 0, jer),
		time.Date(2026, 10, 25, 0, 30, 0, 0, jer),
		time.Date(2026, 10, 25, 1, 30, 0, 0, jer).Add(time.Hour),
		time.Date(2027, 2, 28, 23, 59, 59, 900000000, time.UTC),
		time.Date(2028, 2, 28, 12, 0, 0, 0, time.UTC),
		time.Date(2026, 12, 31, 23, 45, 0, 0, jer),
	}
	type row struct {
		Spec string `json:"spec"`
		Zone string `json:"zone"`
		From string `json:"from"`
		Next string `json:"next"`
	}
	var rows []row
	for _, s := range specs {
		for _, f := range froms {
			next := ""
			if n := background.NextRun(s, f); !n.IsZero() {
				next = n.Format(time.RFC3339Nano)
			}
			rows = append(rows, row{Spec: s, Zone: f.Location().String(), From: f.Format(time.RFC3339Nano), Next: next})
		}
	}
	b, err := json.MarshalIndent(rows, "", " ")
	check(err)
	check(os.WriteFile(path, append(b, '\n'), 0o644))
}
