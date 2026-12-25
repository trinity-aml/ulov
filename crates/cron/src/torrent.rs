//! Magnet из файла `.torrent` — порт `core/torrent_bencode.go`.
//!
//! Разбирается только корневой словарь: `announce`, `announce-list` и сырые
//! байты `info`, от которых считается SHA-1. Отличие от Go: вложенность
//! пропускаемых значений обходится без рекурсии. В Go глубоко вложенный файл
//! из одних `l` растит стек горутины, а здесь переполнил бы стек потока.

use sha1::{Digest, Sha1};

use ulov_filedb::gourl::{query_escape, query_unescape};

/// `TorrentBytesToMagnetErr`: magnet с `dn` и трекерами из файла.
pub fn torrent_to_magnet(data: &[u8]) -> Result<String, String> {
    let (info, name, announces) = parse_torrent_meta(data)?;
    if info.is_empty() {
        return Err("no info dict found".into());
    }
    Ok(build_magnet(&sha1_hex(info), name, &announces))
}

/// `TorrentBytesToMagnetNoTrackersErr`: без трекеров. Для файлов, скачанных
/// под учётной записью: в адресе трекера бывает личный ключ (passkey), а
/// magnet раздаётся всем клиентам поиска и `/sync`.
pub fn torrent_to_magnet_no_trackers(data: &[u8]) -> Result<String, String> {
    let (info, name, _) = parse_torrent_meta(data)?;
    if info.is_empty() {
        return Err("no info dict found".into());
    }
    Ok(build_magnet(&sha1_hex(info), name, &[]))
}

/// С трекерами, но без анонсов с личным ключом: остаются адреса без запроса,
/// в пути которых нет 16 и больше букв и цифр подряд.
pub fn torrent_to_magnet_public_trackers(data: &[u8]) -> Result<String, String> {
    let (info, name, mut announces) = parse_torrent_meta(data)?;
    if info.is_empty() {
        return Err("no info dict found".into());
    }
    announces.retain(|a| !is_personal(a));
    Ok(build_magnet(&sha1_hex(info), name, &announces))
}

fn is_personal(announce: &[u8]) -> bool {
    let path = announce
        .splitn(4, |b| *b == b'/')
        .nth(3)
        .unwrap_or_default();
    announce.contains(&b'?')
        || path
            .split(|b| !b.is_ascii_alphanumeric())
            .any(|w| w.len() >= 16)
}

/// Готовый magnet без анонсов с личным ключом (правило то же). Остальное — как
/// было.
pub fn without_personal_trackers(magnet: &str) -> String {
    magnet
        .split('&')
        .filter(|part| {
            let Some(announce) = part.strip_prefix("tr=") else {
                return true;
            };
            !is_personal(&query_unescape(announce).unwrap_or_else(|| announce.into()))
        })
        .collect::<Vec<_>>()
        .join("&")
}

fn sha1_hex(b: &[u8]) -> String {
    Sha1::digest(b).iter().map(|x| format!("{x:02x}")).collect()
}

/// `buildTorrentMagnet`: трекеры без повторов и по возрастанию байтов.
fn build_magnet(hash: &str, name: &[u8], announces: &[&[u8]]) -> String {
    let mut out = format!("magnet:?xt=urn:btih:{}", hash.trim().to_ascii_lowercase());
    if !trim_space(name).is_empty() {
        out.push_str("&dn=");
        out.push_str(&query_escape(name));
    }
    let mut uniq: Vec<&[u8]> = Vec::new();
    for tr in announces {
        let tr = trim_space(tr);
        if !tr.is_empty() && !uniq.contains(&tr) {
            uniq.push(tr);
        }
    }
    uniq.sort();
    for tr in uniq {
        out.push_str("&tr=");
        out.push_str(&query_escape(tr));
    }
    out
}

