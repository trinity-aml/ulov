//! Анализ дорожек раздач (`tracks: true`) — порт пакета `tracks` из jacred-go.
//!
//! Менеджер (`manager`) отбирает раздачи без сведений о дорожках, анализатор
//! (`torrent`) качает в память только то, что читает `ffprobe`, а сам `ffprobe`
//! берётся из PATH или скачивается (`ffprobe`). Итог — файлы `Data/tracks`. Всё
//! вместе запускает `service`.
//!
//! Под FreeBSD библиотека BitTorrent не собирается, и анализа там нет.

use futures_util::future::BoxFuture;
use ulov_filedb::tracks::FfStream;

#[cfg(not(target_os = "freebsd"))]
mod bencode;
pub mod ffprobe;
pub mod manager;
#[cfg(not(target_os = "freebsd"))]
mod pieces;
pub mod service;
#[cfg(not(target_os = "freebsd"))]
mod swarm;
#[cfg(not(target_os = "freebsd"))]
pub mod torrent;
#[cfg(not(target_os = "freebsd"))]
mod trackers;

/// Анализатор раздачи. Очередь к нему и пределы времени — его дело: ожидание
/// очереди не тратит время, отведённое на сам анализ.
pub trait Analyzer: Send + Sync + 'static {
    /// Дорожки самого большого видеофайла раздачи. `infohash` — 40 знаков в
    /// нижнем регистре, `magnets` — magnet всех записей этой раздачи (из них
    /// нужны только адреса трекеров). Непустой список или текст ошибки.
    /// Отмена — просто бросить future.
    fn analyze<'a>(
        &'a self,
        infohash: &'a str,
        magnets: &'a [String],
    ) -> BoxFuture<'a, Result<Vec<FfStream>, String>>;
}

/// Infohash из 40 шестнадцатеричных знаков.
fn parse_hash(infohash: &str) -> Option<[u8; 20]> {
    let (digits, rest) = infohash.as_bytes().as_chunks::<2>();
    let mut hash = [0; 20];
    if digits.len() != hash.len() || !rest.is_empty() {
        return None;
    }
    for (byte, pair) in hash.iter_mut().zip(digits) {
        *byte = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
    }
    Some(hash)
}

#[cfg(test)]
mod tests {
    use super::parse_hash;

    const HASH: &str = "0123456789abcdef0123456789abcdef01234567";

    #[test]
    fn infohashes() {
        let hash = parse_hash(HASH).unwrap();
        assert_eq!(hash[..4], [0x01, 0x23, 0x45, 0x67]);
        assert_eq!(hash[16..], [0x01, 0x23, 0x45, 0x67]);
        for bad in ["", &HASH[1..], &format!("{HASH}0"), &HASH.replace('0', "x")] {
            assert_eq!(parse_hash(bad), None, "{bad}");
        }
    }
}
