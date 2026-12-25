package main

// Эталон /health/background-jobs, /stats/parsers и
// /cron/maintenance/parseallstatus: настоящий s.Handler() jacred-go на синтетике.
//
// Реестр идущих операций, реестр Cloudflare и хранилище сессий в Go — глобальные,
// поэтому сценарий идёт в своём процессе (jobsscenario), в своём рабочем каталоге:
// парсеры Go держат задачи в "Data" от рабочего каталога.
//
// Синтетические операции заводятся через core.StartJob, а их ход — через
// неэкспортируемые noteSweepTotal и noteSweepAttempt (go:linkname). Сторож
// проверяется настоящим parsealltask rutor на сайте, который не отвечает, с
// пределом простоя 2 с (поле jobLimits сервера ставится через reflect).
//
//	(cd tools/server-golden && GOWORK=off GOPROXY=off go run . jobsgen ../../crates/server/tests/golden/jobs.json)

import (
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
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
	"jacred/core"
	"jacred/filedb"
)

//go:linkname jobsNoteSweepTotal jacred/core.noteSweepTotal
func jobsNoteSweepTotal(tracker string, pending int)

//go:linkname jobsNoteSweepAttempt jacred/core.noteSweepAttempt
func jobsNoteSweepAttempt(tracker string, settled bool)

// jobsRuns сколько раз повторяется сценарий: от раза к разу должен совпасть.
const jobsRuns = 3

// jobsConfig: FAKE — адрес поддельного rutor.
const jobsConfig = `listenport: 9117
evercache:
  enable: false
disable_trackers:
  - " AniFilm "
Rutor:
  host: "FAKE"
  parseDelay: 1
  reqMinute: 1000
Anibelka:
  host: "https://anibelka.test"
Anifilm:
  host: "https://anifilm.test"
Animelayer:
  host: "https://animelayer.test"
  login:
    u: "user"
    p: "pass"
Anistar:
  host: "https://anistar.test"
  login:
    u: "user"
    p: "pass"
Bitru:
  host: "https://bitru.test"
Kinozal:
  host: "https://kinozal.test/"
  login:
    u: "user"
    p: "pass"
Lostfilm:
  host: "https://www.lostfilm.test"
  cookie: "lf_session=x"
Mazepa:
  host: "https://mazepa.test"
  login:
    u: "user"
    p: "pass"
Megapeer:
  host: "https://megapeer.test"
  fetchmode: "FlareSolverr"
NNMClub:
  host: "https://nnmclub.test"
  alias: "  https://NNM.mirror.test:8443/path  "
Rutracker:
  host: "https://rutracker.test"
  login:
    u: "user"
    p: "pass"
Selezen:
  host: "https://selezen.test"
Toloka:
  host: "https://toloka.test"
  login:
    u: "user"
    p: ""
TorrentBy:
  host: "https://torrent.test"
  cookie: "   "
  login:
    u: "user"
    p: "pass"
Ultradox:
  host: ""
  login:
    u: "user"
    p: "pass"
`

type jobsStep struct {
	Name   string `json:"name"`
	Method string `json:"method"`
	URL    string `json:"url"`
	Status int    `json:"status"`
	Allow  string `json:"allow,omitempty"`
	Body   string `json:"body"`
}

type jobsGolden struct {
	Config string            `json:"config"`
	Files  map[string]string `json:"files"`
	Dirs   []string          `json:"dirs"`
	Steps  []jobsStep        `json:"steps"`
	// tracker_runs.json после сценария.
	RunsFile string `json:"runsFile"`
}

// Время запусков в tracker_runs.json: неподвижное, «сейчас» маскируется.
var jobsBase = time.Date(2026, 12, 20, 10, 0, 0, 0, time.UTC)

func jobsAt(min int) string {
	return jobsBase.Add(time.Duration(min) * time.Minute).Format(time.RFC3339Nano)
}

func jobsRun(tracker, op string, min, httpCode int, status, errText string, counts ...int) map[string]any {
	r := map[string]any{"tracker": tracker, "op": op, "at": jobsAt(min), "seconds": 1.5, "http": httpCode, "status": status}
	if errText != "" {
		r["error"] = errText
	}
	for i, k := range []string{"fetched", "added", "updated", "skipped", "failed"} {
		if i < len(counts) {
			r[k] = counts[i]
		} else {
			r[k] = 0
		}
	}
	return r
}

