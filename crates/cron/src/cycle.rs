//! Страницы задач обхода и цикл `parsealltask` — порт `core/parseallcycle.go`,
//! `core/taskpages.go` и общей части `Task` парсеров jacred-go.
//!
//! Цикл отвечает на вопрос «какие страницы ещё не пройдены в этом обходе».
//! Раньше Go спрашивал «пройдена ли сегодня», и обход, прерванный до полуночи,
//! после полуночи начинался заново. Страница принадлежит циклу, который её
//! последним прошёл; цикл кончается, когда пройдены все страницы.
//!
//! Файлы те же, что у Go: `Data/temp/<трекер>_taskParse.json` (задачи) и
//! `Data/temp/<трекер>_parseAllCycle.json` (текущий цикл).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use ulov_filedb::gotime::{self, GoTime};

/// Сколько неудач подряд страница может стоить циклу, прежде чем он на ней
/// сдастся (`ParseAllFailBudget`).
pub const FAIL_BUDGET: i64 = 3;

/// Страница категории в задачах обхода (`Task` с `CycleFields`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Task {
    #[serde(rename = "updateTime", default)]
    pub update_time: String,
    #[serde(default)]
    pub page: i64,
    #[serde(
        rename = "parseAllCycleId",
        default,
        skip_serializing_if = "String::is_empty"
    )]
    pub cycle_id: String,
    #[serde(rename = "parseAllFailCount", default, skip_serializing_if = "is_zero")]
    pub fail_count: i64,
}

fn is_zero(n: &i64) -> bool {
    *n == 0
}

impl Task {
    pub fn new(page: i64) -> Task {
        Task {
            page,
            ..Task::default()
        }
    }

    /// `UpdatedToday`: `updateTime` — сегодняшняя дата (в зоне из самой строки).
    pub fn updated_today(&self) -> bool {
        let s = self.update_time.trim();
        if s.is_empty() {
            return false;
        }
        let Some((t, offset)) = gotime::parse_rfc3339_zoned(s) else {
            return false;
        };
        if t.is_zero() {
            return false;
        }
        let Some(date) = civil_date(t, offset) else {
            return false;
        };
        date == jiff::ZonedDateTime::now().date()
    }

    /// `MarkToday`: полночь сегодняшнего дня по местному времени, RFC 3339.
    pub fn mark_today(&mut self) {
        self.update_time = midnight_rfc3339(&jiff::tz::TimeZone::system());
    }

    /// `UpdatedToday(loc)` парсеров со своей зоной (torrentby — Asia/Jerusalem):
    /// `updateTime`, переведённое в `loc`, — сегодняшняя дата в `loc`. Строка
    /// без смещения читается в `loc` (`parseTaskTime`).
    pub fn updated_today_in(&self, loc: &jiff::tz::TimeZone) -> bool {
        let s = self.update_time.trim();
        if s.is_empty() || s.starts_with("0001-01-01") {
            return false;
        }
        let ts = match gotime::parse_rfc3339_zoned(s) {
            Some((t, _)) => jiff::Timestamp::from_nanosecond(t.unix_nanos()).ok(),
            None => civil_without_offset(s)
                .and_then(|dt| dt.to_zoned_datetime(loc.clone()).ok())
                .map(|z| z.timestamp()),
        };
        let Some(ts) = ts else {
            return false;
        };
        ts.to_zoned_datetime(loc.clone()).date()
            == jiff::Timestamp::now().to_zoned_datetime(loc.clone()).date()
    }

    /// `MarkToday(loc)`: полночь сегодняшнего дня в `loc`, RFC 3339.
    pub fn mark_today_in(&mut self, loc: &jiff::tz::TimeZone) {
        self.update_time = midnight_rfc3339(loc);
    }
}

/// `UpdatedToday` rutor и ultradox: `time.Parse` по RFC 3339, иначе по
/// `2006-01-02T15:04:05` (UTC); дата берётся в смещении самой строки и
/// сравнивается с сегодняшней датой `time.Local`. Пробелы не обрезаются: Go
/// проверяет на пустоту обрезанную строку, а разбирает исходную.
pub fn updated_today_go(task: &Task, local: &jiff::tz::TimeZone) -> bool {
    if task.update_time.trim().is_empty() {
        return false;
    }
    let Some((time, offset)) = gotime::parse_dotnet_time_zoned(&task.update_time) else {
        return false;
    };
    let (Ok(ts), Ok(offset)) = (
        jiff::Timestamp::from_nanosecond(time.unix_nanos()),
        jiff::tz::Offset::from_seconds(offset),
    ) else {
        return false;
    };
    ts.to_zoned_datetime(jiff::tz::TimeZone::fixed(offset))
        .date()
        == jiff::Timestamp::now()
            .to_zoned_datetime(local.clone())
            .date()
}

