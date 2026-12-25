//! Конфиг Ulov: `init.yaml`. Совместим с jacred-go (`app/`) по формату файла,
//! по JSON-форме для `/admin/config` и по тексту предупреждений.

mod edit;
mod parse;
mod perm;
mod types;
mod write;

use std::io;
use std::path::Path;

use serde_json::{Map, Value};

pub use edit::{save_tracker_host, with_tracker_host};
pub use parse::{go_quote, parse_into};
pub use perm::{UnixMode, set_unix_mode};
pub use types::{
    Config, Evercache, FlareSolverrGoConfig, LoginSettings, ProxySettings, TorznabSettings,
    TrackerSettings, Trackers, TracksIntervalConfig,
};
pub use write::marshal_yaml;

/// Разбирает текст init.yaml поверх конфига по умолчанию.
/// Возвращает конфиг и предупреждения о нечитаемых значениях.
pub fn parse(text: &str) -> (Config, Vec<String>) {
    let mut cfg = Config::defaults();
    let warnings = parse_into(text, &mut cfg);
    (cfg, warnings)
}

/// Результат [`load_config`].
#[derive(Debug)]
pub struct Loaded {
    pub config: Config,
    /// Предупреждения разбора, по одному на строку лога.
    pub warnings: Vec<String>,
    /// Файла не было, и на его месте записан конфиг по умолчанию.
    pub wrote_default: bool,
}

/// Читает init.yaml поверх конфига по умолчанию — jacred-go `LoadConfig`.
///
/// Если файла нет, записывает на его место конфиг по умолчанию и возвращает его:
/// первый запуск не должен падать. Прочие ошибки чтения и записи возвращаются.
pub fn load_config(path: impl AsRef<Path>) -> io::Result<Loaded> {
    let path = path.as_ref();
    match std::fs::read(path) {
        Ok(bytes) => {
            let (config, warnings) = parse(&String::from_utf8_lossy(&bytes));
            Ok(Loaded {
                config,
                warnings,
                wrote_default: false,
            })
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let config = Config::defaults();
            std::fs::write(path, marshal_yaml(&config)).map_err(|we| {
                io::Error::new(
                    we.kind(),
                    format!("create default {}: {we}", path.display()),
                )
            })?;
            Ok(Loaded {
                config,
                warnings: Vec::new(),
                wrote_default: true,
            })
        }
        Err(e) => Err(e),
    }
}

impl Config {
    /// Накладывает JSON из `/settings` на текущий конфиг, как `json.Unmarshal` в
    /// jacred-go: ключи, которых нет в JSON, сохраняют значения, поэтому форма
    /// может показывать не все поля. При ошибке конфиг не меняется.
    ///
    /// Как в Go: `null` для обычного поля ничего не меняет, для списка — очищает
    /// его, для `flaresolverr_go.headless` — сбрасывает в «по умолчанию»;
    /// неизвестные ключи игнорируются. Список принимает длину присланного, но
    /// объекты в нём накладываются на прежние элементы с тем же индексом, а не
    /// заменяют их: так `json.Unmarshal` в Go переиспользует элементы среза
    /// (проверено golden-тестом на `globalproxy`).
    pub fn overlay_json(&mut self, body: &[u8]) -> Result<(), serde_json::Error> {
        let patch: Patch = serde_json::from_slice(&go_lossy_utf8(body))?;
        let patch = match patch {
            Patch::Null => return Ok(()),
            Patch::Obj(entries) => entries,
            other => {
                // Ошибка типа — та же, что дал бы разбор не-объекта в Config.
                return serde_json::from_value::<Config>(other.into_value()).map(|_| ());
            }
        };
        let template = key_template();
        let mut merged = serde_json::to_value(&*self)?;
        if let Value::Object(target) = &mut merged {
            merge_object(target, patch, Some(&template));
        }
        *self = serde_json::from_value(merged)?;
        Ok(())
    }
}

/// Поля, для которых `null` означает «сбросить», а не «не трогать»: указатели в Go.
const NULLABLE_FIELDS: &[&str] = &["headless"];

/// JSON запроса, как его видит `json.Unmarshal`: ключи объекта по порядку и с
/// повторами (каждый повтор накладывается снова).
enum Patch {
    Null,
    Leaf(Value),
    Arr(Vec<Patch>),
    Obj(Vec<(String, Patch)>),
}

