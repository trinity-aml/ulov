//! Чтение: `json.Unmarshal` из Go в готовое значение, как делает `encoding/json`.
//!
//! Значение декодируется на месте: повтор ключа-объекта дописывает поля в
//! прежний объект, повтор массива — в прежние элементы (лишние отрезаются),
//! `null` у строки, числа и структуры ничего не меняет, а у указателя
//! (`Option`) и среза (`Vec`) — обнуляет. Имена полей — без учёта регистра
//! (`bytes.EqualFold`), неизвестные пропускаются. Неверный тип любого поля —
//! ошибка всего разбора. Негодные байты UTF-8 заменяются по одному на U+FFFD,
//! как у Go.
//!
//! Не как у Go: одиночный суррогат в `\u` у прочитанной строки — ошибка (Go
//! ставит U+FFFD), а вложенность глубже 10 000 в пропускаемом поле не
//! ошибка (у Go — ошибка всего разбора).

use std::borrow::Cow;

use serde::Deserialize;
use serde::de::{DeserializeSeed, Deserializer, Error as _, SeqAccess, Visitor};
use serde_json::value::RawValue;

/// Тип, который декодируется в уже существующее значение.
pub trait GoDecode: Default {
    fn go_decode<'de, D: Deserializer<'de>>(&mut self, d: D) -> Result<(), D::Error>;
}

/// Декодирование в `&mut T` через `next_value_seed`.
pub struct InPlace<'a, T>(pub &'a mut T);

impl<'de, T: GoDecode> DeserializeSeed<'de> for InPlace<'_, T> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        self.0.go_decode(d)
    }
}

/// `json.Unmarshal(body, &v)` в нулевое значение `T`.
pub fn unmarshal<T: GoDecode>(body: &[u8]) -> Result<T, serde_json::Error> {
    let text = go_lossy_utf8(body);
    let mut de = serde_json::Deserializer::from_str(&text);
    let mut out = T::default();
    out.go_decode(&mut de)?;
    de.end()?;
    Ok(out)
}

/// Байты как UTF-8; каждый негодный байт — U+FFFD (`utf8.DecodeRune`
/// отдаёт ошибку шириной в один байт). `String::from_utf8_lossy` заменяет
/// оборванную последовательность одним знаком, а не по байту.
pub fn go_lossy_utf8(mut b: &[u8]) -> Cow<'_, str> {
    if let Ok(s) = std::str::from_utf8(b) {
        return Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(b.len() + 8);
    loop {
        match std::str::from_utf8(b) {
            Ok(s) => {
                out.push_str(s);
                return Cow::Owned(out);
            }
            Err(e) => {
                let (good, rest) = b.split_at(e.valid_up_to());
                out.push_str(std::str::from_utf8(good).unwrap_or_default());
                out.push('\u{FFFD}');
                b = &rest[1..];
            }
        }
    }
}

/// Строка: `null` ничего не меняет, не строка — ошибка.
impl GoDecode for String {
    fn go_decode<'de, D: Deserializer<'de>>(&mut self, d: D) -> Result<(), D::Error> {
        if let Some(s) = Option::<String>::deserialize(d)? {
            *self = s;
        }
        Ok(())
    }
}

/// `int`/`int64`: литерал числа через `strconv.ParseInt` (`-0` — 0, дробь,
/// экспонента и переполнение — ошибка), `null` ничего не меняет, прочее —
/// ошибка. Нужен десериализатор serde_json: литерал берётся как есть.
impl GoDecode for i64 {
    fn go_decode<'de, D: Deserializer<'de>>(&mut self, d: D) -> Result<(), D::Error> {
        let raw = Box::<RawValue>::deserialize(d)?;
        let text = raw.get();
        if text == "null" {
            return Ok(());
        }
        if text.starts_with(|c: char| c == '-' || c.is_ascii_digit())
            && let Ok(n) = text.parse::<i64>()
        {
            *self = n;
            return Ok(());
        }
        Err(D::Error::custom(format!(
            "json: cannot unmarshal {text} into Go value of type int"
        )))
    }
}