/// Раскладка Go `2006-01-02T15:04:05` (дробь секунд при разборе допустима).
fn civil_without_offset(s: &str) -> Option<jiff::civil::DateTime> {
    let b = s.as_bytes();
    let shape = b.len() >= 19
        && b[4] == b'-'
        && b[7] == b'-'
        && b[10] == b'T'
        && b[13] == b':'
        && b[16] == b':'
        && (b.len() == 19
            || (b[19] == b'.' && b.len() > 20 && b[20..].iter().all(u8::is_ascii_digit)));
    if !shape {
        return None;
    }
    s.parse().ok()
}

fn civil_date(t: GoTime, offset: i32) -> Option<jiff::civil::Date> {
    let ts = jiff::Timestamp::from_nanosecond(t.unix_nanos()).ok()?;
    let tz = jiff::tz::TimeZone::fixed(jiff::tz::Offset::from_seconds(offset).ok()?);
    Some(ts.to_zoned_datetime(tz).date())
}

/// `time.Date(y, m, d, 0, 0, 0, 0, loc).Format(time.RFC3339)` для сегодняшней
/// даты в `loc`.
fn midnight_rfc3339(loc: &jiff::tz::TimeZone) -> String {
    let now = jiff::Timestamp::now().to_zoned_datetime(loc.clone());
    let midnight = now.start_of_day().unwrap_or(now);
    let secs = midnight.offset().seconds();
    let zone = if secs == 0 {
        "Z".to_string()
    } else {
        let sign = if secs < 0 { '-' } else { '+' };
        let a = secs.abs();
        format!("{sign}{:02}:{:02}", a / 3600, a % 3600 / 60)
    };
    format!("{}{zone}", midnight.strftime("%Y-%m-%dT%H:%M:%S"))
}

/// Задачи трекера: категория → страницы.
pub type Tasks = BTreeMap<String, Vec<Task>>;

/// Задачи kinozal: категория → аргумент browse.php → страницы.
///
/// Пустой аргумент — отдельный план `parselatest`; годовые
/// аргументы обходит `parsealltask`.
pub type NestedTasks = BTreeMap<String, BTreeMap<String, Vec<Task>>>;

/// `<data>/temp/<трекер>_taskParse.json`.
pub fn tasks_path(data_dir: &Path, tracker: &str) -> PathBuf {
    data_dir
        .join("temp")
        .join(format!("{tracker}_taskParse.json"))
}

/// Задачи с диска. Нет файла — пусто; не разобрался — `None` (Go оставляет
/// задачи, что были в памяти).
pub fn load_tasks(path: &Path) -> Option<Tasks> {
    match std::fs::read(path) {
        Ok(b) => serde_json::from_slice(&b).ok(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(Tasks::new()),
        Err(_) => None,
    }
}

/// `saveTasksLocked`: `json.Marshal` карты — ключи по порядку, без отступов.
pub fn save_tasks(path: &Path, tasks: &Tasks) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let b = serde_json::to_vec(tasks).map_err(std::io::Error::other)?;
    std::fs::write(path, b)
}

/// Задачи с двумя ключами с диска. Семантика ошибок та же, что у
/// [`load_tasks`].
pub fn load_nested_tasks(path: &Path) -> Option<NestedTasks> {
    match std::fs::read(path) {
        Ok(b) => serde_json::from_slice(&b).ok(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(NestedTasks::new()),
        Err(_) => None,
    }
}

/// `saveTasksLocked` kinozal: компактный JSON, как `json.Marshal` (`&` в
/// ключах `&d=2026&t=1` — `\u0026`).
pub fn save_nested_tasks(path: &Path, tasks: &NestedTasks) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let s = serde_json::to_string(tasks).map_err(std::io::Error::other)?;
    std::fs::write(path, crate::gojson::escape_html(&s))
}

/// Задачи-список (selezen): `Data/temp/<трекер>_taskParse.json` — массив
/// страниц. Нет файла — пусто; не разобрался — `None`.
pub fn load_task_list(path: &Path) -> Option<Vec<Task>> {
    match std::fs::read(path) {
        Ok(b) => serde_json::from_slice::<Option<Vec<Task>>>(&b)
            .ok()
            .map(Option::unwrap_or_default),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(Vec::new()),
        Err(_) => None,
    }
}