// Вход animelayer — после его отказа авторизации, anistar — тоже, но потом был
// удачный запуск; mazepa вошла до отказа.
var (
	jobsAuthAnimelayer = jobsBase.Add(30 * time.Minute).Unix()
	jobsAuthAnistar    = jobsBase.Add(30 * time.Minute).Unix()
	jobsAuthMazepa     = jobsBase.Add(-30 * time.Minute).Unix()
)

func jobsFiles() (map[string]string, []string) {
	runs := []map[string]any{
		jobsRun("anibelka", "parsealltask", 0, 200, "ok", "", 10, 1, 0, 0, 2),
		jobsRun("anifilm", "parse", 0, 200, "ok", ""),
		jobsRun("aniliberty", "parse", 0, 200, "ok", "", 5, 5),
		jobsRun("animelayer", "parse", 0, 500, "work_login", "animelayer: not authorized"),
		jobsRun("anistar", "parse", 0, 500, "work_login", "anistar: not authorized"),
		jobsRun("anistar", "parselatest", 60, 200, "ok", ""),
		jobsRun("bitru", "parse", 0, 500, "cf-challenge", ""),
		jobsRun("bitruapi", "parse", 0, 502, "", ""),
		jobsRun("kinozal", "parse", 0, 200, "ok", "kinozal: <boom> & co"),
		jobsRun("knaben", "parse", 0, 200, "error", ""),
		jobsRun("korsars", "parse", 0, 200, "ok", "", 50, 0, 0, 45, 5),
		jobsRun("lostfilm", "parse", 0, 200, "ok", ""),
		jobsRun("mazepa", "parse", 0, 500, "work_login", "mazepa: not authorized"),
		jobsRun("megapeer", "parse", 0, 200, "ok", ""),
		jobsRun("nnmclub", "parse", 0, 200, "ok", ""),
		jobsRun("rudub", "parse", 5, 200, "ok", "", 3),
		jobsRun("rudub", "parselatest", 10, 200, "ok", ""),
		jobsRun("rudub", "updatetasksparse", 1, 200, "ok", ""),
		jobsRun("rutracker", "parsealltask", 0, 500, "work_login", "rutracker: not authorized"),
		jobsRun("selezen", "parse", 0, 200, "ok", "", 1, 0, 0, 0, 1),
		jobsRun("subsplease", "parse", 0, 200, "work", ""),
		jobsRun("toloka", "parse", 0, 200, "ok", ""),
		jobsRun("torrentby", "parse", 0, 200, "ok", ""),
		jobsRun("ultradox", "parse", 0, 200, "ok", ""),
	}
	// Время в другом смещении и с нулями дроби: Go пишет его обратно по-своему.
	runs[1]["at"] = "2026-12-20T13:00:00.500000000+03:00"
	runsJSON, err := json.Marshal(runs)
	check(err)

	session := func(domain string, cookie string, at int64) string {
		m := map[string]any{"domain": domain, "auth_cookie": cookie}
		if at != 0 {
			m["auth_saved_at"] = at
		}
		b, err := json.Marshal(m)
		check(err)
		return string(b)
	}
	files := map[string]string{
		"temp/tracker_runs.json": string(runsJSON),
		// CFRECENT и CFEXPIRED — «час назад» и «31 день назад» на момент прогона.
		"temp/cf_auto.json":             `{"bitru.test":CFEXPIRED,"kinozal.test":CFRECENT}`,
		"cookie/animelayer.test.json":   session("animelayer.test", "layer_id=1", jobsAuthAnimelayer),
		"cookie/anistar.test.json":      session("anistar.test", "a=1", jobsAuthAnistar),
		"cookie/mazepa.test.json":       session("mazepa.test", "bb_data=1", jobsAuthMazepa),
		"cookie/kinozal.test.json":      session("kinozal.test", "uid=1; pass=2", 0),
		"cookie/torrent.test.json":      session("torrent.test", "  ", jobsAuthAnimelayer),
		"cookie/nnm.mirror.test.json":   session("nnm.mirror.test", "x=1", jobsAuthAnimelayer),
		"cookie/www.lostfilm.test.json": session("www.lostfilm.test", "lf=1", jobsAuthAnimelayer),

		// parseallstatus: карта разделов (korsars), список (selezen), карта
		// разделов и аргументов (kinozal), число страниц не то, что в цикле
		// (toloka), испорченный цикл (mazepa), нет карты (anibelka), карта —
		// не JSON (nnmclub), карта — каталог (ultradox), неизвестный трекер,
		// пустое имя и цикл без id.
		"temp/korsars_parseAllCycle.json":  `{"cycleId":"c1","startedAt":"2026-12-20T00:00:00Z","mapFingerprint":"f","mapCount":4}`,
		"temp/korsars_taskParse.json":      `{"31":[{"page":0,"parseAllCycleId":"c1"},{"page":1,"parseAllCycleId":"c0"}],"46":[{"page":0},{"updateTime":"x","page":1,"parseAllCycleId":"c1","parseAllFailCount":2}]}`,
		"temp/selezen_parseAllCycle.json":  `{"cycleId":"s1","mapCount":3}`,
		"temp/selezen_taskParse.json":      `[{"page":1,"parseAllCycleId":"s1"},{"page":2,"parseAllCycleId":"s1"},{"page":3,"parseAllCycleId":""}]`,
		"temp/kinozal_parseAllCycle.json":  `{"cycleId":"k1","startedAt":"2026-12-21T05:06:07Z","mapCount":0}`,
		"temp/kinozal_taskParse.json":      `{"45":{"&d=2026&t=1":[{"page":0,"parseAllCycleId":"k1"},{"page":1,"parseAllCycleId":7}],"":[{"page":0,"parseAllCycleId":"k1"}]},"46":{"&d=2025&t=1":[{"page":0,"parseAllCycleId":"k1","x":{"page":5}}]}}`,
		"temp/toloka_parseAllCycle.json":   `{"cycleId":"t1","mapCount":5}`,
		"temp/toloka_taskParse.json":       `{"16":[{"page":0,"parseAllCycleId":"t1"}],"page":3}`,
		"temp/mazepa_parseAllCycle.json":   `{"cycleId":`,
		"temp/anibelka_parseAllCycle.json": `{"cycleId":"a1","mapCount":2}`,
		"temp/nnmclub_parseAllCycle.json":  `{"cycleId":"n1"}`,
		"temp/nnmclub_taskParse.json":      `{"10":[{"page":0}`,
		"temp/ultradox_parseAllCycle.json": `{"cycleId":"u1"}`,
		"temp/zzz_parseAllCycle.json":      `{"cycleId":"z1","mapCount":1}`,
		"temp/zzz_taskParse.json":          `{"a":[{"page":0,"parseAllCycleId":"z1"}]}`,
		"temp/_parseAllCycle.json":         `{"cycleId":"e1"}`,
		"temp/rudub_parseAllCycle.json":    `{"cycleId":"  ","mapCount":3}`,
		"temp/rudub_taskParse.json":        `{"a":[{"page":0}]}`,

		// Задачи rutor для прогона под сторожем.
		"temp/rutor_taskParse.json": `{"1":[{"page":0},{"page":1}]}`,
	}
	dirs := []string{"temp/ultradox_taskParse.json", "temp/dir_parseAllCycle.json"}
	return files, dirs
}

