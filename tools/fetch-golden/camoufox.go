package main

// Эталон загрузки Camoufox (core/camoufox_pin.go): настоящие
// core.EnsureCamoufox (а с ним и FindCamoufoxBinary) по сценариям. У каждого
// свой корень ROOT: PATH, HOME и XDG_CACHE_HOME указывают внутрь него.
// http.DefaultClient ходит в поддельный сервер, как в chromepin.go; в журнал
// запросов идут исходный адрес и заголовки Accept и User-Agent, если код их
// задал (у Go они переходят и на шаг редиректа).
//
// В PATH, HOME и XDG_CACHE_HOME сценария ROOT — корень, REL — он же
// относительным путём (столько ../, что из любого рабочего каталога он ведёт
// туда же). Итог и ошибка — с ROOT вместо корня. Дерево — всего корня.

import (
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"syscall"

	"jacred/core"
)

type foxCase struct {
	Name     string           `json:"name"`
	Path     string           `json:"path"`
	Home     string           `json:"home"`
	Cache    string           `json:"cache"`
	Dir      string           `json:"dir"`
	Routes   map[string]route `json:"routes,omitempty"`
	Setup    []setupEnt       `json:"setup,omitempty"`
	Browser  string           `json:"browser"`
	Error    string           `json:"error"`
	Requests []string         `json:"requests"`
	Before   []treeEnt        `json:"before"`
	After    []treeEnt        `json:"after"`
}

type foxRewriter struct {
	host string
	log  *[]string
}

func (t *foxRewriter) RoundTrip(r *http.Request) (*http.Response, error) {
	// Адрес без схемы (пустой browser_download_url) — как у настоящего
	// клиента: «unsupported protocol scheme».
	if r.URL.Scheme != "https" && r.URL.Scheme != "http" {
		return http.DefaultTransport.RoundTrip(r)
	}
	line := r.URL.String()
	if v := r.Header.Get("Accept"); v != "" {
		line += " accept=" + v
	}
	if v := r.Header.Get("User-Agent"); v != "" {
		line += " ua=" + v
	}
	*t.log = append(*t.log, line)
	return (&rewriter{host: t.host, log: new([]string)}).RoundTrip(r)
}

const (
	foxAPI   = "api.github.com/repos/daijro/camoufox/releases/latest"
	foxTag   = "v135.0.1-beta.24"
	foxAsset = "github.com/daijro/camoufox/releases/download/" + foxTag + "/camoufox-135.0.1-beta.24-lin.x86_64.zip"
	foxBlob  = "objects.githubusercontent.com/github-production-release-asset-2e65be/1"
)

func foxAssetJSON(name, url string, size int64) string {
	return fmt.Sprintf(`{"url":"https://api.github.com/repos/daijro/camoufox/releases/assets/1","name":%q,"label":"","content_type":"application/zip","size":%d,"browser_download_url":%q}`, name, size, url)
}

func foxRelease(tag string, assets ...string) string {
	return fmt.Sprintf(`{"url":"https://api.github.com/repos/daijro/camoufox/releases/1","tag_name":%q,"name":"Camoufox","draft":false,"author":{"login":"daijro","id":1},"assets":[%s],"body":"notes"}`,
		tag, strings.Join(assets, ","))
}

