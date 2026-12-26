//! What the backend-TLS and reload tests share: a proxy to send requests to,
//! and backends that say who they are.
#![allow(dead_code)]

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use postrust_proxy::config::ProxyConfig;
use postrust_proxy::health::HealthChecker;
use postrust_proxy::ratelimit::RateLimiter;
use postrust_proxy::vendored::ProxyService;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, RwLock};
use tokio_util::sync::{CancellationToken, DropGuard};

pub const WEBSOCKET: &str = "Upgrade: websocket\r\nConnection: Upgrade\r\n\
     Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n";

/// Read up to the end of a message head; `None` on EOF before one arrived.
pub async fn read_head<S: AsyncRead + Unpin>(stream: &mut S) -> Option<String> {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        match stream.read(&mut byte).await {
            Ok(1) => head.push(byte[0]),
            _ => return None,
        }
    }
    Some(String::from_utf8_lossy(&head).into_owned())
}

/// Answer HTTP/1.1 on `stream` with `name`, whatever is asked.
///
/// A WebSocket upgrade gets a 101, and then its bytes back. `/slow/wait` waits for
/// `release` first. `/health` is counted.
pub async fn answer<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S,
    name: &str,
    release: &Notify,
    checks: &AtomicUsize,
) {
    while let Some(head) = read_head(&mut stream).await {
        let head = head.to_ascii_lowercase();
        if head.contains("upgrade: websocket") {
            let _ = stream
                .write_all(
                    b"HTTP/1.1 101 Switching Protocols\r\n\
                      Upgrade: websocket\r\nConnection: Upgrade\r\n\r\n",
                )
                .await;
            let mut buf = [0u8; 1024];
            while let Ok(n @ 1..) = stream.read(&mut buf).await {
                if stream.write_all(&buf[..n]).await.is_err() || stream.flush().await.is_err() {
                    return;
                }
            }
            return;
        }
        if head.starts_with("get /slow/wait") {
            release.notified().await;
        }
        if head.starts_with("get /health") {
            checks.fetch_add(1, Ordering::SeqCst);
        }
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{name}",
            name.len()
        );
        if stream.write_all(response.as_bytes()).await.is_err() || stream.flush().await.is_err() {
            return;
        }
    }
}

/// A cleartext backend.
pub struct Plain {
    pub addr: SocketAddr,
    pub release: Arc<Notify>,
    pub checks: Arc<AtomicUsize>,
}

pub async fn plain_backend(name: &'static str) -> Plain {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let release = Arc::new(Notify::new());
    let checks = Arc::new(AtomicUsize::new(0));
    let (r, c) = (release.clone(), checks.clone());
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let (r, c) = (r.clone(), c.clone());
            tokio::spawn(async move { answer(stream, name, &r, &c).await });
        }
    });
    Plain {
        addr,
        release,
        checks,
    }
}

/// A proxy listening on 127.0.0.1, stopped when dropped.
pub struct Proxy {
    pub addr: SocketAddr,
    pub service: Arc<ProxyService>,
    pub health: Arc<HealthChecker>,
    pub cancel: CancellationToken,
    _stop: DropGuard,
}

pub async fn proxy(config: ProxyConfig) -> Proxy {
    let health = Arc::new(HealthChecker::new());
    let service = Arc::new(ProxyService::new(
        Arc::new(RwLock::new(config)),
        health.clone(),
        Arc::new(RateLimiter::default()),
    ));
    service.load_config().await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let cancel = CancellationToken::new();
    tokio::spawn(
        service
            .clone()
            .serve_http_listener(listener, cancel.clone()),
    );
    Proxy {
        addr,
        service,
        health,
        _stop: cancel.clone().drop_guard(),
        cancel,
    }
}

impl Proxy {
    /// Send a request on a fresh connection, and return the connection.
    pub async fn send(&self, host: &str, path: &str, headers: &str) -> TcpStream {
        let mut stream = TcpStream::connect(self.addr).await.unwrap();
        let request = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\n{headers}\r\n");
        stream.write_all(request.as_bytes()).await.unwrap();
        stream
    }

    /// Status and body of a request.
    pub async fn get(&self, host: &str, path: &str) -> (u16, String) {
        read_response(&mut self.send(host, path, "").await).await
    }
}

pub async fn read_response(stream: &mut TcpStream) -> (u16, String) {
    let read = async {
        let head = read_head(stream).await.expect("no response");
        let status = head.split_whitespace().nth(1).unwrap().parse().unwrap();
        let length = head
            .lines()
            .find_map(|l| {
                let (name, value) = l.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse().unwrap())
            })
            .unwrap_or(0);
        let mut body = vec![0u8; length];
        stream.read_exact(&mut body).await.unwrap();
        (status, String::from_utf8(body).unwrap())
    };
    tokio::time::timeout(Duration::from_secs(10), read)
        .await
        .expect("no response within 10s")
}

/// Send `text` through a tunnel and check that it comes back.
pub async fn echoes(tunnel: &mut TcpStream, text: &str) {
    tunnel.write_all(text.as_bytes()).await.unwrap();
    let mut back = vec![0u8; text.len()];
    tokio::time::timeout(Duration::from_secs(5), tunnel.read_exact(&mut back))
        .await
        .expect("the tunnel went quiet")
        .expect("the tunnel was closed");
    assert_eq!(back, text.as_bytes());
}
