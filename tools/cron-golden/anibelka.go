package main

// anibelka: раздел 33 — снимок списка, остальные разделы и страницы — пустые;
// у каждой темы снимок topic_rus.html со ссылкой на свой торрент; торрент — по
// id. Тот же сайт — `serve_site` в crates/cron/tests/anibelka.rs.

import (
	"context"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"strings"
	"time"

	"jacred/app"
	"jacred/cron/anibelka"
	"jacred/filedb"
)

func anibelkaTorrent(id string) []byte {
	name := "anime-" + id + ".mkv"
	return []byte(fmt.Sprintf("d8:announce13:http://t/annc4:infod6:lengthi1e4:name%d:%see", len(name), name))
}

func anibelkaGolden(fixtures string) map[string]any {
	forum, topic := readFixture(fixtures, "forum_f33.html"), readFixture(fixtures, "topic_rus.html")
	mux := http.NewServeMux()
	mux.HandleFunc("/viewforum.php", func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "text/html; charset=utf-8")
		q := r.URL.Query()
		if q.Get("f") == "33" && !q.Has("start") {
			io.WriteString(w, forum)
			return
		}
		io.WriteString(w, "<html>пусто</html>")
	})
	mux.HandleFunc("/viewtopic.php", func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "text/html; charset=utf-8")
		io.WriteString(w, strings.ReplaceAll(topic, "file.php?id=7316", "file.php?id=9"+r.URL.Query().Get("t")))
	})
	mux.HandleFunc("/download/file.php", func(w http.ResponseWriter, r *http.Request) {
		w.Write(anibelkaTorrent(r.URL.Query().Get("id")))
	})
	srv := httptest.NewServer(mux)
	defer srv.Close()

	work := workDir()
	defer os.RemoveAll(work)
	cfg := app.DefaultConfig()
	cfg.Anibelka.Host = srv.URL + "/"
	cfg.Anibelka.ParseDelay = 0
	db := filedb.New(cfg, work)
	p := anibelka.New(cfg, db, work)

	result := func(r anibelka.ParseResult) map[string]any {
		return map[string]any{"status": r.Status, "fetched": r.Fetched, "added": r.Added,
			"updated": r.Updated, "skipped": r.Skipped, "failed": r.Failed}
	}
	start := time.Now()
	first, err := p.Parse(context.Background(), 0)
	check(err)
	second, err := p.Parse(context.Background(), 0)
	check(err)
	check(db.SaveChangesToFileNow())
	return map[string]any{
		"first":   result(first),
		"second":  result(second),
		"buckets": dumpBuckets(db, srv.URL, start),
	}
}
