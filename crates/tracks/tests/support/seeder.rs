//! Раздающий для тестов: одна раздача из памяти, по TCP или uTP. Умеет вести
//! себя плохо.

use std::collections::VecDeque;
use std::io;
use std::net::SocketAddr;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use futures_util::StreamExt;
use mtorrent_base::pwp::{
    self, DownloaderMessage, ExtendedHandshake, ExtendedMessage, Extension, PeerExchangeData,
    UploaderMessage,
};
use mtorrent_base::{pe, utp};
use mtorrent_utils::split_stream::SplitStream;
use sha1::{Digest, Sha1};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::task::spawn_local;
use tokio::time::Instant;

pub const PIECE: usize = 64 << 10;

pub struct Torrent {
    pub hash: [u8; 20],
    pub info: Vec<u8>,
    /// Содержимое всех файлов подряд.
    pub content: Vec<u8>,
}

impl Torrent {
    pub fn new(files: &[(&str, &[u8])]) -> Torrent {
        let content: Vec<u8> = files.iter().flat_map(|(_, data)| *data).copied().collect();
        let mut info = b"d5:filesl".to_vec();
        for (name, data) in files {
            let file = format!("d6:lengthi{}e4:pathl{}:{name}ee", data.len(), name.len());
            info.extend(file.bytes());
        }
        let hashes: Vec<u8> = content.chunks(PIECE).flat_map(Sha1::digest).collect();
        // Длинный комментарий: сведения не помещаются в одну часть (16 КиБ).
        let comment = "c".repeat(40_000);
        let rest = format!(
            "e4:name1:x7:comment40000:{comment}12:piece lengthi{PIECE}e6:pieces{}:",
            hashes.len()
        );
        info.extend(rest.bytes().chain(hashes).chain(*b"e"));
        Torrent {
            hash: Sha1::digest(&info).into(),
            info,
            content,
        }
    }

    pub fn infohash(&self) -> String {
        self.hash.iter().map(|b| format!("{b:02x}")).collect()
    }
}

/// Странный раздающий после стольких блоков ненадолго перестаёт отдавать.
const ODD_CHOKE: usize = 20;
/// Начало блока, который он присылает без просьбы — и неверный.
const ODD_BLOCK: usize = 40 * PIECE;

#[derive(Clone)]
pub struct Behavior {
    pub utp: bool,
    /// Принимает только шифрованные (`true`) или только открытые соединения.
    pub encrypted: Option<bool>,
    /// Отдаёт сведения о раздаче; `Some(false)` — испорченные.
    pub info: Option<bool>,
    /// Есть куски раздачи.
    pub pieces: bool,
    /// Портит каждый блок.
    pub corrupt: bool,
    /// Берёт запросы и не отвечает.
    pub silent: bool,
    /// Рвёт соединение после стольких блоков.
    pub drop_after: usize,
    /// Пауза перед каждым блоком.
    pub delay: Duration,
    /// Участники, о которых он рассказывает.
    pub pex: Vec<SocketAddr>,
    /// Пауза перед каждой частью сведений о раздаче.
    pub info_delay: Duration,
    /// Слушается `Cancel`: отменённый блок не присылает.
    pub cancels: bool,
    /// Ведёт себя непривычно, но по правилам, и шлёт лишнее, которое нужно
    /// пропустить (`ODD_CHOKE`, `ODD_BLOCK`).
    pub odd: bool,
    /// Вместо разговора шлёт сообщение с 16 тысячами вложенных списков.
    pub deep: bool,
}

impl Default for Behavior {
    fn default() -> Self {
        Behavior {
            utp: false,
            encrypted: None,
            info: Some(true),
            pieces: true,
            corrupt: false,
            silent: false,
            drop_after: usize::MAX,
            delay: Duration::ZERO,
            pex: Vec::new(),
            info_delay: Duration::ZERO,
            cancels: false,
            odd: false,
            deep: false,
        }
    }
}

pub struct Seeder {
    pub addr: SocketAddr,
    /// Соединений, с которыми дошло до разговора.
    pub connections: Arc<AtomicUsize>,
    /// Из них шифрованных.
    pub encrypted: Arc<AtomicUsize>,
    /// Какие блоки (начало в раздаче) просили.
    pub asked: Arc<Mutex<Vec<usize>>>,
    _stop: tokio::sync::oneshot::Sender<()>,
}

