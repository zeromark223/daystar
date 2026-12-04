//! /api/auth/*: logging in with Authentik and Daystar's own sessions (README
//! "Accounts"). Off unless OIDC_ISSUER is set; guests never need them.
//!
//!   GET  /api/auth/login?return=/r/<room>   → Authentik (code flow, PKCE, state, nonce)
//!   GET  /api/auth/callback                 → sets the cookies, back to `return`
//!   POST /api/auth/refresh                  → new access + refresh cookies   { user, expiresAt }
//!   POST /api/auth/logout                   → revokes this device's tokens   { endSessionUrl }
//!   GET  /api/auth/me                       → { user, expiresAt } or 401
//!
//! Cookies (all HttpOnly, SameSite=Lax, Secure on https):
//!   ds_at    access JWT, path /, lives AUTH_ACCESS_TTL
//!   ds_rt    refresh token, path /api/auth, lives AUTH_REFRESH_TTL_DAYS
//!   ds_oidc  the login in progress (state, nonce, PKCE verifier), path /api/auth/callback, 10 min

pub mod config;
pub mod jwt;
pub mod oidc;
pub mod sessions;
#[cfg(test)]
mod tests;

use crate::db::DbPool;
use crate::stats::epoch_ms;
use crate::ticket::{TicketUser, constant_time_eq};
use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use config::AuthConfig;
use hmac::{Hmac, KeyInit, Mac};
use jwt::{AccessClaims, IdTokenCheck, b64url, from_b64url, id_token_kid, sign_access, verify_access, verify_id_token};
use oidc::OidcClient;
use rand::RngExt;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sessions::User;
use sha2::Sha256;
use std::sync::Arc;
use url::Url;

pub const ACCESS_COOKIE: &str = "ds_at";
pub const REFRESH_COOKIE: &str = "ds_rt";
const FLOW_COOKIE: &str = "ds_oidc";
const FLOW_TTL_SEC: u64 = 600;
const PRUNE_EVERY: std::time::Duration = std::time::Duration::from_secs(3600);

/// The login in progress, sealed in the flow cookie.
#[derive(Serialize, Deserialize)]
struct Flow {
    /// state
    s: String,
    /// nonce
    n: String,
    /// PKCE verifier
    v: String,
    /// where to go back to
    r: String,
}

pub struct Auth {
    pub config: AuthConfig,
    pool: DbPool,
    oidc: OidcClient,
    flow_key: Vec<u8>,
    secure: bool,
}

/// Only same-site paths: "/r/x" yes; "//evil.com", "https://…", "/\evil" no.
pub fn safe_return_path(value: Option<&str>) -> String {
    let Some(value) = value.filter(|v| v.starts_with('/') && !v.starts_with("//") && !v.contains('\\')) else {
        return "/".into();
    };
    let base = Url::parse("http://daystar.invalid").expect("valid");
    match base.join(value) {
        Ok(u) if u.origin() == base.origin() => path_of(&u),
        _ => "/".into(),
    }
}

fn path_of(u: &Url) -> String {
    let mut out = u.path().to_string();
    if let Some(q) = u.query() {
        out.push('?');
        out.push_str(q);
    }
    if let Some(f) = u.fragment() {
        out.push('#');
        out.push_str(f);
    }
    out
}

fn random_token(bytes: usize) -> String {
    let mut rng = rand::rng();
    b64url((0..bytes).map(|_| rng.random::<u8>()).collect::<Vec<_>>())
}

/// A cookie's value from the request's Cookie header.
pub fn cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    headers.get_all(header::COOKIE).iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(';')).find_map(|pair| {
        let (k, v) = pair.trim().split_once('=')?;
        (k == name).then(|| v.to_string())
    })
}

