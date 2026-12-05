//! The game socket's WebSocket (RFC 6455), done by hand for the one way the
//! server uses it: binary messages both ways, small ones from clients, many
//! small ones to them.
//!
//! What a library cost (tokio-tungstenite, measured at 4 threads and 30,000
//! players): a channel and a writer task woken for every frame, a lock between
//! the reader and writer halves of every socket, and a read buffer zeroed on
//! every read. Here instead:
//!
//! - **Rooms write frames straight to the socket**, a non-blocking write on the
//!   room's thread. Only what the socket will not take now is queued, and the
//!   connection's task writes it when the socket can take more.
//! - **Reads go into a buffer that is never zeroed**, and frames are cut out of
//!   it in place (unmasked where they lie, handed to the room without a copy).
//!
//! Over TLS the socket is not a plain TCP stream: every frame is queued and the
//! connection's task writes it (the same task reads, so there is still no lock).

use crate::constants::MAX_FRAME_BYTES;
use crate::registry::Event;
use crate::room::{Peer, Sent};
use crate::stats::Stats;
use crate::ticket::TicketUser;
use base64::Engine;
use bytes::{Buf, Bytes, BytesMut};
use std::collections::VecDeque;
use std::io::{ErrorKind, IoSlice};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{Notify, mpsc};

/// Frames waiting for one client; beyond this the client is not keeping up and
/// frames are dropped (clients recover players they missed with "who").
const OUTBOX: usize = 512;
/// Close sockets that stop answering pings for this long.
const IDLE: Duration = Duration::from_secs(60);
const PING_EVERY: Duration = Duration::from_secs(25);
/// Room to leave in the read buffer before reading (clients send small frames).
const READ_CHUNK: usize = 2048;

const OP_CONTINUE: u8 = 0x0;
const OP_TEXT: u8 = 0x1;
const OP_BINARY: u8 = 0x2;
const OP_CLOSE: u8 = 0x8;
const OP_PING: u8 = 0x9;
const OP_PONG: u8 = 0xA;

/// Close codes the server sends.
const PROTOCOL_ERROR: u16 = 1002;
const TOO_BIG: u16 = 1009;

