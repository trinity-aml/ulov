package main

import (
	"os"
	"time"
)

// Запросы к статике (server/static.go): страницы, файлы из wwwroot, отступление
// на index.html, редиректы ServeMux, условные запросы и диапазоны
// (http.ServeContent), trackers.txt из Data и /opensearch.xml.
func staticRequests(out *[]request) {
	r := func(variant, method, path string, h map[string]string, hash bool) {
		*out = append(*out, request{Variant: variant, Method: method, URL: base + escapeNonASCII(path), Headers: h, Remote: external, HashBody: hash})
	}
	page := func(path string, h map[string]string) { r("default", "GET", path, h, true) }
	html := map[string]string{"Accept": "text/html,application/xhtml+xml"}

	page("/", nil)
	page("/", html)
	r("default", "HEAD", "/", nil, false)
	r("default", "POST", "/", nil, true)
	for _, p := range []string{"/index.html", "/INDEX.HTM", "/index", "/manifest", "/site.webmanifest", "/manifest.webmanifest", "/manifest.json",
		"/stats", "/stats/", "/settings", "/settings/", "/trackers", "/trackers/", "/schedule", "/schedule/",
		"/assets/app.css", "/assets/app.js", "/img/icon-32.png", "/img/favicon.ico", "/img/ico/rutor.ico", "/img/ico/RUTOR.ICO",
		"/assets/fonts/inter-latin.woff2", "/img/jacred.png"} {
		page(p, nil)
	}
	page("/stats/", html)
	page("/schedule/", map[string]string{"Accept": "application/json"})

	// Неизвестные пути: index.html только без расширения, вне служебных
	// префиксов и если клиент примет HTML.
	for _, a := range []map[string]string{nil, html, {"Accept": "application/json"}, {"Accept": "*/*"}, {"Accept": "TEXT/HTML"}} {
		page("/nope", a)
	}
	for _, p := range []string{"/nope.png", "/nope/", "/api/nope", "/api", "/cron/nope", "/sync/nope", "/dev/nope", "/jsondb/nope",
		"/stats/nope", "/img", "/img/", "/assets/", "/a%20b", "/фильм", "/nope.", "/.hidden", "/img/ico/", "/%2e%2e/index.html"} {
		page(p, map[string]string{"Accept": "application/json"})
		page(p, nil)
	}

	// ServeMux чистит путь и отвечает 307. %2E в другом регистре, чем путь
	// после прослойки, — путь заново кодируется и чистится; %2f — не разделитель.
	for _, p := range []string{"//index.html", "/img/../index.html", "/./index.html", "/img//icon-32.png", "/stats/../stats?x=1&y=2",
		"/api/v2.0/indexers", "/api/v2.0/indexers?q=x", "/img/ico/..", "/a/b/../../index.html",
		"/%2E%2E/INDEX.html", "/stats%2fmeta", "/stats%2Fmeta", "/%2e%2e/trackers.txt", "/sync%2fconf", "/a%2f..%2findex.html",
		"/img/../a|b", "/img/../a~b", "/img/../a'b", "/img/../фильм", "/api/v2.0/indexers?q=Ѐ%20ф", "/img/../x?q=Ѐ"} {
		page(p, nil)
	}
	r("default", "HEAD", "//index.html", nil, false)
	r("default", "POST", "/img/../index.html", nil, false)

	// Условные запросы и диапазоны.
	const icon = "/img/icon-32.png"
	future, past := "Sun, 01 Jan 2040 00:00:00 GMT", "Mon, 01 Jan 2001 00:00:00 GMT"
	cond := []map[string]string{
		{"If-Modified-Since": future},
		{"If-Modified-Since": past},
		{"If-Modified-Since": "garbage"},
		{"If-Modified-Since": "Sunday, 01-Jan-40 00:00:00 GMT"},
		{"If-Modified-Since": "Sun Jan  1 00:00:00 2040"},
		{"If-Modified-Since": "sun, 01 jan 2040 00:00:00 GMT"},
		{"If-Modified-Since": "Sun, 01 Jan 2040 00:00:00 UTC"},
		{"If-Modified-Since": " " + future + " "},
		{"If-None-Match": "*"},
		{"If-None-Match": `"x"`},
		{"If-None-Match": `"x"`, "If-Modified-Since": future},
		{"If-None-Match": ` , W/"x", *`},
		{"If-Match": "*"},
		{"If-Match": `"x"`},
		{"If-Match": `,"x", *`},
		{"If-Match": "garbage"},
		{"If-Unmodified-Since": past},
		{"If-Unmodified-Since": future},
		{"If-Unmodified-Since": "garbage"},
		{"If-Match": "*", "If-Unmodified-Since": past},
		{"Range": "bytes=0-9"},
		{"Range": "bytes=-5"},
		{"Range": "bytes=10-"},
		{"Range": "bytes=0-0"},
		{"Range": "bytes= 3 - 4 "},
		{"Range": "bytes=0-99999999"},
		{"Range": "bytes=-99999999"},
		{"Range": "bytes=99999999-"},
		{"Range": "bytes=99999999-,88888888-"},
		{"Range": "bytes=5-2"},
		{"Range": "bytes=-"},
		{"Range": "bytes=--5"},
		{"Range": "bytes=x-5"},
		{"Range": "bytes=5"},
		{"Range": "items=0-1"},
		{"Range": "bytes="},
		{"Range": "bytes=,"},
		{"Range": "bytes=0-1,0-99999999"},
		{"Range": "bytes=-0"},
		{"Range": "0-9"},
		{"Range": "bytes=0-1,5-6"},
		{"Range": "bytes=+3-+4, -2"},
		{"Range": "bytes=0-9", "If-Range": past},
		{"Range": "bytes=0-9", "If-Range": `"etag"`},
		{"Range": "bytes=0-9", "If-Range": "garbage"},
		{"Range": "bytes=99999999-", "If-Modified-Since": past},
	}
	for _, h := range cond {
		r("default", "GET", icon, h, true)
	}
	for _, h := range []map[string]string{{"If-Modified-Since": future}, {"If-None-Match": "*"}, {"Range": "bytes=0-9"}, {"If-Match": `"x"`}} {
		r("default", "HEAD", icon, h, false)
		r("default", "POST", icon, h, true)
	}
	r("default", "GET", "/", map[string]string{"If-Modified-Since": future}, true)

	// trackers.txt — из Data, через http.ServeFile.
	for _, h := range []map[string]string{nil, {"If-Modified-Since": future}, {"Range": "bytes=0-3"}, {"If-None-Match": "*"},
		{"Range": "bytes=0-1,4-5"}, {"Range": "bytes=999-"}} {
		r("default", "GET", "/trackers.txt", h, false)
	}
	r("default", "GET", "/Trackers.TXT", nil, false)
	r("default", "HEAD", "/trackers.txt", nil, false)
	r("default", "POST", "/trackers.txt", nil, false)
	r("default", "HEAD", "/trackers.txt", map[string]string{"If-Modified-Since": future}, false)
	r("default", "POST", "/trackers.txt", map[string]string{"If-Modified-Since": future}, false)

	// /opensearch.xml: адрес — из запроса и заголовков прокси.
	for _, h := range []map[string]string{nil,
		{"X-Forwarded-Proto": "HTTPS, http", "X-Forwarded-Host": " a.example:8443 , b.example"},
		{"X-Forwarded-Proto": "ftp"},
		{"X-Forwarded-Proto": " ", "X-Forwarded-Host": " "},
		{"Host": `evil"<>&'.test`},
		{"Host": "jacred.lan"},
	} {
		r("default", "GET", "/opensearch.xml", h, false)
	}
	r("default", "HEAD", "/opensearch.xml", nil, false)
	r("default", "POST", "/opensearch.xml", nil, false)
	r("default", "GET", "/OpenSearch.XML", nil, false)
}

