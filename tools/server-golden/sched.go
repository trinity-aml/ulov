package main

// Эталон встроенного планировщика (background/scheduler.go) и его счётчиков в
// GET /admin/scheduler. Настоящий Scheduler читает синтетический файл
// расписания и стреляет заданиями по поддельному сайту; минута подставляется
// прямо в tick, а reload и tick берутся через go:linkname. Сценарий — в своём
// процессе, три прогона должны совпасть.

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"log"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"regexp"
	"sort"
	"strings"
	"sync"
	"time"
	_ "unsafe"

	"jacred/app"
	"jacred/background"
)

//go:linkname schedReload jacred/background.(*Scheduler).reload
func schedReload(s *background.Scheduler) error

//go:linkname schedTick jacred/background.(*Scheduler).tick
func schedTick(s *background.Scheduler, ctx context.Context, now time.Time)

const schedRuns = 3

const schedConfig = `listenip: "127.0.0.1"
listenport: 9117
scheduler: true
schedulerfile: " sched/crontab "
`

// Первый файл: годные задания всех видов и строки, которые планировщик
// отвергает. FAKE — адрес поддельного сайта.
const schedCrontab1 = "# расписание\n" +
	"* * * * *    curl -s \"/every\"\n" +
	"*/5   *  * * *  curl -sS \"FAKE/five?x=1&y=2\"\n" +
	"#*/5 * * * * curl \"FAKE/five?x=1&y=2\"\n" +
	"0 4 * * *    curl -s 'FAKE/four'\n" +
	"30 12 13 * 5 curl -s \"/dom-or-dow\"\n" +
	"30 12 18 * 1 curl -s \"/dom-only-matches\"\n" +
	"30 12 * * 1  curl -s \"/monday\"\n" +
	"30 12 19 * * curl -s \"/nineteenth\"\n" +
	"*\t*\t*\t*\t*\tcurl\t-s\t\"/tabs\"\n" +
	"* * * * * curl -s \"/crlf\"\r\n" +
	"* * * * *  curl -s -S \"/slow\"\n" +
	"* * * * *  curl -s \"/missing\"\n" +
	"* * * * *  curl -s \"/redirect\"\n" +
	"* * * * *  curl -s \"/has space\"\n" +
	"* * * * *  curl -s \"cron/relative\"\n" +
	"* * * * *  curl -s \"http://127.0.0.1:1/refused\"\n" +
	"* * * * *  curl -s \"/every\"\n" +
	"* * * * *  curl -s \"/bad%zz\"\n" +
	"99 * * * *  curl -s \"/bad-minute\"\n" +
	"* * * * 7  curl -s \"/bad-dow\"\n" +
	"* * * * *  curl --silent \"/long-flag\"\n" +
	"* * * * *  curl -s \"/x\" # хвост\n" +
	"* * * * *  wget \"/x\"\n" +
	"* * * *  curl -s \"/four-fields\"\n" +
	"   \n" +
	"  # отступ\n"

// Второй файл: /slow с другим выравниванием (то же задание), /every один раз,
// новое задание на 04:00.
const schedCrontab2 = "*  *  *  *  *   curl -s \"/slow\"\n" +
	"* * * * * curl -s \"/every\"\n" +
	"0 4 * * * curl -s \"/at-four\"\n"

// Третий: ни одного годного задания.
const schedCrontab3 = "# пусто\n* * * * * rm -rf /\n"

type schedStep struct {
	Name     string          `json:"name"`
	Err      string          `json:"err,omitempty"`
	Warnings []string        `json:"warnings,omitempty"`
	Jobs     json.RawMessage `json:"jobs,omitempty"`
	Requests []string        `json:"requests,omitempty"`
	Method   string          `json:"method,omitempty"`
	URL      string          `json:"url,omitempty"`
	ReqBody  string          `json:"reqBody,omitempty"`
	Status   int             `json:"status,omitempty"`
	Body     string          `json:"body,omitempty"`
}

type schedGolden struct {
	Config   string      `json:"config"`
	Crontab1 string      `json:"crontab1"`
	Crontab2 string      `json:"crontab2"`
	Crontab3 string      `json:"crontab3"`
	Steps    []schedStep `json:"steps"`
}