/// Указатель: `null` — nil, иначе декодирование в прежнее значение (или в
/// новое нулевое).
impl<T: GoDecode> GoDecode for Option<T> {
    fn go_decode<'de, D: Deserializer<'de>>(&mut self, d: D) -> Result<(), D::Error> {
        struct V<'a, T>(&'a mut Option<T>);
        impl<'de, T: GoDecode> Visitor<'de> for V<'_, T> {
            type Value = ();
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a value or null")
            }
            fn visit_none<E>(self) -> Result<(), E> {
                *self.0 = None;
                Ok(())
            }
            fn visit_unit<E>(self) -> Result<(), E> {
                *self.0 = None;
                Ok(())
            }
            fn visit_some<D2: Deserializer<'de>>(self, d: D2) -> Result<(), D2::Error> {
                self.0.get_or_insert_with(T::default).go_decode(d)
            }
        }
        d.deserialize_option(V(self))
    }
}

/// Срез: `null` — nil, массив — в прежние элементы по порядку, новые — с
/// нулевых, лишние отрезаются (`decodeState.array`).
impl<T: GoDecode> GoDecode for Vec<T> {
    fn go_decode<'de, D: Deserializer<'de>>(&mut self, d: D) -> Result<(), D::Error> {
        struct V<'a, T>(&'a mut Vec<T>);
        impl<'de, T: GoDecode> Visitor<'de> for V<'_, T> {
            type Value = ();
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("an array or null")
            }
            fn visit_unit<E>(self) -> Result<(), E> {
                self.0.clear();
                Ok(())
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
                let v = self.0;
                let mut i = 0;
                loop {
                    let fresh = i >= v.len();
                    if fresh {
                        v.push(T::default());
                    }
                    if seq.next_element_seed(InPlace(&mut v[i]))?.is_none() {
                        if fresh {
                            v.pop();
                        }
                        break;
                    }
                    i += 1;
                }
                v.truncate(i);
                Ok(())
            }
        }
        d.deserialize_any(V(self))
    }
}

/// `bool`: `null` ничего не меняет, не `true`/`false` — ошибка.
impl GoDecode for bool {
    fn go_decode<'de, D: Deserializer<'de>>(&mut self, d: D) -> Result<(), D::Error> {
        if let Some(b) = Option::<bool>::deserialize(d)? {
            *self = b;
        }
        Ok(())
    }
}

/// `json.NewDecoder(r).Decode(&v)`: первое значение потока; что идёт после
/// него, Go не читает.
pub fn decode_first<T: GoDecode>(body: &[u8]) -> Result<T, serde_json::Error> {
    let text = go_lossy_utf8(body);
    let mut de = serde_json::Deserializer::from_str(&text);
    let mut out = T::default();
    out.go_decode(&mut de)?;
    Ok(out)
}

/// Структура Go: `go_decode_struct!(Тип, "что это", { "имя" => поле, … })`.
/// `null` ничего не меняет, не объект — ошибка. Вызывающему крейту нужна
/// зависимость `serde`.
#[macro_export]
macro_rules! go_decode_struct {
    ($ty:ty, $what:literal, { $($name:literal => $field:ident),* $(,)? }) => {
        impl $crate::gojson::GoDecode for $ty {
            fn go_decode<'de, D: serde::Deserializer<'de>>(
                &mut self,
                d: D,
            ) -> Result<(), D::Error> {
                struct V<'a>(&'a mut $ty);
                impl<'de> serde::de::Visitor<'de> for V<'_> {
                    type Value = ();
                    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                        f.write_str($what)
                    }
                    fn visit_unit<E>(self) -> Result<(), E> {
                        Ok(())
                    }
                    fn visit_map<A: serde::de::MapAccess<'de>>(
                        self,
                        mut map: A,
                    ) -> Result<(), A::Error> {
                        while let Some(key) = map.next_key::<String>()? {
                            $(
                                if $crate::gostr::equal_fold(&key, $name) {
                                    map.next_value_seed($crate::gojson::InPlace(&mut self.0.$field))?;
                                    continue;
                                }
                            )*
                            map.next_value::<serde::de::IgnoredAny>()?;
                        }
                        Ok(())
                    }
                }
                d.deserialize_any(V(self))
            }
        }
    };
}
