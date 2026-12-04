//! Accounts configuration from the environment (see example.env).

use url::Url;

#[derive(Clone, Debug)]
pub struct AuthConfig {
    /// Authentik's issuer for the Daystar provider, with its trailing slash.
    pub issuer: String,
    pub client_id: String,
    pub client_secret: String,
    pub redirect_uri: String,
    /// Origin of the site (e.g. https://daystar.ptnn.dev): cookies, Origin checks, redirects.
    pub public_url: String,
    /// Signs Daystar's access tokens and the login flow cookie.
    pub jwt_secret: String,
    pub access_ttl_sec: u64,
    pub refresh_ttl_days: u32,
    /// A refresh token presented again this soon after it was used is taken as a
    /// race (two tabs refreshing at once), not theft.
    pub refresh_grace_sec: f64,
}

const ACCOUNT_VARS: [&str; 6] = ["OIDC_ISSUER", "OIDC_CLIENT_ID", "OIDC_CLIENT_SECRET", "OIDC_REDIRECT_URI", "PUBLIC_URL", "AUTH_JWT_SECRET"];

/// An origin as browsers send it: scheme://host[:port], no trailing slash.
pub fn origin_of(url: &str) -> Option<String> {
    let u = Url::parse(url).ok()?;
    let origin = u.origin();
    origin.is_tuple().then(|| origin.ascii_serialization())
}

/// The accounts configuration, or None when accounts are off (no OIDC_ISSUER).
/// An error when it is half set up, so a typo fails at startup rather than at login.
pub fn from_env(env: impl Fn(&str) -> Option<String>) -> Result<Option<AuthConfig>, String> {
    let env = |name: &str| env(name).filter(|v| !v.is_empty());
    let Some(issuer) = env("OIDC_ISSUER") else { return Ok(None) };
    let mut missing: Vec<&str> = ACCOUNT_VARS.into_iter().filter(|n| env(n).is_none()).collect();
    if env("PGHOST").is_none() {
        missing.push("PGHOST");
    }
    if !missing.is_empty() {
        return Err(format!("accounts need {} (see example.env)", missing.join(", ")));
    }
    let jwt_secret = env("AUTH_JWT_SECRET").unwrap();
    if jwt_secret.len() < 32 {
        return Err("AUTH_JWT_SECRET must be at least 32 characters (openssl rand -base64 48)".into());
    }
    let public_url = origin_of(&env("PUBLIC_URL").unwrap()).ok_or("PUBLIC_URL is not a URL")?;
    let redirect = Url::parse(&env("OIDC_REDIRECT_URI").unwrap()).map_err(|_| "OIDC_REDIRECT_URI is not a URL")?;
    let redirect_origin = redirect.origin().ascii_serialization();
    if redirect_origin != public_url {
        return Err(format!("OIDC_REDIRECT_URI ({redirect_origin}) must be on PUBLIC_URL ({public_url}): the login cookies live there"));
    }
    let positive = |name: &str, fallback: f64| -> Result<f64, String> {
        match env(name) {
            None => Ok(fallback),
            Some(v) => v.parse::<f64>().ok().filter(|n| *n > 0.0).ok_or(format!("{name}: expected a positive number, got {v}")),
        }
    };
    Ok(Some(AuthConfig {
        issuer,
        client_id: env("OIDC_CLIENT_ID").unwrap(),
        client_secret: env("OIDC_CLIENT_SECRET").unwrap(),
        redirect_uri: redirect.to_string(),
        public_url,
        jwt_secret,
        access_ttl_sec: positive("AUTH_ACCESS_TTL", 900.0)? as u64,
        refresh_ttl_days: positive("AUTH_REFRESH_TTL_DAYS", 30.0)? as u32,
        refresh_grace_sec: 10.0,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn off_without_an_issuer_and_loud_when_half_set_up() {
        let secret = "x".repeat(48);
        let full: HashMap<&str, &str> = [
            ("OIDC_ISSUER", "https://auth.example/application/o/daystar/"),
            ("OIDC_CLIENT_ID", "id"),
            ("OIDC_CLIENT_SECRET", "secret"),
            ("OIDC_REDIRECT_URI", "https://daystar.example/api/auth/callback"),
            ("PUBLIC_URL", "https://daystar.example"),
            ("AUTH_JWT_SECRET", &secret),
            ("PGHOST", "db"),
        ]
        .into();
        let with = |over: &[(&'static str, Option<&'static str>)]| {
            let mut m: HashMap<&str, Option<String>> = full.iter().map(|(k, v)| (*k, Some(v.to_string()))).collect();
            for (k, v) in over {
                m.insert(k, v.map(Into::into));
            }
            from_env(move |k| m.get(k).cloned().flatten())
        };
        assert!(from_env(|_| None).unwrap().is_none());
        assert_eq!(with(&[]).unwrap().unwrap().public_url, "https://daystar.example");
        assert!(with(&[("PGHOST", None)]).unwrap_err().contains("PGHOST"));
        assert!(with(&[("AUTH_JWT_SECRET", Some("short"))]).unwrap_err().contains("32"));
        assert!(with(&[("PUBLIC_URL", Some("http://localhost:5173"))]).unwrap_err().contains("must be on PUBLIC_URL"));
        assert_eq!(origin_of("http://localhost:5173/x?y"), Some("http://localhost:5173".into()));
        assert_eq!(origin_of("null"), None);
    }
}
