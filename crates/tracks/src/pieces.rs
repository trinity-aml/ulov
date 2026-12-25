//! Куски раздачи в памяти: что скачано, чего ждут читатели и у кого это
//! просить.
//!
//! Качается только то, что читает `ffprobe`, блоками по 16 КиБ и вразбивку по
//! участникам. Блок отдаётся читателю сразу, не дожидаясь всего куска, — как
//! `SetResponsive` у Go: иначе ради первых килобайт пришлось бы ждать кусок
//! целиком, а он бывает и в 16 МиБ. Хеш куска считается по мере того, как блоки
//! приходят, поэтому держать в памяти весь кусок не нужно: когда место кончается,
//! выбрасывается то, что читали раньше всего. Понадобится снова — блок скачается
//! ещё раз.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::{Duration, Instant};

use bytes::Bytes;
use sha1::{Digest, Sha1};

use crate::bencode::Info;

/// Блок — столько запрашивают за раз все клиенты.
pub(crate) const BLOCK: u64 = 16 << 10;
/// Сколько качать впереди читателя: сначала немного (`ffprobe` часто прочтёт
/// заголовок и прыгнет дальше), а пока он читает подряд — всё больше.
const AHEAD_START: u64 = 512 << 10;
const AHEAD_MAX: u64 = 4 << 20;
/// Столько блок ждут от одного участника, прежде чем попросить у второго. Дальше
/// срок удваивается.
pub(crate) const LATE: Duration = Duration::from_secs(1);

/// Номер куска и номер блока в нём.
pub(crate) type Key = (usize, usize);

struct Block {
    /// `None` — выброшен, чтобы освободить место.
    data: Option<Bytes>,
    sum: [u8; 20],
    peer: usize,
    /// Когда пришёл или читался — по счётчику `Store::clock`.
    used: u64,
}

struct Piece {
    blocks: Vec<Option<Block>>,
    /// Хеш первых `hashed` блоков.
    sha: Sha1,
    hashed: usize,
}

impl Piece {
    /// Кусок собран, и хеш сошёлся: несошедшиеся не хранятся.
    fn checked(&self) -> bool {
        self.hashed == self.blocks.len()
    }
}

struct Reader {
    pos: u64,
    end: u64,
    ahead: u64,
}

