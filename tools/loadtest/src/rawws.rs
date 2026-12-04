//! A minimal WebSocket client for the bots, like tools/rawws.ts was for the Bun
//! ones. A general client (tungstenite) costs a bot more than the server spends
//! on it: a read buffer zero-filled before every read, a `Message` and a copy per
//! frame, a lock between the halves of a split socket. Here bytes are read
//! straight into one buffer that is never zeroed, frames are parsed in place and
//! handed over as slices, and writes go out as they are, frames of one tick in
//! one write.
//!
//! Only what bots need: binary frames, fragments, ping/pong and close; ws:// and
//! wss://. Client frames are masked with a zero key, which the protocol allows
//! (the mask bit must be set; the key may be anything), so sending XORs nothing.

use bytes::{Buf, BytesMut};
use std::io;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;

/// Read at least this much room at a time; the buffer grows only for a bigger frame.
const READ_CHUNK: usize = 16 * 1024;
/// A server frame bigger than this is refused (the biggest, a welcome, is far smaller).
const MAX_FRAME: usize = 16 * 1024 * 1024;

/// A TCP connection, with TLS for wss://.
pub enum Conn {
    Plain(TcpStream),
    Tls(Box<TlsStream<TcpStream>>),
}

impl AsyncRead for Conn {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Conn::Plain(s) => Pin::new(s).poll_read(cx, buf),
            Conn::Tls(s) => Pin::new(s.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for Conn {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Conn::Plain(s) => Pin::new(s).poll_write(cx, buf),
            Conn::Tls(s) => Pin::new(s.as_mut()).poll_write(cx, buf),
        }
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Conn::Plain(s) => Pin::new(s).poll_flush(cx),
            Conn::Tls(s) => Pin::new(s.as_mut()).poll_flush(cx),
        }
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Conn::Plain(s) => Pin::new(s).poll_shutdown(cx),
            Conn::Tls(s) => Pin::new(s.as_mut()).poll_shutdown(cx),
        }
    }
}

fn tls_connector() -> tokio_rustls::TlsConnector {
    static CONFIG: OnceLock<Arc<tokio_rustls::rustls::ClientConfig>> = OnceLock::new();
    let config = CONFIG.get_or_init(|| {
        let roots = tokio_rustls::rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
        Arc::new(tokio_rustls::rustls::ClientConfig::builder().with_root_certificates(roots).with_no_client_auth())
    });
    tokio_rustls::TlsConnector::from(config.clone())
}

/// A random Sec-WebSocket-Key: 16 bytes in standard base64 (22 characters, the
/// last carrying 2 bits, then "==").
fn handshake_key() -> String {
    const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let r: [u8; 22] = rand::random();
    let mut key: String = r[..21].iter().map(|&b| B64[(b & 63) as usize] as char).collect();
    key.push(B64[((r[21] & 3) << 4) as usize] as char);
    key + "=="
}

/// How the socket ended: the server's close code, or "1006" when it dropped.
pub type Closed = String;

pub struct RawWs {
    conn: Conn,
    /// Received bytes not handed over yet (an incomplete frame).
    buf: BytesMut,
    /// A fragmented message being put together.
    fragments: Option<Vec<u8>>,
    /// Control replies (pongs, a close) to send after handing frames over.
    replies: Vec<u8>,
    /// Frames to send, put together for one write.
    out: Vec<u8>,
}

fn bad(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.to_string())
}

impl RawWs {
    /// Connect and upgrade; `url` is ws:// or wss://.
    pub async fn connect(url: &str) -> io::Result<RawWs> {
        let u = url::Url::parse(url).map_err(|e| bad(&e.to_string()))?;
        let tls = match u.scheme() {
            "ws" => false,
            "wss" => true,
            other => return Err(bad(&format!("not a WebSocket URL: {other}"))),
        };
        let host = u.host_str().ok_or_else(|| bad("no host"))?.to_string();
        let port = u.port_or_known_default().unwrap_or(if tls { 443 } else { 80 });
        let tcp = TcpStream::connect((host.as_str(), port)).await?;
        // Like the browser: every move goes out at once.
        tcp.set_nodelay(true)?;
        let conn = if tls {
            let name = tokio_rustls::rustls::pki_types::ServerName::try_from(host.clone()).map_err(|e| bad(&e.to_string()))?;
            Conn::Tls(Box::new(tls_connector().connect(name, tcp).await?))
        } else {
            Conn::Plain(tcp)
        };
        let mut ws = RawWs { conn, buf: BytesMut::with_capacity(READ_CHUNK), fragments: None, replies: Vec::new(), out: Vec::new() };
        let key = handshake_key();
        let path = match u.query() {
            Some(q) => format!("{}?{q}", u.path()),
            None => u.path().to_string(),
        };
        let authority = match u.port() {
            Some(p) => format!("{host}:{p}"),
            None => host.clone(),
        };
        let request = format!(
            "GET {path} HTTP/1.1\r\nHost: {authority}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        ws.conn.write_all(request.as_bytes()).await?;
        // The response's headers; whatever follows them is the first frames.
        loop {
            if let Some(end) = ws.buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = &ws.buf[..end];
                if !(head.starts_with(b"HTTP/1.1 101") || head.starts_with(b"HTTP/1.0 101")) {
                    let line = String::from_utf8_lossy(head.split(|&b| b == b'\r').next().unwrap_or_default()).into_owned();
                    return Err(bad(&format!("upgrade refused: {line}")));
                }
                ws.buf.advance(end + 4);
                return Ok(ws);
            }
            if ws.buf.len() > 16 * 1024 {
                return Err(bad("upgrade response too long"));
            }
            ws.fill().await?;
        }
    }

