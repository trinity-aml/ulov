//! BitTorrent-клиент на одну раздачу, поверх протоколов `mtorrent-base`.
//!
//! Клиент живёт, пока идёт анализ, в своём потоке: участники, поиск их через
//! DHT, трекеры и обмен (PEX), сведения о раздаче, загрузка блоков, которые
//! просит `Store`. Кончился анализ — закрыты все соединения и порты. Раздачи
//! назад нет, входящих соединений — тоже.
//!
//! Протоколы библиотеки держатся одного потока (`spawn_local`), поэтому он свой.

use std::collections::{HashMap, HashSet};
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use bytes::Bytes;
use mtorrent_base::pwp::{
    self, BlockInfo, ChannelError, DownloaderMessage, ExtendedHandshake, ExtendedMessage,
    Extension, UploaderMessage,
};
use mtorrent_base::{pe, utp};
use mtorrent_utils::{peer_id::PeerId, split_stream::SplitStream};
use sha1::{Digest, Sha1};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpStream, UdpSocket};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, SemaphorePermit, mpsc, oneshot, watch};
use tokio::task::spawn_local;
use tokio::time::{Instant, sleep, sleep_until, timeout};

use crate::bencode::Info;
use crate::pieces::{BLOCK, Key, LATE, Read, Store};
use crate::trackers;

/// Стек потока клиента. Библиотека разбирает bencode рекурсивно и без предела
/// вложенности, а UDP-пакет в 64 КБ из одних `l` приходит от кого угодно: на
/// обычных 2 МБ он ронял бы весь процесс. Замер: такому пакету нужно до 32 МБ, в
/// отладочной сборке — до 64. Память занимается, только когда стек вырос.
const STACK: usize = 256 << 20;
/// Соединений сразу, вместе с начатыми.
const CONNECTIONS: usize = 60;
/// Больше адресов на одну раздачу не пробуется.
const MAX_CANDIDATES: usize = 2000;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Участник, который отдавал и пропал, пробуется снова через столько.
const RECONNECT: Duration = Duration::from_secs(3);
/// Бесполезный участник уступает место, если других адресов хватает.
const USELESS: Duration = Duration::from_secs(30);
/// У скольких участников сразу качать сведения о раздаче и сколько ждать
/// каждой их части.
const INFO_SOURCES: usize = 3;
const INFO_TIMEOUT: Duration = Duration::from_secs(10);
/// Сведения длиннее — не раздача (в Go предел тот же).
const MAX_INFO: usize = 16 << 20;
/// Номер куска больше — не бывает.
const MAX_PIECES: usize = 1 << 24;

const _: () = assert!(BLOCK == pwp::MAX_BLOCK_SIZE as u64);

pub(crate) struct Config {
    pub hash: [u8; 20],
    pub trackers: Vec<String>,
    /// Участники, известные заранее.
    pub peers: Vec<SocketAddr>,
    /// Каталог, где DHT хранит известные узлы; `None` — без DHT.
    pub dht: Option<PathBuf>,
    /// Годятся и адреса этой машины и внутренней сети (в тестах).
    pub local: bool,
    /// Память под куски.
    pub memory: u64,
    pub traffic: u64,
}

struct Torrent {
    video: (u64, u64),
    store: Mutex<Store>,
}

struct Shared {
    config: Config,
    id: [u8; 20],
    torrent: OnceLock<Result<Torrent, String>>,
    /// Пришли данные: сведения о раздаче или блок.
    data: watch::Sender<()>,
    /// Сменилось то, что нужно качать.
    wanted: watch::Sender<()>,
    found: mpsc::Sender<SocketAddr>,
    /// Места для соединений и для загрузки сведений.
    slots: Arc<Semaphore>,
    info_slots: Semaphore,
}

impl Shared {
    fn store(&self) -> Option<MutexGuard<'_, Store>> {
        let torrent = self.torrent.get()?.as_ref().ok()?;
        Some(torrent.store.lock().unwrap_or_else(PoisonError::into_inner))
    }

    fn set_torrent(&self, torrent: Result<Torrent, String>) {
        let _ = self.torrent.set(torrent);
        self.data.send_replace(());
        self.wanted.send_replace(());
    }

    /// Адрес из сети: свои адреса от чужих людей не нужны.
    fn add_peer(&self, addr: SocketAddr) {
        if addr.port() != 0 && (self.config.local || !trackers::is_local_ip(addr.ip())) {
            // Переполнено — адресов и так хватает.
            let _ = self.found.try_send(addr);
        }
    }
}

