//! HTTP routes and WebSocket connections.
//!
//!   GET  /healthz            "ok" (container health checks)
//!   GET  /api/health         stats (HEALTH_TOKEN when set)
//!   POST /api/rooms          a new room and its host key
//!   POST /api/join           where to connect; a signed-in user gets a join ticket
//!   GET  /api/rooms/mine     the account's live seat, for "rejoin?"
//!   *    /api/auth/*         accounts (auth/mod.rs)
//!   GET  /ws?room=<id>[&ticket=…]   the game socket
//!   GET  anything else       the built client (client/dist)

use crate::auth::Auth;
use crate::auth::config::origin_of;
use crate::constants::{MAX_FRAME_BYTES, valid_room_id};
use crate::registry::{Event, Registry};
use crate::room::Peer;
use crate::stats::{Stats, epoch_ms};
use crate::ticket::{TicketUser, constant_time_eq, sign_join, verify_join};
use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get};
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::json;
use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::frame::Frame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::{Data, OpCode};
use tokio_tungstenite::tungstenite::protocol::{Role, WebSocketConfig};

type Socket = WebSocketStream<hyper_util::rt::TokioIo<hyper::upgrade::Upgraded>>;

/// Frames waiting for one client; beyond this the client is not keeping up and
/// frames are dropped (clients recover players they missed with "who").
const OUTBOX: usize = 512;
/// Close sockets that stop answering pings for this long.
const IDLE: Duration = Duration::from_secs(60);
const PING_EVERY: Duration = Duration::from_secs(25);
/// Bigger frames go out as fragments of this size. The WebSocket library keeps
/// its write buffer at the size of the largest frame it ever wrote, and "welcome"
/// lists the whole room (~25 B per player): unfragmented, every socket would keep
/// a buffer as big as its welcome (2 GB across 13,000 players).
const FRAGMENT: usize = 8 * 1024;
/// How long a join ticket lets a signed-in client connect.
const JOIN_TICKET_TTL_MS: f64 = 30_000.0;
pub const WS_PATH: &str = "/ws";

#[derive(Clone)]
pub struct AppState {
    pub registry: Arc<Registry>,
    pub stats: Arc<Stats>,
    pub secret: Arc<str>,
    pub health_token: Option<Arc<str>>,
    pub client_dir: Arc<PathBuf>,
    pub auth: Option<Arc<Auth>>,
    /// The site's origin (PUBLIC_URL), allowed to open sockets from another host.
    pub public_origin: Option<Arc<str>>,
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/api/health", get(health))
        .route("/api/join", any(join))
        .route("/api/rooms", any(create_room))
        .route("/api/rooms/mine", any(my_room))
        .route("/api/auth/{*rest}", any(auth_route))
        .route(WS_PATH, get(ws))
        .fallback(static_file)
        .with_state(state)
}

fn no_store(res: impl IntoResponse) -> Response {
    let mut res = res.into_response();
    res.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

fn query(uri: &Uri) -> HashMap<String, String> {
    url::form_urlencoded::parse(uri.query().unwrap_or("").as_bytes()).into_owned().collect()
}

fn method_not_allowed(allow: &'static str) -> Response {
    (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, allow)]).into_response()
}

async fn health(State(s): State<AppState>, headers: HeaderMap, uri: Uri) -> Response {
    let q = query(&uri);
    if let Some(token) = &s.health_token {
        let given = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .map(|v| v.strip_prefix("Bearer ").or(v.strip_prefix("bearer ")).unwrap_or(v).trim().to_string())
            .or_else(|| q.get("token").cloned())
            .unwrap_or_default();
        if !constant_time_eq(given.as_bytes(), token.as_bytes()) {
            return (StatusCode::UNAUTHORIZED, "Unauthorized").into_response();
        }
    }
    let since = q.get("since").and_then(|v| v.parse().ok()).unwrap_or(0.0);
    no_store(axum::Json(s.stats.report(since)))
}