fn no_store(status: StatusCode) -> Response {
    let mut res = status.into_response();
    res.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

fn redirect(location: &str, cookies: Vec<String>) -> Response {
    let mut res = no_store(StatusCode::FOUND);
    res.headers_mut().insert(header::LOCATION, HeaderValue::from_str(location).unwrap_or(HeaderValue::from_static("/")));
    add_cookies(&mut res, cookies);
    res
}

fn json_response(body: serde_json::Value, cookies: Vec<String>) -> Response {
    let mut res = axum::Json(body).into_response();
    res.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    add_cookies(&mut res, cookies);
    res
}

fn add_cookies(res: &mut Response, cookies: Vec<String>) {
    for c in cookies {
        if let Ok(v) = HeaderValue::from_str(&c) {
            res.headers_mut().append(header::SET_COOKIE, v);
        }
    }
}

impl Auth {
    /// Accounts from the environment, migrating the database first; None when off.
    pub async fn from_env() -> Result<Option<Arc<Auth>>, String> {
        let Some(config) = config::from_env(|k| std::env::var(k).ok())? else {
            println!("accounts: off (set OIDC_ISSUER and PGHOST to turn them on, see example.env)");
            return Ok(None);
        };
        let pool = crate::db::pool_from_env(10, None).map_err(|e| e.to_string())?.ok_or("PGHOST is not set")?;
        let applied = crate::db::migrate(&pool).await.map_err(|e| format!("database: {e}"))?;
        if !applied.is_empty() {
            println!("database: applied {}", applied.join(", "));
        }
        let prune = pool.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(PRUNE_EVERY).await;
                if let Err(e) = sessions::prune_refresh(&prune).await {
                    eprintln!("pruning refresh tokens: {e}");
                }
            }
        });
        println!("accounts: on ({}, database {})", config.issuer, std::env::var("PGDATABASE").unwrap_or("?".into()));
        Ok(Some(Arc::new(Auth::new(config, pool))))
    }

    pub fn new(config: AuthConfig, pool: DbPool) -> Auth {
        let oidc = OidcClient::new(&config.issuer, &config.client_id, &config.client_secret, &config.redirect_uri);
        let mut m = Hmac::<Sha256>::new_from_slice(config.jwt_secret.as_bytes()).expect("any key length");
        m.update(b"oidc-flow");
        let flow_key = m.finalize().into_bytes().to_vec();
        let secure = config.public_url.starts_with("https:");
        Auth { config, pool, oidc, flow_key, secure }
    }

    fn cookie(&self, name: &str, value: &str, path: &str, max_age: u64) -> String {
        let secure = if self.secure { "; Secure" } else { "" };
        format!("{name}={value}; Path={path}; Max-Age={max_age}; HttpOnly{secure}; SameSite=Lax")
    }

    fn clear(&self, name: &str, path: &str) -> String {
        self.cookie(name, "", path, 0)
    }

    fn flow_mac(&self, body: &str) -> String {
        let mut m = Hmac::<Sha256>::new_from_slice(&self.flow_key).expect("any key length");
        m.update(body.as_bytes());
        b64url(m.finalize().into_bytes())
    }

    fn seal_flow(&self, flow: &Flow) -> String {
        let body = b64url(serde_json::to_vec(flow).expect("serializable"));
        format!("{body}.{}", self.flow_mac(&body))
    }

    fn open_flow(&self, value: Option<&str>) -> Option<Flow> {
        let (body, mac) = value?.split_once('.')?;
        if body.is_empty() || !constant_time_eq(self.flow_mac(body).as_bytes(), mac.as_bytes()) {
            return None;
        }
        serde_json::from_slice(&from_b64url(body)?).ok()
    }

    /// Cookies for a signed-in user: a fresh access JWT and the refresh token; and when the access expires (ms).
    fn session_cookies(&self, user: &User, refresh: &str) -> (Vec<String>, f64) {
        let c = &self.config;
        let (token, exp) =
            sign_access(&user.id, user.name.as_deref(), user.email.as_deref(), user.email_verified, &c.jwt_secret, c.access_ttl_sec, epoch_ms());
        let cookies = vec![
            self.cookie(ACCESS_COOKIE, &token, "/", c.access_ttl_sec),
            self.cookie(REFRESH_COOKIE, refresh, "/api/auth", c.refresh_ttl_days as u64 * 86_400),
        ];
        (cookies, exp as f64 * 1000.0)
    }

    fn cleared_session(&self) -> Vec<String> {
        vec![self.clear(ACCESS_COOKIE, "/"), self.clear(REFRESH_COOKIE, "/api/auth")]
    }

    fn signed_out(&self) -> Response {
        let mut res = (StatusCode::UNAUTHORIZED, "Signed out").into_response();
        res.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        add_cookies(&mut res, self.cleared_session());
        res
    }

    /// The signed-in user behind a request's access cookie.
    pub fn user_from(&self, headers: &HeaderMap) -> Option<AccessClaims> {
        verify_access(&cookie(headers, ACCESS_COOKIE)?, &self.config.jwt_secret, epoch_ms())
    }

    /// The account as tickets carry it.
    pub fn ticket_user(&self, headers: &HeaderMap) -> Option<TicketUser> {
        self.user_from(headers).map(|c| TicketUser { id: c.sub, ev: c.ev })
    }

    /// Answers any /api/auth/* request.
    pub async fn handle(&self, method: &Method, url: &Url, headers: &HeaderMap) -> Response {
        // POSTs carry cookies only from our own pages (SameSite=Lax); the Origin
        // check also stops other sites' forms and fetches.
        let origin = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok());
        if method == Method::POST && origin.is_some_and(|o| o != self.config.public_url) {
            return (StatusCode::FORBIDDEN, "Forbidden").into_response();
        }
        let result = match (method.as_str(), url.path()) {
            ("GET", "/api/auth/login") => self.login(url).await,
            ("GET", "/api/auth/callback") => Ok(self.callback(url, headers).await),
            ("POST", "/api/auth/refresh") => self.refresh(headers).await,
            ("POST", "/api/auth/logout") => self.logout(headers).await,
            ("GET", "/api/auth/me") => Ok(self.me(headers)),
            _ => Ok((StatusCode::NOT_FOUND, "Not found").into_response()),
        };
        result.unwrap_or_else(|e| {
            eprintln!("{} {}: {e}", method, url.path());
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        })
    }

    async fn login(&self, url: &Url) -> Result<Response, String> {
        let back = url.query_pairs().find(|(k, _)| k == "return").map(|(_, v)| v.into_owned());
        let flow = Flow { s: random_token(16), n: random_token(16), v: random_token(32), r: safe_return_path(back.as_deref()) };
        let target = self.oidc.authorize_url(&flow.s, &flow.n, &flow.v).await?;
        Ok(redirect(&target, vec![self.cookie(FLOW_COOKIE, &self.seal_flow(&flow), "/api/auth/callback", FLOW_TTL_SEC)]))
    }

    async fn callback(&self, url: &Url, headers: &HeaderMap) -> Response {
        let flow = self.open_flow(cookie(headers, FLOW_COOKIE).as_deref());
        let param = |name: &str| url.query_pairs().find(|(k, _)| k == name).map(|(_, v)| v.into_owned());
        let fail = |code: &str, detail: Option<String>| {
            if let Some(d) = detail {
                eprintln!("login failed ({code}): {d}");
            }
            let base = Url::parse("http://daystar.invalid").expect("valid");
            let mut back = base.join(flow.as_ref().map_or("/", |f| f.r.as_str())).unwrap_or(base);
            let kept: Vec<(String, String)> = back.query_pairs().filter(|(k, _)| k != "auth_error").map(|(k, v)| (k.into(), v.into())).collect();
            back.query_pairs_mut().clear().extend_pairs(kept).append_pair("auth_error", code);
            redirect(&path_of(&back), vec![self.clear(FLOW_COOKIE, "/api/auth/callback")])
        };
        let Some(flow) = flow.as_ref() else { return fail("expired", None) };
        if param("state").as_deref() != Some(flow.s.as_str()) {
            return fail("state", None);
        }
        // e.g. access_denied when the person cancels on Authentik's page.
        if let Some(err) = param("error") {
            let code: String = err.chars().filter(|c| c.is_ascii_lowercase() || *c == '_').take(32).collect();
            return fail(if code.is_empty() { "denied" } else { &code }, None);
        }
        let Some(code) = param("code") else { return fail("code", None) };
        let user = match self.sign_in(&code, flow).await {
            Ok(user) => user,
            Err(e) => return fail("failed", Some(e)),
        };
        let ua = headers.get(header::USER_AGENT).and_then(|v| v.to_str().ok());
        let refresh = match sessions::issue_refresh(&self.pool, &user.id, self.config.refresh_ttl_days, ua).await {
            Ok(r) => r,
            Err(e) => return fail("failed", Some(e.to_string())),
        };
        let (mut cookies, _) = self.session_cookies(&user, &refresh);
        cookies.push(self.clear(FLOW_COOKIE, "/api/auth/callback"));
        redirect(&flow.r, cookies)
    }

    async fn sign_in(&self, code: &str, flow: &Flow) -> Result<User, String> {
        let id_token = self.oidc.exchange(code, &flow.v).await?;
        let kid = id_token_kid(&id_token)?;
        let key = self.oidc.key(kid.as_deref()).await?;
        let check = IdTokenCheck {
            issuer: &self.config.issuer,
            audience: &self.config.client_id,
            nonce: &flow.n,
            now_ms: epoch_ms(),
            leeway_sec: 60.0,
        };
        let claims = verify_id_token(&id_token, key.as_ref(), &check)?;
        sessions::upsert_user(&self.pool, &claims).await.map_err(|e| e.to_string())
    }

    async fn refresh(&self, headers: &HeaderMap) -> Result<Response, String> {
        let Some(token) = cookie(headers, REFRESH_COOKIE) else { return Ok(self.signed_out()) };
        let ua = headers.get(header::USER_AGENT).and_then(|v| v.to_str().ok());
        let c = &self.config;
        match sessions::rotate_refresh(&self.pool, &token, c.refresh_ttl_days, c.refresh_grace_sec, ua).await.map_err(|e| e.to_string())? {
            Ok((user, next)) => {
                let (cookies, expires_at) = self.session_cookies(&user, &next);
                Ok(json_response(json!({ "user": user, "expiresAt": expires_at }), cookies))
            }
            Err(reason) => {
                if reason == sessions::RotateError::Reused {
                    eprintln!("refresh token reused; its family is revoked");
                }
                Ok(self.signed_out())
            }
        }
    }

    async fn logout(&self, headers: &HeaderMap) -> Result<Response, String> {
        if let Some(token) = cookie(headers, REFRESH_COOKIE) {
            sessions::revoke_refresh(&self.pool, &token).await.map_err(|e| e.to_string())?;
        }
        Ok(json_response(json!({ "endSessionUrl": self.oidc.end_session_url().await }), self.cleared_session()))
    }

    fn me(&self, headers: &HeaderMap) -> Response {
        let Some(c) = self.user_from(headers) else {
            let mut res = no_store(StatusCode::UNAUTHORIZED);
            *res.body_mut() = Body::from("Signed out");
            return res;
        };
        let user = User { id: c.sub, name: c.name, email: c.email, email_verified: c.ev };
        json_response(json!({ "user": user, "expiresAt": c.exp as f64 * 1000.0 }), vec![])
    }
}
