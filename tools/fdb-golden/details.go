package main

import (
	"encoding/json"
	"sort"

	"jacred/filedb"
)

// Записи — как из файла бакета (json.Unmarshal: числа float64, списки []any),
// и как из парсера (TorrentRecord.ToMap: int и []string). Ответ один и тот же,
// но проверяются оба пути.

func obj(s string) filedb.TorrentDetails {
	var m filedb.TorrentDetails
	check(json.Unmarshal([]byte(s), &m))
	return m
}

// roundTrip — запись так, как её увидит читатель файла.
func roundTrip(m filedb.TorrentDetails) any {
	if m == nil {
		return nil
	}
	b, err := json.Marshal(m)
	check(err)
	var out map[string]any
	check(json.Unmarshal(b, &out))
	// voices, languages и seasons в Go собираются из карты: порядок случаен.
	// Здесь — по возрастанию, тест сверяет без учёта порядка.
	for _, k := range []string{"voices", "languages"} {
		if arr, ok := out[k].([]any); ok {
			sort.Slice(arr, func(i, j int) bool { return arr[i].(string) < arr[j].(string) })
		}
	}
	if arr, ok := out["seasons"].([]any); ok {
		sort.Slice(arr, func(i, j int) bool { return arr[i].(float64) < arr[j].(float64) })
	}
	return out
}

func fullDetailsCases() []string {
	titles := []string{
		"Матрица / The Matrix (1999) BDRip 720p",
		"Матрица / The Matrix (1999) BDRip 1080p",
		"Матрица (1999) 2160p HDR",
		"Матрица (1999) 4K, HDR10",
		"Матрица (1999) [UHD] [SDR]",
		"Матрица (1999) uhd",
		"Матрица (1999) UHDRip",
		"Матрица (1999) 10-bit WEB-DL",
		"Матрица (1999) 10 бит [HDR, SDR]",
		"Матрица (1999) [hdr]",
		"Матрица (1999) WEB-DL 1080p | D, Гоблин",
		"Матрица (1999) BDRip | Дубляж, LostFilm, NewStudio",
		"Матрица (1999) 1080p x dub Ozz Laci",
		"Матрица (1999) | ДБ | Пифагор + Кураж-Бамбей",
		"Матрица (1999) | Ukr | Rus",
		"Матрица (1999) Українською, AdrianZP",
		"Матрица (1999) украинский перевод",
		"Матрица (1999) | QTV | ТакТребаПродакшн",
		"Матрица (1999) | ToNIS",
		"Сериал / Show (2020) 1-3 сезон 1080p",
		"Сериал / Show (2020) Сезон: 2 / Серии: 1-10",
		"Сериал / Show (2020) Сезоны: 1-4",
		"Сериал / Show (2020) сезоны 3-5",
		"Сериал / Show (2020) S01-S03",
		"Сериал / Show (2020) s02-4",
		"Сериал / Show (2020) S02E05",
		"Сериал / Show (2020) 2x10",
		"Сериал / Show (2020) 1-2x5",
		"Сериал / Show (2020) 3-1 сезон",
		"Сериал / Show (2020) 0 сезон",
		"Сериал / Show (2020) [ſ01]",
		"Сериал / Show (2020) сезон",
		"Сериал / Show (2020) 2 СЕЗОН, s05",
		"[rus] Аниме / Anime [TV][2024, s2]",
		"Фильм (2000) dubляж",
	}
	var out []string
	for _, tt := range titles {
		b, _ := json.Marshal(tt)
		out = append(out, `{"title":`+string(b)+`,"types":["serial"],"trackerName":"rutor","magnet":"magnet:?xt=urn:btih:aa"}`)
		out = append(out, `{"title":`+string(b)+`,"types":["movie"],"trackerName":"kinozal"}`)
	}
	return append(out,
		`{"title":"X","trackerName":"lostfilm","types":["serial"]}`,
		`{"title":"X","trackerName":"hdrezka"}`,
		`{"title":"X","trackerName":"toloka","types":["multserial","anime"]}`,
		`{"title":"X 1-2 сезон","types":["docuserial"]}`,
		`{"title":"X 1-2 сезон","types":["tvshow"]}`,
		`{"title":"X 1-2 сезон","types":["multserial"]}`,
		`{"title":"X 1-2 сезон","types":"serial"}`,
		`{"title":"","sizeName":"1 GB"}`,
		`{"title":null,"sizeName":"1 GB"}`,
		`{"title":"X","sizeName":"4.75 ГБ"}`,
		`{"title":"X","sizeName":"1,5\u00a0GB"}`,
		`{"title":"X","sizeName":"15.62 gb"}`,
		`{"title":"X","sizeName":"700 Mb"}`,
		`{"title":"X","sizeName":"700 мб"}`,
		`{"title":"X","sizeName":"2 TB"}`,
		`{"title":"X","sizeName":"1.5 Тб"}`,
		`{"title":"X","sizeName":"500 KB"}`,
		`{"title":"X","sizeName":"1.2.3 GB"}`,
		`{"title":"X","sizeName":"0 GB"}`,
		`{"title":"X","sizeName":".5 GB"}`,
		`{"title":"X","sizeName":"5. GB"}`,
		`{"title":"X","sizeName":"размер 3,25 ГБ из 4 ГБ"}`,
		`{"title":"X","sizeName":"1 GB","size":5}`,
		`{"title":"X 1080p","sizeName":"1 GB","quality":480,"_sn":"x"}`,
		`{"title":"X 1080p","quality":480,"_sn":""}`,
		`{"title":"X 1080p","quality":null,"_sn":"x"}`,
		`{"title":"X 1080p","quality":0,"_sn":"x","voices":["old"]}`,
		`{"title":"X","voices":["old"],"languages":["eng"],"seasons":[9]}`,
		`{"title":17,"types":["serial"]}`,
	)
}

