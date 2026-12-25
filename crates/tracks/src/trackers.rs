//! Участники раздачи от трекеров.
//!
//! UDP — клиентом `mtorrent-base`, HTTP и HTTPS — своим запросом через `wreq`.
//! HTTP-клиент той библиотеки не умеет HTTPS, читает ответ любой длины и
//! разбирает его рекурсивно: ответ из одних `l` уронил бы процесс.

use std::fmt::Write;
use std::net::{IpAddr, SocketAddr};
use std::str::FromStr;
use std::time::Duration;

use futures_util::{FutureExt, StreamExt};
use mtorrent_base::trackers::{
    AnnounceEvent, AnnounceRequest, Client as UdpClient, Manager, TrackerUrl,
};
use wreq::dns::{Addrs, Name, Resolve, Resolving};

use crate::bencode::tracker_peers;

/// На весь запрос к HTTP-трекеру.
const TIMEOUT: Duration = Duration::from_secs(20);
/// Ответ длиннее не читается: 100 участников — это 2 КБ.
const MAX_ANSWER: usize = 1 << 20;
/// Сколько участников просить.
const WANT: usize = 100;

/// Кто спрашивает и про какую раздачу.
#[derive(Clone, Copy)]
pub(crate) struct Client {
    pub hash: [u8; 20],
    pub id: [u8; 20],
    pub port: u16,
    /// Годятся и адреса этой машины и внутренней сети (в тестах).
    pub local: bool,
}

/// UDP-клиент; `Manager` работает своей задачей.
pub(crate) fn udp() -> (UdpClient, Manager) {
    mtorrent_base::trackers::init(Default::default())
}

impl Client {
    pub async fn announce(&self, udp: &UdpClient, url: &str) -> Result<Vec<SocketAddr>, String> {
        if !url.starts_with("udp:") {
            return self.announce_http(url).await;
        }
        let url = TrackerUrl::from_str(url).map_err(|e| e.to_string())?;
        let request = AnnounceRequest {
            info_hash: self.hash,
            downloaded: 0,
            left: 1,
            uploaded: 0,
            local_peer_id: self.id.into(),
            listener_port: self.port,
            event: Some(AnnounceEvent::Started),
            num_want: WANT,
        };
        let answer = udp.announce(url, request).await;
        Ok(answer.map_err(|e| e.to_string())?.peers)
    }

    async fn announce_http(&self, url: &str) -> Result<Vec<SocketAddr>, String> {
        let local = self.local;
        let client = wreq::Client::builder()
            .timeout(TIMEOUT)
            .dns_resolver(Resolver { local })
            .redirect(wreq::redirect::Policy::custom(move |attempt| {
                let url = url::Url::parse(&attempt.uri.to_string());
                if attempt.previous.len() > 5 || !url.is_ok_and(|u| local || !is_local(&u)) {
                    return attempt.stop();
                }
                attempt.follow()
            }))
            .build()
            .map_err(|e| e.to_string())?;
        let answer = client.get(self.query(url)).send().await;
        let answer = answer.map_err(|e| e.without_uri().to_string())?;
        if !answer.status().is_success() {
            return Err(format!("status {}", answer.status().as_u16()));
        }
        let mut body = Vec::new();
        let mut stream = answer.bytes_stream();
        while let Some(chunk) = stream.next().await {
            body.extend_from_slice(&chunk.map_err(|e| e.without_uri().to_string())?);
            if body.len() > MAX_ANSWER {
                return Err("answer is too long".into());
            }
        }
        tracker_peers(&body)
    }

    fn query(&self, url: &str) -> String {
        let hex = |bytes: &[u8; 20]| {
            bytes.iter().fold(String::new(), |mut out, b| {
                let _ = write!(out, "%{b:02X}");
                out
            })
        };
        let url = url.split('#').next().unwrap_or_default();
        format!(
            "{url}{}info_hash={}&peer_id={}&port={}&uploaded=0&downloaded=0&left=1\
             &compact=1&numwant={WANT}&event=started",
            if url.contains('?') { '&' } else { '?' },
            hex(&self.hash),
            hex(&self.id),
            self.port,
        )
    }
}