/// Клиент; брошен — его поток кончается.
pub(crate) struct Swarm {
    shared: Arc<Shared>,
    _stop: oneshot::Sender<()>,
}

impl Swarm {
    /// `permit` освобождается, когда поток клиента кончился.
    pub fn start(config: Config, permit: OwnedSemaphorePermit) -> Result<Swarm, String> {
        let (found, candidates) = mpsc::channel(1000);
        let (stop, stopped) = oneshot::channel::<()>();
        let shared = Arc::new(Shared {
            config,
            id: *PeerId::generate_new(),
            torrent: OnceLock::new(),
            data: watch::Sender::new(()),
            wanted: watch::Sender::new(()),
            found,
            slots: Arc::new(Semaphore::new(CONNECTIONS)),
            info_slots: Semaphore::new(INFO_SOURCES),
        });
        let s = shared.clone();
        let client = move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build_local(Default::default());
            match runtime {
                Ok(runtime) => {
                    runtime.block_on(async {
                        tokio::select! {
                            _ = stopped => {}
                            () = run(s, candidates) => {}
                        }
                    });
                    // Не ждать DNS-запросов, которые ещё идут.
                    runtime.shutdown_background();
                }
                Err(e) => s.set_torrent(Err(format!("torrent client: {e}"))),
            }
            drop(permit);
        };
        std::thread::Builder::new()
            .name("torrent".into())
            .stack_size(STACK)
            .spawn(client)
            .map_err(|e| format!("torrent client: {e}"))?;
        Ok(Swarm {
            shared,
            _stop: stop,
        })
    }

    /// Ждёт сведений о раздаче. Начало видеофайла и его длина.
    pub async fn video(&self) -> Result<(u64, u64), String> {
        let mut data = self.shared.data.subscribe();
        loop {
            if let Some(torrent) = self.shared.torrent.get() {
                return torrent.as_ref().map(|t| t.video).map_err(Clone::clone);
            }
            let _ = data.changed().await;
        }
    }

    /// Байты раздачи `start..end`; ждёт сведений о ней тот, кто зовёт.
    pub fn read(&self, start: u64, end: u64) -> Stream {
        let store = self.shared.store();
        let reader = store.map_or(0, |mut s| s.open(start, end));
        self.shared.wanted.send_replace(());
        Stream {
            shared: self.shared.clone(),
            reader,
        }
    }

    /// Ждёт, пока не кончится память под куски.
    pub async fn exceeded(&self) {
        let mut data = self.shared.data.subscribe();
        while !self.shared.store().is_some_and(|s| s.exceeded()) {
            let _ = data.changed().await;
        }
    }

    /// Сколько раз выбрасывалось уже скачанное.
    pub fn failures(&self) -> usize {
        self.shared.store().map_or(0, |s| s.failures())
    }

    /// Сколько байт прислали участники.
    pub fn received(&self) -> u64 {
        self.shared.store().map_or(0, |s| s.received())
    }
}

/// Отрезок раздачи по порядку. Брошен — его блоки больше не качаются.
pub(crate) struct Stream {
    shared: Arc<Shared>,
    reader: u64,
}

impl Stream {
    pub async fn next(&mut self) -> Option<Bytes> {
        let mut data = self.shared.data.subscribe();
        loop {
            let read = self.shared.store()?.read(self.reader);
            match read {
                Read::Data(bytes) => {
                    self.shared.wanted.send_replace(());
                    return Some(bytes);
                }
                Read::Wait => {
                    let _ = data.changed().await;
                }
                Read::End => return None,
            }
        }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        if let Some(mut store) = self.shared.store() {
            store.close(self.reader);
        }
        self.shared.wanted.send_replace(());
    }
}