/// `saveTasksLocked` задач-списка.
pub fn save_task_list(path: &Path, tasks: &[Task]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let b = serde_json::to_vec(tasks).map_err(std::io::Error::other)?;
    std::fs::write(path, b)
}

/// `PruneTaskPages`: убирает страницы за последней. `max_page` 0 — пейджер не
/// разобран, ничего не трогается. Возвращает число убранных.
pub fn prune_task_pages(tasks: &mut Vec<Task>, max_page: i64) -> usize {
    if max_page <= 0 || tasks.is_empty() {
        return 0;
    }
    let before = tasks.len();
    tasks.retain(|t| t.page <= max_page);
    before - tasks.len()
}

/// Один полный проход по задачам (`ParseAllCycle`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cycle {
    #[serde(rename = "cycleId")]
    pub cycle_id: String,
    #[serde(rename = "startedAt", default)]
    pub started_at: String,
    #[serde(
        rename = "mapFingerprint",
        default,
        skip_serializing_if = "String::is_empty"
    )]
    pub fingerprint: String,
    #[serde(rename = "mapCount", default, skip_serializing_if = "is_zero_usize")]
    pub map_count: usize,
}

fn is_zero_usize(n: &usize) -> bool {
    *n == 0
}

impl Cycle {
    /// `NewParseAllCycle`: id из времени и младших бит наносекунд.
    pub fn new(fingerprint: &str, map_count: usize) -> Cycle {
        let now = jiff::Timestamp::now();
        let utc = now.to_zoned_datetime(jiff::tz::TimeZone::UTC);
        let nanos = now.as_nanosecond();
        Cycle {
            cycle_id: format!("{}-{:04x}", utc.strftime("%Y%m%dT%H%M%S"), nanos & 0xffff),
            started_at: utc.strftime("%Y-%m-%dT%H:%M:%SZ").to_string(),
            fingerprint: fingerprint.to_string(),
            map_count,
        }
    }
}

/// `<data>/temp/<трекер>_parseAllCycle.json`.
pub fn cycle_path(data_dir: &Path, tracker: &str) -> PathBuf {
    data_dir
        .join("temp")
        .join(format!("{tracker}_parseAllCycle.json"))
}

/// `LoadParseAllCycle`: нет файла, не разобран или пустой id — `None`.
pub fn load_cycle(path: &Path) -> Option<Cycle> {
    let b = std::fs::read(path).ok()?;
    let c: Cycle = serde_json::from_slice(&b).ok()?;
    (!c.cycle_id.trim().is_empty()).then_some(c)
}

/// `SaveParseAllCycle`: `MarshalIndent` с двумя пробелами, через временный файл.
pub fn save_cycle(path: &Path, c: &Cycle) -> std::io::Result<()> {
    save_json(path, c)
}

pub(crate) fn save_json(path: &Path, c: &impl Serialize) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let b = serde_json::to_vec_pretty(c).map_err(std::io::Error::other)?;
    let tmp = path.with_file_name(format!(
        "{}.tmp",
        path.file_name().unwrap_or_default().to_string_lossy()
    ));
    std::fs::write(&tmp, b)?;
    std::fs::rename(tmp, path)
}