/// The Sec-WebSocket-Accept answer to a client's Sec-WebSocket-Key.
pub fn accept_key(key: &[u8]) -> String {
    use sha1::{Digest, Sha1};
    let mut sha = Sha1::new();
    sha.update(key);
    sha.update(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
    base64::engine::general_purpose::STANDARD.encode(sha.finalize())
}

/// A server frame's header (never masked): its bytes and their count.
fn header(opcode: u8, len: usize) -> ([u8; 10], usize) {
    let mut h = [0u8; 10];
    h[0] = 0x80 | opcode;
    if len < 126 {
        h[1] = len as u8;
        (h, 2)
    } else if len <= 0xffff {
        h[1] = 126;
        h[2..4].copy_from_slice(&(len as u16).to_be_bytes());
        (h, 4)
    } else {
        h[1] = 127;
        h[2..10].copy_from_slice(&(len as u64).to_be_bytes());
        (h, 10)
    }
}

/// One frame from a client, unmasked.
#[derive(Debug, PartialEq)]
enum Parsed {
    Frame { fin: bool, opcode: u8, payload: BytesMut },
    /// Not all there yet.
    Incomplete,
    /// Broken or too big: close with this code.
    Fault(u16),
}

/// Cut the next frame off the front of `buf`.
fn parse(buf: &mut BytesMut, max: usize) -> Parsed {
    if buf.len() < 2 {
        return Parsed::Incomplete;
    }
    let (b0, b1) = (buf[0], buf[1]);
    let (fin, opcode) = (b0 & 0x80 != 0, b0 & 0x0f);
    // No extensions were agreed, and clients must mask.
    if b0 & 0x70 != 0 || b1 & 0x80 == 0 {
        return Parsed::Fault(PROTOCOL_ERROR);
    }
    let (len, at) = match b1 & 0x7f {
        126 if buf.len() >= 4 => (u16::from_be_bytes([buf[2], buf[3]]) as u64, 4),
        127 if buf.len() >= 10 => (u64::from_be_bytes(buf[2..10].try_into().expect("8 bytes")), 10),
        126 | 127 => return Parsed::Incomplete,
        n => (n as u64, 2),
    };
    let control = opcode & 0x8 != 0;
    if control && (!fin || len > 125) {
        return Parsed::Fault(PROTOCOL_ERROR);
    }
    if len > max as u64 {
        return Parsed::Fault(TOO_BIG);
    }
    let len = len as usize;
    if buf.len() < at + 4 + len {
        return Parsed::Incomplete;
    }
    let mask: [u8; 4] = buf[at..at + 4].try_into().expect("4 bytes");
    buf.advance(at + 4);
    let mut payload = buf.split_to(len);
    unmask(&mut payload, mask);
    Parsed::Frame { fin, opcode, payload }
}

fn unmask(data: &mut [u8], mask: [u8; 4]) {
    let m = u32::from_ne_bytes(mask) as u64;
    let m = m | (m << 32);
    let mut chunks = data.chunks_exact_mut(8);
    for c in &mut chunks {
        let v = u64::from_ne_bytes((&*c).try_into().expect("8 bytes")) ^ m;
        c.copy_from_slice(&v.to_ne_bytes());
    }
    // The rest starts at a multiple of 8, so the mask lines up from its first byte.
    for (i, b) in chunks.into_remainder().iter_mut().enumerate() {
        *b ^= mask[i % 4];
    }
}

#[derive(Default)]
struct Outbox {
    /// What the socket has not taken yet: headers and payloads, the first one
    /// perhaps partly written.
    queue: VecDeque<Bytes>,
    /// A close frame is queued: once it is out, the connection ends.
    closing: bool,
    /// The socket failed or the connection ended: frames go nowhere.
    dead: bool,
}

/// The room's handle on a client.
pub struct WsPeer {
    out: Mutex<Outbox>,
    /// Frames were queued: the connection's task has writing to do.
    wake: Notify,
    /// Plain TCP, written to directly by whoever sends. None over TLS: only the
    /// connection's task writes.
    direct: Option<Arc<TcpStream>>,
}

/// What the connection's task found after writing what was queued.
#[derive(Debug, PartialEq)]
enum Flushed {
    /// All of it.
    Done,
    /// The socket is full: wait until it can take more.
    More,
    /// The connection is over (closed, or the socket failed).
    End,
}

impl WsPeer {
    fn new(direct: Option<Arc<TcpStream>>) -> WsPeer {
        WsPeer { out: Mutex::default(), wake: Notify::new(), direct }
    }

    fn outbox(&self) -> MutexGuard<'_, Outbox> {
        self.out.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Send one frame. Control frames (pings, pongs, close) pass a full outbox.
    fn frame(&self, opcode: u8, data: Bytes, closing: bool) -> Sent {
        let (head, n) = header(opcode, data.len());
        let mut out = self.outbox();
        if out.dead || out.closing {
            return Sent::Dropped;
        }
        out.closing = closing;
        // Two entries a frame: its header and its payload (none when empty).
        let depth = out.queue.len() / 2;
        let control = opcode & 0x8 != 0;
        if depth >= OUTBOX && !control {
            return Sent::Dropped;
        }
        if out.queue.is_empty()
            && let Some(tcp) = &self.direct
        {
            match tcp.try_write_vectored(&[IoSlice::new(&head[..n]), IoSlice::new(&data)]) {
                Ok(w) if w == n + data.len() => {
                    if closing {
                        self.wake.notify_one();
                    }
                    return Sent::Queued { depth: 0 };
                }
                Ok(w) if w < n => {
                    out.queue.push_back(Bytes::copy_from_slice(&head[w..n]));
                    push_payload(&mut out.queue, data);
                }
                Ok(w) => out.queue.push_back(data.slice(w - n..)),
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    out.queue.push_back(Bytes::copy_from_slice(&head[..n]));
                    push_payload(&mut out.queue, data);
                }
                Err(_) => {
                    out.dead = true;
                    self.wake.notify_one();
                    return Sent::Dropped;
                }
            }
            self.wake.notify_one();
            return Sent::Queued { depth: 0 };
        }
        let was_empty = out.queue.is_empty();
        out.queue.push_back(Bytes::copy_from_slice(&head[..n]));
        push_payload(&mut out.queue, data);
        if was_empty {
            self.wake.notify_one();
        }
        Sent::Queued { depth }
    }

    /// Write what is queued to a plain TCP socket, as far as it will take it.
    fn flush_direct(&self, tcp: &TcpStream) -> Flushed {
        let mut out = self.outbox();
        while !out.dead && !out.queue.is_empty() {
            let slices: Vec<IoSlice> = out.queue.iter().take(64).map(|b| IoSlice::new(b)).collect();
            match tcp.try_write_vectored(&slices) {
                // Nothing written of something queued: the socket is gone (and
                // looping would spin with the outbox locked).
                Ok(0) => out.dead = true,
                Ok(written) => advance(&mut out.queue, written),
                Err(e) if e.kind() == ErrorKind::WouldBlock => return Flushed::More,
                Err(_) => out.dead = true,
            }
        }
        if out.dead || out.closing { Flushed::End } else { Flushed::Done }
    }

    /// Take what is queued, for the task to write (TLS), and whether to end after.
    fn take(&self) -> (VecDeque<Bytes>, bool) {
        let mut out = self.outbox();
        let end = out.dead || out.closing;
        (std::mem::take(&mut out.queue), end)
    }

    fn end(&self) {
        let mut out = self.outbox();
        out.dead = true;
        out.queue.clear();
    }
}