func foxCases() []foxCase {
	exe := func(p string) setupEnt {
		return setupEnt{Path: p, Type: "file", Mode: "0755", Body: "#!/bin/sh\necho " + p + "\n"}
	}
	file := func(p, mode string) setupEnt { return setupEnt{Path: p, Type: "file", Mode: mode, Body: p} }
	link := func(p, to string) setupEnt { return setupEnt{Path: p, Type: "symlink", Link: to} }
	dir := func(p string) setupEnt { return setupEnt{Path: p, Type: "dir", Mode: "0755"} }

	// Обычный релиз: архив для mac, контрольная сумма с похожим именем, наш
	// архив (через редирект, как у GitHub) и ещё один подходящий — он не нужен.
	release := foxRelease(foxTag,
		foxAssetJSON("camoufox-135.0.1-beta.24-mac.arm64.zip", "https://github.com/mac.zip", 300<<20),
		foxAssetJSON("camoufox-135.0.1-beta.24-lin.x86_64.zip.sha256", "https://github.com/sum", 64),
		foxAssetJSON("camoufox-135.0.1-beta.24-lin.x86_64.zip", "https://"+foxAsset, 700<<20+12345),
		foxAssetJSON("other-lin.x86_64.zip", "https://github.com/other.zip", 1),
	)
	withZip := func(zip string, extra map[string]route) map[string]route {
		m := map[string]route{
			foxAPI:   {Status: 200, Body: release},
			foxAsset: {Status: 302, Location: "https://" + foxBlob + "?name=fox.zip&sig=x"},
			foxBlob:  {Status: 200, Zip: zip},
		}
		for k, v := range extra {
			m[k] = v
		}
		return m
	}
	api := func(status int, body string) map[string]route {
		return map[string]route{foxAPI: {Status: status, Body: body}}
	}
	// 403 GitHub при исчерпанном лимите: 512-й байт приходится на середину «я».
	limited := "\n  " + strings.Repeat("я", 300)

	return []foxCase{
		{Name: "path_first", Path: "ROOT/empty:ROOT//bin/", Setup: []setupEnt{
			exe("bin/camoufox"), exe("home/.cache/camoufox/camoufox")}},
		{Name: "path_not_executable", Path: "ROOT/a:ROOT/b", Setup: []setupEnt{
			file("a/camoufox", "0644"), exe("b/camoufox")}},
		{Name: "path_dir_and_symlink", Path: "ROOT/a:ROOT/b", Setup: []setupEnt{
			file("a/camoufox/inner", "0755"), link("b/camoufox", "../real/camoufox"), exe("real/camoufox")}},
		// Относительный каталог PATH, где camoufox есть: LookPath отвечает
		// ErrDot и дальше не ищет. Пустой каталог («.») — без camoufox.
		{Name: "path_dot", Path: ":REL/a:ROOT/b", Setup: []setupEnt{
			exe("a/camoufox"), exe("b/camoufox"), file("home/.cache/camoufox/camoufox-bin", "0600")}},
		{Name: "path_dot_missing", Path: "REL/a:ROOT/b", Setup: []setupEnt{
			exe("a/other"), exe("b/camoufox")}},
		{Name: "path_dangling_home_symlink", Path: "ROOT/a", Setup: []setupEnt{
			link("a/camoufox", "missing"),
			file("home/.cache/camoufox/camoufox/inner", "0644"),
			link("home/.cache/camoufox/camoufox-bin", "camoufox/inner")}},
		// В ~/.cache/camoufox сначала camoufox, затем camoufox-bin; висячая
		// ссылка (os.Stat) не годится.
		{Name: "home_both", Setup: []setupEnt{
			file("home/.cache/camoufox/camoufox-bin", "0644"), file("home/.cache/camoufox/camoufox", "0644")}},
		{Name: "home_dangling", Setup: []setupEnt{
			link("home/.cache/camoufox/camoufox", "missing"), file("home/.cache/camoufox/camoufox-bin", "0644")}},
		// Без HOME: шаг ~/.cache/camoufox пропускается, кэш — из XDG_CACHE_HOME.
		{Name: "no_home_walk_order", Home: "-", Setup: []setupEnt{
			exe("home/.cache/camoufox/camoufox"),
			file("cache/jacred/camoufox/Z/readme", "0644"),
			file("cache/jacred/camoufox/.hidden/readme", "0644"),
			exe("cache/jacred/camoufox/b/camoufox"),
			file("cache/jacred/camoufox/a/0/readme", "0644"),
			file("cache/jacred/camoufox/a/camoufox.sh", "0644"),
			file("cache/jacred/camoufox/a/x/camoufox", "0600")}},
		{Name: "xdg_unset", Cache: "-", Setup: []setupEnt{
			exe("cache/jacred/camoufox/camoufox"),
			file("home/.cache/jacred/camoufox/v1/camoufox", "0644")}},
		{Name: "cache_root_is_a_file", Setup: []setupEnt{file("cache/jacred/camoufox", "0644")}},
		{Name: "cache_symlink_to_dir", Setup: []setupEnt{
			dir("cache/jacred/elsewhere"), link("cache/jacred/camoufox/camoufox", "../elsewhere")}},

		{Name: "download", Routes: withZip("fox.zip", nil)},
		{Name: "download_nested", Routes: withZip("nested.zip", nil), Setup: []setupEnt{
			file("cache/jacred/camoufox/old/readme", "0644")}},
		// Ключи без учёта регистра (ſ — s), повтор массива дописывает поля в
		// прежние элементы, null вместо элемента оставляет прежний, null у
		// строки ничего не меняет, хвост после JSON не читается.
		{Name: "download_go_json", Routes: map[string]route{
			foxAPI: {Status: 200, Body: `{"TAG_NAME":"v1","Assets":[{"name":"x-mac.arm64.zip","browser_download_url":"https://github.com/mac.zip"},` +
				`{"NAME":"x-lin.x86_64.zip","Size":5}],"note":{"deep":[1,{"a":null}],"assets":"x"},` +
				`"aſſets":[null,{"Browser_Download_URL":"https://github.com/dl/x-lin.x86_64.zip"}],"tag_name":null} trailing`},
			"github.com/dl/x-lin.x86_64.zip": {Status: 200, Zip: "fox.zip"},
		}},
		{Name: "api_rate_limited", Routes: api(403, limited)},
		{Name: "api_404_blank", Routes: api(404, " \n\t")},
		{Name: "api_203", Routes: api(203, release)},
		{Name: "api_redirect", Routes: withZip("fox.zip", map[string]route{
			foxAPI: {Status: 301, Location: "https://api.github.com/repositories/1/releases/latest"},
			"api.github.com/repositories/1/releases/latest": {Status: 200, Body: release},
		})},
		{Name: "api_bad_json", Routes: api(200, `{"tag_name": "v1", "assets": [`)},
		{Name: "api_type_error", Routes: api(200, foxRelease("v1",
			`{"name":"a-lin.x86_64.zip","browser_download_url":"https://github.com/a.zip","size":1.5}`))},
		{Name: "api_empty", Routes: api(200, "")},
		{Name: "api_array", Routes: api(200, `[1]`)},
		{Name: "api_null", Routes: api(200, "null")},
		{Name: "api_no_asset", Routes: api(200, foxRelease(foxTag,
			foxAssetJSON("camoufox-mac.arm64.zip", "https://github.com/mac.zip", 1),
			foxAssetJSON("camoufox-lin.x86_64.zip.sha256", "https://github.com/sum", 1)))},
		{Name: "asset_404", Routes: withZip("fox.zip", map[string]route{foxAsset: {Status: 404, Body: "Not Found"}})},
		{Name: "asset_redirect_500", Routes: withZip("fox.zip", map[string]route{foxBlob: {Status: 500, Body: "oops"}})},
		{Name: "asset_not_zip", Routes: withZip("", map[string]route{foxBlob: {Status: 200, Body: "<html>not a zip</html>"}})},
		{Name: "asset_no_binary", Routes: withZip("nobinary.zip", nil)},
		{Name: "asset_escape", Routes: withZip("escape.zip", nil)},
		{Name: "asset_empty_url", Routes: api(200, foxRelease("v1", foxAssetJSON("a-lin.x86_64.zip", "", 1)))},
		// Остатки прежней распаковки без camoufox: архив ложится поверх.
		{Name: "leftovers", Routes: withZip("fox.zip", nil), Setup: []setupEnt{
			file("cache/jacred/camoufox/camoufox-bin", "0600"),
			file("cache/jacred/camoufox/defaults/pref/old.js", "0644")}},
		{Name: "mkdir_fails", Setup: []setupEnt{file("cache/jacred", "0644")}},
		// Новое имя браузера (релизы camoucat с v159.0-beta.45): Go его не
		// знает. Rust-тест ждёт здесь своё (отличие от Go).
		{Name: "cache_camoucat", Setup: []setupEnt{exe("cache/jacred/camoufox/camoucat")}},
		{Name: "cache_both_names", Setup: []setupEnt{
			exe("cache/jacred/camoufox/a/camoucat"), exe("cache/jacred/camoufox/b/camoufox")}},
		{Name: "download_camoucat", Routes: map[string]route{
			foxAPI: {Status: 200, Body: foxRelease("v159.0-beta.52",
				foxAssetJSON("camoucat-159.0-beta.52-lin.x86_64.zip", "https://github.com/daijro/camoufox/releases/download/v159.0-beta.52/camoucat-159.0-beta.52-lin.x86_64.zip", 1277<<20))},
			"github.com/daijro/camoufox/releases/download/v159.0-beta.52/camoucat-159.0-beta.52-lin.x86_64.zip": {Status: 200, Zip: "cat.zip"},
		}},
		// В архиве оба имени: camoufox главнее, хотя camoucat встречается раньше.
		{Name: "download_both_names", Routes: withZip("both.zip", nil)},
	}
}