/// Поиск участников и соединения с ними. Сама не кончается.
async fn run(s: Arc<Shared>, mut candidates: mpsc::Receiver<SocketAddr>) {
    // Порт uTP объявляется и как свой: другого нет.
    let any: SocketAddr = match s.config.local {
        true => ([127, 0, 0, 1], 0).into(),
        false => ([0, 0, 0, 0], 0).into(),
    };
    let (mut port, mut utp) = (0, None);
    if let Ok(socket) = UdpSocket::bind(any).await {
        port = socket.local_addr().map_or(0, |a| a.port());
        let (endpoint, _, driver) = utp::new_endpoint(socket);
        spawn_local(driver.run());
        utp = Some(endpoint);
    }
    if let Some(dir) = s.config.dht.clone() {
        spawn_local(search_dht(s.clone(), dir, any, port));
    }
    let (udp, manager) = trackers::udp();
    spawn_local(manager.run());
    let client = trackers::Client {
        hash: s.config.hash,
        id: s.id,
        port,
        local: s.config.local,
    };
    for url in s.config.trackers.clone() {
        let (s, udp) = (s.clone(), udp.clone());
        spawn_local(async move {
            match client.announce(&udp, &url).await {
                Ok(peers) => peers.into_iter().for_each(|p| s.add_peer(p)),
                Err(e) => tracing::debug!("tracks: tracker {url}: {e}"),
            }
        });
    }

    let mut seen = HashSet::new();
    for addr in s.config.peers.clone() {
        seen.insert(addr);
        connect_peer(&s, seen.len(), addr, &utp).await;
    }
    while let Some(addr) = candidates.recv().await {
        if seen.len() < MAX_CANDIDATES && seen.insert(addr) {
            connect_peer(&s, seen.len(), addr, &utp).await;
        }
    }
}

/// Заводит задачу участника, когда освободится место.
async fn connect_peer(
    s: &Arc<Shared>,
    me: usize,
    addr: SocketAddr,
    utp: &Option<utp::EndpointHandle>,
) {
    let slot = s.slots.clone().acquire_owned().await;
    let (s, utp) = (s.clone(), utp.clone());
    spawn_local(async move {
        let _slot = slot;
        while let Ok(channels) = connect(&s, addr, utp.as_ref()).await {
            let useful = serve(&s, me, channels).await;
            if !useful {
                return;
            }
            sleep(RECONNECT).await;
        }
    });
}

/// Узел DHT. Известные узлы лежат в `dir` между анализами. Библиотека заводит узел
/// один раз: если сети в этот миг не было, он остаётся ни с чем, и поиск тут же
/// кончается, — тогда узел заводится заново.
async fn search_dht(s: Arc<Shared>, dir: PathBuf, bind: SocketAddr, port: u16) {
    if let Err(e) = std::fs::create_dir_all(&dir) {
        tracing::warn!("tracks: dht: {}: {e}", dir.display());
    }
    loop {
        if let Err(e) = search_dht_once(&s, &dir, bind, port).await {
            tracing::debug!("tracks: dht: {e}");
        }
        sleep(RECONNECT).await;
    }
}

async fn search_dht_once(
    s: &Shared,
    dir: &Path,
    bind: SocketAddr,
    port: u16,
) -> Result<(), io::Error> {
    let socket = UdpSocket::bind(bind).await?;
    let (sink, source, driver) = mtorrent_dht::setup_udp(socket);
    let (outbound, inbound, router) = mtorrent_dht::setup_queries(sink, source, None);
    let node = mtorrent_dht::Processor::new(dir.into(), outbound, None);
    let (commands, queue) = mtorrent_dht::setup_commands();
    let search = async {
        let (callback, mut peers) = mpsc::channel(256);
        let command = mtorrent_dht::Command::FindPeers {
            info_hash: s.config.hash,
            callback,
            local_peer_port: port,
        };
        if commands.send(command).await.is_ok() {
            while let Some(addr) = peers.recv().await {
                s.add_peer(addr);
            }
        }
    };
    tokio::select! {
        () = search => {}
        () = driver.run() => {}
        () = router.run() => {}
        () = node.run(inbound, queue) => {}
    }
    Ok(())
}

type Channels = (
    pwp::DownloadChannels,
    pwp::UploadChannels,
    Option<pwp::ExtendedChannels>,
);