// jobsCFTimes: «час назад» и «31 день назад» — в cf_auto.json, а в ответе
// первое из них маскируется.
func jobsCFTimes(now time.Time) (recent, expired int64) {
	return now.Add(-time.Hour).Unix(), now.Add(-31 * 24 * time.Hour).Unix()
}

var (
	jobsTimeKeyRe = regexp.MustCompile(`"(startedAtUtc|stallsAtUtc|deadlineUtc)":"[^"]*"`)
	jobsSecsRe    = regexp.MustCompile(`"(elapsedSeconds|idleSeconds)":\d+`)
	jobsElapsedRe = regexp.MustCompile(`elapsed [0-9hms.]+`)
	jobsAtRe      = regexp.MustCompile(`"at":"([^"]*)","seconds":[^,]+`)
	jobsNoteRe    = regexp.MustCompile(`task map unreadable: ([^"]*)`)
)

// jobsMask — то же делает Rust-тест: время и длительности идущих операций,
// время и длительность запусков этого прогона, время Cloudflare, местное время
// входа animelayer, адрес поддельного сайта, каталог Data и текст ошибки
// разбора JSON.
func jobsMask(body string, start time.Time, cfRecent int64, dataDir, fakeURL string) string {
	body = strings.ReplaceAll(body, fakeURL, "FAKE")
	body = jobsTimeKeyRe.ReplaceAllString(body, `"$1":"T"`)
	body = jobsSecsRe.ReplaceAllString(body, `"$1":0`)
	body = jobsElapsedRe.ReplaceAllString(body, "elapsed N")
	body = jobsAtRe.ReplaceAllStringFunc(body, func(m string) string {
		at := jobsAtRe.FindStringSubmatch(m)[1]
		t, err := time.Parse(time.RFC3339Nano, at)
		if err == nil && !t.Before(start) {
			return `"at":"NOW","seconds":0`
		}
		return m
	})
	body = strings.ReplaceAll(body, time.Unix(cfRecent, 0).UTC().Format(time.RFC3339Nano), "CFRECENT")
	body = strings.ReplaceAll(body, "прогона ("+time.Unix(jobsAuthAnimelayer, 0).Local().Format("15:04:05")+")", "прогона (AUTHLOCAL)")
	body = strings.ReplaceAll(body, dataDir, "DATA")
	body = jobsNoteRe.ReplaceAllStringFunc(body, func(m string) string {
		text := jobsNoteRe.FindStringSubmatch(m)[1]
		if strings.HasPrefix(text, "open ") || strings.HasPrefix(text, "read ") {
			return m
		}
		return "task map unreadable: JSONERR"
	})
	return body
}