#[derive(Deserialize)]
struct JoinRequest {
    room: serde_json::Value,
    #[serde(default)]
    reconnect: serde_json::Value,
}

/// Clients ask where to connect; the answer is this server. A signed-in client
/// also gets a join ticket carrying its account (guests connect without one).
async fn join(State(s): State<AppState>, method: Method, headers: HeaderMap, body: Bytes) -> Response {
    if method != Method::POST {
        return method_not_allowed("POST");
    }
    let parsed = (body.len() <= 1024).then(|| serde_json::from_slice::<JoinRequest>(&body).ok()).flatten();
    let Some((room, reconnect)) = parsed.and_then(|r| {
        let room = r.room.as_str().filter(|r| valid_room_id(r))?.to_string();
        Some((room, r.reconnect == serde_json::Value::Bool(true)))
    }) else {
        return (StatusCode::BAD_REQUEST, "Invalid room").into_response();
    };
    let user = s.auth.as_ref().and_then(|a| a.ticket_user(&headers));
    let ws_url = match user {
        None => format!("{WS_PATH}?room={room}"),
        Some(user) => {
            let ticket = sign_join(&room, &user, epoch_ms() + JOIN_TICKET_TTL_MS, reconnect, &s.secret);
            format!("{WS_PATH}?room={room}&ticket={ticket}")
        }
    };
    no_store(axum::Json(json!({ "serverId": 0, "wsUrl": ws_url })))
}

async fn create_room(State(s): State<AppState>, method: Method) -> Response {
    if method != Method::POST {
        return method_not_allowed("POST");
    }
    let room = crate::host_key::new_room_id();
    let host_key = crate::host_key::host_key_for(&room, &s.secret);
    no_store(axum::Json(json!({ "room": room, "hostKey": host_key })))
}

/// The live room where the signed-in account holds a seat (host or speaker,
/// connected or within the grace), the latest one taken: `{ room, role }`, or
/// `{ room: null }`. For "rejoin?" on another device.
async fn my_room(State(s): State<AppState>, method: Method, headers: HeaderMap) -> Response {
    if method != Method::GET {
        return method_not_allowed("GET");
    }
    let Some(user) = s.auth.as_ref().and_then(|a| a.user_from(&headers)) else {
        return no_store((StatusCode::UNAUTHORIZED, "Signed out"));
    };
    match s.registry.seat_of(&user.sub).await {
        Some((room, seat)) => no_store(axum::Json(json!({ "room": room, "role": seat.role }))),
        None => no_store(axum::Json(json!({ "room": null }))),
    }
}

async fn auth_route(State(s): State<AppState>, method: Method, headers: HeaderMap, uri: Uri) -> Response {
    let Some(auth) = &s.auth else { return (StatusCode::NOT_FOUND, "Accounts are off").into_response() };
    let base = url::Url::parse("http://daystar.invalid").expect("valid");
    let Ok(url) = base.join(uri.path_and_query().map_or("/", |p| p.as_str())) else {
        return (StatusCode::BAD_REQUEST, "Bad request").into_response();
    };
    auth.handle(&method, &url, &headers).await
}

/// WebSocket upgrades from another site's page (cross-site WebSocket hijacking):
/// browsers always send Origin, so a page may connect only from this server's own
/// host or from PUBLIC_URL. No Origin (bots, tools) is not a browser and passes.
pub fn is_foreign_origin(headers: &HeaderMap, public_origin: Option<&str>) -> bool {
    let Some(origin) = headers.get(header::ORIGIN).map(|v| v.to_str().unwrap_or("null")) else { return false };
    let Some(host) = url::Url::parse(origin).ok().filter(|u| u.origin().is_tuple()).map(|u| {
        let host = u.host_str().unwrap_or("").to_string();
        u.port().map_or(host.clone(), |p| format!("{host}:{p}"))
    }) else {
        return true;
    };
    if headers.get(header::HOST).and_then(|v| v.to_str().ok()) == Some(host.as_str()) {
        return false;
    }
    public_origin != origin_of(origin).as_deref()
}

