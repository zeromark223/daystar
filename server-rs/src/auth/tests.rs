//! Logging in end to end against a fake Authentik and the database in .env (a
//! throwaway schema, see db::TestDb). The database tests are skipped without
//! PGHOST; the pure ones always run.

use super::*;
use crate::db::TestDb;
use crate::stats::epoch_ms;
use axum::extract::State;
use axum::routing::{get, post};
use rsa::pkcs1v15::SigningKey;
use rsa::signature::Signer;
use rsa::traits::PublicKeyParts;
use std::collections::HashMap;
use std::sync::Mutex as StdMutex;

const PUBLIC: &str = "http://daystar.test";
const SECRET: &str = "xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx";

// ------------------------------------------------------------------ fake Authentik

type Forge = Box<dyn FnOnce(&FakeOidc, serde_json::Value) -> String + Send>;

/// A stand-in for Authentik: discovery, JWKS and the token endpoint on a random
/// local port, signing id_tokens with a fresh RSA key. Tests play the browser:
/// they read the authorization URL Daystar built and ask for a code.
pub struct FakeOidc {
    pub issuer: String,
    pub client_id: String,
    pub client_secret: String,
    key: rsa::PrivateKey,
    /// A key the provider does not publish.
    stranger: rsa::PrivateKey,
    codes: StdMutex<HashMap<String, (serde_json::Value, String, String)>>,
    /// Replaces the next id_token the token endpoint hands out.
    next_id_token: StdMutex<Option<Forge>>,
    counter: StdMutex<u32>,
}

fn new_key() -> rsa::PrivateKey {
    rsa::PrivateKey::new(&mut rand::rng(), 2048).expect("RSA key")
}

impl FakeOidc {
    pub async fn start() -> Arc<FakeOidc> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (key, stranger) = tokio::task::spawn_blocking(|| (new_key(), new_key())).await.unwrap();
        let fake = Arc::new(FakeOidc {
            issuer: format!("http://127.0.0.1:{port}/application/o/daystar/"),
            client_id: "daystar-test".into(),
            client_secret: "test-secret".into(),
            key,
            stranger,
            codes: StdMutex::new(HashMap::new()),
            next_id_token: StdMutex::new(None),
            counter: StdMutex::new(0),
        });
        let app = axum::Router::new()
            .route("/application/o/daystar/.well-known/openid-configuration", get(discovery))
            .route("/jwks", get(jwks))
            .route("/token", post(token))
            .with_state(fake.clone());
        tokio::spawn(async move { axum::serve(listener, app).await });
        fake
    }

    fn origin(&self) -> String {
        config::origin_of(&self.issuer).unwrap()
    }

    /// Signs any claims and header (for broken tokens), with the provider's key or another.
    pub fn sign(&self, claims: &serde_json::Value, header: serde_json::Value, stranger: bool) -> String {
        let body = format!("{}.{}", b64url(header.to_string()), b64url(claims.to_string()));
        let key = if stranger { &self.stranger } else { &self.key };
        let sig = SigningKey::<Sha256>::new(key.clone()).sign(body.as_bytes());
        format!("{body}.{}", b64url(Box::<[u8]>::from(sig)))
    }

    fn sign_rs256(&self, claims: &serde_json::Value) -> String {
        self.sign(claims, json!({ "alg": "RS256", "kid": "k1", "typ": "JWT" }), false)
    }

    /// Approves an authorization URL as a signed-in person: a code and the state to send back.
    pub fn authorize(&self, authorize_url: &str, claims: serde_json::Value) -> (String, String) {
        let url = Url::parse(authorize_url).unwrap();
        let p: HashMap<String, String> = url.query_pairs().into_owned().collect();
        assert_eq!(p["client_id"], self.client_id);
        assert_eq!(p["code_challenge_method"], "S256");
        let now = (epoch_ms() / 1000.0).floor();
        let mut full = json!({ "iss": self.issuer, "aud": self.client_id, "iat": now, "exp": now + 300.0, "nonce": p["nonce"], "sub": "sub-1" });
        for (k, v) in claims.as_object().unwrap() {
            full[k] = v.clone();
        }
        let mut counter = self.counter.lock().unwrap();
        *counter += 1;
        let code = format!("code-{counter}");
        self.codes.lock().unwrap().insert(code.clone(), (full, p["code_challenge"].clone(), p["redirect_uri"].clone()));
        (code, p["state"].clone())
    }

    pub fn forge_next(&self, forge: Forge) {
        *self.next_id_token.lock().unwrap() = Some(forge);
    }
}