impl<'de> serde::Deserialize<'de> for Patch {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> serde::de::Visitor<'de> for V {
            type Value = Patch;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("JSON")
            }
            fn visit_unit<E>(self) -> Result<Patch, E> {
                Ok(Patch::Null)
            }
            fn visit_none<E>(self) -> Result<Patch, E> {
                Ok(Patch::Null)
            }
            fn visit_bool<E>(self, v: bool) -> Result<Patch, E> {
                Ok(Patch::Leaf(Value::Bool(v)))
            }
            fn visit_i64<E>(self, v: i64) -> Result<Patch, E> {
                Ok(Patch::Leaf(Value::from(v)))
            }
            fn visit_u64<E>(self, v: u64) -> Result<Patch, E> {
                Ok(Patch::Leaf(Value::from(v)))
            }
            fn visit_f64<E>(self, v: f64) -> Result<Patch, E> {
                Ok(Patch::Leaf(Value::from(v)))
            }
            fn visit_str<E>(self, v: &str) -> Result<Patch, E> {
                Ok(Patch::Leaf(Value::String(v.to_string())))
            }
            fn visit_string<E>(self, v: String) -> Result<Patch, E> {
                Ok(Patch::Leaf(Value::String(v)))
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut a: A) -> Result<Patch, A::Error> {
                let mut out = Vec::new();
                while let Some(v) = a.next_element()? {
                    out.push(v);
                }
                Ok(Patch::Arr(out))
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(self, mut a: A) -> Result<Patch, A::Error> {
                let mut out = Vec::new();
                while let Some(kv) = a.next_entry()? {
                    out.push(kv);
                }
                Ok(Patch::Obj(out))
            }
        }
        d.deserialize_any(V)
    }
}

impl Patch {
    /// Значение как есть; у повторов ключа остаётся последний.
    fn into_value(self) -> Value {
        match self {
            Patch::Null => Value::Null,
            Patch::Leaf(v) => v,
            Patch::Arr(a) => Value::Array(a.into_iter().map(Patch::into_value).collect()),
            Patch::Obj(o) => {
                Value::Object(o.into_iter().map(|(k, v)| (k, v.into_value())).collect())
            }
        }
    }
}

/// Негодные байты UTF-8 — по U+FFFD на каждый, как у декодера строк
/// `encoding/json`. Вне строки такой байт и так синтаксическая ошибка.
fn go_lossy_utf8(b: &[u8]) -> std::borrow::Cow<'_, [u8]> {
    if std::str::from_utf8(b).is_ok() {
        return std::borrow::Cow::Borrowed(b);
    }
    let mut out = Vec::with_capacity(b.len() + 8);
    let mut rest = b;
    loop {
        match std::str::from_utf8(rest) {
            Ok(s) => {
                out.extend_from_slice(s.as_bytes());
                break;
            }
            Err(e) => {
                let good = e.valid_up_to();
                out.extend_from_slice(&rest[..good]);
                let bad = e.error_len().unwrap_or(rest.len() - good);
                for _ in 0..bad {
                    out.extend_from_slice("\u{fffd}".as_bytes());
                }
                rest = &rest[good + bad..];
            }
        }
    }
    std::borrow::Cow::Owned(out)
}

/// Все JSON-ключи конфига, в том числе `omitempty`, которых нет в JSON пустого
/// значения: по ним имена из запроса сводятся к настоящим без учёта регистра.
/// У списков — один элемент, образец для элементов.
fn key_template() -> Value {
    let mut c = Config::defaults();
    let s = || "x".to_string();
    c.api_key = s();
    c.dev_key = s();
    c.sync_api = s();
    c.sync_trackers = vec![String::new()];
    c.disable_trackers = vec![String::new()];
    c.global_proxy = vec![ProxySettings {
        list: vec![String::new()],
        ..Default::default()
    }];
    let f = &mut c.flaresolverr_go;
    f.max_concurrent_solves = 1;
    f.browser_backend = s();
    f.browser_path = s();
    f.driver_path = s();
    f.headless = Some(true);
    f.chrome_version = s();
    for name in Trackers::NAMES {
        if let Some(t) = c.trackers.get_mut(name) {
            t.alias = s();
            t.cookie = s();
            t.insecure_skip_verify = true;
            t.fetch_mode = s();
            t.user_agent = s();
        }
    }
    serde_json::to_value(&c).expect("конфиг пишется в JSON")
}

/// `foldName` из `encoding/json`: ASCII без регистра, `ſ` — `S`, знак Кельвина — `K`.
fn fold(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '\u{17f}' => 'S',
            '\u{212a}' => 'K',
            c => c.to_ascii_uppercase(),
        })
        .collect()
}

/// Имя поля, к которому `json.Unmarshal` отнесёт ключ: точное совпадение, иначе
/// без учёта регистра. Неизвестный ключ остаётся как есть (и игнорируется).
fn canonical_key(k: &str, target: &Map<String, Value>, tmpl: Option<&Value>) -> String {
    let tmpl = tmpl.and_then(Value::as_object);
    if target.contains_key(k) || tmpl.is_some_and(|t| t.contains_key(k)) {
        return k.to_string();
    }
    let f = fold(k);
    tmpl.into_iter()
        .flat_map(|t| t.keys())
        .chain(target.keys())
        .find(|name| fold(name) == f)
        .cloned()
        .unwrap_or_else(|| k.to_string())
}