func schedGen(out string) {
	exe, err := os.Executable()
	check(err)
	var first []byte
	for i := 0; i < schedRuns; i++ {
		work, err := os.MkdirTemp("", "sched-golden-")
		check(err)
		cmd := exec.Command(exe, "schedscenario", work)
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
	fmt.Fprintf(os.Stderr, "sched: %d прогона совпали\n", schedRuns)
}

var schedNextRun = regexp.MustCompile(`"nextRun":"[^"]*"`)

func schedScenarioRun(work string) {
	check(os.Chdir(work))
	log.SetFlags(0)
	log.SetOutput(os.Stderr)

	var mu sync.Mutex
	var requests []string
	slowHit := make(chan struct{}, 8)
	release := make(chan struct{})
	fake := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		mu.Lock()
		requests = append(requests, r.Method+" "+r.RequestURI+" "+r.Header.Get("User-Agent"))
		mu.Unlock()
		switch r.URL.Path {
		case "/slow":
			slowHit <- struct{}{}
			<-release
		case "/missing":
			http.Error(w, "  not here  ", http.StatusNotFound)
			return
		case "/redirect":
			http.Redirect(w, r, "/landed?from=redirect", http.StatusFound)
			return
		}
		w.Write([]byte(`{"status":"ok"}`))
	}))
	defer fake.Close()
	mask := func(s string) string {
		s = strings.ReplaceAll(s, fake.URL, "FAKE")
		return schedNextRun.ReplaceAllString(s, `"nextRun":"T"`)
	}
	takeRequests := func() []string {
		mu.Lock()
		defer mu.Unlock()
		out := make([]string, len(requests))
		for i, r := range requests {
			out[i] = mask(r)
		}
		requests = nil
		sort.Strings(out)
		return out
	}

	check(os.WriteFile("init.yaml", []byte(schedConfig), 0o644))
	cfg, err := app.LoadConfig("init.yaml")
	check(err)
	check(os.MkdirAll("sched", 0o755))
	path := "sched/crontab"
	writeCrontab := func(body string) {
		check(os.WriteFile(path, []byte(strings.ReplaceAll(body, "FAKE", fake.URL)), 0o644))
	}
	writeCrontab(schedCrontab1)
	check(os.MkdirAll("Data/fdb", 0o755))
	srv := newServer(cfg, "Data")
	sched := background.NewScheduler(path, fake.URL+"/", nil)
	srv.SetScheduler(sched)
	h := srv.Handler()

	g := schedGolden{Config: schedConfig, Crontab1: schedCrontab1, Crontab2: schedCrontab2, Crontab3: schedCrontab3}
	jobsJSON := func() json.RawMessage {
		b, err := json.Marshal(sched.Jobs())
		check(err)
		return json.RawMessage(mask(string(b)))
	}
	reload := func(name string) {
		var buf bytes.Buffer
		log.SetOutput(&buf)
		err := schedReload(sched)
		log.SetOutput(os.Stderr)
		st := schedStep{Name: name, Jobs: jobsJSON()}
		if err != nil {
			st.Err = mask(err.Error())
		}
		for _, l := range strings.Split(strings.TrimRight(buf.String(), "\n"), "\n") {
			if l != "" {
				st.Warnings = append(st.Warnings, mask(strings.TrimPrefix(l, "scheduler: ")))
			}
		}
		g.Steps = append(g.Steps, st)
	}
	httpStep := func(name, method, url, body string) {
		code, _, out := do(h, request{Method: method, URL: url, ReqBody: body, Remote: "127.0.0.1:1234"})
		g.Steps = append(g.Steps, schedStep{Name: name, Method: method, URL: url, ReqBody: body, Status: code, Body: mask(out)})
	}
	// settle ждёт, пока кончатся все задания, кроме тех, что висят на /slow.
	settle := func() {
		deadline := time.Now().Add(10 * time.Second)
		for {
			busy := false
			for _, j := range sched.Jobs() {
				if j["running"].(bool) && !strings.HasSuffix(j["url"].(string), "/slow") {
					busy = true
				}
			}
			if !busy {
				return
			}
			if time.Now().After(deadline) {
				check(fmt.Errorf("задания не кончились"))
			}
			time.Sleep(5 * time.Millisecond)
		}
	}
	tick := func(name string, at time.Time, times int) {
		for i := 0; i < times; i++ {
			schedTick(sched, context.Background(), at)
			settle()
		}
		g.Steps = append(g.Steps, schedStep{Name: name, Jobs: jobsJSON(), Requests: takeRequests()})
	}

	// Пятница, 18 декабря 2026, 12:30 UTC.
	t1 := time.Date(2026, 12, 18, 12, 30, 0, 0, time.UTC)
	reload("load")
	reload("unchanged")
	httpStep("admin before", "GET", "/admin/scheduler", "")
	schedTick(sched, context.Background(), t1)
	<-slowHit
	settle()
	g.Steps = append(g.Steps, schedStep{Name: "first tick", Jobs: jobsJSON(), Requests: takeRequests()})
	tick("two more ticks", t1, 2)
	tick("12:31", t1.Add(time.Minute), 1)
	httpStep("admin counters", "GET", "/admin/scheduler", "")

	time.Sleep(20 * time.Millisecond)
	writeCrontab(schedCrontab2)
	reload("edited")
	httpStep("admin after edit", "GET", "/admin/scheduler", "")
	tick("04:00", time.Date(2026, 12, 18, 4, 0, 0, 0, time.UTC), 1)

	close(release)
	deadline := time.Now().Add(10 * time.Second)
	for {
		busy := false
		for _, j := range sched.Jobs() {
			busy = busy || j["running"].(bool)
		}
		if !busy {
			break
		}
		if time.Now().After(deadline) {
			check(fmt.Errorf("/slow не отпустило флаг"))
		}
		time.Sleep(20 * time.Millisecond)
	}
	g.Steps = append(g.Steps, schedStep{Name: "released", Jobs: jobsJSON(), Requests: takeRequests()})
	tick("after release", t1, 1)

	time.Sleep(20 * time.Millisecond)
	writeCrontab(schedCrontab3)
	reload("no usable jobs")
	check(os.Remove(path))
	reload("missing")
	httpStep("admin missing", "GET", "/admin/scheduler", "")
	check(os.Mkdir(path, 0o755))
	reload("directory")
	check(os.Remove(path))

	writeCrontab(schedCrontab2)
	httpStep("disable", "POST", "/admin/config", `{"scheduler":false}`)
	httpStep("admin disabled", "GET", "/admin/scheduler", "")

	b, err := json.MarshalIndent(g, "", "  ")
	check(err)
	os.Stdout.Write(append(b, '\n'))
}
