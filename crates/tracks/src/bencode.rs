//! Bencode: словарь `info` раздачи и ответ HTTP-трекера.
//!
//! Разбор без рекурсии: вложенность приходит из сети, и её ничто не
//! ограничивает. Значение, которого не ждали, — `None`.

use std::net::SocketAddr;
use std::path::Path;

/// Раздача: куски и самый большой видеофайл.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Info {
    pub piece_len: u64,
    pub total: u64,
    pub hashes: Vec<[u8; 20]>,
    /// Начало видеофайла в раздаче и его длина.
    pub video: Option<(u64, u64)>,
}

/// Длиннее кусков не бывает (на деле — до 64 МиБ), а под каждый заводится
/// таблица блоков.
const MAX_PIECE_LEN: u64 = 1 << 30;

impl Info {
    pub fn parse(raw: &[u8]) -> Option<Info> {
        let (mut piece_len, mut length, mut files) = (0, None, None);
        let (mut hashes, mut name): (&[u8], &[u8]) = (&[], &[]);
        Reader::new(raw).dict(|key, r| {
            match key {
                b"piece length" => piece_len = r.size()?,
                b"pieces" => hashes = r.bytes()?,
                b"length" => length = Some(r.size()?),
                b"name" => name = r.bytes()?,
                b"files" => files = Some(read_files(r)?),
                _ => r.skip()?,
            }
            Some(())
        })?;
        let files = match (files, length) {
            (Some(files), _) => files,
            (None, Some(length)) => vec![(length, name)],
            (None, None) => return None,
        };
        let (mut total, mut video) = (0u64, None::<(u64, u64)>);
        for (len, name) in files {
            // Из равных — первый; пустые не в счёт.
            if is_video(name) && len > video.map_or(0, |(_, best)| best) {
                video = Some((total, len));
            }
            total = total.checked_add(len)?;
        }
        let (hashes, rest) = hashes.as_chunks::<20>();
        let fits = (1..=MAX_PIECE_LEN).contains(&piece_len)
            && rest.is_empty()
            && hashes.len() as u64 == total.div_ceil(piece_len);
        fits.then(|| Info {
            piece_len,
            total,
            hashes: hashes.to_vec(),
            video,
        })
    }
}

/// Длина и имя (последняя часть пути) каждого файла.
fn read_files<'a>(r: &mut Reader<'a>) -> Option<Vec<(u64, &'a [u8])>> {
    let mut files = Vec::new();
    r.list(|r| {
        let (mut len, mut name): (_, &[u8]) = (None, &[]);
        r.dict(|key, r| {
            match key {
                b"length" => len = Some(r.size()?),
                b"path" => r.list(|r| {
                    name = r.bytes()?;
                    Some(())
                })?,
                _ => r.skip()?,
            }
            Some(())
        })?;
        files.push((len?, name));
        Some(())
    })?;
    Some(files)
}

/// Список Go и ещё `m2ts` (Blu-ray), `mpg` и `mpeg` из C#-оригинала.
const VIDEO_EXTENSIONS: [&str; 12] = [
    "mkv", "mp4", "m4v", "avi", "mov", "ts", "webm", "flv", "wmv", "m2ts", "mpg", "mpeg",
];

fn is_video(name: &[u8]) -> bool {
    let name = String::from_utf8_lossy(name).to_lowercase();
    let extension = Path::new(&name).extension().and_then(|e| e.to_str());
    extension.is_some_and(|e| VIDEO_EXTENSIONS.contains(&e))
}

/// Участники из ответа HTTP-трекера или его `failure reason`.
pub(crate) fn tracker_peers(raw: &[u8]) -> Result<Vec<SocketAddr>, String> {
    let (mut peers, mut failure) = (Vec::new(), None);
    let parsed = Reader::new(raw).dict(|key, r| {
        match key {
            b"failure reason" => failure = Some(String::from_utf8_lossy(r.bytes()?).into_owned()),
            b"peers" if r.peek()? == b'l' => r.list(|r| {
                peers.extend(read_peer(r)?);
                Some(())
            })?,
            b"peers" => peers.extend(r.bytes()?.as_chunks::<6>().0.iter().map(|p| {
                let [a, b, c, d, hi, lo] = *p;
                SocketAddr::from(([a, b, c, d], u16::from_be_bytes([hi, lo])))
            })),
            b"peers6" => peers.extend(r.bytes()?.as_chunks::<18>().0.iter().map(|p| {
                let mut ip = [0; 16];
                ip.copy_from_slice(&p[..16]);
                SocketAddr::from((ip, u16::from_be_bytes([p[16], p[17]])))
            })),
            _ => r.skip()?,
        }
        Some(())
    });
    match (failure, parsed) {
        (Some(reason), _) => Err(reason),
        (None, Some(())) => Ok(peers),
        (None, None) => Err("bad answer".into()),
    }
}