/// WebSocket upgrade, done by hand so frames can be fragmented (see FRAGMENT).
async fn ws(State(s): State<AppState>, uri: Uri, req: Request) -> Response {
    let headers = req.headers();
    if is_foreign_origin(headers, s.public_origin.as_deref()) {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    let q = query(&uri);
    let Some(room) = q.get("room").filter(|r| valid_room_id(r)).cloned() else {
        return (StatusCode::BAD_REQUEST, "Bad request").into_response();
    };
    // Guests come without a ticket; a ticket that is there must be valid and for this room.
    let (account, reconnect): (Option<TicketUser>, bool) = match q.get("ticket").filter(|t| !t.is_empty()) {
        None => (None, false),
        Some(value) => match verify_join(value, &s.secret, epoch_ms()).filter(|t| t.room == room) {
            Some(t) => (Some(t.user), t.reconnect == Some(true)),
            None => return (StatusCode::UNAUTHORIZED, "Invalid or expired ticket").into_response(),
        },
    };
    let upgrade = headers.get(header::UPGRADE).and_then(|v| v.to_str().ok()).is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
    let Some(key) = headers.get(header::SEC_WEBSOCKET_KEY).filter(|_| upgrade) else {
        return (StatusCode::UPGRADE_REQUIRED, "WebSocket upgrade required").into_response();
    };
    let accept = derive_accept_key(key.as_bytes());
    let events = s.registry.acquire(&room);
    let stats = s.stats.clone();
    let conn = next_conn();
    let on_upgrade = hyper::upgrade::on(req);
    tokio::spawn(async move {
        match on_upgrade.await {
            Ok(upgraded) => {
                let config = WebSocketConfig::default()
                    .read_buffer_size(8 * 1024)
                    .write_buffer_size(8 * 1024)
                    .max_write_buffer_size(4 * 1024 * 1024)
                    .max_message_size(Some(MAX_FRAME_BYTES))
                    .max_frame_size(Some(MAX_FRAME_BYTES));
                let io = hyper_util::rt::TokioIo::new(upgraded);
                let socket = WebSocketStream::from_raw_socket(io, Role::Server, Some(config)).await;
                connection(conn, socket, events, stats, account, reconnect).await;
            }
            // The room counted this connection: let it know it is not coming.
            Err(_) => {
                let _ = events.send(Event::Close { conn });
            }
        }
    });
    Response::builder()
        .status(StatusCode::SWITCHING_PROTOCOLS)
        .header(header::CONNECTION, "upgrade")
        .header(header::UPGRADE, "websocket")
        .header(header::SEC_WEBSOCKET_ACCEPT, accept)
        .body(Body::empty())
        .expect("valid response")
}

fn next_conn() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

enum Out {
    Data(Bytes),
    Close,
}

/// The room's handle on a client: frames go to its outbox, dropped when full.
struct OutboxPeer {
    out: mpsc::Sender<Out>,
    stats: Arc<Stats>,
}

impl Peer for OutboxPeer {
    fn send(&self, data: Bytes) {
        let depth = self.out.max_capacity() - self.out.capacity();
        let dropped = matches!(self.out.try_send(Out::Data(data)), Err(mpsc::error::TrySendError::Full(_)));
        self.stats.record_outbox(depth, dropped);
    }

    fn close(&self) {
        // Past a full outbox too: the writer closes the socket when it gets there.
        let out = self.out.clone();
        if let Err(mpsc::error::TrySendError::Full(_)) = out.try_send(Out::Close) {
            tokio::spawn(async move {
                let _ = out.send(Out::Close).await;
            });
        }
    }
}

/// One client: a writer task drains its outbox (several frames per flush when
/// they pile up); this task reads frames and forwards them to the room.
async fn connection(
    conn: u64,
    socket: Socket,
    events: mpsc::UnboundedSender<Event>,
    stats: Arc<Stats>,
    account: Option<TicketUser>,
    reconnect: bool,
) {
    let (mut sink, mut stream) = socket.split();
    let (out_tx, mut out_rx) = mpsc::channel::<Out>(OUTBOX);
    let peer = Arc::new(OutboxPeer { out: out_tx, stats: stats.clone() });
    let _ = events.send(Event::Open { conn, peer, account, reconnect });
    stats.sockets.fetch_add(1, Ordering::Relaxed);

    let writer = tokio::spawn(async move {
        let mut ping = tokio::time::interval_at(tokio::time::Instant::now() + PING_EVERY, PING_EVERY);
        loop {
            tokio::select! {
                out = out_rx.recv() => {
                    let mut next = out;
                    loop {
                        match next {
                            Some(Out::Data(data)) if data.len() <= FRAGMENT => {
                                if sink.feed(Message::Binary(data)).await.is_err() {
                                    return;
                                }
                            }
                            Some(Out::Data(data)) => {
                                // One message in several frames: binary, continue..., final.
                                let mut offset = 0;
                                while offset < data.len() {
                                    let end = (offset + FRAGMENT).min(data.len());
                                    let opcode = OpCode::Data(if offset == 0 { Data::Binary } else { Data::Continue });
                                    let frame = Frame::message(data.slice(offset..end), opcode, end == data.len());
                                    if sink.feed(Message::Frame(frame)).await.is_err() {
                                        return;
                                    }
                                    offset = end;
                                }
                            }
                            Some(Out::Close) | None => {
                                let _ = sink.send(Message::Close(None)).await;
                                return;
                            }
                        }
                        match out_rx.try_recv() {
                            Ok(more) => next = Some(more),
                            Err(_) => break,
                        }
                    }
                    if sink.flush().await.is_err() {
                        return;
                    }
                }
                _ = ping.tick() => {
                    if sink.send(Message::Ping(Default::default())).await.is_err() {
                        return;
                    }
                }
            }
        }
    });

    // A client silent for IDLE is gone. Checked every quarter of it rather than
    // with a timer per read: one timer for the socket's life, not one per frame.
    let mut last_heard = tokio::time::Instant::now();
    let mut check = tokio::time::interval_at(last_heard + IDLE / 4, IDLE / 4);
    loop {
        tokio::select! {
            frame = stream.next() => {
                last_heard = tokio::time::Instant::now();
                match frame {
                    Some(Ok(Message::Binary(data))) => {
                        if events.send(Event::Frame { conn, data }).is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                    Some(Ok(_)) => {} // text, pings and pongs: still alive
                }
            }
            _ = check.tick() => {
                if last_heard.elapsed() >= IDLE {
                    break;
                }
            }
        }
    }
    let _ = events.send(Event::Close { conn });
    writer.abort();
    stats.sockets.fetch_sub(1, Ordering::Relaxed);
}

// ------------------------------------------------------------------ static client

const NOT_BUILT_HINT: &str = "The web client is not built yet: run <code>npm install &amp;&amp; npm run build</code>, then reload.";

pub fn client_is_built(root: &Path) -> bool {
    root.join("index.html").is_file()
}

/// Warn at startup instead of silently answering 503 to every page.
pub fn warn_if_client_missing(root: &Path) {
    if !client_is_built(root) {
        eprintln!("warning: the web client is not built yet: run `npm install && npm run build` (looked in {})", root.display());
    }
}

fn mime(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()) {
        Some("html") => "text/html; charset=utf-8",
        Some("js") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json") => "application/json; charset=utf-8",
        Some("txt") => "text/plain; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("ico") => "image/x-icon",
        Some("woff2") => "font/woff2",
        _ => "application/octet-stream",
    }
}

/// The built client; paths without an extension fall back to index.html (/r/<room>).
async fn static_file(State(s): State<AppState>, method: Method, uri: Uri) -> Response {
    if method != Method::GET && method != Method::HEAD {
        return method_not_allowed("GET, HEAD");
    }
    let root = s.client_dir.as_path();
    if !client_is_built(root) {
        let page = format!(
            "<!doctype html><meta charset=\"utf-8\"><title>Daystar</title><body style=\"font:16px system-ui;background:#04050c;color:#e8ecff;padding:40px\"><h1>Almost there</h1><p>{NOT_BUILT_HINT}</p></body>"
        );
        return (StatusCode::SERVICE_UNAVAILABLE, [(header::CONTENT_TYPE, "text/html; charset=utf-8")], page).into_response();
    }
    let Ok(path) = percent_decode(uri.path()) else { return (StatusCode::BAD_REQUEST, "Bad request").into_response() };
    let relative = Path::new(path.trim_start_matches('/'));
    if relative.components().any(|c| !matches!(c, Component::Normal(_))) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let mut target = root.join(relative);
    if target.is_dir() {
        target = target.join("index.html");
    }
    if !target.is_file() && relative.extension().is_none() {
        target = root.join("index.html");
    }
    let Ok(bytes) = tokio::fs::read(&target).await else {
        return (StatusCode::NOT_FOUND, "Not found").into_response();
    };
    // Vite emits content-hashed files under /assets-build; everything else revalidates.
    let cache = if path.starts_with("/assets-build/") { "public, max-age=31536000, immutable" } else { "no-cache" };
    let len = bytes.len();
    let mut res = Response::new(if method == Method::HEAD { Body::empty() } else { Body::from(bytes) });
    let h = res.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(mime(&target)));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
    h.insert(header::CONTENT_LENGTH, HeaderValue::from(len));
    res
}