/// Нулевое значение типа по образцу: так `json.Unmarshal` заводит новый
/// элемент среза.
fn zero_like(tmpl: Option<&Value>) -> Value {
    match tmpl {
        Some(Value::Object(_)) => Value::Object(Map::new()),
        Some(Value::String(_)) => Value::String(String::new()),
        Some(Value::Bool(_)) => Value::Bool(false),
        Some(Value::Number(_)) => Value::from(0),
        Some(Value::Array(_)) => Value::Array(Vec::new()),
        _ => Value::Null,
    }
}

fn merge_object(
    target: &mut Map<String, Value>,
    patch: Vec<(String, Patch)>,
    tmpl: Option<&Value>,
) {
    for (k, v) in patch {
        let k = canonical_key(&k, target, tmpl);
        let sub = tmpl.and_then(|t| t.get(&k));
        match (target.get_mut(&k), v) {
            (Some(Value::Array(arr)), Patch::Null) => arr.clear(),
            (Some(_), Patch::Null) if NULLABLE_FIELDS.contains(&k.as_str()) => {
                target.insert(k, Value::Null);
            }
            // `null` у строки, числа, структуры — ничего; у пустого поля
            // `omitempty`, которого нет в JSON, — тоже.
            (_, Patch::Null) => {}
            (Some(Value::Object(t)), Patch::Obj(p)) => merge_object(t, p, sub),
            (Some(Value::Array(t)), Patch::Arr(p)) => merge_array(t, p, element_template(sub)),
            (None, Patch::Obj(p)) if matches!(sub, Some(Value::Object(_))) => {
                let mut t = Map::new();
                merge_object(&mut t, p, sub);
                target.insert(k, Value::Object(t));
            }
            (None, Patch::Arr(p)) if matches!(sub, Some(Value::Array(_))) => {
                let mut t = Vec::new();
                merge_array(&mut t, p, element_template(sub));
                target.insert(k, Value::Array(t));
            }
            (_, v) => {
                target.insert(k, v.into_value());
            }
        }
    }
}

fn element_template(tmpl: Option<&Value>) -> Option<&Value> {
    tmpl.and_then(Value::as_array).and_then(|a| a.first())
}

fn merge_array(target: &mut Vec<Value>, patch: Vec<Patch>, tmpl: Option<&Value>) {
    let len = patch.len();
    for (i, v) in patch.into_iter().enumerate() {
        if i >= target.len() {
            target.push(zero_like(tmpl));
        }
        match (&mut target[i], v) {
            // `null` у элемента-структуры или строки — ничего.
            (_, Patch::Null) => {}
            (Value::Object(t), Patch::Obj(p)) => merge_object(t, p, tmpl),
            (Value::Array(t), Patch::Arr(p)) => merge_array(t, p, element_template(tmpl)),
            (slot, v) => *slot = v.into_value(),
        }
    }
    target.truncate(len);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Каждое поле `omitempty` должно быть заполнено в [`key_template`], иначе
    /// его имя в другом регистре не узнается, пока поле пусто.
    #[test]
    fn key_template_fills_every_omitempty_field() {
        let fields = include_str!("types.rs")
            .lines()
            .filter(|l| {
                l.trim_start().starts_with("#[serde") || l.trim_start().starts_with("skip_")
            })
            .filter(|l| l.contains("skip_serializing_if"))
            .count();
        let tmpl = key_template();
        let tracker = &tmpl["Rutor"];
        let present = [
            "apikey",
            "devkey",
            "syncapi",
            "synctrackers",
            "disable_trackers",
        ]
        .iter()
        .filter(|k| tmpl.get(**k).is_some())
        .count()
            + [
                "alias",
                "cookie",
                "insecureSkipVerify",
                "fetchmode",
                "useragent",
            ]
            .iter()
            .filter(|k| tracker.get(**k).is_some())
            .count()
            + tmpl["flaresolverr_go"].as_object().unwrap().len();
        assert_eq!(
            fields, 16,
            "новое поле omitempty: заполните его в key_template"
        );
        assert_eq!(present, fields);
    }

    #[test]
    fn keys_fold_like_go() {
        let mut c = Config::defaults();
        c.disable_trackers = vec!["a".into()];
        c.overlay_json(
            "{\"\u{17f}CHEDULER\":true,\"\u{212a}inozal\":{\"COOKIE\":\"x\"},\"Disable_Trackers\":[null,null]}"
                .as_bytes(),
        )
        .unwrap();
        assert!(c.scheduler);
        assert_eq!(c.trackers.get("Kinozal").unwrap().cookie, "x");
        assert_eq!(c.disable_trackers, ["a", ""]);
    }
}
