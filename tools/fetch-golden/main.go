// Эталоны для тестов крейтов ulov-fetch и ulov-tracks из настоящего кода
// jacred-go.
//
// Закрепление Chrome for Testing (chromepin.go): core.unzip на собранных здесь
// архивах и core.EnsureChromeVersion против поддельных googlechromelabs.github.io
// и storage.googleapis.com. Пишет в каталог архивы (chromepin/*.zip) и
// chromepin.json.
//
// Запуск из корня ulov:
//
//	(cd tools/fetch-golden && GOWORK=off GOPROXY=off go run . chromepin ../../crates/fetch/tests/golden)
//
// Живая сверка: настоящий EnsureChromeVersion качает версию в кэш
// (XDG_CACHE_HOME), как пример chromepin крейта ulov-fetch:
//
//	(cd tools/fetch-golden && XDG_CACHE_HOME=<каталог> GOWORK=off GOPROXY=off go run . ensure <версия>)
//
// Загрузка Camoufox (camoufox.go): core.EnsureCamoufox по сценариям, пишет
// архивы (camoufox/*.zip) и camoufox.json:
//
//	(cd tools/fetch-golden && GOWORK=off GOPROXY=off go run . camoufox ../../crates/fetch/tests/golden)
//
// Живая сверка — режим ensurefox: настоящий EnsureCamoufox с PATH, HOME и
// XDG_CACHE_HOME процесса (собирайте бинарник заранее: с чужим HOME go run
// не найдёт модули).
//
// Загрузка ffprobe (ffprobe.go): tracks.EnsureFFprobe по сценариям, пишет
// архивы (ffprobe/*) и ffprobe.json:
//
//	(cd tools/fetch-golden && GOWORK=off GOPROXY=off go run . ffprobe ../../crates/tracks/tests/golden)
package main

import (
	"fmt"
	"log"
	"os"
	"time"

	"jacred/core"
)

func main() {
	log.SetFlags(0)
	arg := func() string {
		if len(os.Args) != 3 {
			fmt.Fprintln(os.Stderr, "usage: fetch-golden chromepin <каталог> | camoufox <каталог> | ffprobe <каталог> | ensure <версия> | ensurefox")
			os.Exit(2)
		}
		return os.Args[2]
	}
	if len(os.Args) < 2 {
		arg()
	}
	switch os.Args[1] {
	case "chromepin":
		if err := chromePin(arg()); err != nil {
			log.Fatal(err)
		}
	case "camoufox":
		if err := camoufox(arg()); err != nil {
			log.Fatal(err)
		}
	case "ffprobe":
		if err := ffprobe(arg()); err != nil {
			log.Fatal(err)
		}
	case "ensure":
		started := time.Now()
		b, d, err := core.EnsureChromeVersion(arg())
		if err != nil {
			log.Fatal(err)
		}
		fmt.Printf("chrome=%s driver=%s (%.1f с)\n", b, d, time.Since(started).Seconds())
	case "ensurefox":
		started := time.Now()
		p, err := core.EnsureCamoufox()
		if err != nil {
			log.Fatal(err)
		}
		fmt.Printf("camoufox=%s (%.1f с)\n", p, time.Since(started).Seconds())
	default:
		log.Fatalf("неизвестный режим %q", os.Args[1])
	}
}