impl Reader {
    /// Место чтения и то, что качается впереди него.
    fn near(&self) -> (u64, u64) {
        (self.pos, self.end.min(self.pos + self.ahead))
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Read {
    Data(Bytes),
    /// Следующий блок ещё не пришёл.
    Wait,
    End,
}

pub(crate) struct Store {
    info: Info,
    /// Сколько блоков (в байтах) держать в памяти и сколько скачать всего.
    memory: u64,
    traffic: u64,
    held: u64,
    clock: u64,
    pieces: HashMap<usize, Piece>,
    /// Открытые запросы `ffprobe`; самый новый — самый срочный.
    readers: BTreeMap<u64, Reader>,
    last_reader: u64,
    /// У кого и когда просили блок; последний запрос — в конце.
    asked: HashMap<Key, Vec<(usize, Instant)>>,
    /// Куски, которые приходили испорченными. Такой кусок качает целиком один
    /// участник: сойдётся хеш — видно, кто портил, не сойдётся — портит он сам.
    /// Читатель получает его только проверенным.
    solo: HashMap<usize, Option<usize>>,
    /// Блоки испорченных кусков: кто прислал и что (SHA-1).
    suspects: HashMap<usize, Vec<(usize, usize, [u8; 20])>>,
    banned: HashSet<usize>,
    failures: usize,
    received: u64,
    exceeded: bool,
}

impl Store {
    pub fn new(info: Info, memory: u64, traffic: u64) -> Store {
        Store {
            info,
            memory,
            traffic,
            held: 0,
            clock: 0,
            pieces: HashMap::new(),
            readers: BTreeMap::new(),
            last_reader: 0,
            asked: HashMap::new(),
            solo: HashMap::new(),
            suspects: HashMap::new(),
            banned: HashSet::new(),
            failures: 0,
            received: 0,
            exceeded: false,
        }
    }

    /// Скачано слишком много, или читают сразу столько мест, что не помещаются
    /// даже нужные сейчас блоки.
    pub fn exceeded(&self) -> bool {
        self.exceeded
    }

    /// Сколько раз выбрасывалось уже скачанное: читатель мог получить
    /// испорченное.
    pub fn failures(&self) -> usize {
        self.failures
    }

    /// Сколько байт прислали участники.
    pub fn received(&self) -> u64 {
        self.received
    }

    pub fn banned(&self, peer: usize) -> bool {
        self.banned.contains(&peer)
    }

    fn piece_size(&self, piece: usize) -> u64 {
        let start = piece as u64 * self.info.piece_len;
        self.info.piece_len.min(self.info.total - start)
    }

    fn key(&self, offset: u64) -> Key {
        let within = offset % self.info.piece_len;
        (
            (offset / self.info.piece_len) as usize,
            (within / BLOCK) as usize,
        )
    }

    fn start(&self, (piece, block): Key) -> u64 {
        piece as u64 * self.info.piece_len + block as u64 * BLOCK
    }

    /// Место блока в куске и его длина.
    pub fn span(&self, (piece, block): Key) -> (usize, usize) {
        let offset = block as u64 * BLOCK;
        let len = BLOCK.min(self.piece_size(piece) - offset);
        (offset as usize, len as usize)
    }

    /// Новый читатель отрезка раздачи.
    pub fn open(&mut self, pos: u64, end: u64) -> u64 {
        self.last_reader += 1;
        let (end, ahead) = (end.min(self.info.total), self.ahead(AHEAD_START));
        self.readers
            .insert(self.last_reader, Reader { pos, end, ahead });
        self.last_reader
    }

    /// Читают иногда и в несколько мест: каждому — не больше четверти памяти.
    fn ahead(&self, len: u64) -> u64 {
        len.min(AHEAD_MAX).min(self.memory / 4)
    }

    pub fn close(&mut self, reader: u64) {
        self.readers.remove(&reader);
    }

    /// Следующие байты читателя — не больше блока.
    pub fn read(&mut self, reader: u64) -> Read {
        let Some((pos, end)) = self.readers.get(&reader).map(|r| (r.pos, r.end)) else {
            return Read::End;
        };
        if pos >= end {
            return Read::End;
        }
        let key = self.key(pos);
        let from = (pos - self.start(key)) as usize;
        self.clock += 1;
        let used = self.clock;
        let ready = self.block_mut(key).and_then(|block| {
            block.used = used;
            block.data.clone()
        });
        let ready = ready.filter(|_| !self.solo.contains_key(&key.0));
        let Some(data) = ready else {
            return Read::Wait;
        };
        let to = data.len().min(from + (end - pos) as usize);
        let data = data.slice(from..to);
        let len = data.len() as u64;
        let ahead = self.readers.get(&reader).map_or(0, |r| r.ahead);
        let ahead = self.ahead(ahead + 2 * len);
        if let Some(r) = self.readers.get_mut(&reader) {
            (r.pos, r.ahead) = (pos + len, ahead);
        }
        Read::Data(data)
    }

    fn block(&self, (piece, block): Key) -> Option<&Block> {
        self.pieces.get(&piece)?.blocks[block].as_ref()
    }

    fn block_mut(&mut self, (piece, block): Key) -> Option<&mut Block> {
        self.pieces.get_mut(&piece)?.blocks[block].as_mut()
    }

    /// Что нужно читателю сейчас.
    fn range(&self, r: &Reader) -> (u64, u64) {
        let (pos, end) = r.near();
        let (piece, _) = self.key(pos);
        if pos < end && self.solo.contains_key(&piece) {
            let start = self.start((piece, 0));
            return (start, end.max(start + self.piece_size(piece)));
        }
        (pos, end)
    }

    pub fn has(&self, key: Key) -> bool {
        self.block(key).is_some_and(|b| b.data.is_some())
    }

    /// Блоки, которых ждут читатели, по срочности.
    fn window(&self) -> impl Iterator<Item = Key> {
        self.readers.values().rev().flat_map(move |r| {
            let (mut at, end) = self.range(r);
            std::iter::from_fn(move || {
                let key = (at < end).then(|| self.key(at))?;
                at = self.start(key) + self.span(key).1 as u64;
                Some(key)
            })
        })
    }

    /// Блок нужен: его нет, и он рядом с местом чтения. Испорченный кусок нужен
    /// целиком, но только ради хеша: что уже сосчитано, второй раз не качается.
    pub fn needs(&self, key: Key) -> bool {
        let piece = self.pieces.get(&key.0);
        let counted = piece.is_some_and(|p| key.1 < p.hashed);
        let range = |r: &Reader| if counted { r.near() } else { self.range(r) };
        !self.has(key) && self.wanted(key, range)
    }

    fn wanted(&self, key: Key, range: impl Fn(&Reader) -> (u64, u64)) -> bool {
        let start = self.start(key);
        let end = start + self.span(key).1 as u64;
        self.readers.values().any(|r| {
            let (from, to) = range(r);
            end > from && start < to
        })
    }

    /// Что просить у участника, у которого есть куски `has`. Блок записывается за
    /// ним.
    pub fn next(&mut self, peer: usize, has: impl Fn(usize) -> bool, now: Instant) -> Option<Key> {
        let free = |key: &Key| has(key.0) && self.needs(*key) && self.is_free(*key, peer, now);
        let key = self.window().find(free)?;
        self.asked.entry(key).or_default().push((peer, now));
        if let Some(owner) = self.solo.get_mut(&key.0) {
            *owner = Some(peer);
        }
        Some(key)
    }

    /// Блока ни у кого не просили, или его везут слишком долго.
    fn is_free(&self, key: Key, peer: usize, now: Instant) -> bool {
        let asked = self.asked.get(&key).map_or(&[][..], Vec::as_slice);
        match asked.last() {
            Some((_, last)) => {
                let wait = LATE * (1 << (asked.len() - 1).min(16));
                now.duration_since(*last) >= wait && asked.iter().all(|(p, _)| *p != peer)
            }
            None => {
                let owner = self.solo.get(&key.0).copied().flatten();
                owner.is_none_or(|owner| owner == peer)
            }
        }
    }

    /// Участник этот блок не привезёт.
    pub fn give_up(&mut self, peer: usize, key: Key) {
        if let Some(asked) = self.asked.get_mut(&key) {
            asked.retain(|(p, _)| *p != peer);
        }
    }

    /// Участник не привезёт ничего: отключился или больше не отдаёт.
    pub fn release(&mut self, peer: usize) {
        for asked in self.asked.values_mut() {
            asked.retain(|(p, _)| *p != peer);
        }
        for owner in self.solo.values_mut() {
            owner.take_if(|p| *p == peer);
        }
    }

    /// Блок от участника. `data` — ровно той длины, что у `span`.
    pub fn put(&mut self, peer: usize, key: Key, data: Vec<u8>) {
        let len = data.len() as u64;
        self.received += len;
        self.exceeded |= self.received > self.traffic;
        self.asked.remove(&key);
        if self.has(key) || self.banned(peer) {
            return;
        }
        if !self.make_room(len) {
            self.exceeded = true;
            return;
        }
        let sum = <[u8; 20]>::from(Sha1::digest(&data));
        self.clock += 1;
        let block = Block {
            data: Some(data.into()),
            sum,
            peer,
            used: self.clock,
        };
        let count = self.piece_size(key.0).div_ceil(BLOCK) as usize;
        let piece = self.pieces.entry(key.0).or_insert_with(|| Piece {
            blocks: std::iter::repeat_with(|| None).take(count).collect(),
            sha: Sha1::new(),
            hashed: 0,
        });
        // Этот блок уже был. Пришёл другим — кто-то из двоих соврал.
        if piece.blocks[key.1].as_ref().is_some_and(|b| b.sum != sum) {
            if piece.checked() {
                self.ban(peer);
            } else {
                self.spoil(key.0, Some((key.1, peer, sum)));
            }
            return;
        }
        piece.blocks[key.1] = Some(block);
        self.held += len;
        self.verify(key.0);
    }

    /// Освобождает место, начиная с того, что читали раньше всего.
    fn make_room(&mut self, len: u64) -> bool {
        while self.held + len > self.memory {
            let held = self.pieces.iter().flat_map(|(index, piece)| {
                let blocks = piece.blocks.iter().enumerate();
                blocks.filter_map(|(i, b)| {
                    let b = b.as_ref().filter(|b| b.data.is_some())?;
                    Some((b.used, (*index, i)))
                })
            });
            let oldest = held
                .filter(|(_, key)| !self.wanted(*key, Reader::near))
                .min();
            let Some(data) = oldest.and_then(|(_, key)| self.block_mut(key)?.data.take()) else {
                return false;
            };
            self.held -= data.len() as u64;
        }
        true
    }

    /// Досчитывает хеш куска; сосчитан весь — сверяет.
    fn verify(&mut self, index: usize) {
        let Some(piece) = self.pieces.get_mut(&index) else {
            return;
        };
        while let Some(Some(Block {
            data: Some(data), ..
        })) = piece.blocks.get(piece.hashed)
        {
            piece.sha.update(data);
            piece.hashed += 1;
        }
        if !piece.checked() {
            return;
        }
        if <[u8; 20]>::from(piece.sha.clone().finalize()) != self.info.hashes[index] {
            return self.spoil(index, None);
        }
        self.solo.remove(&index);
        for (block, peer, sum) in self.suspects.remove(&index).unwrap_or_default() {
            let good = self.block((index, block)).map(|b| b.sum);
            if good != Some(sum) {
                self.ban(peer);
            }
        }
    }

    /// Кусок испорчен. Виноват один из тех, кто его присылал, и ещё, может быть,
    /// `other`: его блок не такой, каким приходил раньше.
    fn spoil(&mut self, index: usize, other: Option<(usize, usize, [u8; 20])>) {
        let Some(piece) = self.pieces.remove(&index) else {
            return;
        };
        self.failures += 1;
        self.solo.insert(index, None);
        let blocks = piece.blocks.iter().flatten();
        self.held -= blocks
            .flat_map(|b| &b.data)
            .map(|d| d.len() as u64)
            .sum::<u64>();
        let blocks = piece.blocks.iter().enumerate();
        let from = blocks.filter_map(|(i, b)| b.as_ref().map(|b| (i, b.peer, b.sum)));
        let from: Vec<_> = from.chain(other).collect();
        if from.iter().all(|(_, peer, _)| *peer == from[0].1) {
            self.ban(from[0].1);
        } else {
            self.suspects.entry(index).or_default().extend(from);
        }
    }

    /// Участник прислал испорченное. Его блоки в кусках, которые ещё не
    /// проверены, выбрасываются: кусок на краю файла целиком не качается, и
    /// проверки можно не дождаться.
    fn ban(&mut self, peer: usize) {
        self.banned.insert(peer);
        for piece in self.pieces.values_mut().filter(|p| !p.checked()) {
            for block in &mut piece.blocks {
                if let Some(bad) = block.take_if(|b| b.peer == peer) {
                    self.held -= bad.data.map_or(0, |d| d.len() as u64);
                    self.failures += 1;
                    (piece.sha, piece.hashed) = (Sha1::new(), 0);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const B: usize = BLOCK as usize;

    /// Байт блока — номер блока в раздаче.
    fn block(n: usize) -> Vec<u8> {
        vec![n as u8; B]
    }

    /// Раздача из `pieces` кусков по `blocks` блоков; последний блок — в 5 байт.
    fn store(pieces: usize, blocks: usize) -> Store {
        let count = pieces * blocks;
        let mut content: Vec<u8> = (0..count).flat_map(block).collect();
        content.truncate((count - 1) * B + 5);
        let info = Info {
            piece_len: (blocks * B) as u64,
            total: content.len() as u64,
            hashes: content
                .chunks(blocks * B)
                .map(|p| Sha1::digest(p).into())
                .collect(),
            video: None,
        };
        Store::new(info, u64::MAX, u64::MAX)
    }

    fn all(_: usize) -> bool {
        true
    }

    /// Всё, что можно попросить у участника сейчас.
    fn take(s: &mut Store, peer: usize, now: Instant) -> Vec<Key> {
        std::iter::from_fn(|| s.next(peer, all, now)).collect()
    }

    /// Читает, пока есть что; сколько байт вышло.
    fn drain(s: &mut Store, reader: u64) -> Vec<u8> {
        let mut out = Vec::new();
        while let Read::Data(bytes) = s.read(reader) {
            out.extend_from_slice(&bytes);
        }
        out
    }

    #[test]
    fn a_reader_gets_its_range() {
        let mut s = store(2, 2);
        let now = Instant::now();
        let (from, to) = (B as u64 - 3, 3 * B as u64 + 2);
        let reader = s.open(from, to);
        assert_eq!(s.read(reader), Read::Wait);
        assert_eq!(take(&mut s, 1, now), [(0, 0), (0, 1), (1, 0), (1, 1)]);
        assert_eq!((s.span((0, 1)), s.span((1, 1))), ((B, B), (B, 5)));
        // Не по порядку: читателю нужен первый.
        s.put(1, (0, 1), block(1));
        assert_eq!(s.read(reader), Read::Wait);
        s.put(1, (0, 0), block(0));
        assert_eq!(s.read(reader), Read::Data(vec![0; 3].into()));
        assert_eq!(s.read(reader), Read::Data(vec![1; B].into()));
        assert_eq!(s.read(reader), Read::Wait);
        s.put(1, (1, 0), block(2));
        s.put(1, (1, 1), vec![3; 5]);
        assert_eq!(s.read(reader), Read::Data(vec![2; B].into()));
        assert_eq!(s.read(reader), Read::Data(vec![3; 2].into()));
        assert_eq!(s.read(reader), Read::End);
        assert_eq!(s.failures(), 0);
        assert_eq!(s.received(), 3 * BLOCK + 5);

        s.close(reader);
        assert_eq!(s.read(reader), Read::End);
        let empty = s.open(7, 7);
        assert_eq!(s.read(empty), Read::End);
        assert_eq!(s.next(1, all, now), None);
    }

    #[test]
    fn readahead_grows_with_reading() {
        let mut s = store(100, 8);
        let now = Instant::now();
        let reader = s.open(0, u64::MAX >> 1);
        let first = take(&mut s, 1, now);
        assert_eq!(first.len(), 32, "512 КБ");
        assert_eq!(first[9], (1, 1));
        s.put(1, (0, 0), block(0));
        assert!(matches!(s.read(reader), Read::Data(_)));
        // Прочитан один — вперёд на три больше: его место и двойной прирост.
        assert_eq!(take(&mut s, 1, now).len(), 3);
        let max = 256; // 4 МБ
        for n in 1..200 {
            s.put(1, (n / 8, n % 8), block(n));
            drain(&mut s, reader);
            take(&mut s, 1, now);
        }
        assert!(s.needs((199 / 8, 7)) || s.has((199 / 8, 7)));
        let last = 199 + max;
        assert!(s.needs((last / 8, last % 8)));
        let last = last + 1;
        assert!(!s.needs((last / 8, last % 8)));
        // Место чтения — ровно на краю блока.
        let edge = s.open(700 * BLOCK, 701 * BLOCK);
        assert!(!s.needs((699 / 8, 699 % 8)) && s.needs((700 / 8, 700 % 8)));
        assert!(!s.needs((701 / 8, 701 % 8)));
        s.close(edge);
    }

    #[test]
    fn the_newest_reader_is_served_first() {
        let mut s = store(100, 8);
        let now = Instant::now();
        let old = s.open(0, 3 * BLOCK);
        let new = s.open(80 * BLOCK + 1, 82 * BLOCK);
        assert_eq!(s.next(1, all, now), Some((10, 0)));
        // Кусков, которых у участника нет, не просят.
        assert_eq!(s.next(1, |p| p == 0, now), Some((0, 0)));
        assert!(s.needs((10, 1)) && !s.needs((10, 2)) && s.needs((0, 2)));
        s.close(new);
        assert!(!s.needs((10, 1)));
        assert_eq!(take(&mut s, 1, now), [(0, 1), (0, 2)]);
        s.close(old);
        assert!(!s.needs((0, 2)));
    }

    #[test]
    fn a_late_block_is_asked_from_another_peer() {
        let mut s = store(1, 2);
        s.open(0, 1);
        let now = Instant::now();
        let at = |ms| now + Duration::from_millis(ms);
        assert_eq!(s.next(1, all, now), Some((0, 0)));
        assert_eq!(s.next(2, all, at(999)), None);
        assert_eq!(s.next(1, all, at(1000)), None, "у того же — нет");
        assert_eq!(s.next(2, all, at(1000)), Some((0, 0)));
        // У третьего — ещё через две секунды.
        assert_eq!(s.next(3, all, at(2999)), None);
        assert_eq!(s.next(3, all, at(3000)), Some((0, 0)));
        // Привёз один — больше никому.
        assert!(s.needs((0, 0)));
        s.put(2, (0, 0), block(0));
        assert!(!s.needs((0, 0)), "уже есть");
        assert_eq!(s.next(4, all, at(60_000)), None);
        s.put(1, (0, 0), block(0));
        assert_eq!(s.held, BLOCK, "второй раз не хранится");
        assert_eq!(s.received(), 2 * BLOCK);
    }

    #[test]
    fn a_lost_peer_frees_its_blocks() {
        let mut s = store(1, 4);
        s.open(0, 4 * BLOCK);
        let now = Instant::now();
        assert_eq!(take(&mut s, 1, now).len(), 4);
        s.give_up(2, (0, 1));
        assert_eq!(s.next(2, all, now), None, "просили не у него");
        s.give_up(1, (0, 1));
        assert_eq!(take(&mut s, 2, now), [(0, 1)]);
        s.release(1);
        assert_eq!(take(&mut s, 3, now), [(0, 0), (0, 2), (0, 3)]);
    }

    #[test]
    fn a_peer_with_a_whole_bad_piece_is_banned() {
        let mut s = store(4, 2);
        let reader = s.open(BLOCK, 6 * BLOCK);
        let now = Instant::now();
        // Проверенный кусок остаётся, кто бы его ни прислал.
        s.put(1, (3, 0), block(6));
        s.put(1, (3, 1), vec![7; 5]);
        // Кусок 0 целиком не нужен, поэтому проверки не дождётся.
        s.put(1, (0, 1), block(9));
        s.put(2, (2, 0), block(4));
        s.put(1, (1, 0), block(2));
        assert_eq!(drain(&mut s, reader).len(), 2 * B, "до проверки");
        assert!(!s.banned(1));
        s.put(1, (1, 1), block(9));
        assert!(s.banned(1) && !s.banned(2));
        assert_eq!(s.failures(), 2);
        assert!(s.has((3, 0)));
        assert_eq!(s.held, BLOCK + BLOCK + 5, "и блок второго");
        assert!(!s.has((0, 1)) && !s.has((1, 0)) && s.has((2, 0)));
        // От него больше ничего не берётся.
        s.put(1, (0, 1), block(1));
        assert!(!s.has((0, 1)));

        // Новый читатель: кусок 0 не проверялся и отдаётся сразу, а кусок 1 уже
        // приходил испорченным и нужен целиком.
        let again = s.open(BLOCK, 4 * BLOCK);
        assert_eq!(take(&mut s, 2, now), [(0, 1), (1, 0), (1, 1), (2, 1)]);
        s.put(2, (0, 1), block(1));
        s.put(2, (1, 0), block(2));
        assert_eq!(drain(&mut s, again), block(1));
        s.put(2, (1, 1), block(3));
        assert_eq!(drain(&mut s, again), [block(2), block(3)].concat());
        assert_eq!(s.failures(), 2);
    }

    /// Кусок от двух участников испорчен: кто виноват, видно, когда его целиком
    /// привёз один.
    #[test]
    fn the_guilty_one_of_two_is_found() {
        let mut s = store(2, 3);
        let reader = s.open(BLOCK, 2 * BLOCK);
        let now = Instant::now();
        for (peer, n, byte) in [(1, 0, 0), (2, 1, 9), (1, 2, 2)] {
            s.put(peer, (0, n), block(byte));
        }
        assert_eq!((s.failures(), s.held), (1, 0));
        assert!(!s.banned(1) && !s.banned(2));
        // Нужен весь кусок, хотя читается только середина, и — от одного.
        assert!(s.needs((0, 0)) && s.needs((0, 2)) && !s.needs((1, 0)));
        assert_eq!(s.next(1, all, now), Some((0, 0)));
        assert_eq!(s.next(2, all, now), None);
        // Первый пропал — кусок берёт другой.
        s.release(1);
        assert_eq!(take(&mut s, 3, now), [(0, 0), (0, 1), (0, 2)]);
        for n in 0..3 {
            assert_eq!(s.read(reader), Read::Wait);
            s.put(3, (0, n), block(n));
        }
        assert_eq!(drain(&mut s, reader), block(1));
        assert!(s.banned(2) && !s.banned(1) && !s.banned(3));
        assert_eq!(s.failures(), 1);
    }

    /// Кто всё прочёл, тому испорченный кусок заново не нужен.
    #[test]
    fn a_finished_reader_needs_nothing() {
        let mut s = store(2, 2);
        let reader = s.open(0, BLOCK);
        s.put(1, (0, 0), block(0));
        assert_eq!(drain(&mut s, reader).len(), B);
        s.put(1, (0, 1), block(9));
        assert_eq!(s.failures(), 1);
        assert!(!s.needs((0, 0)));
    }

    #[test]
    fn old_blocks_make_room() {
        let mut s = store(4, 2);
        s.memory = 3 * BLOCK;
        let now = Instant::now();
        let reader = s.open(0, 7 * BLOCK);
        for n in 0..3 {
            s.put(1, (n / 2, n % 2), block(n));
        }
        assert_eq!(s.read(reader), Read::Data(block(0).into()));
        s.put(1, (1, 1), block(3));
        // Блок 0 только что читали, блок 1 сейчас прочтут.
        let has: Vec<_> = (0..4).map(|n| s.has((n / 2, n % 2))).collect();
        assert_eq!((has, s.held), (vec![true, true, false, true], 3 * BLOCK));
        // Для хеша выброшенный блок уже не нужен, а читателю — нужен.
        assert!(!s.needs((1, 0)));
        assert_eq!(s.read(reader), Read::Data(block(1).into()));
        assert_eq!(s.read(reader), Read::Wait);
        assert_eq!(take(&mut s, 2, now), [(1, 0)]);
        // Кусок проверен, поэтому подмену видно сразу.
        s.put(2, (1, 0), block(9));
        assert!(s.banned(2) && !s.has((1, 0)));
        assert_eq!(take(&mut s, 1, now), [(1, 0)]);
        s.put(1, (1, 0), block(2));
        assert_eq!(drain(&mut s, reader), [block(2), block(3)].concat());
        assert_eq!((s.failures(), s.held), (0, 3 * BLOCK));
    }

    /// Блок пришёл второй раз и другим, а кусок ещё не проверен: кто соврал,
    /// покажет третий. Кусок при этом больше отведённой памяти.
    #[test]
    fn a_block_that_changed_spoils_its_piece() {
        // Кто прислал блок сначала и потом и что.
        for (first, second, liar) in [((2, 9), (1, 0), 2), ((2, 0), (1, 9), 1)] {
            let mut s = store(2, 4);
            s.memory = 3 * BLOCK;
            s.put(first.0, (0, 0), block(first.1));
            s.put(first.0, (0, 1), block(1));
            s.put(first.0, (1, 0), block(4));
            s.put(first.0, (1, 1), block(5));
            assert!(!s.has((0, 0)) && s.has((0, 1)));
            let reader = s.open(0, BLOCK);
            assert!(s.needs((0, 0)));
            s.put(second.0, (0, 0), block(second.1));
            assert_eq!(s.failures(), 1);
            assert!(!s.banned(1) && !s.banned(2));
            assert_eq!(s.read(reader), Read::Wait);
            for n in 0..4 {
                assert!(s.needs((0, n)));
                s.put(3, (0, n), block(n));
            }
            assert_eq!(drain(&mut s, reader), block(0));
            let banned: Vec<_> = (1..4).filter(|p| s.banned(*p)).collect();
            assert_eq!((banned, s.exceeded()), (vec![liar], false));
        }
        // Оба раза один и тот же — ждать нечего.
        let mut s = store(2, 4);
        s.memory = 3 * BLOCK;
        s.put(1, (0, 1), block(9));
        for n in 0..3 {
            s.put(1, (1, n), block(4 + n));
        }
        assert!(!s.has((0, 1)) && !s.banned(1));
        s.put(1, (0, 1), block(1));
        assert!(s.banned(1));
    }

    /// Испорченный кусок нужен целиком, пока не сосчитан: выброшенное до этого
    /// качается снова, после — нет.
    #[test]
    fn a_bad_piece_larger_than_memory_is_finished() {
        let mut s = store(2, 5);
        s.memory = 3 * BLOCK;
        for n in 0..5 {
            s.put(1 + n % 2, (0, n), block(if n == 3 { 9 } else { n }));
        }
        assert_eq!((s.failures(), s.held), (1, 0));
        let reader = s.open(BLOCK, 2 * BLOCK);
        for n in [2, 3, 1, 0] {
            s.put(3, (0, n), block(n));
        }
        // Выброшен блок 2, а сосчитаны только 0 и 1.
        assert!(!s.has((0, 2)) && s.needs((0, 2)));
        s.put(3, (0, 2), block(2));
        assert!(!s.has((0, 3)) && s.needs((0, 3)));
        s.put(3, (0, 3), block(3));
        assert!(!s.has((0, 0)) && !s.needs((0, 0)), "сосчитан");
        assert_eq!(s.read(reader), Read::Wait);
        s.put(3, (0, 4), block(4));
        assert_eq!(drain(&mut s, reader), block(1));
        assert_eq!((s.failures(), s.exceeded()), (1, false));
    }

    /// Блок наказанного уже вошёл в хеш куска — счёт начинается заново.
    #[test]
    fn the_hash_starts_again_without_a_banned_peer() {
        let mut s = store(3, 2);
        s.put(1, (0, 0), block(9));
        s.put(1, (1, 0), block(9));
        s.put(1, (1, 1), block(9));
        assert!(s.banned(1));
        assert_eq!((s.failures(), s.held), (2, 0));
        s.put(2, (0, 0), block(0));
        s.put(2, (0, 1), block(1));
        assert!(s.has((0, 0)) && s.has((0, 1)) && !s.banned(2));
        assert_eq!(s.failures(), 2);
    }

    #[test]
    fn limits() {
        let mut s = store(2, 2);
        s.traffic = 2 * BLOCK;
        s.put(1, (0, 0), block(0));
        s.put(1, (0, 0), block(0));
        assert!(!s.exceeded());
        s.put(1, (0, 0), block(0));
        assert!(s.exceeded(), "повтор тоже скачан");

        // Нужное сейчас не выбрасывается.
        let mut s = store(2, 2);
        s.memory = BLOCK;
        let reader = s.open(0, 2 * BLOCK);
        s.put(1, (0, 0), block(0));
        s.put(1, (0, 0), block(0));
        assert!(!s.exceeded(), "повтор места не требует");
        s.put(1, (0, 1), block(1));
        assert!(s.exceeded() && !s.has((0, 1)));
        assert_eq!(drain(&mut s, reader), block(0));

        // Читая подряд, вперёд качают не больше четверти памяти.
        let mut s = store(100, 8);
        s.memory = 64 * BLOCK;
        let reader = s.open(0, 800 * BLOCK);
        for n in 0..100 {
            assert!(s.needs((n / 8, n % 8)));
            s.put(1, (n / 8, n % 8), block(n));
            drain(&mut s, reader);
        }
        assert!(s.needs((115 / 8, 115 % 8)) && !s.needs((116 / 8, 116 % 8)));
        assert_eq!((s.held, s.exceeded()), (64 * BLOCK, false));
    }
}
