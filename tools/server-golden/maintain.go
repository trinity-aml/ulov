package main

// Эталон `jacred maintain` (cmd/maintain.go): настоящий бинарник jacred-go,
// собранный из ../../../jacred-go, запускается по шагам в каталогах с копией
// сида /dev/* (golden/dev/seed). У шага сверяются код выхода, stdout, stderr
// без строк журнала (`2026/12/25 10:00:00 …`) и файлы fdb/ и backup/ (SHA-256).
// Даты снимков — метки DAYn, причина порчи бакета — CORRUPT.

import (
	"bytes"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"io/fs"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"strings"

	"jacred/app"
	"jacred/filedb"
)

type maintainStep struct {
	Name string   `json:"name"`
	Dir  string   `json:"dir"`
	Args []string `json:"args"`
	// Перед шагом: содержимое init.yaml ("DIR" — каталог на его месте, "" — нет).
	Init   string            `json:"init,omitempty"`
	Code   int               `json:"code"`
	Stdout string            `json:"stdout"`
	Stderr string            `json:"stderr"`
	Files  map[string]string `json:"files"`
}

var (
	reMaintainLog     = regexp.MustCompile(`(?m)^\d{4}/\d\d/\d\d \d\d:\d\d:\d\d .*\n`)
	reMaintainCorrupt = regexp.MustCompile(`(filedb: \S+) (?:is not readable as gzip|holds invalid JSON): .*`)
)

func maintainFiles(root string) map[string]string {
	out := map[string]string{}
	for _, sub := range []string{"fdb", "backup"} {
		base := filepath.Join(root, "Data", sub)
		err := filepath.WalkDir(base, func(p string, d fs.DirEntry, err error) error {
			if errors.Is(err, fs.ErrNotExist) {
				return nil
			}
			check(err)
			if d.IsDir() {
				return nil
			}
			b, err := os.ReadFile(p)
			check(err)
			r, err := filepath.Rel(root, p)
			check(err)
			sum := sha256.Sum256(b)
			out[devUntokens(r)] = hex.EncodeToString(sum[:8])
			return nil
		})
		check(err)
	}
	return out
}

