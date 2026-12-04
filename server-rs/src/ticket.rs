//! Join tickets: base64url(JSON payload) + "." + base64url(HMAC-SHA256(payload)),
//! signed with ROOM_SECRET. /api/join gives one to a signed-in client (the
//! account comes from its access cookie); the WebSocket upgrade presents it, so
//! the socket joins the room as that account. Byte-compatible with the
//! TypeScript server's tickets.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use hmac::{Hmac, KeyInit, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;

/// The account behind a connection. Known only to the server: never sent to
/// other clients.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TicketUser {
    /// users.id
    pub id: String,
    /// Authentik vouches for the account's email.
    pub ev: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct JoinTicket {
    pub kind: String,
    pub room: String,
    pub user: TicketUser,
    /// Unix epoch ms after which the ticket cannot be used to connect.
    pub exp: f64,
    /// The client rejoins by itself (lost connection): it must not take a seat
    /// its account holds live on another device.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reconnect: Option<bool>,
}

fn mac(body: &str, secret: &str) -> Vec<u8> {
    let mut m = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("any key length");
    m.update(body.as_bytes());
    m.finalize().into_bytes().to_vec()
}

pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = a.len() ^ b.len();
    for i in 0..a.len().max(b.len()) {
        diff |= (a.get(i).copied().unwrap_or(0) ^ b.get(i).copied().unwrap_or(0)) as usize;
    }
    diff == 0
}

/// base64url(JSON) "." base64url(HMAC) of any payload.
pub fn sign<T: Serialize>(payload: &T, secret: &str) -> String {
    let body = B64.encode(serde_json::to_vec(payload).expect("serializable"));
    let sig = B64.encode(mac(&body, secret));
    format!("{body}.{sig}")
}

/// The payload when the signature is valid, else None.
pub fn open<T: for<'de> Deserialize<'de>>(value: &str, secret: &str) -> Option<T> {
    let (body, sig) = value.split_once('.')?;
    if body.is_empty() {
        return None;
    }
    let given = B64.decode(sig.trim_end_matches('=')).ok()?;
    if !constant_time_eq(&given, &mac(body, secret)) {
        return None;
    }
    serde_json::from_slice(&B64.decode(body.trim_end_matches('=')).ok()?).ok()
}

pub fn sign_join(room: &str, user: &TicketUser, exp: f64, reconnect: bool, secret: &str) -> String {
    let ticket = JoinTicket {
        kind: "join".into(),
        room: room.into(),
        user: user.clone(),
        exp,
        reconnect: reconnect.then_some(true),
    };
    sign(&ticket, secret)
}

/// A valid, unexpired join ticket.
pub fn verify_join(value: &str, secret: &str, now_ms: f64) -> Option<JoinTicket> {
    let t: JoinTicket = open(value, secret)?;
    (t.kind == "join" && t.exp >= now_ms).then_some(t)
}

#[cfg(test)]
mod tests {
    use super::*;

    const USER: fn() -> TicketUser = || TicketUser { id: "42".into(), ev: true };

    #[test]
    fn tickets_open_with_their_secret_until_they_expire() {
        let t = sign_join("golden-comet-abc", &USER(), 2_000.0, true, "s1");
        let got = verify_join(&t, "s1", 1_000.0).unwrap();
        assert_eq!((got.room.as_str(), got.user, got.reconnect), ("golden-comet-abc", USER(), Some(true)));
        assert!(verify_join(&t, "s2", 1_000.0).is_none());
        assert!(verify_join(&t, "s1", 3_000.0).is_none());
        let (body, sig) = t.split_once('.').unwrap();
        assert!(verify_join(&format!("{body}x.{sig}"), "s1", 1_000.0).is_none());
        assert!(verify_join("garbage", "s1", 0.0).is_none());
    }

    #[test]
    fn reads_tickets_signed_by_the_typescript_server() {
        // node: sign({kind:"join",room:"r",user:{id:"7",ev:false},exp:9e15}, "s1") from server/src/cluster/ticket.ts
        let t = include_str!("../fixtures/join-ticket.txt").trim();
        let got = verify_join(t, "s1", 0.0).expect("valid");
        assert_eq!(got.user, TicketUser { id: "7".into(), ev: false });
        assert_eq!(got.reconnect, None);
    }
}
