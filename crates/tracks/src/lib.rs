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