func maintainGen(outDir string) {
	outDir, err := filepath.Abs(outDir)
	check(err)
	work, err := os.MkdirTemp("", "maintain-golden-")
	check(err)
	defer os.RemoveAll(work)
	repo, err := filepath.Abs("../../../jacred-go")
	check(err)
	exe := filepath.Join(work, "jacred")
	build := exec.Command("go", "build", "-o", exe, "./cmd")
	build.Dir = repo
	build.Stderr = os.Stderr
	check(build.Run())

	kb, err := os.ReadFile(filepath.Join(outDir, "dev", "keys.json"))
	check(err)
	keys := map[string]string{}
	check(json.Unmarshal(kb, &keys))

	for _, d := range []string{"nodata", "nofdb/Data", "clean/Data/fdb", "flat/Data/fdb"} {
		check(os.MkdirAll(filepath.Join(work, "run", d), 0o755))
	}
	devCopy(filepath.Join(outDir, "dev", "seed"), filepath.Join(work, "run", "seed", "Data"))

	// «one» — тот же сид, где из испорченных бакетов остался один.
	one := filepath.Join(work, "run", "one", "Data")
	devCopy(filepath.Join(outDir, "dev", "seed"), one)
	oneDB := filedb.New(app.Config{}, one)
	for _, short := range []string{"c2", "c3", "c4", "dir", "amp"} {
		p := oneDB.PathDb(keys[short])
		_, err := os.Stat(p)
		check(err)
		check(os.RemoveAll(p))
	}
	// «good» — он же без дней, в которых у этого бакета нет годной копии: день
	// без копии Go тоже называет испорченным.
	good := filepath.Join(work, "run", "good", "Data")
	devCopy(one, good)
	rel, err := filepath.Rel(filepath.Join(one, "fdb"), oneDB.PathDb(keys["c1"]))
	check(err)
	days, err := os.ReadDir(filepath.Join(good, "backup"))
	check(err)
	for _, day := range days {
		day := filepath.Join(good, "backup", day.Name())
		if _, err := os.Stat(filepath.Join(day, rel)); err != nil {
			check(os.RemoveAll(day))
		}
	}

	k := func(short string) string { return keys[short] }
	steps := []maintainStep{
		{Name: "нет базы", Dir: "nodata"},
		{Name: "нет базы и init.yaml не читается", Dir: "nodata", Init: "DIR"},
		{Name: "пустая база", Dir: "clean", Init: "listenport: 9117\n"},
		{Name: "пустая база, restore", Dir: "clean", Args: []string{"--mode=restore"}},
		{Name: "отчёт", Dir: "seed"},
		{Name: "отчёт с настройками", Dir: "seed", Init: "fdbPathLevels: 2\n", Args: []string{"-mode", "REPORT"}},
		{Name: "отчёт по ключу", Dir: "seed", Args: []string{"--key", " " + k("c1") + " "}},
		{Name: "отчёт по ключу без снимков", Dir: "seed", Args: []string{"--key=" + k("missing")}},
		{Name: "отчёт по здоровому ключу", Dir: "seed", Args: []string{"--key=" + k("bitru")}},
		{Name: "отчёт по ключу с испорченным снимком", Dir: "seed", Args: []string{"-key=" + k("c2")}},
		{Name: "неизвестный режим", Dir: "seed", Args: []string{"--mode=fix"}},
		{Name: "пустой режим", Dir: "seed", Args: []string{"--mode="}},
		{Name: "неизвестный флаг", Dir: "seed", Args: []string{"--all"}},
		{Name: "неизвестный флаг со значением", Dir: "seed", Args: []string{"-dry=true", "--mode=restore"}},
		{Name: "флаг без значения", Dir: "seed", Args: []string{"--mode"}},
		{Name: "негодный флаг", Dir: "seed", Args: []string{"---mode=report"}},
		{Name: "флаг без имени", Dir: "seed", Args: []string{"--=x"}},
		{Name: "справка", Dir: "seed", Args: []string{"-h"}},
		{Name: "справка --help", Dir: "seed", Args: []string{"--mode=restore", "--help"}},
		{Name: "после слова флаги не читаются", Dir: "seed", Args: []string{"report", "--mode=restore"}},
		{Name: "после -- флаги не читаются", Dir: "seed", Args: []string{"--", "--mode=restore"}},
		{Name: "дефис — не флаг", Dir: "seed", Args: []string{"-", "--mode=restore"}},
		{Name: "ключ, неизвестная дата", Dir: "seed", Args: []string{"--mode=restore", "--key=" + k("c1"), "--date=01-01-2000"}},
		{Name: "ключ, снимок испорчен", Dir: "seed", Args: []string{"--mode=restore", "--key=" + k("c2")}},
		{Name: "ключ и дата", Dir: "seed", Args: []string{"--mode", "Restore", "--key", k("c1"), "--date", "DAY2"}},
		{Name: "повтор флага — последний", Dir: "seed", Args: []string{"--mode=report", "--key=" + k("missing"), "--mode=restore"}},
		{Name: "всё за один день", Dir: "seed", Args: []string{"--mode=restore", "--date=DAY5"}},
		{Name: "всё", Dir: "seed", Args: []string{"--mode=restore"}},
		{Name: "отчёт после восстановления", Dir: "seed"},
		{Name: "снимков нет", Dir: "clean", Args: []string{"--key=a:b"}},
		{Name: "снимков нет, restore", Dir: "clean", Args: []string{"--mode=restore", "--key=a:b"}},
		{Name: "негодный ключ, restore", Dir: "clean", Args: []string{"--mode=restore", "--key=ab"}},
		{Name: "один испорченный: отчёт", Dir: "one"},
		{Name: "один испорченный: restore", Dir: "one", Args: []string{"--mode=restore"}},
		{Name: "один испорченный: чисто", Dir: "one"},
		{Name: "все копии целы", Dir: "good"},
		{Name: "Data без fdb", Dir: "nofdb"},
		{Name: "другая раскладка", Dir: "flat", Init: "fdbPathLevels: 1\n"},
	}
	for i := range steps {
		s := &steps[i]
		dir := filepath.Join(work, "run", s.Dir)
		init := filepath.Join(dir, "init.yaml")
		check(os.RemoveAll(init))
		switch s.Init {
		case "":
		case "DIR":
			check(os.Mkdir(init, 0o755))
		default:
			check(os.WriteFile(init, []byte(s.Init), 0o644))
		}
		if s.Args == nil {
			s.Args = []string{}
		}
		args := []string{"maintain"}
		for _, a := range s.Args {
			args = append(args, devTokens(a))
		}
		cmd := exec.Command(exe, args...)
		cmd.Dir = dir
		var stdout, stderr bytes.Buffer
		cmd.Stdout, cmd.Stderr = &stdout, &stderr
		var ee *exec.ExitError
		if err := cmd.Run(); err != nil && !errors.As(err, &ee) {
			check(err)
		}
		s.Code = cmd.ProcessState.ExitCode()
		mask := func(b []byte) string {
			return reMaintainCorrupt.ReplaceAllString(devUntokens(string(b)), "$1 CORRUPT")
		}
		s.Stdout = mask(stdout.Bytes())
		s.Stderr = mask([]byte(reMaintainLog.ReplaceAllString(stderr.String(), "")))
		s.Files = maintainFiles(dir)
		if _, err := os.Stat(init); s.Init == "" && err == nil {
			check(errors.New(s.Name + ": init.yaml создан"))
		}
	}
	var b strings.Builder
	enc := json.NewEncoder(&b)
	enc.SetEscapeHTML(false)
	enc.SetIndent("", " ")
	check(enc.Encode(steps))
	check(os.WriteFile(filepath.Join(outDir, "maintain.json"), []byte(b.String()), 0o644))
}