async fn discovery(State(f): State<Arc<FakeOidc>>) -> axum::Json<serde_json::Value> {
    let o = f.origin();
    axum::Json(json!({
        "issuer": f.issuer,
        "authorization_endpoint": format!("{o}/authorize"),
        "token_endpoint": format!("{o}/token"),
        "jwks_uri": format!("{o}/jwks"),
        "end_session_endpoint": format!("{o}/end-session"),
    }))
}

async fn jwks(State(f): State<Arc<FakeOidc>>) -> axum::Json<serde_json::Value> {
    let public = f.key.to_public_key();
    let n = b64url(public.n().to_be_bytes());
    let e = b64url(public.e().to_be_bytes().iter().skip_while(|b| **b == 0).copied().collect::<Vec<_>>());
    axum::Json(json!({ "keys": [{ "kty": "RSA", "kid": "k1", "use": "sig", "alg": "RS256", "n": n, "e": e }] }))
}

async fn token(State(f): State<Arc<FakeOidc>>, headers: HeaderMap, body: String) -> Response {
    let basic = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, format!("{}:{}", f.client_id, f.client_secret));
    if headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()) != Some(&format!("Basic {basic}")) {
        return (StatusCode::UNAUTHORIZED, axum::Json(json!({ "error": "invalid_client" }))).into_response();
    }
    let form: HashMap<String, String> = url::form_urlencoded::parse(body.as_bytes()).into_owned().collect();
    let code = form.get("code").cloned().unwrap_or_default();
    let entry = f.codes.lock().unwrap().remove(&code);
    let invalid = || (StatusCode::BAD_REQUEST, axum::Json(json!({ "error": "invalid_grant" }))).into_response();
    let Some((claims, challenge, redirect_uri)) = entry else { return invalid() };
    if form.get("grant_type").map(String::as_str) != Some("authorization_code")
        || oidc::pkce_challenge(form.get("code_verifier").map_or("", |v| v)) != challenge
        || form.get("redirect_uri") != Some(&redirect_uri)
    {
        return invalid();
    }
    let forge = f.next_id_token.lock().unwrap().take();
    let id_token = match forge {
        Some(forge) => forge(&f, claims),
        None => f.sign_rs256(&claims),
    };
    axum::Json(json!({ "access_token": "unused", "token_type": "Bearer", "id_token": id_token })).into_response()
}

// ------------------------------------------------------------------ the browser

/// Keeps cookies across requests (paths ignored, Max-Age=0 deletes).
struct Browser {
    auth: Arc<Auth>,
    jar: HashMap<String, String>,
}

struct Reply {
    status: StatusCode,
    location: Option<String>,
    body: serde_json::Value,
}

impl Browser {
    fn new(auth: &Arc<Auth>) -> Browser {
        Browser { auth: auth.clone(), jar: HashMap::new() }
    }

    async fn send(&mut self, method: Method, path: &str, origin: Option<&str>) -> Reply {
        let mut headers = HeaderMap::new();
        if !self.jar.is_empty() {
            let c: Vec<String> = self.jar.iter().map(|(k, v)| format!("{k}={v}")).collect();
            headers.insert(header::COOKIE, c.join("; ").parse().unwrap());
        }
        if let Some(o) = origin {
            headers.insert(header::ORIGIN, o.parse().unwrap());
        }
        let url = Url::parse(PUBLIC).unwrap().join(path).unwrap();
        let res = self.auth.handle(&method, &url, &headers).await;
        for line in res.headers().get_all(header::SET_COOKIE) {
            let line = line.to_str().unwrap();
            let (name, value) = line.split(';').next().unwrap().split_once('=').unwrap();
            if line.contains("Max-Age=0;") || line.ends_with("Max-Age=0") {
                self.jar.remove(name);
            } else {
                self.jar.insert(name.into(), value.into());
            }
        }
        let status = res.status();
        let location = res.headers().get(header::LOCATION).map(|v| v.to_str().unwrap().to_string());
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap();
        Reply { status, location, body: serde_json::from_slice(&bytes).unwrap_or_default() }
    }