impl Seeder {
    pub fn start(torrent: &Arc<Torrent>, behavior: Behavior) -> Seeder {
        let connections = Arc::new(AtomicUsize::new(0));
        let encrypted = Arc::new(AtomicUsize::new(0));
        let asked = Arc::new(Mutex::new(Vec::new()));
        let peer = Peer {
            torrent: torrent.clone(),
            behavior,
            connections: connections.clone(),
            encrypted: encrypted.clone(),
            asked: asked.clone(),
        };
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let (send_addr, addr) = mpsc::channel();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build_local(Default::default())
                .unwrap();
            runtime.block_on(async {
                tokio::select! {
                    _ = stopped => {}
                    () = listen(Rc::new(peer), send_addr) => {}
                }
            });
            runtime.shutdown_background();
        });
        Seeder {
            addr: addr.recv().unwrap(),
            connections,
            encrypted,
            asked,
            _stop: stop,
        }
    }
}

struct Peer {
    torrent: Arc<Torrent>,
    behavior: Behavior,
    connections: Arc<AtomicUsize>,
    encrypted: Arc<AtomicUsize>,
    asked: Arc<Mutex<Vec<usize>>>,
}

async fn listen(peer: Rc<Peer>, addr: mpsc::Sender<SocketAddr>) {
    if peer.behavior.utp {
        let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        addr.send(socket.local_addr().unwrap()).unwrap();
        let (endpoint, mut inbound, driver) = utp::new_endpoint(socket);
        spawn_local(driver.run());
        while let Some((from, data)) = inbound.next().await {
            let (peer, endpoint) = (peer.clone(), endpoint.clone());
            spawn_local(async move {
                let stream = endpoint.add_inbound_connection(from, data).await?;
                peer.accept(stream, from, true).await
            });
        }
        return;
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    addr.send(listener.local_addr().unwrap()).unwrap();
    loop {
        let (mut stream, from) = listener.accept().await.unwrap();
        let peer = peer.clone();
        spawn_local(async move {
            let mut head = [0; 20];
            while stream.peek(&mut head).await? < head.len() {}
            let encrypted = head != *b"\x13BitTorrent protocol";
            if peer.behavior.encrypted.is_some_and(|e| e != encrypted) {
                return Ok(());
            }
            if peer.behavior.deep {
                return peer.send_deep(&mut stream).await;
            }
            peer.accept(stream, from, encrypted).await
        });
    }
}

impl Peer {
    /// Открытый протокол руками: рукопожатие и расширенное рукопожатие из `l`.
    async fn send_deep(&self, stream: &mut tokio::net::TcpStream) -> io::Result<()> {
        let mut hello = [0; 68];
        stream.read_exact(&mut hello).await?;
        stream.write_all(&hello[..48]).await?;
        stream.write_all(&[b'd'; 20]).await?;
        let body = [&[20, 0][..], &[b'l'; 16_000]].concat();
        stream.write_u32(body.len() as u32).await?;
        stream.write_all(&body).await?;
        self.connections.fetch_add(1, Ordering::SeqCst);
        // Пусть дочитает.
        tokio::time::sleep(Duration::from_secs(5)).await;
        Ok(())
    }

    async fn accept<S>(&self, mut stream: S, from: SocketAddr, encrypted: bool) -> io::Result<()>
    where
        S: AsyncRead + AsyncWrite + SplitStream + Unpin + 'static,
    {
        let hash = &self.torrent.hash;
        let crypto = match encrypted {
            true => pe::inbound_handshake(&mut stream, hash, &mut Vec::new()).await?,
            false => None,
        };
        let id = [b's'; 20];
        let (down, up, extended) =
            pwp::channels_for_inbound_connection(&id, hash, true, from, stream, crypto).await?;
        self.connections.fetch_add(1, Ordering::SeqCst);
        self.encrypted.fetch_add(encrypted.into(), Ordering::SeqCst);
        let pwp::DownloadChannels(_tx, mut rest) = down;
        tokio::select! {
            _ = self.upload(up) => {}
            _ = self.extensions(extended.unwrap()) => {}
            () = async { while rest.receive_message().await.is_ok() {} } => {}
        }
        Ok(())
    }

    async fn upload(&self, channels: pwp::UploadChannels) -> Result<(), pwp::ChannelError> {
        let pwp::UploadChannels(mut tx, mut rx) = channels;
        let b = &self.behavior;
        let count = self.torrent.content.len().div_ceil(PIECE);
        if b.pieces {
            // Последний кусок — отдельным сообщением, у странного — и все прочие.
            let mut first = count - 1;
            if b.odd {
                first = 0;
            } else {
                let mut has = pwp::Bitfield::repeat(true, count);
                has.set(first, false);
                has.resize(count.next_multiple_of(8), false);
                tx.send_message(UploaderMessage::Bitfield(has)).await?;
            }
            for piece_index in first..count {
                tx.send_message(UploaderMessage::Have { piece_index })
                    .await?;
            }
        }
        let (mut queue, mut served) = (VecDeque::<pwp::BlockInfo>::new(), 0);
        let mut next = Instant::now();
        loop {
            let ready = !queue.is_empty() && !b.silent;
            let message = tokio::select! {
                message = rx.receive_message() => message?,
                () = tokio::time::sleep_until(next), if ready => {
                    let Some(info) = queue.pop_front() else { continue };
                    let start = info.piece_index * PIECE + info.in_piece_offset;
                    let mut data = self.torrent.content[start..start + info.block_length].to_vec();
                    if b.corrupt {
                        data[0] ^= 1;
                    }
                    if b.odd && served == 0 {
                        data.pop();
                    }
                    tx.send_message(UploaderMessage::Block(info, data)).await?;
                    served += 1;
                    next = Instant::now() + b.delay;
                    if served == b.drop_after {
                        return Ok(());
                    }
                    if b.odd && served == 1 {
                        let piece_index = ODD_BLOCK / PIECE;
                        let info = pwp::BlockInfo { piece_index, in_piece_offset: 0, block_length: pwp::MAX_BLOCK_SIZE };
                        let data = vec![0; pwp::MAX_BLOCK_SIZE];
                        tx.send_message(UploaderMessage::Block(info, data)).await?;
                    }
                    if b.odd && served == ODD_CHOKE {
                        tx.send_message(UploaderMessage::Choke).await?;
                        // Что просят до разрешения, пропадает.
                        let pause = Duration::from_millis(300);
                        let deaf = async { while rx.receive_message().await.is_ok() {} };
                        let _ = tokio::time::timeout(pause, deaf).await;
                        queue.clear();
                        tx.send_message(UploaderMessage::Unchoke).await?;
                    }
                    continue;
                }
            };
            match message {
                DownloaderMessage::Interested => {
                    tx.send_message(UploaderMessage::Unchoke).await?;
                }
                DownloaderMessage::Request(info) => {
                    let start = info.piece_index * PIECE + info.in_piece_offset;
                    self.asked.lock().unwrap().push(start);
                    assert!(b.pieces, "просят то, чего нет");
                    if queue.is_empty() {
                        next = Instant::now() + b.delay;
                    }
                    queue.push_back(info);
                }
                DownloaderMessage::Cancel(info) if b.cancels => queue.retain(|i| *i != info),
                _ => {}
            }
        }
    }

    async fn extensions(&self, channels: pwp::ExtendedChannels) -> Result<(), pwp::ChannelError> {
        let pwp::ExtendedChannels(mut tx, mut rx) = channels;
        let info = &self.torrent.info;
        let hello = ExtendedHandshake {
            extensions: [Extension::Metadata, Extension::PeerExchange]
                .iter()
                .map(|e| (*e, e.local_id()))
                .collect(),
            metadata_size: self.behavior.info.map(|_| info.len()),
            ..Default::default()
        };
        let hello = ExtendedMessage::Handshake(Box::new(hello));
        tx.send_message((hello, 0)).await?;
        let mut theirs = Default::default();
        loop {
            match rx.receive_message().await? {
                ExtendedMessage::Handshake(h) => {
                    theirs = h.extensions;
                    let pex = PeerExchangeData {
                        added: self.behavior.pex.iter().copied().collect(),
                        dropped: Default::default(),
                    };
                    let id = theirs[&Extension::PeerExchange];
                    let pex = ExtendedMessage::PeerExchange(Box::new(pex));
                    tx.send_message((pex, id)).await?;
                }
                ExtendedMessage::MetadataRequest { piece } => {
                    let start = piece * pwp::MAX_BLOCK_SIZE;
                    let end = info.len().min(start + pwp::MAX_BLOCK_SIZE);
                    tokio::time::sleep(self.behavior.info_delay).await;
                    let mut data = info[start..end].to_vec();
                    if self.behavior.info == Some(false) {
                        data[0] ^= 1;
                    }
                    let block = |data| ExtendedMessage::MetadataBlock {
                        piece,
                        total_size: info.len(),
                        data,
                    };
                    let id = theirs[&Extension::Metadata];
                    if self.behavior.odd {
                        tx.send_message((block(vec![0]), id)).await?;
                    }
                    tx.send_message((block(data), id)).await?;
                }
                _ => {}
            }
        }
    }
}
