//! A whole server end to end: /api/join puts the signed-in account in a join
//! ticket, and the WebSocket upgrade checks it (and the Origin). Accounts need
//! a database: skipped without PGHOST.

use daystar::auth::Auth;
use daystar::auth::config::AuthConfig;
use daystar::auth::jwt::{b64url, from_b64url, sign_access};
use daystar::db::TestDb;
use daystar::http::{AppState, router};
use daystar::protocol::{ClientMessage, ServerMessage, decode_server, encode_client};
use daystar::registry::Registry;
use daystar::stats::{Stats, epoch_ms};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

const SECRET: &str = "jjjjjjjjjjjjjjjjjjjjjjjjjjjjjjjjjjjjjjjjjjjjjjjj";
const PUBLIC: &str = "http://daystar.test";

type Ws = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

struct Server {
    base: String,
    http: reqwest::Client,
    db: TestDb,
}

async fn start() -> Option<Server> {
    let db = TestDb::create(true).await?;
    let config = AuthConfig {
        // Never contacted: joining only reads the access cookie.
        issuer: "http://127.0.0.1:1/application/o/daystar/".into(),
        client_id: "id".into(),
        client_secret: "secret".into(),
        redirect_uri: format!("{PUBLIC}/api/auth/callback"),
        public_url: PUBLIC.into(),
        jwt_secret: SECRET.into(),
        access_ttl_sec: 900,
        refresh_ttl_days: 30,
        refresh_grace_sec: 10.0,
    };
    let stats = Arc::new(Stats::new("test".into()));
    let secret: Arc<str> = "room-secret-for-tests".into();
    let state = AppState {
        registry: Registry::new(stats.clone(), secret.clone(), "dev".into()),
        stats,
        secret,
        health_token: None,
        client_dir: Arc::new("/nonexistent".into()),
        auth: Some(Arc::new(Auth::new(config, db.pool.clone()))),
        public_origin: Some(PUBLIC.into()),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router(state)).await });
    Some(Server { base, http: reqwest::Client::new(), db })
}

fn signed_in() -> String {
    format!("ds_at={}", sign_access("42", Some("Ana"), None, true, SECRET, 60, epoch_ms()).0)
}

impl Server {
    async fn join(&self, room: &str, cookie: Option<&str>) -> String {
        let mut req = self.http.post(format!("{}/api/join", self.base)).json(&json!({ "room": room }));
        if let Some(c) = cookie {
            req = req.header("cookie", c);
        }
        let res = req.send().await.unwrap();
        assert_eq!(res.status(), 200);
        res.json::<Value>().await.unwrap()["wsUrl"].as_str().unwrap().to_string()
    }

    async fn mine(&self, cookie: Option<&str>) -> Value {
        let mut req = self.http.get(format!("{}/api/rooms/mine", self.base));
        if let Some(c) = cookie {
            req = req.header("cookie", c);
        }
        let res = req.send().await.unwrap();
        if res.status() != 200 {
            return json!(res.status().as_u16());
        }
        res.json().await.unwrap()
    }

    /// Opens the socket and joins: the socket on "welcome", or None when refused.
    async fn connect(&self, ws_url: &str, origin: Option<&str>, host_key: &str) -> Option<Ws> {
        let mut req = format!("{}{ws_url}", self.base.replace("http", "ws")).into_client_request().unwrap();
        if let Some(o) = origin {
            req.headers_mut().insert("origin", o.parse().unwrap());
        }
        let (mut ws, _) = tokio_tungstenite::connect_async(req).await.ok()?;
        let join = ClientMessage::Join { name: "Ana".into(), appearance: 0, host_key: host_key.into() };
        ws.send(Message::Binary(encode_client(&join))).await.ok()?;
        let welcome = tokio::time::timeout(Duration::from_secs(3), async {
            while let Some(Ok(msg)) = ws.next().await {
                if let Message::Binary(data) = msg
                    && matches!(decode_server(&data), Some(ServerMessage::Welcome { .. }))
                {
                    return true;
                }
            }
            false
        })
        .await;
        (welcome == Ok(true)).then_some(ws)
    }
}

fn ticket_of(ws_url: &str) -> Option<String> {
    url::Url::parse("http://x").unwrap().join(ws_url).unwrap().query_pairs().find(|(k, _)| k == "ticket").map(|(_, v)| v.into_owned())
}

fn payload(ticket: &str) -> Value {
    serde_json::from_slice(&from_b64url(ticket.split('.').next().unwrap()).unwrap()).unwrap()
}