/// TCP и uTP сразу — что ответит раньше. uTP — только IPv4.
async fn connect(
    s: &Shared,
    addr: SocketAddr,
    utp: Option<&utp::EndpointHandle>,
) -> io::Result<Channels> {
    let tcp = handshake(s, addr, async || {
        let stream = TcpStream::connect(addr).await?;
        stream.set_nodelay(true)?;
        Ok(stream)
    });
    let utp = async {
        let Some(utp) = utp.filter(|_| addr.is_ipv4()) else {
            return Err(io::ErrorKind::Unsupported.into());
        };
        handshake(s, addr, async || utp.add_outbound_connection(addr).await).await
    };
    tokio::pin!(tcp, utp);
    tokio::select! {
        Ok(channels) = &mut tcp => Ok(channels),
        Ok(channels) = &mut utp => Ok(channels),
        else => Err(io::ErrorKind::ConnectionRefused.into()),
    }
}

/// Сначала шифрованное соединение, как в Go: открытое провайдер может и
/// зарезать. Участник не понял — ещё раз, открыто.
async fn handshake<S>(
    s: &Shared,
    addr: SocketAddr,
    dial: impl AsyncFn() -> io::Result<S>,
) -> io::Result<Channels>
where
    S: AsyncRead + AsyncWrite + SplitStream + Unpin + 'static,
{
    let mut last = io::ErrorKind::TimedOut.into();
    for encrypt in [true, false] {
        // Не соединились — и во второй раз не выйдет.
        let mut stream = timeout(CONNECT_TIMEOUT, dial()).await??;
        let work = async {
            let crypto = match encrypt {
                true => pe::outbound_handshake(&mut stream, &s.config.hash, &[][..]).await?,
                false => None,
            };
            let hash = &s.config.hash;
            pwp::channels_for_outbound_connection(&s.id, hash, true, addr, stream, None, crypto)
                .await
        };
        match timeout(HANDSHAKE_TIMEOUT, work).await {
            Ok(Ok(channels)) => return Ok(channels),
            Ok(Err(e)) => last = e,
            Err(e) => last = e.into(),
        }
    }
    Err(last)
}

/// Разговор с участником до разрыва. Стоит ли соединяться с ним снова.
async fn serve(s: &Shared, me: usize, channels: Channels) -> bool {
    let (down, up, extended) = channels;
    // `_up` держит канал открытым; участника мы не разблокируем и не отдаём ничего.
    let pwp::UploadChannels(_up, mut requests) = up;
    let ignore = async { while requests.receive_message().await.is_ok() {} };
    let mut download = Download {
        s,
        me,
        has: pwp::Bitfield::new(),
        choked: true,
        asked: HashMap::new(),
        cancelled: HashSet::new(),
        queue: START_QUEUE,
        stalled_until: Instant::now(),
        useful: false,
        useful_at: Instant::now(),
    };
    let end = tokio::select! {
        r = download.run(down) => r,
        r = fetch_info(s, extended) => r,
        () = ignore => Err(ChannelError::ConnectionClosed),
    };
    end.is_err() && download.useful
}