func camoufox(out string) error {
	if runtime.GOOS != "linux" || runtime.GOARCH != "amd64" {
		return fmt.Errorf("эталон снимается на linux/amd64 (lin.x86_64.zip), а здесь %s/%s", runtime.GOOS, runtime.GOARCH)
	}
	syscall.Umask(0o022)
	zipDir := filepath.Join(out, "camoufox")
	must(os.RemoveAll(zipDir))
	must(os.MkdirAll(zipDir, 0o755))
	archives := map[string][]byte{
		"fox.zip": buildZip([]zent{
			{name: "camoufox", body: "#!/bin/sh\necho camoufox\n", creator: creatorUnix, attrs: unix(sIFREG | 0o755)},
			{name: "camoufox-bin", body: "ELF camoufox-bin", creator: creatorUnix, attrs: unix(sIFREG | 0o755)},
			{name: "libxul.so", body: strings.Repeat("xul ", 600), creator: creatorUnix, attrs: unix(sIFREG | 0o755)},
			{name: "defaults/", creator: creatorUnix, attrs: unix(sIFDIR | 0o755)},
			{name: "defaults/pref/local-settings.js", body: "pref", creator: creatorUnix, attrs: unix(sIFREG | 0o644)},
			{name: "properties.json", body: `{"version":"135.0.1"}`, creator: creatorUnix, attrs: unix(sIFREG | 0o644)},
		}, ""),
		"nested.zip": buildZip([]zent{
			{name: "camoufox-135/", creator: creatorUnix, attrs: unix(sIFDIR | 0o755)},
			{name: "camoufox-135/camoufox", body: "#!/bin/sh\necho nested\n", creator: creatorUnix, attrs: unix(sIFREG | 0o644)},
			{name: "camoufox-135/camoufox-bin", body: "ELF", creator: creatorUnix, attrs: unix(sIFREG | 0o755)},
		}, ""),
		"nobinary.zip": buildZip([]zent{
			{name: "readme", body: "no binary here", creator: creatorUnix, attrs: unix(sIFREG | 0o644)},
			{name: "camoufox-bin", body: "ELF", creator: creatorUnix, attrs: unix(sIFREG | 0o755)},
		}, ""),
		"both.zip": buildZip([]zent{
			{name: "a/camoucat", body: "cat", creator: creatorUnix, attrs: unix(sIFREG | 0o755)},
			{name: "b/camoufox", body: "fox", creator: creatorUnix, attrs: unix(sIFREG | 0o644)},
		}, ""),
		"cat.zip": buildZip([]zent{
			{name: "application.ini", body: "[App]\nName=Camoucat\n", creator: creatorUnix, attrs: unix(sIFREG | 0o644)},
			{name: "browser/", creator: creatorUnix, attrs: unix(sIFDIR | 0o755)},
			{name: "browser/omni.ja", body: "omni", creator: creatorUnix, attrs: unix(sIFREG | 0o644)},
			{name: "camoucat", body: "#!/bin/sh\necho camoucat\n", creator: creatorUnix, attrs: unix(sIFREG | 0o644)},
			{name: "camoucat-bin", body: "ELF camoucat-bin", creator: creatorUnix, attrs: unix(sIFREG | 0o755)},
			{name: "camoucat.cfg", body: "cfg", creator: creatorUnix, attrs: unix(sIFREG | 0o644)},
		}, ""),
		"escape.zip": buildZip([]zent{
			{name: "camoufox", body: "#!/bin/sh\necho half\n", creator: creatorUnix, attrs: unix(sIFREG | 0o755)},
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
	http.DefaultClient.Transport = &foxRewriter{host: strings.TrimPrefix(srv.URL, "http://"), log: &requests}

	base, err := os.MkdirTemp("", "camoufox-golden-")
	must(err)
	defer os.RemoveAll(base)
	tmp := filepath.Join(base, "tmp")
	must(os.MkdirAll(tmp, 0o755))
	// Временный архив Go — вне корня сценария.
	must(os.Setenv("TMPDIR", tmp))

	var cases []foxCase
	for i, c := range foxCases() {
		root := filepath.Join(base, fmt.Sprint(i))
		must(os.MkdirAll(root, 0o755))
		rel := strings.Repeat("../", 40) + strings.TrimPrefix(root, "/")
		expand := func(s string) string {
			return strings.ReplaceAll(strings.ReplaceAll(s, "REL", rel), "ROOT", root)
		}
		mask := func(s string) string { return strings.ReplaceAll(s, root, "ROOT") }
		if c.Home == "" {
			c.Home = "ROOT/home"
		} else if c.Home == "-" {
			c.Home = ""
		}
		if c.Cache == "" {
			c.Cache = "ROOT/cache"
		} else if c.Cache == "-" {
			c.Cache = ""
		}
		must(os.Setenv("PATH", expand(c.Path)))
		must(os.Setenv("HOME", expand(c.Home)))
		must(os.Setenv("XDG_CACHE_HOME", expand(c.Cache)))
		cacheBase, err := os.UserCacheDir()
		must(err)
		c.Dir = mask(filepath.Join(cacheBase, "jacred", "camoufox"))

		routes = c.Routes
		requests = []string{}
		applySetup(root, c.Setup)
		c.Before = tree(root)
		p, err := core.EnsureCamoufox()
		if err != nil {
			c.Error = mask(err.Error())
		}
		c.Browser = mask(p)
		c.Requests = requests
		c.After = tree(root)
		left, err := os.ReadDir(tmp)
		must(err)
		if len(left) != 0 {
			return fmt.Errorf("%s: во временном каталоге осталось %d", c.Name, len(left))
		}
		cases = append(cases, c)
	}

	data, err := json.MarshalIndent(cases, "", "  ")
	must(err)
	return os.WriteFile(filepath.Join(out, "camoufox.json"), append(data, '\n'), 0o644)
}
