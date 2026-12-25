package main

// Эталон RunTrackersCronOnce (background/trackerscron.go): Data/trackers.txt
// из адресов tr= в magnet раздач. Трекеры — поддельный HTTP-сайт, UDP на
// 127.0.0.1 и localhost (соединение UDP пакетов не шлёт) и адреса, которые
// badTrackerURL отсеивает без запроса. Сценарий — в своём процессе, три
// прогона должны совпасть.

import (
	"context"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"sort"
	"strings"
	"sync"
	"time"

	"jacred/app"
	"jacred/background"
	"jacred/filedb"
)

const trackersRuns = 3

// trackersBucket — бакет эталона: {HP} в magnet — хост:порт поддельного сайта.
type trackersBucket struct {
	Name   string                    `json:"name"`
	Orig   string                    `json:"orig"`
	Broken bool                      `json:"broken,omitempty"`
	Rows   map[string]map[string]any `json:"rows"`
}

type trackersGolden struct {
	Buckets []trackersBucket `json:"buckets"`
	// TrackersTxt — Data/trackers.txt после прогона ({HP} — хост:порт).
	TrackersTxt string `json:"trackersTxt"`
	// Requests — разные запросы к поддельному сайту, по порядку.
	Requests []string `json:"requests"`
	Err      string   `json:"err"`
	// CancelledWrote: прогон с отменённым контекстом записал файл.
	CancelledWrote bool `json:"cancelledWrote"`
}

func trackersBuckets() []trackersBucket {
	row := func(magnet any) map[string]any {
		r := map[string]any{"trackerName": "rutor", "title": "t", "name": "n", "originalname": "o"}
		if magnet != nil {
			r["magnet"] = magnet
		}
		return r
	}
	return []trackersBucket{
		{Name: "Первый", Orig: "First", Rows: map[string]map[string]any{
			"http://rutor.test/1": row("magnet:?xt=urn:btih:A&dn=x&tr=http%3A%2F%2F{HP}%2Fannounce&tr=http%3A%2F%2F{HP}%2Fdead&tr=udp%3A%2F%2F127.0.0.1%3A6969%2Fannounce"),
			"http://rutor.test/2": row("magnet:?xt=urn:btih:B&tr=http://{HP}/raw?passkey=1&tr=HTTP%3A%2F%2F{HP}%2FUPPER"),
			"http://rutor.test/3": row("magnet:?xt=urn:btih:C&tr=http%3A%2F%2F{HP}%2Fq%3Fpk%3D2&tr=http%3A%2F%2F127.0.0.1%3A1%2Fannounce"),
			"http://rutor.test/4": row("magnet:?xt=urn:btih:D&tr=http%3A%2F%2F{HP}%2Fredirect-refused&tr=http%3A%2F%2F{HP}%2Fredirect&tr=https%3A%2F%2F{HP}%2Ftls"),
			"http://rutor.test/5": row("  magnet:?xt=urn:btih:E&tr=http%3A%2F%2Fno-port.example%2Fannounce&tr=udp%3A%2F%2F%5B%3A%3A1%5D%3A80&tr=http%3A%2F%2F{HP}%2Fa+b&tr=%zz&tr=http%3A%2F%2Ftorrentsmd.eu%3A80%2Fannounce&tr=http%3A%2F%2F{HP}%2Fx%2Fannounce  "),
			"http://rutor.test/6": row("magnet:?tr=http%3A%2F%2F{HP}%2Fnoamp"),
			"http://rutor.test/7": row("   "),
			"http://rutor.test/8": row(nil),
		}},
		{Name: "Второй", Orig: "Second", Rows: map[string]map[string]any{
			"http://rutor.test/9":  row(5),
			"http://rutor.test/10": row([]any{"magnet:?xt=urn:btih:F&tr=http%3A%2F%2F{HP}%2Ffromarray"}),
			"http://rutor.test/11": row("magnet:?xt=urn:btih:G&tr=udp%3A%2F%2Flocalhost%2Fannounce&tr=udp%3A%2F%2F127.0.0.1%3A99999&tr=udp%3A%2F%2F127.0.0.1%3Aabc&tr=udp%3A%2F%2F127.0.0.1%3A0"),
			"http://rutor.test/12": row("magnet:?xt=urn:btih:H&tr=udp%3A%2F%2F127.0.0.1%3A6969%2F%FF&tr=wss%3A%2F%2F{HP}%2Fws&tr=+http%3A%2F%2F{HP}%2Ftrim+"),
			"http://rutor.test/13": row("magnet:?xt=urn:btih:I&tr=http%3A%2F%2F{HP}%2Fannounce&xtr=http%3A%2F%2F{HP}%2Fxtr&amp;tr=http%3A%2F%2F{HP}%2Famp"),
			"http://rutor.test/14": row("magnet:?xt=urn:btih:J&tr=udp%3A%2F%2F127.0.0.1%3A6969%2Fannounce%3Fa%3Db?c=d&tr=udp://127.0.0.1"),
			"http://rutor.test/15": row(map[string]any{"a": "x&tr=http%3A%2F%2F{HP}%2Ffrommap"}),
			"http://rutor.test/16": row("magnet:?xt=urn:btih:L&tr=udp%3A%2F%2F%3A6969%2Fempty-host&tr=udp%3A%2F%2F0.0.0.0%3A6969&tr=udp%3A%2F%2F127.0.0.1%3A%2B80&tr=udp%3A%2F%2F127.0.0.1%3A-0&tr=udp%3A%2F%2F127.0.0.1%3A-5&tr=udp%3A%2F%2F127.0.0.1%3A%2Fempty-port&tr=udp%3A%2F%2F127.0.0.1%3A65536&tr=udp%3A%2F%2F127.0.0.1%3A000081"),
		}},
		{Name: "Сломанный", Orig: "Broken", Broken: true, Rows: map[string]map[string]any{
			"http://rutor.test/20": row("magnet:?xt=urn:btih:K&tr=http%3A%2F%2F{HP}%2Fbroken"),
		}},
	}
}