    /// Wait for more bytes. Cancel safe: a cancelled read loses nothing.
    pub async fn fill(&mut self) -> io::Result<()> {
        if self.buf.capacity() - self.buf.len() < READ_CHUNK {
            self.buf.reserve(READ_CHUNK);
        }
        // read_buf writes into the spare capacity as it is, without zeroing it first.
        match self.conn.read_buf(&mut self.buf).await? {
            0 => Err(io::ErrorKind::UnexpectedEof.into()),
            _ => Ok(()),
        }
    }

    /// Hand every complete binary message over to `on_message`, in place. Err:
    /// the server closed the socket (its code) or broke the protocol.
    pub fn drain(&mut self, mut on_message: impl FnMut(&[u8])) -> Result<(), Closed> {
        loop {
            let b = &self.buf[..];
            if b.len() < 2 {
                return Ok(());
            }
            let (b0, b1) = (b[0], b[1]);
            let (mut head, len) = match b1 & 0x7f {
                126 if b.len() >= 4 => (4, u16::from_be_bytes([b[2], b[3]]) as usize),
                127 if b.len() >= 10 => (10, u64::from_be_bytes(b[2..10].try_into().unwrap()) as usize),
                126 | 127 => return Ok(()),
                n => (2, n as usize),
            };
            if len > MAX_FRAME {
                return Err("1009".into());
            }
            // Servers do not mask; skip a key if one is there anyway.
            let key = if b1 & 0x80 != 0 { Some(head) } else { None };
            if key.is_some() {
                head += 4;
            }
            if b.len() < head + len {
                // Make room for the rest of a big frame in one go.
                self.buf.reserve(head + len - b.len());
                return Ok(());
            }
            let fin = b0 & 0x80 != 0;
            let opcode = b0 & 0x0f;
            if let Some(k) = key {
                let mask: [u8; 4] = self.buf[k..k + 4].try_into().unwrap();
                for (i, byte) in self.buf[head..head + len].iter_mut().enumerate() {
                    *byte ^= mask[i % 4];
                }
            }
            let payload = &self.buf[head..head + len];
            match opcode {
                // Binary, or the start of a fragmented one; text is not used.
                0x1 | 0x2 => {
                    if fin {
                        if opcode == 0x2 {
                            on_message(payload);
                        }
                    } else {
                        self.fragments = Some(payload.to_vec());
                    }
                }
                0x0 => {
                    if let Some(f) = self.fragments.as_mut() {
                        f.extend_from_slice(payload);
                    }
                    if fin && let Some(message) = self.fragments.take() {
                        on_message(&message);
                    }
                }
                0x8 => {
                    let code = if len >= 2 { u16::from_be_bytes([payload[0], payload[1]]).to_string() } else { "1005".into() };
                    self.replies.extend_from_slice(&[0x88, 0x80, 0, 0, 0, 0]);
                    self.buf.advance(head + len);
                    return Err(code);
                }
                0x9 if len <= 125 => {
                    self.replies.extend_from_slice(&[0x8a, 0x80 | len as u8, 0, 0, 0, 0]);
                    self.replies.extend_from_slice(payload);
                }
                0xa => {}
                _ => return Err("1002".into()),
            }
            self.buf.advance(head + len);
        }
    }