/// `strings.TrimSpace` над байтами: пробелы Unicode по краям; негодный UTF-8
/// пробелом не считается.
fn trim_space(b: &[u8]) -> &[u8] {
    let mut start = 0;
    for chunk in b.utf8_chunks() {
        let v = chunk.valid();
        let t = v.trim_start();
        start += v.len() - t.len();
        if !t.is_empty() || !chunk.invalid().is_empty() {
            break;
        }
    }
    let b = &b[start..];
    let (mut end, mut pos) = (0, 0);
    for chunk in b.utf8_chunks() {
        let v = chunk.valid();
        let t = v.trim_end();
        if !t.is_empty() {
            end = pos + t.len();
        }
        pos += v.len();
        if !chunk.invalid().is_empty() {
            pos += chunk.invalid().len();
            end = pos;
        }
    }
    &b[..end]
}

type Meta<'a> = (&'a [u8], &'a [u8], Vec<&'a [u8]>);

fn parse_torrent_meta(data: &[u8]) -> Result<Meta<'_>, String> {
    let mut p = Parser { b: data, i: 0 };
    if data.is_empty() || p.peek() != b'd' {
        return Err("torrent root is not dict".into());
    }
    p.i += 1;
    let mut info: &[u8] = &[];
    let mut announces = Vec::new();
    while p.i < data.len() && p.peek() != b'e' {
        let key = p.parse_bytes()?;
        match key {
            b"announce" => announces.push(p.parse_bytes()?),
            b"announce-list" => announces.extend(p.parse_announce_list()?),
            b"info" => {
                let start = p.i;
                p.skip_value()?;
                info = &data[start..p.i];
            }
            _ => p.skip_value()?,
        }
    }
    if p.i >= data.len() || p.peek() != b'e' {
        return Err("unterminated root dict".into());
    }
    Ok((info, name_from_info(info), announces))
}

/// `torrentNameFromInfo`: первое `name` в словаре `info`; при ошибке — пусто.
fn name_from_info(info: &[u8]) -> &[u8] {
    let mut p = Parser { b: info, i: 0 };
    if p.peek() != b'd' {
        return &[];
    }
    p.i += 1;
    while p.i < info.len() && p.peek() != b'e' {
        let Ok(key) = p.parse_bytes() else {
            return &[];
        };
        if key == b"name" {
            return p.parse_bytes().unwrap_or(&[]);
        }
        if p.skip_value().is_err() {
            return &[];
        }
    }
    &[]
}

struct Parser<'a> {
    b: &'a [u8],
    i: usize,
}

#[derive(Clone, Copy)]
enum Frame {
    List,
    Dict,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> u8 {
        self.b.get(self.i).copied().unwrap_or(0)
    }