/// Сведения о раздаче (`ut_metadata`) и адреса других участников (PEX). `Ok` —
/// никогда.
async fn fetch_info(
    s: &Shared,
    channels: Option<pwp::ExtendedChannels>,
) -> Result<(), ChannelError> {
    let Some(pwp::ExtendedChannels(mut tx, mut rx)) = channels else {
        return std::future::pending().await;
    };
    let hello = ExtendedHandshake {
        extensions: [Extension::Metadata, Extension::PeerExchange]
            .iter()
            .map(|e| (*e, e.local_id()))
            .collect(),
        ..Default::default()
    };
    let hello = ExtendedMessage::Handshake(Box::new(hello));
    tx.send_message((hello, 0)).await?;

    struct Loading<'a> {
        raw: Vec<u8>,
        parts: HashSet<usize>,
        deadline: Instant,
        _slot: SemaphorePermit<'a>,
    }
    const PART: usize = BLOCK as usize;
    // Номер расширения у участника и длина сведений.
    let mut offer: Option<(u8, usize)> = None;
    let mut loading: Option<Loading> = None;
    loop {
        let wait = loading.as_ref().map(|l| l.deadline);
        tokio::select! {
            message = rx.receive_message() => match message? {
                ExtendedMessage::Handshake(h) => {
                    let id = h.extensions.get(&Extension::Metadata).filter(|id| **id != 0);
                    let size = h.metadata_size.filter(|n| (1..=MAX_INFO).contains(n));
                    offer = id.copied().zip(size);
                }
                ExtendedMessage::MetadataBlock { piece, data, .. } => {
                    let Some(l) = &mut loading else { continue };
                    let at = piece.saturating_mul(PART);
                    let end = l.raw.len().min(at.saturating_add(PART));
                    if at >= end || data.len() != end - at {
                        continue;
                    }
                    l.raw[at..end].copy_from_slice(&data);
                    l.parts.insert(piece);
                    l.deadline = Instant::now() + INFO_TIMEOUT;
                    if l.parts.len() == l.raw.len().div_ceil(PART) {
                        accept_info(s, &l.raw);
                        (offer, loading) = (None, None);
                    }
                }
                ExtendedMessage::MetadataReject { .. } => (offer, loading) = (None, None),
                ExtendedMessage::PeerExchange(p) => p.added.iter().for_each(|a| s.add_peer(*a)),
                _ => {}
            },
            Ok(slot) = s.info_slots.acquire(), if offer.is_some() && loading.is_none() => {
                let Some((id, size)) = offer.filter(|_| s.torrent.get().is_none()) else {
                    offer = None;
                    continue;
                };
                loading = Some(Loading {
                    raw: vec![0; size],
                    parts: HashSet::new(),
                    deadline: Instant::now() + INFO_TIMEOUT,
                    _slot: slot,
                });
                for piece in 0..size.div_ceil(PART) {
                    tx.send_message((ExtendedMessage::MetadataRequest { piece }, id)).await?;
                }
            }
            () = sleep_until(wait.unwrap_or_else(Instant::now)), if wait.is_some() => {
                (offer, loading) = (None, None);
            }
        }
    }
}

/// Сведения верны, если их SHA-1 — это и есть infohash.
fn accept_info(s: &Shared, raw: &[u8]) {
    if <[u8; 20]>::from(Sha1::digest(raw)) != s.config.hash {
        return;
    }
    let info = Info::parse(raw).ok_or("unsupported torrent info");
    s.set_torrent(info.map_err(str::to_owned).and_then(|info| {
        Ok(Torrent {
            video: info.video.ok_or("no video file in torrent")?,
            store: Mutex::new(Store::new(info, s.config.memory, s.config.traffic)),
        })
    }));
}

/// Сколько блоков просить у участника сразу: примерно на полсекунды его
/// скорости. Больше — и прыжок по файлу ждал бы, пока придёт лишнее.
const START_QUEUE: usize = 4;
const QUEUE: std::ops::RangeInclusive<usize> = 2..=128;
const FAST: Duration = Duration::from_millis(400);
const SLOW: Duration = Duration::from_millis(800);

/// Столько не просить ничего у участника, вместо которого блок привёз другой.
/// Иначе молчащий участник раз за разом забирал бы самые срочные блоки.
const STALLED: Duration = Duration::from_secs(10);

/// Загрузка блоков у одного участника.
struct Download<'a> {
    s: &'a Shared,
    me: usize,
    has: pwp::Bitfield,
    choked: bool,
    asked: HashMap<Key, Instant>,
    /// Отменённые запросы: блок мог уже быть в пути, и он тоже пригодится.
    cancelled: HashSet<Key>,
    queue: usize,
    stalled_until: Instant,
    useful: bool,
    useful_at: Instant,
}

impl Drop for Download<'_> {
    fn drop(&mut self) {
        self.release();
    }
}