/// Имя трекера, которое ведёт на эту машину, — не трекер (`is_local`).
struct Resolver {
    local: bool,
}

impl Resolve for Resolver {
    fn resolve(&self, name: Name) -> Resolving {
        let local = self.local;
        async move {
            let all = tokio::net::lookup_host((name.as_str(), 0)).await?;
            let good: Vec<_> = all.filter(|a| local || !is_local_ip(a.ip())).collect();
            if good.is_empty() {
                return Err(format!("no public address for {name}").into());
            }
            Ok(Box::new(good.into_iter()) as Addrs)
        }
        .boxed()
    }
}

/// Адрес без хоста, этой машины или внутренней сети. Magnet приходит с чужого
/// сайта, и `tr=http://127.0.0.1:9117/dev/…` вызвал бы служебный запрос Ulov.
pub(crate) fn is_local(tracker: &url::Url) -> bool {
    match tracker.host() {
        None => true,
        Some(url::Host::Ipv4(ip)) => is_local_ip(ip.into()),
        Some(url::Host::Ipv6(ip)) => is_local_ip(ip.into()),
        // У udp:// адрес не разобран: для url это схема без правил.
        Some(url::Host::Domain(name)) => match name.parse() {
            Ok(ip) => is_local_ip(ip),
            Err(_) => {
                let name = name.trim_end_matches('.').to_lowercase();
                name.is_empty() || name == "localhost" || name.ends_with(".localhost")
            }
        },
    }
}

