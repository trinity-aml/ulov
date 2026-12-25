//! Озвучки и языки в эталоне Go → то, что находит `ulov-filedb`. Go ищет
//! каждое имя списка подстрокой («МИР» в «мире», «НСТ» в «монстры»), здесь —
//! словарь C#-оригинала (`voicematch.rs`, осознанное отличие), поэтому озвучек
//! становится то меньше, то больше, а часть имён пишется иначе.
//!
//! Что меняется:
//! - Уходит имя внутри другого слова («МИР» в «мире», «НСТ» в «Институт») и в
//!   самом названии раздачи, до года: «Россия» — страна, «Интерстеллар»,
//!   «Хочу на ТНТ», «Viasat History: …» (там это канал, а не озвучка).
//! - Уходят релиз-группы и общие слова: ELEKTRI4KA, DeMon, «ТВ-3» (третий сезон
//!   аниме). Язык остаётся, если он виден и по общему слову («Мосфильм»).
//! - Одно имя у разных написаний: DreamCast — Dream Cast, «Гоблин» —
//!   «Д. Пучков», «Яроцкий» — «М. Яроцкий», SHIZA — SHIZA Project.
//! - Находятся студии, которых в списках Go нет (Movie Dubbing, WinMedia,
//!   «Дубляжная»), имена не длиннее четырёх байтов (DEEP, JAM, ОРТ) — и язык
//!   по ним, и студия трекера (anidub, anistar, aniliberty, leproduction).
//!
//! Отличия перечислены в `voices.json`: трекер → группы записей, у которых они
//! одинаковы. В группе — озвучки и языки у Go (`go`), здесь (`now`) и названия
//! раздач. Список просмотрен по одной записи; он собран не этим кодом, а
//! отдельным переносом C#-исходника на JS, так что сверяет и сам словарь.

use serde_json::{Map, Value};

/// Переводит бакеты эталона `golden` (разделы `buckets` и, у kinozal,
/// `bucketsEnd`: `ключ → адрес → запись`). Запись меняется, только если
/// совпали и название, и всё, что в ней нашёл Go. Строка списка, которая не
/// подошла ни к одной записи, роняет тест: устаревший список не проходит молча.
pub fn translate(tracker: &str, golden: &mut Value) {
    let list: Value = serde_json::from_str(include_str!("voices.json")).unwrap();
    let groups = list[tracker].as_array().expect("трекера нет в voices.json");
    let mut unused: Vec<(usize, &str)> = Vec::new();
    for (i, g) in groups.iter().enumerate() {
        assert_ne!(g["go"], g["now"], "{tracker}: группа {i} ничего не меняет");
        let titles = g["titles"].as_array().unwrap();
        unused.extend(titles.iter().map(|t| (i, t.as_str().unwrap())));
    }
    for section in ["buckets", "bucketsEnd"] {
        let buckets = golden.get_mut(section).and_then(Value::as_object_mut);
        let rows = buckets.into_iter().flat_map(Map::values_mut);
        for row in rows.flat_map(|b| b.as_object_mut().unwrap().values_mut()) {
            let row = row.as_object_mut().unwrap();
            let title = row["title"].as_str().unwrap().to_string();
            let found = groups.iter().position(|g| {
                fields(row) == g["go"] && g["titles"].as_array().unwrap().contains(&row["title"])
            });
            let Some(i) = found else { continue };
            unused.retain(|u| *u != (i, title.as_str()));
            for (field, list) in ["voices", "languages"].iter().zip([0, 1]) {
                let list = &groups[i]["now"][list];
                if list.as_array().unwrap().is_empty() {
                    row.remove(*field);
                } else {
                    row.insert((*field).into(), list.clone());
                }
            }
        }
    }
    assert!(
        unused.is_empty(),
        "{tracker}: лишнее в voices.json: {unused:?}"
    );
}

/// Озвучки и языки записи, по алфавиту (как в эталоне); поля нет — пусто.
fn fields(row: &Map<String, Value>) -> Value {
    let list = |k: &str| row.get(k).cloned().unwrap_or_else(|| Value::Array(vec![]));
    Value::Array(vec![list("voices"), list("languages")])
}
