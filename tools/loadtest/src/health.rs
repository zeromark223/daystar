//! The server's GET /api/health: its load, a sample a second.

use serde::Deserialize;
use std::time::Duration;

/// One second of server load.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Sample {
    #[serde(default)]
    pub players: Option<f64>,
    #[serde(default)]
    pub cpu: f64,
    #[serde(default)]
    pub loop_p99_ms: f64,
    #[serde(default)]
    pub tick_p99_ms: Option<f64>,
    /// How late room ticks start (p99 over the players they serve); servers
    /// with threads report it instead of judging by the loop probe.
    #[serde(default)]
    pub tick_late_p99_ms: Option<f64>,
    #[serde(default)]
    pub rss_mb: Option<f64>,
    #[serde(default)]
    pub egress_mbps: Option<f64>,
    /// Overcharge load score.
    #[serde(default)]
    pub load: Option<f64>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Report {
    pub runtime: Option<String>,
    pub now: f64,
    pub latest: Option<Sample>,
    #[serde(default)]
    pub samples: Vec<Sample>,
}

#[derive(Debug)]
pub enum HealthError {
    Unreachable(String),
    NeedsToken(String),
    Other(String),
}

impl std::fmt::Display for HealthError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            HealthError::Unreachable(m) | HealthError::NeedsToken(m) | HealthError::Other(m) => f.write_str(m),
        }
    }
}

pub struct HealthClient {
    url: String,
    token: String,
    http: reqwest::Client,
}

impl HealthClient {
    pub fn new(base_url: &str, token: &str) -> HealthClient {
        HealthClient {
            url: format!("{base_url}/api/health"),
            token: token.to_string(),
            http: reqwest::Client::builder().timeout(Duration::from_secs(10)).build().expect("http client"),
        }
    }

    pub async fn fetch(&self, since: f64) -> Result<Report, HealthError> {
        let mut req = self.http.get(format!("{}?since={since}", self.url));
        if !self.token.is_empty() {
            req = req.bearer_auth(&self.token);
        }
        let res = req.send().await.map_err(|e| HealthError::Unreachable(format!("{} is not reachable: {e}", self.url)))?;
        match res.status().as_u16() {
            401 => Err(HealthError::NeedsToken(format!("{} needs a token: pass --health-token (server HEALTH_TOKEN)", self.url))),
            200..=299 => res.json().await.map_err(|e| HealthError::Other(format!("{}: {e}", self.url))),
            s => Err(HealthError::Other(format!("{} returned HTTP {s}", self.url))),
        }
    }

    /// Poll until the server answers (a freshly spawned one needs a moment).
    pub async fn wait_ready(&self, timeout: Duration) -> Result<(), HealthError> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            match self.fetch(crate::now_ms()).await {
                Ok(_) => return Ok(()),
                Err(HealthError::Unreachable(_)) if tokio::time::Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
                Err(e) => return Err(e),
            }
        }
    }
}