func fullDetails() []any {
	var out []any
	for _, in := range fullDetailsCases() {
		t := obj(in)
		filedb.UpdateFullDetails(t)
		out = append(out, []any{json.RawMessage(in), roundTrip(t)})
	}
	// Запись прямо из парсера: int и []string.
	rec := filedb.TorrentRecord{TrackerName: "anibelka", Types: []string{"anime"}, URL: "u",
		Title: "[rus] Сериал / Show [TV][2023, s1-s2] 1080p", Sid: 5, SizeName: "4.75 ГБ", Magnet: "magnet:?xt=urn:btih:aa",
		Name: "Сериал", OriginalName: "Show", Relased: 2023}
	t := rec.ToMap()
	in := roundTrip(t)
	filedb.UpdateFullDetails(t)
	out = append(out, []any{in, roundTrip(t)})
	return out
}

// mergeCase — существующая запись (или null), входящая и tracksAttempt.
type mergeCase struct {
	existing string
	incoming string
	attempt  int
}

func mergeCases() []mergeCase {
	base := `{"trackerName":"rutor","types":["movie"],"url":"http://x/1","title":"Матрица 1080p","sid":3,"pir":1,` +
		`"sizeName":"1 GB","size":1073741824,"magnet":"magnet:?xt=urn:btih:aa","createTime":"2020-01-01T00:00:00Z",` +
		`"updateTime":"2020-01-02T00:00:00Z","name":"Матрица","originalname":"The Matrix","relased":1999,` +
		`"_sn":"матрица","_so":"thematrix","quality":1080,"videotype":"sdr","voices":["Гоблин"],"languages":["rus"],"seasons":[1],"ffprobe_tryingdata":7}`
	same := `{"trackerName":"rutor","types":["movie"],"url":"http://x/1","title":"Матрица 1080p","sid":3,"pir":1,` +
		`"sizeName":"1 GB","magnet":"magnet:?xt=urn:btih:aa","createTime":"2020-01-01T00:00:00Z","name":"Матрица","originalname":"The Matrix","relased":1999}`
	return []mergeCase{
		{"null", `{"types":["movie"],"title":"A"}`, 5},
		{"null", `{"magnet":"m","title":"A"}`, 5},
		{"null", `{"magnet":"  ","types":["movie"]}`, 5},
		{"null", `{"magnet":"m","types":[]}`, 5},
		{"null", `{"magnet":"m","types":["movie"],"title":"Матрица 1999","name":"Матрица","originalname":"The Matrix","sid":0,"x":null}`, 5},
		{"null", `{"magnet":"m","types":["movie"],"title":"  Матрица 1999 "}`, 5},
		{"null", `{"magnet":"m","types":["movie"],"name":"Ёлки"}`, 5},
		{"null", `{"magnet":"m","types":["movie"]}`, 5},
		{"null", `{"magnet":"m","types":["movie"],"title":"!!!","name":"!!!"}`, 5},
		{base, same, 5},
		{base, `{"types":["movie"],"sid":10,"pir":0}`, 5},
		{base, `{}`, 5},
		{`{"title":"A","sid":0,"ffprobe_tryingdata":5}`, `{"sid":2}`, 5},
		{`{"title":"A","sid":0,"ffprobe_tryingdata":4}`, `{"sid":2}`, 5},
		{`{"title":"A","sid":0,"ffprobe_tryingdata":9}`, `{"sid":1}`, 5},
		{`{"title":"A","sid":0,"ffprobe_tryingdata":9}`, `{"sid":3}`, 0},
		{`{"title":"A","name":"A","_sn":"a","originalname":"A","_so":"a","sid":0,"ffprobe_tryingdata":5}`, `{"sid":2}`, 5},
		{`{"title":"A","name":"A","_sn":"a","originalname":"A","_so":"a","sid":0,"ffprobe_tryingdata":4}`, `{"sid":2}`, 5},
		{`{"title":"A","name":"A","_sn":"a","originalname":"A","_so":"a","sid":0,"ffprobe_tryingdata":9}`, `{"sid":1}`, 5},
		{`{"title":"A","name":"A","_sn":"a","originalname":"A","_so":"a","sid":0,"ffprobe_tryingdata":9}`, `{"sid":3}`, 0},
		{`{"title":"A","name":"A","_sn":"a","originalname":"A","_so":"a","sid":0,"ffprobe_tryingdata":"6"}`, `{"sid":2}`, 5},
		{`{"title":"A","name":"A","_sn":"a","originalname":"A","_so":"a","sid":0,"ffprobe_tryingdata":6}`, `{"sid":-1}`, 5},
		{`{"title":"A","name":"A","_sn":"a","originalname":"A","_so":"a","sid":0,"ffprobe_tryingdata":1}`, `{"sid":0,"pir":0}`, 5},
		{base, `{"types":["movie","serial"]}`, 5},
		{base, `{"types":["serial"]}`, 5},
		{base, `{"types":[""]}`, 5},
		{`{"title":"A","types":[]}`, `{"types":["movie"]}`, 5},
		{`{"title":"A"}`, `{"types":["movie"]}`, 5},
		{base, `{"trackerName":"kinozal"}`, 5},
		{base, `{"title":"Матрица 720p"}`, 5},
		{base, `{"createTime":"2021-01-01T00:00:00+03:00"}`, 5},
		{base, `{"createTime":"2019-01-01T00:00:00Z"}`, 5},
		{base, `{"createTime":"2021-01-01T00:00:00"}`, 5},
		{base, `{"createTime":" 2021-01-01T00:00:00.123456789Z "}`, 5},
		{`{"title":"A","createTime":"bad"}`, `{"createTime":"2001-02-03T04:05:06Z"}`, 5},
		{base, `{"magnet":" magnet:?xt=urn:btih:bb "}`, 5},
		{base, `{"sizeName":" 2 GB "}`, 5},
		{base, `{"name":"Матрица: Перезагрузка"}`, 5},
		{`{"title":"Заголовок","name":""}`, `{"title":""}`, 5},
		{`{"title":"Заголовок","name":" "}`, `{"title":"Новый"}`, 5},
		{`{"title":"","name":""}`, `{}`, 5},
		{`{"title":"A","name":"Имя","_sn":""}`, `{}`, 5},
		{`{"title":"A","name":"!!!","_sn":""}`, `{}`, 5},
		{base, `{"originalname":"Matrix Reloaded"}`, 5},
		{`{"title":"A","name":"Имя","originalname":""}`, `{}`, 5},
		{`{"title":"A","name":"","originalname":""}`, `{"title":"Входящий"}`, 5},
		{`{"title":"A","name":"Имя","originalname":"Orig","_so":""}`, `{}`, 5},
		{base, `{"relased":2003}`, 5},
		{base, `{"relased":0}`, 5},
		{base, `{"relased":"1999"}`, 5},
		{base, `{"url":"http://x/2"}`, 5},
		{base, `{"sid":"7","pir":2.9}`, 5},
	}
}

