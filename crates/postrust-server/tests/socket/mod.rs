//! A `graphql-transport-ws` client spoken by hand, as the older tests here do,
//! for the tests of what an operation over a WebSocket is held to.
//!
//! Unlike theirs it reports the server's close frame rather than failing on
//! it: being closed is half of what these tests are about.

use axum::Router;
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// What the server sent.
#[derive(Debug)]
pub enum Frame {
    Message(Value),
    /// The connection is over, with the close frame's code if there was one.
    // Not every test that includes this asks which.
    #[allow(dead_code)]
    Closed(Option<u16>),
}

pub struct Socket(TcpStream);

/// Serve an application on a port of its own.
pub async fn listen(app: &Router) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = app.clone();
    tokio::spawn(async move { axum::serve(listener, app).await });
    address
}

impl Socket {
    /// Upgraded, and told who is asking; the answer to that is not read.
    pub async fn open(address: SocketAddr, headers: Value) -> Self {
        let mut stream = TcpStream::connect(address).await.unwrap();
        let handshake = format!(
            "GET /v1/graphql/ws HTTP/1.1\r\nHost: {address}\r\nUpgrade: websocket\r\n\
             Connection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             Sec-WebSocket-Version: 13\r\n\
             Sec-WebSocket-Protocol: graphql-transport-ws\r\n\r\n"
        );
        stream.write_all(handshake.as_bytes()).await.unwrap();
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(stream.read_u8().await.unwrap());
        }
        let head = String::from_utf8_lossy(&head);
        assert!(head.starts_with("HTTP/1.1 101"), "{head}");
        let mut socket = Self(stream);
        let init = json!({"type": "connection_init", "payload": {"headers": headers}});
        socket.send(&init).await;
        socket
    }

    /// Opened, and acknowledged.
    pub async fn ready(address: SocketAddr, headers: Value) -> Self {
        let mut socket = Self::open(address, headers).await;
        let ack = socket.message().await;
        assert_eq!(ack["type"], "connection_ack", "{ack}");
        socket
    }

    /// A text frame with a zero mask, which leaves the payload as it is.
    pub async fn send(&mut self, message: &Value) {
        let payload = message.to_string();
        let mut frame = vec![0x81];
        match payload.len() {
            n if n < 126 => frame.push(0x80 | n as u8),
            n => {
                frame.push(0x80 | 126);
                frame.extend_from_slice(&u16::try_from(n).unwrap().to_be_bytes());
            }
        }
        frame.extend_from_slice(&[0; 4]);
        frame.extend_from_slice(payload.as_bytes());
        self.0.write_all(&frame).await.unwrap();
    }

    pub async fn subscribe(&mut self, id: &str, payload: Value) {
        self.send(&json!({"type": "subscribe", "id": id, "payload": payload}))
            .await;
    }

    /// The next text frame or the end of the connection, or a failure where
    /// neither comes.
    pub async fn next(&mut self) -> Frame {
        tokio::time::timeout(Duration::from_secs(20), self.read())
            .await
            .expect("an answer over the socket")
            // Gone without a close frame.
            .unwrap_or(Frame::Closed(None))
    }

    /// The next text frame, where the connection must still be open.
    pub async fn message(&mut self) -> Value {
        match self.next().await {
            Frame::Message(message) => message,
            closed => panic!("{closed:?}"),
        }
    }

    /// Run a query or a mutation: its one answer, once it is complete.
    // Not every test that includes this does.
    #[allow(dead_code)]
    pub async fn run(&mut self, id: &str, payload: Value) -> Value {
        self.subscribe(id, payload).await;
        let mut answer = self.message().await;
        assert_eq!(answer["type"], "next", "{answer}");
        assert_eq!(answer["id"], id, "{answer}");
        let complete = self.message().await;
        assert_eq!(complete, json!({"type": "complete", "id": id}));
        answer["payload"].take()
    }

    async fn read(&mut self) -> std::io::Result<Frame> {
        loop {
            // A server's frames are not masked.
            let opcode = self.0.read_u8().await? & 0x0f;
            let length = match self.0.read_u8().await? & 0x7f {
                126 => u64::from(self.0.read_u16().await?),
                127 => self.0.read_u64().await?,
                n => u64::from(n),
            };
            let mut body = vec![0; length as usize];
            self.0.read_exact(&mut body).await?;
            match opcode {
                0x1 => return Ok(Frame::Message(serde_json::from_slice(&body).unwrap())),
                0x8 => {
                    let code = body.first_chunk().map(|code| u16::from_be_bytes(*code));
                    return Ok(Frame::Closed(code));
                }
                _ => continue,
            }
        }
    }
}