fn percent_decode(path: &str) -> Result<String, ()> {
    let mut out = Vec::with_capacity(path.len());
    let mut it = path.bytes();
    while let Some(b) = it.next() {
        if b == b'%' {
            let hex = [it.next().ok_or(())?, it.next().ok_or(())?];
            let s = std::str::from_utf8(&hex).map_err(|_| ())?;
            out.push(u8::from_str_radix(s, 16).map_err(|_| ())?);
        } else {
            out.push(b);
        }
    }
    String::from_utf8(out).map_err(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn upgrade(host: &str, origin: Option<&str>) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(header::HOST, host.parse().unwrap());
        if let Some(o) = origin {
            h.insert(header::ORIGIN, o.parse().unwrap());
        }
        h
    }

    #[test]
    fn websocket_origins_same_host_or_the_site_pass_other_sites_do_not() {
        let site = Some("https://daystar.example");
        // The page served by this very server.
        assert!(!is_foreign_origin(&upgrade("daystar.example", Some("https://daystar.example")), site));
        assert!(!is_foreign_origin(&upgrade("192.168.1.20:3000", Some("https://192.168.1.20:3000")), None));
        // A game server on its own host, opened from the site.
        assert!(!is_foreign_origin(&upgrade("s1.daystar.example", site), site));
        // Bots and tools send no Origin.
        assert!(!is_foreign_origin(&upgrade("s1.daystar.example", None), site));
        // Someone else's page.
        assert!(is_foreign_origin(&upgrade("s1.daystar.example", Some("https://evil.example")), site));
        assert!(is_foreign_origin(&upgrade("s1.daystar.example", Some("https://evil.example")), None));
        assert!(is_foreign_origin(&upgrade("daystar.example", Some("null")), site));
    }

    #[test]
    fn decodes_paths() {
        assert_eq!(percent_decode("/r/a%20b").unwrap(), "/r/a b");
        assert!(percent_decode("/%zz").is_err());
        assert!(percent_decode("/%e2").is_err());
    }
}
