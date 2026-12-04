//! The OIDC client side of logging in with Authentik: discovery, the
//! authorization URL (code flow with PKCE S256), the code exchange and the
//! issuer's signing keys.

use super::jwt::{b64url, rsa_key};
use rsa::PublicKey;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use url::Url;

#[derive(Clone, Deserialize)]
struct Discovery {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    jwks_uri: String,
    end_session_endpoint: Option<String>,
}

/// Don't refetch the JWKS more often than this for an unknown key id.
const JWKS_REFETCH: Duration = Duration::from_secs(60);

pub fn pkce_challenge(verifier: &str) -> String {
    b64url(Sha256::digest(verifier.as_bytes()))
}

pub struct OidcClient {
    http: reqwest::Client,
    issuer: String,
    client_id: String,
    client_secret: String,
    redirect_uri: String,
    /// Fetched on first use; a failed discovery (Authentik down) is retried next time.
    discovery: Mutex<Option<Discovery>>,
    keys: Mutex<(HashMap<String, PublicKey>, Option<Instant>)>,
}

#[derive(Deserialize)]
struct Jwk {
    kty: String,
    #[serde(rename = "use")]
    use_: Option<String>,
    kid: Option<String>,
    n: Option<String>,
    e: Option<String>,
}

fn enc(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>().replace('+', "%20")
}

impl OidcClient {
    pub fn new(issuer: &str, client_id: &str, client_secret: &str, redirect_uri: &str) -> OidcClient {
        OidcClient {
            http: reqwest::Client::builder().timeout(Duration::from_secs(10)).build().expect("http client"),
            issuer: issuer.into(),
            client_id: client_id.into(),
            client_secret: client_secret.into(),
            redirect_uri: redirect_uri.into(),
            discovery: Mutex::new(None),
            keys: Mutex::new((HashMap::new(), None)),
        }
    }

    async fn config(&self) -> Result<Discovery, String> {
        let mut cached = self.discovery.lock().await;
        if let Some(d) = cached.as_ref() {
            return Ok(d.clone());
        }
        let url = Url::parse(&self.issuer).and_then(|u| u.join(".well-known/openid-configuration")).map_err(|e| e.to_string())?;
        let d: Discovery = self.get_json(url.as_str()).await?;
        if d.issuer != self.issuer {
            return Err(format!("OIDC_ISSUER is {} but the provider says {}", self.issuer, d.issuer));
        }
        *cached = Some(d.clone());
        Ok(d)
    }

    async fn get_json<T: for<'de> Deserialize<'de>>(&self, url: &str) -> Result<T, String> {
        let res = self.http.get(url).header("accept", "application/json").send().await.map_err(|e| format!("GET {url}: {e}"))?;
        if !res.status().is_success() {
            return Err(format!("GET {url}: {}", res.status().as_u16()));
        }
        res.json().await.map_err(|e| format!("GET {url}: {e}"))
    }

    pub async fn authorize_url(&self, state: &str, nonce: &str, verifier: &str) -> Result<String, String> {
        let mut url = Url::parse(&self.config().await?.authorization_endpoint).map_err(|e| e.to_string())?;
        url.query_pairs_mut()
            .clear()
            .append_pair("response_type", "code")
            .append_pair("client_id", &self.client_id)
            .append_pair("redirect_uri", &self.redirect_uri)
            .append_pair("scope", "openid email profile")
            .append_pair("state", state)
            .append_pair("nonce", nonce)
            .append_pair("code_challenge", &pkce_challenge(verifier))
            .append_pair("code_challenge_method", "S256");
        Ok(url.to_string())
    }

    /// Trades an authorization code for the id_token (not yet verified).
    pub async fn exchange(&self, code: &str, verifier: &str) -> Result<String, String> {
        let token_endpoint = self.config().await?.token_endpoint;
        let basic = base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            format!("{}:{}", enc(&self.client_id), enc(&self.client_secret)),
        );
        let res = self
            .http
            .post(&token_endpoint)
            .header("authorization", format!("Basic {basic}"))
            .form(&[
                ("grant_type", "authorization_code"),
                ("code", code),
                ("redirect_uri", &self.redirect_uri),
                ("code_verifier", verifier),
            ])
            .send()
            .await
            .map_err(|e| format!("token exchange failed: {e}"))?;
        let status = res.status();
        let body: serde_json::Value = res.json().await.unwrap_or_default();
        match body["id_token"].as_str() {
            Some(t) if status.is_success() => Ok(t.to_string()),
            _ => Err(format!("token exchange failed: {} {}", status.as_u16(), body["error"].as_str().unwrap_or("")).trim().to_string()),
        }
    }

    /// The issuer's RS256 key `kid`; an unknown id refetches the JWKS (key rotation).
    pub async fn key(&self, kid: Option<&str>) -> Result<Option<PublicKey>, String> {
        let id = kid.unwrap_or("");
        let mut keys = self.keys.lock().await;
        if !keys.0.contains_key(id) && keys.1.is_none_or(|at| at.elapsed() > JWKS_REFETCH) {
            keys.1 = Some(Instant::now());
            let jwks_uri = self.config().await?.jwks_uri;
            #[derive(Deserialize)]
            struct Set {
                keys: Vec<Jwk>,
            }
            let set: Set = self.get_json(&jwks_uri).await?;
            keys.0 = set
                .keys
                .into_iter()
                .filter(|k| k.kty == "RSA" && k.use_.as_deref().is_none_or(|u| u == "sig"))
                .filter_map(|k| Some((k.kid.unwrap_or_default(), rsa_key(k.n.as_deref()?, k.e.as_deref()?)?)))
                .collect();
        }
        Ok(keys.0.get(id).cloned())
    }

    pub async fn end_session_url(&self) -> Option<String> {
        self.config().await.ok()?.end_session_endpoint
    }
}