#[tokio::test]
async fn joining_as_an_account() {
    let Some(s) = start().await else { return };
    let room = daystar::host_key::new_room_id();

    // Guests get no ticket and still join.
    let ws_url = s.join(&room, None).await;
    assert_eq!(ticket_of(&ws_url), None);
    assert!(s.connect(&ws_url, None, "").await.is_some());

    // A signed-in player gets a ticket carrying the account, and joins with it.
    let ws_url = s.join(&room, Some(&signed_in())).await;
    let ticket = ticket_of(&ws_url).unwrap();
    let p = payload(&ticket);
    assert_eq!((p["kind"].as_str(), p["room"].as_str()), (Some("join"), Some(room.as_str())));
    assert_eq!(p["user"], json!({ "id": "42", "ev": true }));
    assert!(s.connect(&ws_url, None, "").await.is_some());

    // An expired access cookie joins as a guest.
    let stale = format!("ds_at={}", sign_access("42", None, None, true, SECRET, 60, epoch_ms() - 120_000.0).0);
    assert_eq!(ticket_of(&s.join(&room, Some(&stale)).await), None);

    // Forged, foreign or misplaced tickets are refused.
    let ws_url = s.join(&room, Some(&signed_in())).await;
    let ticket = ticket_of(&ws_url).unwrap();
    let (body, mac) = ticket.split_once('.').unwrap();
    let mut forged = payload(&ticket);
    forged["user"] = json!({ "id": "1", "ev": true });
    assert!(s.connect(&ws_url.replace(body, &b64url(forged.to_string())), None, "").await.is_none());
    assert!(s.connect(&ws_url.replace(mac, &format!("{}xx", &mac[..mac.len() - 2])), None, "").await.is_none());
    let other = daystar::host_key::new_room_id();
    assert!(s.connect(&ws_url.replace(&format!("room={room}"), &format!("room={other}")), None, "").await.is_none());

    // The account's live room, for "rejoin?" on another device.
    assert_eq!(s.mine(None).await, json!(401));
    assert_eq!(s.mine(Some(&signed_in())).await, json!({ "room": null }));
    let created: Value = s.http.post(format!("{}/api/rooms", s.base)).send().await.unwrap().json().await.unwrap();
    let (host_room, host_key) = (created["room"].as_str().unwrap(), created["hostKey"].as_str().unwrap());
    let ws_url = s.join(host_room, Some(&signed_in())).await;
    let open = s.connect(&ws_url, None, host_key).await;
    assert!(open.is_some());
    assert_eq!(s.mine(Some(&signed_in())).await, json!({ "room": host_room, "role": "host" }));
    drop(open);

    // Pages from other sites cannot open a socket.
    let ws_url = s.join(&room, None).await;
    assert!(s.connect(&ws_url, Some("https://evil.example"), "").await.is_none());
    assert!(s.connect(&ws_url, Some(PUBLIC), "").await.is_some());

    s.db.drop().await;
}

#[tokio::test]
async fn bad_requests() {
    let stats = Arc::new(Stats::new("test".into()));
    let secret: Arc<str> = "s".into();
    let state = AppState {
        registry: Registry::new(stats.clone(), secret.clone(), "dev".into()),
        stats,
        secret,
        health_token: Some("h".into()),
        client_dir: Arc::new("/nonexistent".into()),
        auth: None,
        public_origin: None,
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router(state)).await });
    let http = reqwest::Client::new();
    let status = |r: reqwest::Response| r.status().as_u16();
    assert_eq!(status(http.post(format!("{base}/api/join")).body("{\"room\":\"Bad Room\"}").send().await.unwrap()), 400);
    assert_eq!(status(http.post(format!("{base}/api/join")).body("x".repeat(2000)).send().await.unwrap()), 400);
    assert_eq!(status(http.get(format!("{base}/api/join")).send().await.unwrap()), 405);
    assert_eq!(status(http.get(format!("{base}/api/health")).send().await.unwrap()), 401);
    assert_eq!(status(http.get(format!("{base}/api/health?token=h")).send().await.unwrap()), 200);
    assert_eq!(status(http.get(format!("{base}/api/health")).bearer_auth("h").send().await.unwrap()), 200);
    assert_eq!(status(http.get(format!("{base}/api/auth/me")).send().await.unwrap()), 404);
    assert_eq!(status(http.get(format!("{base}/api/rooms/mine")).send().await.unwrap()), 401);
    assert_eq!(status(http.get(format!("{base}/ws?room=abc")).send().await.unwrap()), 426);
    assert_eq!(status(http.get(format!("{base}/ws?room=Bad!")).send().await.unwrap()), 400);
    // No client built: the "Almost there" page.
    let page = http.get(format!("{base}/r/abc")).send().await.unwrap();
    assert_eq!(page.status().as_u16(), 503);
    assert!(page.text().await.unwrap().contains("npm run build"));
}