/// `{ip, port}`; вместо адреса бывает и имя — такой участник пропускается.
fn read_peer(r: &mut Reader<'_>) -> Option<Option<SocketAddr>> {
    let (mut ip, mut port): (&[u8], u64) = (&[], 0);
    r.dict(|key, r| {
        match key {
            b"ip" => ip = r.bytes()?,
            b"port" => port = r.size()?,
            _ => r.skip()?,
        }
        Some(())
    })?;
    let ip = std::str::from_utf8(ip).ok().and_then(|ip| ip.parse().ok());
    Some(
        ip.zip(u16::try_from(port).ok())
            .map(|(ip, port)| SocketAddr::new(ip, port)),
    )
}

struct Reader<'a> {
    rest: &'a [u8],
}

impl<'a> Reader<'a> {
    fn new(rest: &'a [u8]) -> Reader<'a> {
        Reader { rest }
    }

    fn peek(&self) -> Option<u8> {
        self.rest.first().copied()
    }

    fn eat(&mut self, byte: u8) -> Option<()> {
        self.rest = self.rest.strip_prefix(&[byte])?;
        Some(())
    }

    /// Число до знака `end`.
    fn number(&mut self, end: u8) -> Option<i64> {
        let len = self.rest.iter().position(|b| *b == end)?;
        let (digits, rest) = self.rest.split_at(len);
        self.rest = &rest[1..];
        std::str::from_utf8(digits).ok()?.parse().ok()
    }

    fn int(&mut self) -> Option<i64> {
        self.eat(b'i')?;
        self.number(b'e')
    }

    fn size(&mut self) -> Option<u64> {
        self.int()?.try_into().ok()
    }

    fn bytes(&mut self) -> Option<&'a [u8]> {
        let len = usize::try_from(self.number(b':')?).ok()?;
        let (value, rest) = self.rest.split_at_checked(len)?;
        self.rest = rest;
        Some(value)
    }

    fn list(&mut self, mut item: impl FnMut(&mut Self) -> Option<()>) -> Option<()> {
        self.eat(b'l')?;
        while self.peek()? != b'e' {
            item(self)?;
        }
        self.eat(b'e')
    }