    fn parse_bytes(&mut self) -> Result<&'a [u8], String> {
        let start = self.i;
        while self.i < self.b.len() && self.b[self.i] != b':' {
            if !self.b[self.i].is_ascii_digit() {
                return Err("invalid byte string length".into());
            }
            self.i += 1;
        }
        if self.i >= self.b.len() {
            return Err("byte string missing colon".into());
        }
        let n: usize = std::str::from_utf8(&self.b[start..self.i])
            .ok()
            .and_then(|s| s.parse().ok())
            .filter(|n| *n <= i64::MAX as usize)
            .ok_or("bad byte string length")?;
        self.i += 1;
        let end = self
            .i
            .checked_add(n)
            .filter(|e| *e <= self.b.len())
            .ok_or("byte string overflow")?;
        let v = &self.b[self.i..end];
        self.i = end;
        Ok(v)
    }

    /// Строка, а значение другого вида пропускается: в старых файлах korsars
    /// вместо пустого уровня трекеров стоит словарь `de`, и Go из-за него
    /// отвергает весь файл.
    fn bytes_or_skip(&mut self) -> Result<Option<&'a [u8]>, String> {
        if matches!(self.peek(), b'd' | b'l' | b'i') {
            self.skip_value()?;
            return Ok(None);
        }
        self.parse_bytes().map(Some)
    }

    fn parse_announce_list(&mut self) -> Result<Vec<&'a [u8]>, String> {
        if self.peek() != b'l' {
            // Бывает пустая строка `0:` вместо списка — пропускается.
            self.skip_value()?;
            return Ok(Vec::new());
        }
        self.i += 1;
        let mut out = Vec::new();
        while self.i < self.b.len() && self.peek() != b'e' {
            if self.peek() == b'l' {
                self.i += 1;
                while self.i < self.b.len() && self.peek() != b'e' {
                    out.extend(self.bytes_or_skip()?);
                }
                if self.i >= self.b.len() {
                    return Err("unterminated nested announce-list".into());
                }
                self.i += 1;
                continue;
            }
            out.extend(self.bytes_or_skip()?);
        }
        if self.i >= self.b.len() {
            return Err("unterminated announce-list".into());
        }
        self.i += 1;
        Ok(out)
    }

    /// `skipValue` без рекурсии: открытые списки и словари — на своём стеке.
    fn skip_value(&mut self) -> Result<(), String> {
        let mut stack: Vec<Frame> = Vec::new();
        'value: loop {
            if self.i >= self.b.len() {
                return Err("unexpected eof".into());
            }
            match self.peek() {
                b'0'..=b'9' => {
                    self.parse_bytes()?;
                }
                b'i' => {
                    self.i += 1;
                    while self.i < self.b.len() && self.b[self.i] != b'e' {
                        self.i += 1;
                    }
                    if self.i >= self.b.len() {
                        return Err("unterminated int".into());
                    }
                    self.i += 1;
                }
                b'l' => {
                    self.i += 1;
                    stack.push(Frame::List);
                }
                b'd' => {
                    self.i += 1;
                    stack.push(Frame::Dict);
                }
                _ => return Err("invalid bencode token".into()),
            }
            loop {
                let Some(&top) = stack.last() else {
                    return Ok(());
                };
                if self.i < self.b.len() && self.peek() != b'e' {
                    if let Frame::Dict = top {
                        self.parse_bytes()?;
                    }
                    continue 'value;
                }
                if self.i >= self.b.len() {
                    return Err(match top {
                        Frame::List => "unterminated list",
                        Frame::Dict => "unterminated dict",
                    }
                    .into());
                }
                self.i += 1;
                stack.pop();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bs(s: &str) -> String {
        format!("{}:{s}", s.len())
    }

    #[test]
    fn magnet_from_info_name_and_trackers() {
        let info = format!("d6:lengthi5e{}{}e", bs("name"), bs("Матрица 1"));
        let data = format!(
            "d{}{}{}ll{}{}el{}ee{}{}e",
            bs("announce"),
            bs("http://b/annc"),
            bs("announce-list"),
            bs(" http://b/annc "),
            bs("udp://a:80/x?k="),
            bs("http://a"),
            bs("info"),
            info
        );
        let m = torrent_to_magnet(data.as_bytes()).unwrap();
        let hash = sha1_hex(info.as_bytes());
        assert_eq!(
            m,
            format!(
                "magnet:?xt=urn:btih:{hash}&dn=%D0%9C%D0%B0%D1%82%D1%80%D0%B8%D1%86%D0%B0+1&tr=http%3A%2F%2Fa&tr=http%3A%2F%2Fb%2Fannc&tr=udp%3A%2F%2Fa%3A80%2Fx%3Fk%3D"
            )
        );
        let bare = torrent_to_magnet_no_trackers(data.as_bytes()).unwrap();
        assert_eq!(bare.split('&').count(), 2);
    }

    #[test]
    fn personal_announces_are_dropped() {
        let list = [
            "https://tr.example/announce.php",
            "https://tr.example/announce.php?passkey=1",
            "http://tr.example/0123456789abcdef/announce",
            "http://averylongtrackerhostname.example/ann/123456789012345",
        ];
        let tiers: String = list.iter().map(|u| format!("l{}e", bs(u))).collect();
        let torrent = format!(
            "d8:announce{}13:announce-listl{tiers}e4:infod4:name1:xee",
            bs(list[1])
        );
        let magnet = torrent_to_magnet_public_trackers(torrent.as_bytes()).unwrap();
        let (_, trackers) = magnet.split_once("&dn=x").unwrap();
        assert_eq!(
            trackers,
            format!(
                "&tr={}&tr={}",
                query_escape(list[3].as_bytes()),
                query_escape(list[0].as_bytes())
            )
        );
        assert!(torrent_to_magnet_public_trackers(b"de").is_err());
    }

    #[test]
    fn personal_announces_leave_a_ready_magnet() {
        let f = without_personal_trackers;
        let hash = "magnet:?xt=urn:btih:ab";
        let key = "&tr=http%3A%2F%2Fkorsars.pro%2Fbt%2Fannounce.php%3Fuk%3Dabc";
        let raw = "&tr=http://a.example/0123456789abcdef/announce&tr=udp://a.example/ann?uk=1";
        // Негодные `%`-коды: адрес читается как есть.
        let broken = "&tr=http://a.example/%zz?uk=1";
        assert_eq!(
            f(&format!("{hash}{key}{raw}&dn=x%3Fy{broken}")),
            format!("{hash}&dn=x%3Fy")
        );
        let public = format!("{hash}&dn=x?&tr=udp%3A%2F%2Fopentor.net%3A6969&tr=&xl=1");
        assert_eq!(f(&public), public);
        assert_eq!(f(""), "");
    }

    #[test]
    fn odd_values_in_the_announce_list_are_skipped() {
        let magnet = |list: &str| {
            torrent_to_magnet(format!("d13:announce-list{list}4:infod4:name1:xee").as_bytes())
                .map(|m| m.split("&tr=").skip(1).collect::<Vec<_>>().join(" "))
        };
        // Как в файлах korsars 2016 года: `de` между уровнями.
        assert_eq!(
            magnet("ll3:a:1ede3:b:2l3:c:3ee").unwrap(),
            "a%3A1 b%3A2 c%3A3"
        );
        assert_eq!(magnet("li1el3:a:1i2edelee3:b:2e").unwrap(), "a%3A1 b%3A2");
        assert_eq!(magnet("lxe").unwrap_err(), "invalid byte string length");
        assert_eq!(magnet("llxee").unwrap_err(), "invalid byte string length");
    }

    #[test]
    fn errors_match_go() {
        assert_eq!(
            torrent_to_magnet(b"").unwrap_err(),
            "torrent root is not dict"
        );
        assert_eq!(
            torrent_to_magnet(b"<html>").unwrap_err(),
            "torrent root is not dict"
        );
        assert_eq!(
            torrent_to_magnet(b"d3:fooi1ee").unwrap_err(),
            "no info dict found"
        );
        assert_eq!(
            torrent_to_magnet(b"d4:infod").unwrap_err(),
            "unterminated dict"
        );
        assert_eq!(torrent_to_magnet(b"d4:info").unwrap_err(), "unexpected eof");
        assert_eq!(
            torrent_to_magnet(b"d4:infox").unwrap_err(),
            "invalid bencode token"
        );
        assert_eq!(
            torrent_to_magnet(b"d9:info").unwrap_err(),
            "byte string overflow"
        );
        assert_eq!(
            torrent_to_magnet(b"d4:infode").unwrap_err(),
            "unterminated root dict"
        );
        assert_eq!(
            torrent_to_magnet(b"d99999999999999999999:x").unwrap_err(),
            "bad byte string length"
        );
    }

    #[test]
    fn deep_nesting_does_not_overflow_the_stack() {
        let mut data = b"d4:info".to_vec();
        data.extend(std::iter::repeat_n(b'l', 1_000_000));
        assert_eq!(torrent_to_magnet(&data).unwrap_err(), "unterminated list");
    }

    #[test]
    fn trim_space_handles_invalid_utf8() {
        assert_eq!(trim_space(b"  a b \t"), b"a b");
        assert_eq!(trim_space(b" \xff "), b"\xff");
        assert_eq!(trim_space("\u{a0}x\u{2003}".as_bytes()), b"x");
        assert_eq!(trim_space(b"   "), b"");
    }
}