    async fn get(&mut self, path: &str) -> Reply {
        self.send(Method::GET, path, None).await
    }

    async fn post(&mut self, path: &str) -> Reply {
        self.send(Method::POST, path, Some(PUBLIC)).await
    }
}

// ------------------------------------------------------------------ the tests

struct Setup {
    db: TestDb,
    fake: Arc<FakeOidc>,
    config: AuthConfig,
    auth: Arc<Auth>,
}

impl Setup {
    async fn new() -> Option<Setup> {
        let db = TestDb::create(true).await?;
        let fake = FakeOidc::start().await;
        let config = AuthConfig {
            issuer: fake.issuer.clone(),
            client_id: fake.client_id.clone(),
            client_secret: fake.client_secret.clone(),
            redirect_uri: format!("{PUBLIC}/api/auth/callback"),
            public_url: PUBLIC.into(),
            jwt_secret: SECRET.into(),
            access_ttl_sec: 900,
            refresh_ttl_days: 30,
            refresh_grace_sec: 0.0,
        };
        let auth = Arc::new(Auth::new(config.clone(), db.pool.clone()));
        Some(Setup { db, fake, config, auth })
    }

    fn auth_with(&self, grace_sec: f64) -> Arc<Auth> {
        Arc::new(Auth::new(AuthConfig { refresh_grace_sec: grace_sec, ..self.config.clone() }, self.db.pool.clone()))
    }

    /// Login up to Authentik's redirect back: the callback URL to visit.
    async fn start_login(&self, b: &mut Browser, claims: serde_json::Value, return_to: &str) -> String {
        let back: String = url::form_urlencoded::byte_serialize(return_to.as_bytes()).collect();
        let res = b.get(&format!("/api/auth/login?return={back}")).await;
        assert_eq!(res.status, StatusCode::FOUND);
        let (code, state) = self.fake.authorize(&res.location.unwrap(), claims);
        format!("/api/auth/callback?code={code}&state={state}")
    }

    async fn sign_in_with(&self, claims: serde_json::Value, auth: &Arc<Auth>) -> (Browser, Reply) {
        let mut b = Browser::new(auth);
        let path = self.start_login(&mut b, claims, "/r/calm-orbit-abc234").await;
        let res = b.get(&path).await;
        assert_eq!(res.status, StatusCode::FOUND);
        (b, res)
    }

    async fn sign_in(&self, claims: serde_json::Value) -> (Browser, Reply) {
        self.sign_in_with(claims, &self.auth).await
    }

    async fn users_with_sub(&self, sub: &str) -> i64 {
        let c = self.db.pool.get().await.unwrap();
        c.query_one("SELECT count(*) FROM users WHERE authentik_sub = $1", &[&sub]).await.unwrap().get(0)
    }

    /// A callback that must fail with `code`, sending no session.
    async fn rejected(b: &mut Browser, path: &str, code: &str) {
        let res = b.get(path).await;
        assert_eq!(res.status, StatusCode::FOUND);
        let back = Url::parse(PUBLIC).unwrap().join(&res.location.unwrap()).unwrap();
        assert_eq!(back.query_pairs().find(|(k, _)| k == "auth_error").map(|(_, v)| v.into_owned()).as_deref(), Some(code));
        assert!(!b.jar.contains_key(ACCESS_COOKIE));
        assert!(!b.jar.contains_key(REFRESH_COOKIE));
    }
}