func jobsGen(out string) {
	exe, err := os.Executable()
	check(err)
	var first []byte
	for i := 0; i < jobsRuns; i++ {
		work, err := os.MkdirTemp("", "jobs-golden-")
		check(err)
		cmd := exec.Command(exe, "jobsscenario", work)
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
	fmt.Fprintf(os.Stderr, "jobs: %d прогона совпали\n", jobsRuns)
}

func jobsScenarioRun(work string) {
	check(os.Chdir(work))
	const dataDir = "Data"
	start := time.Now()
	cfRecent, cfExpired := jobsCFTimes(start)
	files, dirs := jobsFiles()
	for name, content := range files {
		p := filepath.Join(dataDir, name)
		check(os.MkdirAll(filepath.Dir(p), 0o755))
		content = strings.ReplaceAll(content, "CFRECENT", fmt.Sprint(cfRecent))
		content = strings.ReplaceAll(content, "CFEXPIRED", fmt.Sprint(cfExpired))
		check(os.WriteFile(p, []byte(content), 0o644))
	}
	for _, d := range dirs {
		check(os.MkdirAll(filepath.Join(dataDir, d), 0o755))
	}
	check(os.MkdirAll(filepath.Join(dataDir, "fdb"), 0o755))

	// Поддельный rutor: страница не отвечает, пока сценарий её не отпустит.
	hit := make(chan struct{}, 8)
	release := make(chan struct{})
	fake := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		hit <- struct{}{}
		<-release
		w.WriteHeader(http.StatusOK)
	}))
	defer fake.Close()
	yaml := strings.ReplaceAll(jobsConfig, "FAKE", fake.URL)
	check(os.WriteFile("init.yaml", []byte(yaml), 0o644))
	cfg, err := app.LoadConfig("init.yaml")
	check(err)
	core.SetSessionStoreDir(filepath.Join(dataDir, "cookie"))
	core.SetCFAutoPersistFile(filepath.Join(dataDir, "temp", "cf_auto.json"))
	db := filedb.New(cfg, dataDir)
	check(db.RebuildIndexes())
	srv := newServer(cfg, dataDir)
	f := reflect.ValueOf(srv).Elem().FieldByName("jobLimits")
	reflect.NewAt(f.Type(), unsafe.Pointer(f.UnsafeAddr())).Elem().Set(reflect.ValueOf(func(op string) core.JobLimits {
		if op == "parsealltask" {
			return core.JobLimits{Stall: 2 * time.Second}
		}
		return core.JobLimits{}
	}))
	h := srv.Handler()

	g := jobsGolden{Config: jobsConfig, Files: files, Dirs: dirs}
	step := func(name, method, url string) {
		code, hdr, body := do(h, request{Method: method, URL: url, Remote: "127.0.0.1:1234"})
		g.Steps = append(g.Steps, jobsStep{Name: name, Method: method, URL: url, Status: code, Allow: hdr.Get("Allow"),
			Body: jobsMask(body, start, cfRecent, dataDir, fake.URL)})
	}

	step("no jobs", "GET", "/health/background-jobs")

	// Синтетические операции, по порядку запуска.
	never := func() {}
	syn := []*core.Job{
		core.StartJob("anibelka", "parsealltask", never, core.JobLimits{Stall: time.Hour}),
	}
	jobsNoteSweepTotal("anibelka", 7)
	jobsNoteSweepAttempt("anibelka", true)
	jobsNoteSweepAttempt("anibelka", false)
	jobsNoteSweepAttempt("anibelka", true)
	jobsNoteSweepAttempt("anibelka", true)
	time.Sleep(2 * time.Millisecond)
	syn = append(syn, core.StartJob(" Kinozal ", "UpdateTasksParse", never, core.JobLimits{Wall: time.Hour}))
	time.Sleep(2 * time.Millisecond)
	syn = append(syn, core.StartJob("toloka", "parse", never, core.JobLimits{}))
	time.Sleep(2 * time.Millisecond)
	// У parselatest только ход без итога: «N pages».
	syn = append(syn, core.StartJob("torrentby", "parselatest", never, core.JobLimits{Stall: time.Hour}))
	jobsNoteSweepAttempt("torrentby", true)
	jobsNoteSweepAttempt("torrentby", true)
	time.Sleep(2 * time.Millisecond)
	// Обход, который ещё не закрыл ни одной страницы, приговора не меняет.
	syn = append(syn, core.StartJob("rutracker", "parsealltask", never, core.JobLimits{Stall: time.Hour}))
	jobsNoteSweepTotal("rutracker", 3)
	time.Sleep(2 * time.Millisecond)
	syn = append(syn, core.StartJob("nosuch", "parse", never, core.JobLimits{}))
	time.Sleep(2 * time.Millisecond)
	// Итог больше 100 %: процент — не больше 100.
	syn = append(syn, core.StartJob("korsars", "parsealltask", never, core.JobLimits{}))
	jobsNoteSweepTotal("korsars", 1)
	jobsNoteSweepAttempt("korsars", true)
	jobsNoteSweepAttempt("korsars", true)
	time.Sleep(2 * time.Millisecond)
	// Осуждённая сторожем: в /stats/parsers её нет.
	cancelled := make(chan struct{})
	syn = append(syn, core.StartJob("selezen", "parsealltask", func() { close(cancelled) }, core.JobLimits{Wall: 20 * time.Millisecond}))
	jobsNoteSweepTotal("selezen", 4)
	jobsNoteSweepAttempt("selezen", true)
	<-cancelled

	step("synthetic jobs", "GET", "/health/background-jobs")
	step("jobs post", "POST", "/health/background-jobs")
	step("parsers", "GET", "/stats/parsers")
	step("parsers post", "POST", "/stats/parsers")
	step("parseallstatus", "GET", "/cron/maintenance/parseallstatus")
	step("parseallstatus one", "GET", "/cron/maintenance/parseallstatus?tracker=%20KorSars%20")
	step("parseallstatus none", "GET", "/cron/maintenance/parseallstatus?tracker=nosuch")
	step("parseallstatus post", "POST", "/cron/maintenance/parseallstatus")
	for _, j := range syn {
		j.Finish()
	}
	step("finished", "GET", "/health/background-jobs")

	// Сторож: parsealltask rutor висит на первой странице.
	var wg sync.WaitGroup
	var first jobsStep
	wg.Add(1)
	go func() {
		defer wg.Done()
		code, _, body := do(h, request{Method: "GET", URL: "/cron/rutor/parsealltask", Remote: "127.0.0.1:1234"})
		first = jobsStep{Name: "watchdog", Method: "GET", URL: "/cron/rutor/parsealltask", Status: code, Body: jobsMask(body, start, cfRecent, dataDir, fake.URL)}
	}()
	<-hit
	step("sweep running", "GET", "/health/background-jobs")
	step("second sweep", "GET", "/cron/rutor/parsealltask")
	// Ждём приговора сторожа; Go-шный парсер узнает о нём, только когда
	// страница ответит.
	for deadline := time.Now().Add(20 * time.Second); ; {
		done := false
		for _, j := range core.RunningJobs() {
			if j.Tracker == "rutor" && j.Cancelled != "" {
				done = true
			}
		}
		if done {
			break
		}
		if time.Now().After(deadline) {
			check(fmt.Errorf("сторож не сработал"))
		}
		time.Sleep(20 * time.Millisecond)
	}
	close(release)
	wg.Wait()
	g.Steps = append(g.Steps, first)
	step("after watchdog", "GET", "/health/background-jobs")
	step("parsers after", "GET", "/stats/parsers")

	b, err := os.ReadFile(filepath.Join(dataDir, "temp", "tracker_runs.json"))
	check(err)
	g.RunsFile = jobsMask(string(b), start, cfRecent, dataDir, fake.URL)
	sort.SliceStable(g.Dirs, func(a, b int) bool { return g.Dirs[a] < g.Dirs[b] })
	writeJSON(g)
}
