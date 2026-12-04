//! The two kinds of JWT accounts deal with:
//! - Daystar's own access tokens (HS256 over "access:" + header.payload, with
//!   AUTH_JWT_SECRET), checked on every authenticated request with no database
//!   round trip. Same format as the TypeScript server's, so sessions survive the switch;
//! - Authentik's id_tokens (RS256, keys from its JWKS), checked once at login.

use crate::ticket::constant_time_eq;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use hmac::{Hmac, KeyInit, Mac};
use rsa::PublicKey;
use rsa::pkcs1v15::{Signature, VerifyingKey};
use rsa::signature::Verifier;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::Sha256;

pub fn b64url(data: impl AsRef<[u8]>) -> String {
    B64.encode(data)
}

pub fn from_b64url(s: &str) -> Option<Vec<u8>> {
    B64.decode(s.trim_end_matches('=')).ok()
}

/// What the browser's access cookie says about its user.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AccessClaims {
    /// users.id
    pub sub: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub email: Option<String>,
    /// Authentik vouches for the email.
    #[serde(default)]
    pub ev: bool,
    #[serde(default)]
    pub iat: i64,
    pub exp: i64,
}

/// b64url('{"alg":"HS256","typ":"JWT"}')
fn hs256_header() -> String {
    b64url(r#"{"alg":"HS256","typ":"JWT"}"#)
}

fn hs256(input: &str, secret: &str) -> String {
    let mut m = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("any key length");
    m.update(format!("access:{input}").as_bytes());
    b64url(m.finalize().into_bytes())
}

/// A signed access token for `claims` (iat and exp are set here) and its expiry (Unix seconds).
pub fn sign_access(sub: &str, name: Option<&str>, email: Option<&str>, ev: bool, secret: &str, ttl_sec: u64, now_ms: f64) -> (String, i64) {
    let iat = (now_ms / 1000.0).floor() as i64;
    let exp = iat + ttl_sec as i64;
    let claims = AccessClaims { sub: sub.into(), name: name.map(Into::into), email: email.map(Into::into), ev, iat, exp };
    let body = format!("{}.{}", hs256_header(), b64url(serde_json::to_vec(&claims).expect("serializable")));
    let sig = hs256(&body, secret);
    (format!("{body}.{sig}"), exp)
}

pub fn verify_access(token: &str, secret: &str, now_ms: f64) -> Option<AccessClaims> {
    let parts: Vec<&str> = token.split('.').collect();
    let [header, payload, sig] = parts[..] else { return None };
    if header != hs256_header() {
        return None;
    }
    if !constant_time_eq(hs256(&format!("{header}.{payload}"), secret).as_bytes(), sig.as_bytes()) {
        return None;
    }
    let claims: AccessClaims = serde_json::from_slice(&from_b64url(payload)?).ok()?;
    ((claims.exp as f64) > now_ms / 1000.0).then_some(claims)
}

/// The claims Daystar reads from an Authentik id_token.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct IdClaims {
    pub iss: String,
    pub sub: String,
    pub aud: Value,
    pub exp: f64,
    pub iat: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nonce: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email_verified: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preferred_username: Option<String>,
}

#[derive(Deserialize)]
struct JwtHeader {
    alg: Option<String>,
    kid: Option<String>,
}

pub struct IdTokenCheck<'a> {
    pub issuer: &'a str,
    pub audience: &'a str,
    pub nonce: &'a str,
    pub now_ms: f64,
    /// Clock difference tolerated between Authentik and this server.
    pub leeway_sec: f64,
}

/// The parts of an id_token before its signature is checked: the key id it names.
pub fn id_token_kid(token: &str) -> Result<Option<String>, String> {
    let header = token.split('.').next().ok_or("id_token is not a JWT")?;
    let header: JwtHeader = from_b64url(header).and_then(|h| serde_json::from_slice(&h).ok()).ok_or("id_token header is not JSON")?;
    // Pinning the algorithm stops "alg: none" and HS256-with-the-public-key tricks.
    if header.alg.as_deref() != Some("RS256") {
        return Err(format!("id_token alg {} is not RS256", header.alg.unwrap_or_default()));
    }
    Ok(header.kid)
}