func trackersGen(out string) {
	exe, err := os.Executable()
	check(err)
	var first []byte
	for i := 0; i < trackersRuns; i++ {
		work, err := os.MkdirTemp("", "trackers-golden-")
		check(err)
		cmd := exec.Command(exe, "trackersscenario", work)
		cmd.Stderr = os.Stderr
		got, err := cmd.Output()
		os.RemoveAll(work)
		check(err)
		if i == 0 {
			first = got
		} else if string(got) != string(first) {
			check(fmt.Errorf("прогон %d отличается от первого", i))
		}
	}
	check(os.WriteFile(out, first, 0o644))
	fmt.Fprintf(os.Stderr, "trackers: %d прогона совпали\n", trackersRuns)
}

func trackersScenarioRun(work string) {
	check(os.Chdir(work))
	const dataDir = "Data"

	var mu sync.Mutex
	seen := map[string]bool{}
	fake := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		mu.Lock()
		seen[r.Method+" "+r.RequestURI] = true
		mu.Unlock()
		switch r.URL.Path {
		case "/dead":
			http.Error(w, "gone", http.StatusNotFound)
		case "/redirect":
			http.Redirect(w, r, "/landed", http.StatusFound)
		case "/redirect-refused":
			http.Redirect(w, r, "http://127.0.0.1:1/x", http.StatusFound)
		default:
			w.Write([]byte("d8:intervali1800ee"))
		}
	}))
	defer fake.Close()
	hostPort := strings.TrimPrefix(fake.URL, "http://")

	cfg := app.DefaultConfig()
	db := filedb.New(cfg, dataDir)
	at := time.Date(2026, 12, 1, 12, 0, 0, 0, time.UTC)
	buckets := trackersBuckets()
	var broken []string
	for _, b := range buckets {
		rows := map[string]filedb.TorrentDetails{}
		for u, r := range b.Rows {
			t := filedb.TorrentDetails{}
			for k, v := range r {
				if s, ok := v.(string); ok {
					v = strings.ReplaceAll(s, "{HP}", hostPort)
				}
				if a, ok := v.([]any); ok {
					v = []any{strings.ReplaceAll(a[0].(string), "{HP}", hostPort)}
				}
				if m, ok := v.(map[string]any); ok {
					v = map[string]any{"a": strings.ReplaceAll(m["a"].(string), "{HP}", hostPort)}
				}
				t[k] = v
			}
			rows[u] = t
		}
		before := trackersFiles(dataDir)
		check(db.SaveBucket(db.KeyDb(b.Name, b.Orig), rows, at))
		check(db.SaveChangesToFileNow())
		if b.Broken {
			for f := range trackersFiles(dataDir) {
				if !before[f] {
					broken = append(broken, f)
				}
			}
		}
		at = at.Add(time.Hour)
	}
	for _, f := range broken {
		check(os.WriteFile(f, []byte("not gzip"), 0o644))
	}

	g := trackersGolden{Buckets: buckets}
	if err := background.RunTrackersCronOnce(context.Background(), db, dataDir); err != nil {
		g.Err = err.Error()
	}
	txt, err := os.ReadFile(filepath.Join(dataDir, "trackers.txt"))
	check(err)
	g.TrackersTxt = strings.ReplaceAll(string(txt), hostPort, "{HP}")
	for r := range seen {
		g.Requests = append(g.Requests, r)
	}
	sort.Strings(g.Requests)

	// Отменённый контекст: прогон кончается сразу и файл не пишет.
	check(os.Remove(filepath.Join(dataDir, "trackers.txt")))
	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	check(background.RunTrackersCronOnce(ctx, db, dataDir))
	_, err = os.Stat(filepath.Join(dataDir, "trackers.txt"))
	g.CancelledWrote = err == nil

	b, err := json.MarshalIndent(g, "", "  ")
	check(err)
	os.Stdout.Write(append(b, '\n'))
}

// trackersFiles — файлы бакетов в Data/fdb.
func trackersFiles(dataDir string) map[string]bool {
	out := map[string]bool{}
	filepath.Walk(filepath.Join(dataDir, "fdb"), func(p string, info os.FileInfo, err error) error {
		if err == nil && !info.IsDir() {
			out[p] = true
		}
		return nil
	})
	return out
}