    /// `item` получает ключ и обязан прочитать значение.
    fn dict(&mut self, mut item: impl FnMut(&'a [u8], &mut Self) -> Option<()>) -> Option<()> {
        self.eat(b'd')?;
        while self.peek()? != b'e' {
            let key = self.bytes()?;
            item(key, self)?;
        }
        self.eat(b'e')
    }

    /// Пропускает одно значение любой вложенности.
    fn skip(&mut self) -> Option<()> {
        let mut depth = 0usize;
        loop {
            match self.peek()? {
                b'l' | b'd' => {
                    depth += 1;
                    self.rest = &self.rest[1..];
                }
                b'e' => {
                    depth = depth.checked_sub(1)?;
                    self.rest = &self.rest[1..];
                }
                b'i' => {
                    self.int()?;
                }
                _ => {
                    self.bytes()?;
                }
            }
            if depth == 0 {
                return Some(());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(files: &str, piece_len: u64, pieces: usize) -> Option<Info> {
        let hashes = "h".repeat(pieces * 20);
        let raw = format!(
            "d{files}4:name4:x.ts12:piece lengthi{piece_len}e6:pieces{}:{hashes}7:privatei1ee",
            hashes.len()
        );
        Info::parse(raw.as_bytes())
    }

    fn files(list: &[(&str, u64)]) -> String {
        let file = |(path, len): &(&str, u64)| {
            let path: String = path
                .split('/')
                .map(|p| format!("{}:{p}", p.len()))
                .collect();
            format!("d4:attr1:x6:lengthi{len}e4:pathl{path}ee")
        };
        format!("5:filesl{}e", list.iter().map(file).collect::<String>())
    }

    #[test]
    fn the_biggest_video_is_chosen() {
        let video = |list: &[(&str, u64)]| {
            let total: u64 = list.iter().map(|(_, len)| len).sum();
            info(&files(list), 1000, total.div_ceil(1000) as usize)
                .unwrap()
                .video
        };
        assert_eq!(
            video(&[("a.mkv", 5), ("b.iso", 9), ("d/c.MKV", 7), ("e.avi", 7)]),
            Some((14, 7))
        );
        assert_eq!(video(&[("BDMV/STREAM/0.m2ts", 1)]), Some((0, 1)));
        assert_eq!(video(&[("Кино.ts", 3000)]), Some((0, 3000)));
        assert_eq!(
            video(&[("a.mkv", 0), ("mkv", 5), ("a.mkv.txt", 5), ("a.mkv/b", 5)]),
            None
        );
        assert_eq!(video(&[]), None);
        // Один файл: имя — `name`.
        assert_eq!(
            info("6:lengthi2001e", 1000, 3).unwrap(),
            Info {
                piece_len: 1000,
                total: 2001,
                hashes: vec![[b'h'; 20]; 3],
                video: Some((0, 2001)),
            }
        );
    }

    #[test]
    fn bad_info() {
        let one = "6:lengthi2001e";
        assert!(info(one, 1000, 2).is_none(), "хешей меньше, чем кусков");
        assert!(info(one, 1000, 4).is_none(), "хешей больше, чем кусков");
        assert!(info(one, 0, 3).is_none());
        assert!(info(one, 1 << 30, 1).is_some());
        assert!(info(one, (1 << 30) + 1, 1).is_none());
        assert!(info("", 1000, 0).is_none(), "нет ни файлов, ни длины");
        assert!(info("6:lengthi-1e", 1000, 0).is_none());
        assert!(info(&files(&[("a", u64::MAX / 2)]), 1000, 1).is_none());
        let huge = i64::MAX as u64;
        assert!(info(&files(&[("a", huge), ("b", huge), ("c", 9)]), 1000, 1).is_none());
        assert!(
            info("5:filesld4:pathl1:aeee", 1000, 0).is_none(),
            "без длины"
        );
        let odd = b"d6:lengthi1e12:piece lengthi9e6:pieces21:hhhhhhhhhhhhhhhhhhhhhe";
        assert!(Info::parse(odd).is_none(), "хвост у хешей");
        for bad in [
            "", "d", "le", "i1e", "d1:ae", "d1:a", "d9:a", "di1e1:ae", "d-1:e",
        ] {
            assert!(Info::parse(bad.as_bytes()).is_none(), "{bad}");
        }
    }

    #[test]
    fn unknown_values_are_skipped() {
        let nested = "d1:ali5e0:de1:xld1:yi-1eeeee";
        assert!(info(&format!("1:0{nested}6:lengthi1e"), 1000, 1).is_some());
        let mut r = Reader::new(b"l1:aei7e");
        assert_eq!(r.skip(), Some(()));
        assert_eq!(r.int(), Some(7));
        for bad in ["", "e", "l", "li1e", "5:abc", "i5", "x"] {
            assert_eq!(Reader::new(bad.as_bytes()).skip(), None, "{bad}");
        }
        // Вложенность в мегабайт стека не занимает.
        let deep = "l".repeat(1 << 20) + &"e".repeat(1 << 20);
        assert!(info(&format!("1:0{deep}6:lengthi1e"), 1000, 1).is_some());
    }

    #[test]
    fn peers_of_a_tracker() {
        let peers = |raw: &[u8]| {
            let list = tracker_peers(raw)?;
            Ok::<_, String>(list.iter().map(|p| p.to_string()).collect::<Vec<_>>())
        };
        assert_eq!(
            peers(
                b"d8:intervali60e5:peers13:\x01\x02\x03\x04\x1a\xe1\x05\x06\x07\x08\0\x50x\
                 6:peers618:\x20\x01\x0d\xb8\0\0\0\0\0\0\0\0\0\0\0\x01\0\x50e"
            )
            .unwrap(),
            ["1.2.3.4:6881", "5.6.7.8:80", "[2001:db8::1]:80"]
        );
        assert_eq!(
            peers(
                b"d5:peersld2:ip7:1.2.3.47:peer id1:x4:porti80eed2:ip3:::14:porti81ee\
                  d2:ip5:a.org4:porti80eed2:ip7:1.2.3.44:porti65536eeee"
            )
            .unwrap(),
            ["1.2.3.4:80", "[::1]:81"]
        );
        assert_eq!(peers(b"de").unwrap(), [""; 0]);
        assert_eq!(peers(b"d14:failure reason4:nopee").unwrap_err(), "nope");
        for bad in [&b"<html>"[..], b"", b"d5:peersi1ee", b"d5:peers5:ab"] {
            assert_eq!(peers(bad).unwrap_err(), "bad answer");
        }
    }
}