/// Queue a frame's payload, unless empty: an empty entry alone in the queue
/// would make a write of nothing.
fn push_payload(queue: &mut VecDeque<Bytes>, data: Bytes) {
    if !data.is_empty() {
        queue.push_back(data);
    }
}

/// Drop `written` bytes off the front of the queue.
fn advance(queue: &mut VecDeque<Bytes>, mut written: usize) {
    while written > 0 {
        let front = queue.front_mut().expect("written no more than queued");
        if written < front.len() {
            front.advance(written);
            return;
        }
        written -= front.len();
        queue.pop_front();
    }
}

impl Peer for WsPeer {
    fn send(&self, data: Bytes) -> Sent {
        self.frame(OP_BINARY, data, false)
    }

    fn close(&self) {
        self.frame(OP_CLOSE, Bytes::new(), true);
    }
}

/// Reads frames, puts messages together and answers control frames.
struct Reader {
    conn: u64,
    events: mpsc::UnboundedSender<Event>,
    buf: BytesMut,
    /// A message coming in fragments: its opcode and what has come so far.
    partial: Option<(u8, BytesMut)>,
}

impl Reader {
    /// Make room to read into (never zeroed: read_buf fills what it reads).
    fn room_to_read(&mut self) -> &mut BytesMut {
        if self.buf.capacity() - self.buf.len() < READ_CHUNK / 4 {
            self.buf.reserve(READ_CHUNK);
        }
        &mut self.buf
    }

    /// Handle every whole frame read so far. False: the connection is over.
    fn frames(&mut self, peer: &WsPeer) -> bool {
        loop {
            let (fin, opcode, payload) = match parse(&mut self.buf, MAX_FRAME_BYTES) {
                Parsed::Incomplete => return true,
                Parsed::Fault(code) => {
                    peer.frame(OP_CLOSE, Bytes::copy_from_slice(&code.to_be_bytes()), true);
                    return false;
                }
                Parsed::Frame { fin, opcode, payload } => (fin, opcode, payload),
            };
            let message = match (opcode, self.partial.take()) {
                (OP_PING, partial) => {
                    self.partial = partial;
                    peer.frame(OP_PONG, payload.freeze(), false);
                    continue;
                }
                (OP_PONG, partial) => {
                    self.partial = partial;
                    continue;
                }
                (OP_CLOSE, _) => {
                    // Echo the client's code, as the protocol asks.
                    let code = Bytes::copy_from_slice(&payload[..payload.len().min(2)]);
                    peer.frame(OP_CLOSE, code, true);
                    return false;
                }
                (OP_TEXT | OP_BINARY, None) if fin => (opcode, payload),
                (OP_TEXT | OP_BINARY, None) => {
                    self.partial = Some((opcode, payload));
                    continue;
                }
                (OP_CONTINUE, Some((first, mut so_far))) => {
                    if so_far.len() + payload.len() > MAX_FRAME_BYTES {
                        peer.frame(OP_CLOSE, Bytes::copy_from_slice(&TOO_BIG.to_be_bytes()), true);
                        return false;
                    }
                    so_far.extend_from_slice(&payload);
                    if !fin {
                        self.partial = Some((first, so_far));
                        continue;
                    }
                    (first, so_far)
                }
                _ => {
                    peer.frame(OP_CLOSE, Bytes::copy_from_slice(&PROTOCOL_ERROR.to_be_bytes()), true);
                    return false;
                }
            };
            // Text is not part of the protocol: ignored, as before.
            if message.0 == OP_BINARY && self.events.send(Event::Frame { conn: self.conn, data: message.1.freeze() }).is_err() {
                return false;
            }
        }
    }
}

/// A socket after the upgrade: plain TCP (rooms write to it directly), or
/// anything else, TLS (only its task writes).
pub enum Io {
    Tcp(TcpStream),
    Other(Box<dyn Duplex>),
}

pub trait Duplex: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Duplex for T {}

/// A socket after the upgrade: plain TCP when it is one, with whatever the
/// client sent already, else the upgraded connection as it is.
pub fn io_of(upgraded: hyper::upgrade::Upgraded) -> (Io, Bytes) {
    use hyper_util::rt::TokioIo;
    match upgraded.downcast::<TokioIo<TcpStream>>() {
        Ok(parts) => (Io::Tcp(parts.io.into_inner()), parts.read_buf),
        Err(upgraded) => (Io::Other(Box::new(TokioIo::new(upgraded))), Bytes::new()),
    }
}