/// Verified id_token claims, given the issuer's key it names; an error (with a reason) when anything is off.
pub fn verify_id_token(token: &str, key: Option<&PublicKey>, check: &IdTokenCheck) -> Result<IdClaims, String> {
    let parts: Vec<&str> = token.split('.').collect();
    let [header, payload, sig] = parts[..] else { return Err("id_token is not a JWT".into()) };
    let kid = id_token_kid(token)?;
    let key = key.ok_or(format!("no signing key {}", kid.unwrap_or_default()))?;
    let sig = from_b64url(sig).and_then(|s| Signature::try_from(s.as_slice()).ok()).ok_or("id_token signature is malformed")?;
    VerifyingKey::<Sha256>::new(key.clone())
        .verify(format!("{header}.{payload}").as_bytes(), &sig)
        .map_err(|_| "id_token signature is invalid")?;
    let claims: IdClaims =
        from_b64url(payload).and_then(|p| serde_json::from_slice(&p).ok()).ok_or("id_token claims are not valid")?;
    let now = check.now_ms / 1000.0;
    if claims.iss != check.issuer {
        return Err(format!("id_token issuer {} is not {}", claims.iss, check.issuer));
    }
    let aud_ok = match &claims.aud {
        Value::String(a) => a == check.audience,
        Value::Array(list) => list.iter().any(|a| a.as_str() == Some(check.audience)),
        _ => false,
    };
    if !aud_ok {
        return Err("id_token is for another client".into());
    }
    if claims.exp + check.leeway_sec <= now {
        return Err("id_token has expired".into());
    }
    if claims.iat - check.leeway_sec > now {
        return Err("id_token is from the future".into());
    }
    if claims.nonce.as_deref() != Some(check.nonce) {
        return Err("id_token nonce does not match".into());
    }
    if claims.sub.is_empty() {
        return Err("id_token has no subject".into());
    }
    Ok(claims)
}

/// An RS256 public key from a JWK's base64url modulus and exponent.
pub fn rsa_key(n: &str, e: &str) -> Option<PublicKey> {
    let (n, e) = (from_b64url(n)?, from_b64url(e)?);
    let big = |b: &[u8]| rsa::BoxedUint::from_be_slice(b, (b.len() * 8).next_multiple_of(64) as u32).ok();
    PublicKey::new(big(&n)?, big(&e)?).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx";

    #[test]
    fn access_tokens_are_signed_expiring_and_tied_to_the_secret() {
        let (token, exp) = sign_access("7", Some("A"), None, false, SECRET, 60, 1_000_000.0);
        assert_eq!(exp, 1_060);
        assert_eq!(verify_access(&token, SECRET, 1_000_000.0).unwrap().sub, "7");
        assert!(verify_access(&token, SECRET, 1_000_000.0 + 61_000.0).is_none());
        assert!(verify_access(&token, &"y".repeat(48), 1_000_000.0).is_none());
        let parts: Vec<&str> = token.split('.').collect();
        let forged = b64url(r#"{"sub":"1","exp":9000000000}"#);
        assert!(verify_access(&format!("{}.{forged}.{}", parts[0], parts[2]), SECRET, 1_000_000.0).is_none());
        assert!(verify_access(&format!("{}.{}", parts[0], parts[1]), SECRET, 1_000_000.0).is_none());
    }

    #[test]
    fn reads_access_tokens_signed_by_the_typescript_server() {
        // signAccess({ sub: "42", name: "Ana", email: null, ev: true }, "x".repeat(48), 60, 1e12) in server/src/auth/jwt.ts
        let token = include_str!("../../fixtures/access-token.txt").trim();
        let claims = verify_access(token, SECRET, 1e12).expect("valid");
        assert_eq!((claims.sub.as_str(), claims.name.as_deref(), claims.ev), ("42", Some("Ana"), true));
    }
}