/// The database tests share one schema and one fake provider, like the TS suite.
#[tokio::test]
async fn accounts() {
    let Some(s) = Setup::new().await else { return };

    // Login sets the session cookies and goes back to the room.
    let (mut b, res) = s.sign_in(json!({ "sub": "sub-ana", "email": "ana@example.com", "email_verified": true, "name": "Ana" })).await;
    assert_eq!(res.location.as_deref(), Some("/r/calm-orbit-abc234"));
    let mut names: Vec<_> = b.jar.keys().cloned().collect();
    names.sort();
    assert_eq!(names, ["ds_at", "ds_rt"]);
    let me = b.get("/api/auth/me").await.body;
    assert_eq!(me["user"]["name"], "Ana");
    assert_eq!(me["user"]["email"], "ana@example.com");
    assert_eq!(me["user"]["emailVerified"], true);

    // Logging in again is the same account, with the new profile.
    let (mut first, _) = s.sign_in(json!({ "sub": "sub-bo", "name": "Bo" })).await;
    let (mut second, _) = s.sign_in(json!({ "sub": "sub-bo", "name": "Bo Tran", "preferred_username": "bo" })).await;
    let a = first.get("/api/auth/me").await.body;
    let c = second.get("/api/auth/me").await.body;
    assert_eq!(a["user"]["id"], c["user"]["id"]);
    assert_eq!(c["user"]["name"], "Bo Tran");
    assert_eq!(s.users_with_sub("sub-bo").await, 1);

    // Refresh swaps both cookies; a used refresh token revokes the family.
    let (mut b, _) = s.sign_in(json!({ "sub": "sub-cy" })).await;
    let stolen = b.jar[REFRESH_COOKIE].clone();
    let res = b.post("/api/auth/refresh").await;
    assert_eq!(res.status, StatusCode::OK);
    assert_ne!(b.jar[REFRESH_COOKIE], stolen);
    assert!(res.body["expiresAt"].as_f64().unwrap() > epoch_ms() + 800_000.0);
    let mut thief = Browser::new(&s.auth);
    thief.jar.insert(REFRESH_COOKIE.into(), stolen);
    assert_eq!(thief.post("/api/auth/refresh").await.status, StatusCode::UNAUTHORIZED);
    assert_eq!(b.post("/api/auth/refresh").await.status, StatusCode::UNAUTHORIZED);
    assert!(!b.jar.contains_key(REFRESH_COOKIE));

    // Two tabs refreshing at once both stay signed in (grace).
    let lenient = s.auth_with(10.0);
    let (mut b, _) = s.sign_in_with(json!({ "sub": "sub-di" }), &lenient).await;
    let mut tab2 = Browser { auth: lenient.clone(), jar: b.jar.clone() };
    let (r1, r2) = tokio::join!(b.post("/api/auth/refresh"), tab2.post("/api/auth/refresh"));
    assert_eq!((r1.status, r2.status), (StatusCode::OK, StatusCode::OK));
    assert_eq!(b.post("/api/auth/refresh").await.status, StatusCode::OK);

    // Logout revokes the refresh token and clears the cookies.
    let (mut b, _) = s.sign_in(json!({ "sub": "sub-ed" })).await;
    let token = b.jar[REFRESH_COOKIE].clone();
    let res = b.post("/api/auth/logout").await;
    assert!(res.body["endSessionUrl"].as_str().unwrap().ends_with("/end-session"));
    assert!(b.jar.is_empty());
    b.jar.insert(REFRESH_COOKIE.into(), token);
    assert_eq!(b.post("/api/auth/refresh").await.status, StatusCode::UNAUTHORIZED);

    // Posts from other sites are refused.
    let (mut b, _) = s.sign_in(json!({ "sub": "sub-fa" })).await;
    assert_eq!(b.send(Method::POST, "/api/auth/refresh", Some("https://evil.example")).await.status, StatusCode::FORBIDDEN);
    assert_eq!(b.send(Method::POST, "/api/auth/logout", Some("https://evil.example")).await.status, StatusCode::FORBIDDEN);

    // Never redirects off the site.
    let mut b = Browser::new(&s.auth);
    let path = s.start_login(&mut b, json!({ "sub": "sub-gi" }), "//evil.example/x").await;
    assert_eq!(b.get(&path).await.location.as_deref(), Some("/"));

    // Callback: no login in progress, wrong state, or cancelled on Authentik.
    let mut b = Browser::new(&s.auth);
    Setup::rejected(&mut b, "/api/auth/callback?code=x&state=y", "expired").await;
    let path = s.start_login(&mut b, json!({ "sub": "sub-ha" }), "/r/calm-orbit-abc234").await;
    let forged = path.split("&state=").next().unwrap().to_string() + "&state=forged";
    Setup::rejected(&mut b, &forged, "state").await;
    let mut c = Browser::new(&s.auth);
    let path = s.start_login(&mut c, json!({ "sub": "sub-ha" }), "/r/calm-orbit-abc234").await;
    let state = path.split("&state=").nth(1).unwrap().to_string();
    Setup::rejected(&mut c, &format!("/api/auth/callback?error=access_denied&state={state}"), "access_denied").await;

    // id_tokens that are not right are refused.
    let now = (epoch_ms() / 1000.0).floor();
    let with = |over: serde_json::Value| {
        move |c: serde_json::Value| {
            let mut c = c;
            for (k, v) in over.as_object().unwrap() {
                c[k] = v.clone();
            }
            c
        }
    };
    let cases: Vec<(&str, Forge)> = vec![
        ("wrong nonce", Box::new({ let w = with(json!({ "nonce": "other" })); move |f, c| f.sign_rs256(&w(c)) })),
        ("another client", Box::new({ let w = with(json!({ "aud": "someone-else" })); move |f, c| f.sign_rs256(&w(c)) })),
        ("another issuer", Box::new({ let w = with(json!({ "iss": "https://evil.example/" })); move |f, c| f.sign_rs256(&w(c)) })),
        ("expired", Box::new({ let w = with(json!({ "iat": now - 3600.0, "exp": now - 600.0 })); move |f, c| f.sign_rs256(&w(c)) })),
        ("unknown key", Box::new(|f, c| f.sign(&c, json!({ "alg": "RS256", "kid": "k1" }), true))),
        ("alg none", Box::new(|f, c| {
            let t = f.sign(&c, json!({ "alg": "none", "kid": "k1" }), false);
            t[..t.rfind('.').unwrap() + 1].to_string()
        })),
        ("HS256", Box::new(|f, c| f.sign(&c, json!({ "alg": "HS256", "kid": "k1" }), false))),
    ];
    for (name, forge) in cases {
        let mut b = Browser::new(&s.auth);
        let sub = format!("sub-{name}");
        let path = s.start_login(&mut b, json!({ "sub": sub }), "/r/calm-orbit-abc234").await;
        s.fake.forge_next(forge);
        Setup::rejected(&mut b, &path, "failed").await;
        assert_eq!(s.users_with_sub(&sub).await, 0, "{name}");
    }

    // A code works once.
    let mut b = Browser::new(&s.auth);
    let path = s.start_login(&mut b, json!({ "sub": "sub-io" }), "/r/calm-orbit-abc234").await;
    let flow = b.jar[FLOW_COOKIE].clone();
    assert_eq!(b.get(&path).await.status, StatusCode::FOUND);
    let mut replay = Browser::new(&s.auth);
    replay.jar.insert(FLOW_COOKIE.into(), flow);
    Setup::rejected(&mut replay, &path, "failed").await;

    s.db.drop().await;
}

#[test]
fn return_paths_stay_on_the_site() {
    assert_eq!(safe_return_path(Some("/r/calm-orbit-abc234?x=1#y")), "/r/calm-orbit-abc234?x=1#y");
    for bad in [None, Some(""), Some("https://evil.example"), Some("//evil.example"), Some("/\\evil.example"), Some("r/x"), Some("javascript:alert(1)")] {
        assert_eq!(safe_return_path(bad), "/", "{bad:?}");
    }
}

#[test]
fn reads_cookies() {
    let mut h = HeaderMap::new();
    h.insert(header::COOKIE, "a=1; ds_at=tok.en; b=2".parse().unwrap());
    assert_eq!(cookie(&h, ACCESS_COOKIE).as_deref(), Some("tok.en"));
    assert_eq!(cookie(&h, "c"), None);
}