pub(crate) fn is_local_ip(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(ip) => {
            ip.is_loopback() || ip.is_private() || ip.is_link_local() || ip.is_unspecified()
        }
        IpAddr::V6(ip) => {
            ip.is_loopback()
                || ip.is_unique_local()
                || ip.is_unicast_link_local()
                || ip.is_unspecified()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write as _};

    fn client(local: bool) -> Client {
        let mut hash = [0; 20];
        hash[..4].copy_from_slice(b"\xff &a");
        Client {
            hash,
            id: [b'-'; 20],
            port: 6881,
            local,
        }
    }

    /// Сервер на `answers.len()` запросов; отдаёт первые строки запросов.
    fn server(answers: Vec<Vec<u8>>) -> (u16, std::thread::JoinHandle<Vec<String>>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let run = move || {
            let serve = |answer: Vec<u8>| {
                let (mut s, _) = listener.accept().unwrap();
                let mut request = Vec::new();
                let mut buf = [0; 4096];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = s.read(&mut buf).unwrap();
                    request.extend_from_slice(&buf[..n]);
                }
                let _ = s.write_all(&answer);
                let request = String::from_utf8(request).unwrap();
                request.lines().next().unwrap().to_owned()
            };
            answers.into_iter().map(serve).collect()
        };
        (port, std::thread::spawn(run))
    }

    fn ok(body: &[u8]) -> Vec<u8> {
        let head = "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n";
        [head.as_bytes(), body].concat()
    }

    fn redirect(to: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 302 Found\r\nLocation: {to}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
        .into()
    }

    const PEER: &[u8] = b"d5:peers6:\x01\x02\x03\x04\0\x50e";

    #[tokio::test]
    async fn an_http_tracker_is_asked() {
        let (port, server) = server(vec![ok(PEER), redirect("/b?c=1"), ok(PEER)]);
        for path in ["ann?x=1#y", "ann"] {
            let url = format!("http://localhost:{port}/{path}");
            let peers = client(true).announce_http(&url).await.unwrap();
            assert_eq!(peers, ["1.2.3.4:80".parse().unwrap()]);
        }
        let query = "info_hash=%FF%20%26%61%00%00%00%00%00%00%00%00%00%00%00%00%00%00%00%00\
                     &peer_id=%2D%2D%2D%2D%2D%2D%2D%2D%2D%2D%2D%2D%2D%2D%2D%2D%2D%2D%2D%2D\
                     &port=6881&uploaded=0&downloaded=0&left=1&compact=1&numwant=100&event=started";
        assert_eq!(
            server.join().unwrap(),
            [
                format!("GET /ann?x=1&{query} HTTP/1.1"),
                format!("GET /ann?{query} HTTP/1.1"),
                "GET /b?c=1 HTTP/1.1".into(),
            ]
        );
    }

    #[tokio::test]
    async fn bad_answers_of_an_http_tracker() {
        let long = [b"d1:a2000000:", &[b'x'; 2_000_000][..], b"e"].concat();
        let deep = b"l".repeat(1_000_000);
        let not_found = b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_vec();
        let (port, server) = server(vec![ok(&long), ok(&deep), not_found]);
        for expected in ["answer is too long", "bad answer", "status 404"] {
            let url = format!("http://127.0.0.1:{port}/");
            let error = client(true).announce_http(&url).await.unwrap_err();
            assert_eq!(error, expected);
        }
        server.join().unwrap();
        let error = client(true).announce_http("http://a b/").await;
        assert!(error.is_err());
    }

    /// Ни имя, ни редирект не приводят запрос на эту машину.
    #[tokio::test]
    async fn a_tracker_on_this_machine_is_not_asked() {
        // Имя `localhost` отсеивает уже `is_local`; здесь — любое имя, которое
        // ведёт на 127.0.0.1.
        let resolver = Resolver { local: false };
        assert!(resolver.resolve("localhost".into()).await.is_err());
        let resolver = Resolver { local: true };
        assert!(resolver.resolve("localhost".into()).await.is_ok());
        let nobody = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        nobody.set_nonblocking(true).unwrap();
        let url = format!("http://localhost:{}/", nobody.local_addr().unwrap().port());
        assert!(client(false).announce_http(&url).await.is_err());
        assert!(nobody.accept().is_err(), "соединились с этой машиной");

        // Сам адрес не проверяется — это дело `probe_magnet`; редирект — здесь.
        let (port, server) = server(vec![redirect("http://127.0.0.1:9/dev/x")]);
        let url = format!("http://127.0.0.1:{port}/");
        let error = client(false).announce_http(&url).await.unwrap_err();
        assert_eq!(error, "status 302");
        server.join().unwrap();
    }

    #[tokio::test]
    async fn an_https_tracker_gets_tls() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("https://{}/", listener.local_addr().unwrap());
        let listener = tokio::net::TcpListener::from_std(listener).unwrap();
        let (udp, _manager) = udp();
        let client = client(true);
        let hello = async {
            let (s, _) = listener.accept().await.unwrap();
            let mut first = [0];
            while s.peek(&mut first).await.unwrap() == 0 {}
            first
        };
        let (error, hello) = tokio::join!(client.announce(&udp, &url), hello);
        assert!(error.is_err());
        assert_eq!(hello, [0x16], "ClientHello");
    }

    /// UDP-трекер (BEP 15): сначала соединение, потом анонс.
    #[tokio::test(flavor = "local")]
    async fn a_udp_tracker_is_asked() {
        let tracker = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let url = format!("udp://{}/announce", tracker.local_addr().unwrap());
        let (udp, manager) = udp();
        tokio::task::spawn_local(manager.run());
        let serve = async {
            let mut buf = [0; 200];
            let (_, from) = tracker.recv_from(&mut buf).await.unwrap();
            let connect = [&[0, 0, 0, 0], &buf[12..16], &[7; 8]].concat();
            tracker.send_to(&connect, from).await.unwrap();
            let (n, from) = tracker.recv_from(&mut buf).await.unwrap();
            let request = buf[..n].to_vec();
            let head = [&[0, 0, 0, 1], &buf[12..16], &[0; 12]].concat();
            let answer = [&head[..], &[1, 2, 3, 4, 0, 80]].concat();
            tracker.send_to(&answer, from).await.unwrap();
            request
        };
        let client = client(true);
        let (peers, request) = tokio::join!(client.announce(&udp, &url), serve);
        assert_eq!(peers.unwrap(), ["1.2.3.4:80".parse().unwrap()]);
        assert_eq!(request[..8], [7; 8]);
        assert_eq!(request[16..36], client.hash);
        assert_eq!(request[36..56], client.id);
        assert_eq!(request[92..98], [0, 0, 0, 100, 0x1a, 0xe1]);
        assert!(client.announce(&udp, "udp:").await.is_err());
    }
}