/// `MapFingerprint`: SHA-256 отсортированных ключей страниц через `\n`.
pub fn map_fingerprint(keys: &[String]) -> String {
    let mut sorted = keys.to_vec();
    sorted.sort();
    Sha256::digest(sorted.join("\n").as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// `PendingInCycle`: без цикла все страницы не пройдены.
pub fn pending_in_cycle(t: &Task, c: Option<&Cycle>) -> bool {
    match c {
        Some(c) if !c.cycle_id.trim().is_empty() => t.cycle_id != c.cycle_id,
        _ => true,
    }
}

/// `CycleSlotsFromMap`: страницы по категориям (по имени), внутри — по номеру
/// (сортировка устойчивая), и ключи `категория/страница` для отпечатка.
pub fn slots_from_map(tasks: &mut Tasks) -> (Vec<&mut Task>, Vec<String>) {
    let mut slots = Vec::new();
    let mut keys = Vec::new();
    for (cat, list) in tasks.iter_mut() {
        let mut items: Vec<&mut Task> = list.iter_mut().collect();
        items.sort_by_key(|t| t.page);
        for t in items {
            keys.push(format!("{cat}/{}", t.page));
            slots.push(t);
        }
    }
    (slots, keys)
}

/// `CycleSlotsFromNestedMap`: слоты по категории, аргументу и
/// номеру страницы. `include_arg` — часть контракта: слот, который
/// цикл посчитал, но обход не посещает, никогда не закроется.
pub fn slots_from_nested_map(
    tasks: &mut NestedTasks,
    include_arg: impl Fn(&str) -> bool,
) -> (Vec<&mut Task>, Vec<String>) {
    let mut slots = Vec::new();
    let mut keys = Vec::new();
    for (cat, by_arg) in tasks.iter_mut() {
        for (arg, list) in by_arg.iter_mut() {
            if !include_arg(arg) {
                continue;
            }
            let mut items: Vec<&mut Task> = list.iter_mut().collect();
            items.sort_by_key(|t| t.page);
            for t in items {
                keys.push(format!("{cat}/{arg}/{}", t.page));
                slots.push(t);
            }
        }
    }
    (slots, keys)
}

/// `BeginParseAllCycle` для задач-карты: цикл для полного обхода и сколько
/// страниц ему осталось.
///
/// При первом запуске (файла цикла нет) страницы, пройденные сегодня по старой
/// отметке даты, засчитываются новому циклу — иначе переход на циклы повторил
/// бы весь сегодняшний обход. `rotate_if_complete` — полный обход начинает
/// новый цикл, если текущий закончен; частичный присоединяется к текущему.
pub fn begin_cycle(path: &Path, tasks: &mut Tasks, rotate_if_complete: bool) -> (Cycle, usize) {
    begin_cycle_with(path, tasks, rotate_if_complete, Task::updated_today)
}

/// [`begin_cycle`] со своей проверкой «пройдена сегодня» — у парсеров, чьи
/// задачи живут в своей зоне ([`Task::updated_today_in`]).
pub fn begin_cycle_with(
    path: &Path,
    tasks: &mut Tasks,
    rotate_if_complete: bool,
    updated_today: impl Fn(&Task) -> bool,
) -> (Cycle, usize) {
    let (slots, keys) = slots_from_map(tasks);
    begin_slots(path, slots, &keys, rotate_if_complete, updated_today)
}

/// [`begin_cycle_with`] для двухуровневой карты kinozal.
pub fn begin_cycle_nested_with(
    path: &Path,
    tasks: &mut NestedTasks,
    rotate_if_complete: bool,
    include_arg: impl Fn(&str) -> bool,
    updated_today: impl Fn(&Task) -> bool,
) -> (Cycle, usize) {
    let (slots, keys) = slots_from_nested_map(tasks, include_arg);
    begin_slots(path, slots, &keys, rotate_if_complete, updated_today)
}

/// `CycleSlotsFromSlice`: задачи-список по номеру страницы (сортировка
/// устойчивая), ключи отпечатка — номера страниц.
pub fn slots_from_list(list: &mut [Task]) -> (Vec<&mut Task>, Vec<String>) {
    let mut slots: Vec<&mut Task> = list.iter_mut().collect();
    slots.sort_by_key(|t| t.page);
    let keys = slots.iter().map(|t| t.page.to_string()).collect();
    (slots, keys)
}

/// [`begin_cycle_with`] для задач-списка.
pub fn begin_cycle_list(
    path: &Path,
    list: &mut [Task],
    rotate_if_complete: bool,
    updated_today: impl Fn(&Task) -> bool,
) -> (Cycle, usize) {
    let (slots, keys) = slots_from_list(list);
    begin_slots(path, slots, &keys, rotate_if_complete, updated_today)
}

/// [`count_pending`] для задач-списка.
pub fn count_pending_list(list: &mut [Task], c: &Cycle) -> usize {
    list.iter().filter(|t| pending_in_cycle(t, Some(c))).count()
}

/// `BeginParseAllCycle` по готовым слотам. Это единственное место, где
/// известно, сколько страниц должен обход, поэтому отсюда его узнаёт и
/// сторож ([`crate::jobs`]).
fn begin_slots(
    path: &Path,
    slots: Vec<&mut Task>,
    keys: &[String],
    rotate_if_complete: bool,
    updated_today: impl Fn(&Task) -> bool,
) -> (Cycle, usize) {
    let (state, pending) = begin_slots_inner(path, slots, keys, rotate_if_complete, updated_today);
    crate::jobs::note_sweep_total(
        &crate::jobs::tracker_from_cycle_path(&path.to_string_lossy()),
        i64::try_from(pending).unwrap_or(i64::MAX),
    );
    (state, pending)
}

fn begin_slots_inner(
    path: &Path,
    mut slots: Vec<&mut Task>,
    keys: &[String],
    rotate_if_complete: bool,
    updated_today: impl Fn(&Task) -> bool,
) -> (Cycle, usize) {
    let fingerprint = map_fingerprint(keys);
    let count = |slots: &[&mut Task], c: &Cycle| {
        slots
            .iter()
            .filter(|t| pending_in_cycle(t, Some(c)))
            .count()
    };
    let Some(mut state) = load_cycle(path) else {
        let state = Cycle::new(&fingerprint, slots.len());
        for t in slots.iter_mut() {
            if updated_today(t) {
                t.cycle_id = state.cycle_id.clone();
            }
        }
        let _ = save_cycle(path, &state);
        let pending = count(&slots, &state);
        return (state, pending);
    };
    state.fingerprint = fingerprint.clone();
    state.map_count = slots.len();
    let mut pending = count(&slots, &state);
    if rotate_if_complete && pending == 0 && !slots.is_empty() {
        state = Cycle::new(&fingerprint, slots.len());
        pending = slots.len();
    }
    let _ = save_cycle(path, &state);
    (state, pending)
}

/// `NoteParseAllAttempt`: отмечает попытку и отвечает, закрыта ли страница в
/// этом цикле. Успех закрывает сразу, неудача — после [`FAIL_BUDGET`] подряд.
///
/// Каждая попытка — признак жизни для сторожа, закрытая страница — ход обхода.
pub fn note_attempt(tracker: &str, t: &mut Task, c: Option<&Cycle>, ok: bool) -> bool {
    let settled = note_attempt_inner(tracker, t, c, ok);
    crate::jobs::note_sweep_attempt(tracker, settled);
    settled
}

fn note_attempt_inner(tracker: &str, t: &mut Task, c: Option<&Cycle>, ok: bool) -> bool {
    let Some(c) = c else {
        return ok;
    };
    if ok {
        t.fail_count = 0;
        t.cycle_id = c.cycle_id.clone();
        return true;
    }
    t.fail_count += 1;
    if t.fail_count < FAIL_BUDGET {
        return false;
    }
    t.fail_count = 0;
    t.cycle_id = c.cycle_id.clone();
    tracing::info!(
        "{tracker}: parsealltask giving up on a page after {FAIL_BUDGET} consecutive failures"
    );
    true
}

/// `CountPendingInCycle` по задачам.
pub fn count_pending(tasks: &mut Tasks, c: &Cycle) -> usize {
    let (slots, _) = slots_from_map(tasks);
    slots
        .iter()
        .filter(|t| pending_in_cycle(t, Some(c)))
        .count()
}

/// [`count_pending`] для двухуровневой карты kinozal.
pub fn count_pending_nested(
    tasks: &mut NestedTasks,
    c: &Cycle,
    include_arg: impl Fn(&str) -> bool,
) -> usize {
    let (slots, _) = slots_from_nested_map(tasks, include_arg);
    slots
        .iter()
        .filter(|t| pending_in_cycle(t, Some(c)))
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tasks(pages: &[(&str, &[i64])]) -> Tasks {
        pages
            .iter()
            .map(|(c, p)| (c.to_string(), p.iter().map(|&n| Task::new(n)).collect()))
            .collect()
    }

    #[test]
    fn task_json_is_go_shape() {
        let mut t = tasks(&[("33", &[1, 0])]);
        t.get_mut("33").unwrap()[0].cycle_id = "c".into();
        t.get_mut("33").unwrap()[0].fail_count = 2;
        assert_eq!(
            serde_json::to_string(&t).unwrap(),
            r#"{"33":[{"updateTime":"","page":1,"parseAllCycleId":"c","parseAllFailCount":2},{"updateTime":"","page":0}]}"#
        );
        let back: Tasks = serde_json::from_str(r#"{"33":[{"page":3,"extra":1}]}"#).unwrap();
        assert_eq!(back["33"][0], Task::new(3));
    }

    #[test]
    fn mark_today_is_today() {
        let mut t = Task::default();
        assert!(!t.updated_today());
        t.mark_today();
        assert!(t.updated_today(), "{}", t.update_time);
        assert!(t.update_time.contains("T00:00:00"));
        t.update_time = "2001-01-01T00:00:00Z".into();
        assert!(!t.updated_today());
    }

    #[test]
    fn today_in_a_zone() {
        let far = jiff::tz::TimeZone::fixed(jiff::tz::offset(14));
        let behind = jiff::tz::TimeZone::fixed(jiff::tz::offset(-12));
        let mut t = Task::default();
        t.mark_today_in(&far);
        assert!(
            t.update_time.ends_with("T00:00:00+14:00"),
            "{}",
            t.update_time
        );
        assert!(t.updated_today_in(&far));
        // Строка со смещением сначала переводится в зону, и только потом
        // берётся дата. Моменты — от «сегодня» в −12, записанные в +14: там
        // у них другая дата, так что дата из самой строки дала бы обратный
        // ответ. От часа запуска проверка не зависит: «полночь в +14 — это
        // вчера в −12» неверно в первые два часа суток по +14.
        let today = jiff::Timestamp::now()
            .to_zoned_datetime(behind.clone())
            .date();
        let in_far = |date: jiff::civil::Date, hour: i8| {
            let at = date
                .at(hour, 0, 0, 0)
                .to_zoned_datetime(behind.clone())
                .unwrap()
                .timestamp();
            gotime::format_rfc3339_nano_at(GoTime::from_unix(at.as_second(), 0), 14 * 3600)
        };
        t.update_time = in_far(today, 23);
        assert!(
            t.update_time.ends_with("T01:00:00+14:00"),
            "{}",
            t.update_time
        );
        assert!(t.updated_today_in(&behind));
        t.update_time = in_far(today.yesterday().unwrap(), 23);
        assert!(!t.updated_today_in(&behind));
        // Без смещения строка читается в зоне.
        t.update_time = format!("{today}T12:00:00");
        assert!(t.updated_today_in(&behind));
        t.update_time = format!("{today}T12:00:00.5");
        assert!(t.updated_today_in(&behind));
        t.update_time = format!("{today} 12:00:00");
        assert!(!t.updated_today_in(&behind));
        t.update_time = "0001-01-01T00:00:00Z".into();
        assert!(!t.updated_today_in(&behind));
    }

    #[test]
    fn cycle_settles_rotates_and_survives_reload() {
        let dir = tempfile::tempdir().unwrap();
        let path = cycle_path(dir.path(), "x");
        let mut t = tasks(&[("b", &[1, 0]), ("a", &[0])]);
        t.get_mut("b").unwrap()[0].mark_today();
        let (c, pending) = begin_cycle(&path, &mut t, true);
        // Первый запуск: сегодняшняя страница засчитана новому циклу.
        assert_eq!(pending, 2);
        assert_eq!(t["b"][0].cycle_id, c.cycle_id);
        assert_eq!(c.map_count, 3);
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(saved.starts_with("{\n  \"cycleId\": "), "{saved}");

        // Неудача тратит бюджет, третья подряд закрывает страницу.
        let p = &mut t.get_mut("a").unwrap()[0];
        assert!(!note_attempt("x", p, Some(&c), false));
        assert!(!note_attempt("x", p, Some(&c), false));
        assert!(note_attempt("x", p, Some(&c), false));
        assert_eq!(p.fail_count, 0);
        assert!(note_attempt(
            "x",
            &mut t.get_mut("b").unwrap()[1],
            Some(&c),
            true
        ));
        assert_eq!(count_pending(&mut t, &c), 0);

        // Цикл закончен: полный обход начинает новый, частичный — нет.
        let (same, pending) = begin_cycle(&path, &mut t, false);
        assert_eq!((same.cycle_id.as_str(), pending), (c.cycle_id.as_str(), 0));
        let (next, pending) = begin_cycle(&path, &mut t, true);
        assert_ne!(next.cycle_id, c.cycle_id);
        assert_eq!(pending, 3);
    }

    #[test]
    fn fingerprint_ignores_order() {
        let a = map_fingerprint(&["b/1".into(), "a/0".into()]);
        assert_eq!(a, map_fingerprint(&["a/0".into(), "b/1".into()]));
        assert_eq!(a.len(), 64);
    }

    #[test]
    fn prune_keeps_unparsed_pager() {
        let mut list: Vec<Task> = (0..5).map(Task::new).collect();
        assert_eq!(prune_task_pages(&mut list, 0), 0);
        assert_eq!(prune_task_pages(&mut list, 2), 2);
        assert_eq!(list.len(), 3);
    }
}
