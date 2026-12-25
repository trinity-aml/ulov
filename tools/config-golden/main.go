// Прогоняет каждый crates/config/tests/golden/*.in.yaml через настоящий
// app.LoadConfig и app.MarshalYAML из jacred-go и пишет рядом эталоны:
//
//	<имя>.out.yaml  — MarshalYAML(загруженный конфиг)
//	<имя>.json      — json.MarshalIndent(конфиг): то, что отдаёт /admin/config
//	<имя>.warnings  — строки, которые LoadConfig написал в лог
//
// Запуск из корня ulov: (cd tools/config-golden && go run . ../../crates/config/tests/golden)
package main

import (
	"bytes"
	"encoding/json"
	"fmt"
	"log"
	"os"
	"path/filepath"
	"strings"

	"jacred/app"
)

func main() {
	if len(os.Args) != 2 {
		fmt.Fprintln(os.Stderr, "использование: go run . <каталог с *.in.yaml>")
		os.Exit(2)
	}
	inputs, err := filepath.Glob(filepath.Join(os.Args[1], "*.in.yaml"))
	if err != nil || len(inputs) == 0 {
		fmt.Fprintln(os.Stderr, "нет входных файлов *.in.yaml:", err)
		os.Exit(1)
	}
	for _, in := range inputs {
		base := strings.TrimSuffix(in, ".in.yaml")
		var logBuf bytes.Buffer
		log.SetOutput(&logBuf)
		log.SetFlags(0)
		cfg, err := app.LoadConfig(in)
		log.SetOutput(os.Stderr)
		if err != nil {
			fmt.Fprintln(os.Stderr, in, err)
			os.Exit(1)
		}
		js, err := json.MarshalIndent(cfg, "", "  ")
		if err != nil {
			fmt.Fprintln(os.Stderr, in, err)
			os.Exit(1)
		}
		must(os.WriteFile(base+".out.yaml", []byte(app.MarshalYAML(cfg)), 0o644))
		must(os.WriteFile(base+".json", append(js, '\n'), 0o644))
		must(os.WriteFile(base+".warnings", logBuf.Bytes(), 0o644))

		// Сохранение из /settings: json.Unmarshal поверх загруженного конфига
		// (server/admin.go handleAdminConfigSave), затем MarshalYAML.
		if patch, err := os.ReadFile(base + ".patch.json"); err == nil {
			if err := json.Unmarshal(patch, &cfg); err != nil {
				fmt.Fprintln(os.Stderr, base+".patch.json", err)
				os.Exit(1)
			}
			pjs, _ := json.MarshalIndent(cfg, "", "  ")
			must(os.WriteFile(base+".patched.json", append(pjs, '\n'), 0o644))
			must(os.WriteFile(base+".patched.yaml", []byte(app.MarshalYAML(cfg)), 0o644))
		}
		fmt.Println("ok", filepath.Base(in))
	}
}

func must(err error) {
	if err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
}