func merges() []any {
	var out []any
	for _, c := range mergeCases() {
		var ex filedb.TorrentDetails
		if c.existing != "null" {
			ex = obj(c.existing)
		}
		before := ""
		if ex != nil {
			before, _ = ex["updateTime"].(string)
		}
		r := filedb.MergeTorrent(ex, obj(c.incoming), c.attempt)
		res := roundTrip(r.Torrent)
		// updateTime = «сейчас» — маскируется.
		if m, ok := res.(map[string]any); ok {
			if u, _ := m["updateTime"].(string); u != "" && u != before && r.TimeUpdated {
				m["updateTime"] = "<now>"
			}
		}
		out = append(out, map[string]any{
			"existing": json.RawMessage(c.existing),
			"incoming": json.RawMessage(c.incoming),
			"attempt":  c.attempt,
			"torrent":  res,
			"changed":  r.Changed, "isNew": r.IsNew, "needsFull": r.NeedsFull, "timeUpdated": r.TimeUpdated,
		})
	}
	return out
}

func idCases() []any {
	var out []any
	for _, c := range [][2]string{
		{"rutor", "http://rutor.is/torrent/123/matrica"}, {"rutor", "http://rutor.is/torrent/x"}, {"rutor", ""},
		{"megapeer", "https://megapeer.vip/torrent/77/x"}, {"torrentby", "https://torrent.by/55/slug/"},
		{"torrentby", "/66/slug/"}, {"torrentby", "https://torrent.by/slug"}, {"selezen", "https://use.selezen.club/relizy-ot-selezen/42-film.html"},
		{"selezen", "https://x/relizy-ot-selezen/abc-film.html"}, {"kinozal", "https://kinozal.guru/details.php?id=5"},
		{"rutor", "http://rutor.is/torrent/99999999999999999999/x"},
	} {
		out = append(out, []any{c[0], c[1], filedb.GetTorrentIDFromURL(c[0], c[1])})
	}
	return out
}

func details() map[string]any {
	return map[string]any{
		"fullDetails": fullDetails(),
		"merge":       merges(),
		"torrentId":   idCases(),
	}
}