impl Download<'_> {
    /// Кончается, когда участник больше не нужен (`Ok`) или отключился.
    async fn run(&mut self, channels: pwp::DownloadChannels) -> Result<(), ChannelError> {
        let pwp::DownloadChannels(mut tx, mut rx) = channels;
        let mut wanted = self.s.wanted.subscribe();
        tx.send_message(DownloaderMessage::Interested).await?;
        loop {
            while let Some(block) = self.next_block() {
                tx.send_message(DownloaderMessage::Request(block)).await?;
            }
            // Чужие запросы стареют: их блоки пора просить самому.
            let idle = Duration::from_millis(if self.choked { 5000 } else { 300 });
            tokio::select! {
                message = rx.receive_message() => self.receive(message?),
                _ = wanted.changed() => {
                    for block in self.cancel() {
                        tx.send_message(DownloaderMessage::Cancel(block)).await?;
                    }
                }
                () = sleep(idle) => {}
            }
            let crowded = self.s.slots.available_permits() == 0;
            if crowded && self.useful_at.elapsed() > USELESS {
                return Ok(());
            }
            if self.s.store().is_some_and(|s| s.banned(self.me)) {
                tracing::debug!("tracks: peer {} sent corrupted data", self.me);
                return Ok(());
            }
        }
    }

    fn release(&mut self) {
        self.asked.clear();
        if let Some(mut store) = self.s.store() {
            store.release(self.me);
        }
        self.s.wanted.send_replace(());
    }

    fn next_block(&mut self) -> Option<BlockInfo> {
        if self.choked || self.asked.len() >= self.queue {
            return None;
        }
        let mut store = self.s.store()?;
        let has = |piece: usize| self.has.get(piece).is_some_and(|b| *b);
        let now = Instant::now();
        if now < self.stalled_until {
            return None;
        }
        let key = store.next(self.me, has, now.into_std())?;
        self.asked.insert(key, now);
        Some(block_info(&store, key))
    }

    /// Запросы, которые стали не нужны: читатель ушёл или блок привёз другой.
    fn cancel(&mut self) -> Vec<BlockInfo> {
        let Some(mut store) = self.s.store() else {
            return Vec::new();
        };
        let gone = self.asked.extract_if(|key, _| !store.needs(*key));
        let gone: Vec<(Key, Instant)> = gone.collect();
        for (key, at) in &gone {
            store.give_up(self.me, *key);
            self.cancelled.insert(*key);
            if store.has(*key) && at.elapsed() >= LATE {
                self.stalled_until = Instant::now() + STALLED;
            }
        }
        gone.iter()
            .map(|(key, _)| block_info(&store, *key))
            .collect()
    }

    fn receive(&mut self, message: UploaderMessage) {
        match message {
            UploaderMessage::Choke => {
                self.choked = true;
                self.release();
            }
            UploaderMessage::Unchoke => self.choked = false,
            UploaderMessage::Bitfield(b) => self.has = b,
            UploaderMessage::Have { piece_index } => {
                if piece_index < MAX_PIECES {
                    if piece_index >= self.has.len() {
                        self.has.resize(piece_index + 1, false);
                    }
                    self.has.set(piece_index, true);
                }
            }
            UploaderMessage::Block(info, data) => self.receive_block(&info, data),
        }
    }

    fn receive_block(&mut self, info: &BlockInfo, data: Vec<u8>) {
        let key = (info.piece_index, info.in_piece_offset / BLOCK as usize);
        let asked = self.asked.remove(&key);
        if asked.is_none() && !self.cancelled.remove(&key) {
            return;
        }
        let Some(mut store) = self.s.store() else {
            return;
        };
        if store.span(key) != (info.in_piece_offset, data.len()) {
            store.give_up(self.me, key);
            return;
        }
        store.put(self.me, key, data);
        drop(store);
        self.stalled_until = Instant::now();
        if let Some(at) = asked {
            if at.elapsed() < FAST {
                self.queue += 1;
            } else if at.elapsed() > SLOW {
                self.queue -= 1;
            }
            self.queue = self.queue.clamp(*QUEUE.start(), *QUEUE.end());
        }
        (self.useful, self.useful_at) = (true, Instant::now());
        self.s.data.send_replace(());
        self.s.wanted.send_replace(());
    }
}

fn block_info(store: &Store, key: Key) -> BlockInfo {
    let (in_piece_offset, block_length) = store.span(key);
    BlockInfo {
        piece_index: key.0,
        in_piece_offset,
        block_length,
    }
}