// Запросы к /stats/* (кроме /stats/parsers). nostats — до default: каталог
// Data у генератора один на все варианты, а stats.json пишет /stats/refresh.
func statsRequests(out *[]request) {
	add := func(variant, method, path string) *request {
		*out = append(*out, request{Variant: variant, Method: method, URL: base + escapeNonASCII(path), Remote: external})
		return &(*out)[len(*out)-1]
	}
	for _, p := range []string{"/stats/trackers", "/stats/trackers/rutor/new", "/stats/torrents", "/stats/torrents?trackerName=rutor", "/stats/meta"} {
		add("nostats", "GET", p)
	}
	add("nostats", "GET", "/stats/refresh").NoProbe = true
	add("nostats", "GET", "/stats/torrents")

	add("default", "GET", "/stats/meta")
	add("default", "POST", "/stats/meta")
	add("default", "GET", "/stats/torrents")
	for _, p := range []string{"", "/", "?newtoday=1", "?updatedtoday=1", "?newToday=1&limit=2", "?take=1", "?limit=0", "?limit=-1",
		"?limit=abc", "?limit=%201", "?newtoday=1&updatedtoday=1", "?newtoday=2", "?newtoday=+1"} {
		add("default", "GET", "/stats/trackers"+p)
	}
	for _, p := range []string{"/rutor/new", "/RUTOR/UPDATED", "/kinozal/new?limit=1", "/kinozal/new?take=2", "/rutor/x", "/rutor", "/rutor/new/x",
		"//new", "/%20rutor%20/new", "/rutor/%20new%20", "/rutor/new/", "/nope/new", "/rutor//new"} {
		add("default", "GET", "/stats/trackers"+p)
	}
	add("default", "POST", "/stats/trackers")
	for _, p := range []string{"?trackerName=rutor", "?trackerName=%20rutor%20", "?trackerName=RUTOR&newtoday=1&limit=1", "?trackerName=nope",
		"?trackerName=kinozal&updatedToday=1", "?trackerName=rutor&take=2", "?trackerName=rutor&limit=0", "?trackerName="} {
		add("default", "GET", "/stats/torrents"+p)
	}
	add("default", "POST", "/stats/refresh")
	rr := add("default", "GET", "/stats/refresh")
	rr.NoProbe, rr.WaitFile = true, "temp/stats.json"
	add("default", "GET", "/stats/torrents").ForceUnordered = true
	add("default", "GET", "/stats/meta")
}

// waitFile ждёт, пока фоновая задача допишет файл: он есть и не меняется 200 мс.
func waitFile(path string) {
	deadline := time.Now().Add(10 * time.Second)
	var last int64 = -1
	for time.Now().Before(deadline) {
		if st, err := os.Stat(path); err == nil && st.Size() > 0 {
			if st.Size() == last {
				return
			}
			last = st.Size()
		}
		time.Sleep(200 * time.Millisecond)
	}
	check(os.ErrDeadlineExceeded)
}