    /// Queue a binary frame (sent by `flush`).
    pub fn queue(&mut self, data: &[u8]) {
        let n = data.len();
        if n < 126 {
            self.out.extend_from_slice(&[0x82, 0x80 | n as u8]);
        } else if n < 65_536 {
            self.out.extend_from_slice(&[0x82, 0x80 | 126]);
            self.out.extend_from_slice(&(n as u16).to_be_bytes());
        } else {
            self.out.extend_from_slice(&[0x82, 0x80 | 127]);
            self.out.extend_from_slice(&(n as u64).to_be_bytes());
        }
        // The zero mask key: the payload goes out as it is.
        self.out.extend_from_slice(&[0, 0, 0, 0]);
        self.out.extend_from_slice(data);
    }

    /// Send the queued control replies and frames, in one write.
    pub async fn flush(&mut self) -> io::Result<()> {
        if !self.replies.is_empty() {
            let mut all = std::mem::take(&mut self.replies);
            all.append(&mut self.out);
            self.out = all;
        }
        if self.out.is_empty() {
            return Ok(());
        }
        let result = self.conn.write_all(&self.out).await;
        self.out.clear();
        result
    }

    /// Send one binary frame now.
    pub async fn send(&mut self, data: &[u8]) -> io::Result<()> {
        self.queue(data);
        self.flush().await
    }

    /// Say goodbye (1000) and stop.
    pub async fn close(mut self) {
        self.out.extend_from_slice(&[0x88, 0x82, 0, 0, 0, 0, 0x03, 0xe8]);
        let _ = self.flush().await;
        let _ = self.conn.shutdown().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::tungstenite::protocol::frame::Frame;
    use tokio_tungstenite::tungstenite::protocol::frame::coding::{Data, OpCode};

    /// A tungstenite server: echoes binary messages until "bye", then sends a
    /// ping, one big fragmented message, and closes with 4000.
    async fn server() -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            while let Some(Ok(m)) = ws.next().await {
                match m {
                    Message::Binary(b) if &b[..] == b"bye" => break,
                    Message::Binary(b) => ws.send(Message::Binary(b)).await.unwrap(),
                    _ => {}
                }
            }
            ws.send(Message::Ping(b"hi".to_vec().into())).await.unwrap();
            // 70,000 bytes in fragments of up to 30,000: binary, continuation, continuation.
            let big: Vec<u8> = (0..70_000u32).map(|i| i as u8).collect();
            let parts: Vec<&[u8]> = big.chunks(30_000).collect();
            for (i, part) in parts.iter().enumerate() {
                let opcode = if i == 0 { Data::Binary } else { Data::Continue };
                let frame = Frame::message(part.to_vec(), OpCode::Data(opcode), i == parts.len() - 1);
                ws.send(Message::Frame(frame)).await.unwrap();
            }
            ws.close(Some(tokio_tungstenite::tungstenite::protocol::CloseFrame {
                code: 4000u16.into(),
                reason: "done".into(),
            }))
            .await
            .unwrap();
            while ws.next().await.is_some() {}
        });
        format!("ws://{addr}/ws?ticket=x")
    }

    #[tokio::test]
    async fn talks_to_a_real_server() {
        let mut ws = RawWs::connect(&server().await).await.unwrap();
        // Small, medium (16-bit length) and large (64-bit length) frames echo back intact.
        let sizes = [5usize, 300, 70_000];
        for n in sizes {
            ws.queue(&vec![n as u8; n]);
        }
        ws.flush().await.unwrap();
        let mut got = Vec::new();
        while got.len() < sizes.len() {
            ws.fill().await.unwrap();
            ws.drain(|m| got.push(m.to_vec())).unwrap();
        }
        assert_eq!(got.iter().map(Vec::len).collect::<Vec<_>>(), sizes);
        for m in &got { assert!(m.iter().all(|&b| b == m.len() as u8), "{} {:?}", m.len(), &m[..8.min(m.len())]); }

        ws.send(b"bye").await.unwrap();
        // Then a ping (answered), a message in three fragments, and the close.
        let mut big = Vec::new();
        let closed = loop {
            ws.fill().await.unwrap();
            match ws.drain(|m| big = m.to_vec()) {
                Ok(()) => ws.flush().await.unwrap(),
                Err(code) => break code,
            }
        };
        assert_eq!(big.len(), 70_000);
        assert!(big.iter().enumerate().all(|(i, &b)| b == i as u8));
        assert_eq!(closed, "4000");
    }

    #[tokio::test]
    async fn a_refused_upgrade_is_an_error() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut tcp, _) = listener.accept().await.unwrap();
            let mut req = [0u8; 1024];
            let _ = tcp.read(&mut req).await;
            tcp.write_all(b"HTTP/1.1 403 Forbidden\r\ncontent-length: 0\r\n\r\n").await.unwrap();
        });
        let err = RawWs::connect(&format!("ws://{addr}/ws")).await.err().unwrap();
        assert!(err.to_string().contains("403"), "{err}");
    }
}