/// One client, in one task: frames from the socket go to the room; the room
/// writes its frames itself, and this task writes what the socket could not
/// take at once.
pub async fn connection(
    conn: u64,
    io: Io,
    early: Bytes,
    events: mpsc::UnboundedSender<Event>,
    stats: Arc<Stats>,
    account: Option<TicketUser>,
    reconnect: bool,
) {
    let mut reader = Reader { conn, events: events.clone(), buf: BytesMut::with_capacity(READ_CHUNK), partial: None };
    reader.buf.extend_from_slice(&early);
    stats.sockets.fetch_add(1, Ordering::Relaxed);
    match io {
        Io::Tcp(tcp) => {
            let tcp = Arc::new(tcp);
            let peer = Arc::new(WsPeer::new(Some(tcp.clone())));
            let _ = events.send(Event::Open { conn, peer: peer.clone(), account, reconnect });
            if reader.frames(&peer) {
                run_direct(&tcp, &peer, &mut reader).await;
            }
            // Out what is still queued (a close frame), as far as the socket takes it.
            peer.flush_direct(&tcp);
            peer.end();
        }
        Io::Other(mut io) => {
            let peer = Arc::new(WsPeer::new(None));
            let _ = events.send(Event::Open { conn, peer: peer.clone(), account, reconnect });
            if reader.frames(&peer) {
                run_queued(&mut io, &peer, &mut reader).await;
            }
            let (queue, _) = peer.take();
            for b in queue {
                if io.write_all(&b).await.is_err() {
                    break;
                }
            }
            let _ = io.flush().await;
            peer.end();
        }
    }
    let _ = events.send(Event::Close { conn });
    stats.sockets.fetch_sub(1, Ordering::Relaxed);
}

/// Plain TCP: read, and write when the socket would not take a frame at once.
async fn run_direct(tcp: &TcpStream, peer: &WsPeer, reader: &mut Reader) {
    let mut ping = tokio::time::interval_at(tokio::time::Instant::now() + PING_EVERY, PING_EVERY);
    // A client silent for IDLE is gone, checked every quarter of it.
    let mut last_heard = tokio::time::Instant::now();
    let mut check = tokio::time::interval_at(last_heard + IDLE / 4, IDLE / 4);
    let mut want_write = false;
    loop {
        tokio::select! {
            ready = tcp.readable() => {
                if ready.is_err() {
                    return;
                }
                match tcp.try_read_buf(reader.room_to_read()) {
                    Ok(0) => return,
                    Ok(_) => {
                        last_heard = tokio::time::Instant::now();
                        if !reader.frames(peer) {
                            return;
                        }
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                    Err(_) => return,
                }
            }
            _ = peer.wake.notified(), if !want_write => match peer.flush_direct(tcp) {
                Flushed::Done => {}
                Flushed::More => want_write = true,
                Flushed::End => return,
            },
            ready = tcp.writable(), if want_write => {
                if ready.is_err() {
                    return;
                }
                match peer.flush_direct(tcp) {
                    Flushed::Done => want_write = false,
                    Flushed::More => {}
                    Flushed::End => return,
                }
            }
            _ = ping.tick() => {
                peer.frame(OP_PING, Bytes::new(), false);
            }
            _ = check.tick() => {
                if last_heard.elapsed() >= IDLE {
                    return;
                }
            }
        }
    }
}

/// TLS and the like: every frame was queued; this task writes them.
async fn run_queued(io: &mut Box<dyn Duplex>, peer: &WsPeer, reader: &mut Reader) {
    let mut ping = tokio::time::interval_at(tokio::time::Instant::now() + PING_EVERY, PING_EVERY);
    let mut last_heard = tokio::time::Instant::now();
    let mut check = tokio::time::interval_at(last_heard + IDLE / 4, IDLE / 4);
    loop {
        tokio::select! {
            read = io.read_buf(reader.room_to_read()) => match read {
                Ok(0) | Err(_) => return,
                Ok(_) => {
                    last_heard = tokio::time::Instant::now();
                    if !reader.frames(peer) {
                        return;
                    }
                }
            },
            _ = peer.wake.notified() => {
                // While writing nothing is read: a client that stops reading for
                // IDLE is dropped.
                let (queue, end) = peer.take();
                let write = async {
                    for b in &queue {
                        io.write_all(b).await?;
                    }
                    io.flush().await
                };
                match tokio::time::timeout(IDLE, write).await {
                    Ok(Ok(())) if !end => {}
                    _ => return,
                }
            }
            _ = ping.tick() => {
                peer.frame(OP_PING, Bytes::new(), false);
            }
            _ = check.tick() => {
                if last_heard.elapsed() >= IDLE {
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "ws_tests.rs"]
mod tests;
