//! The load test with a web UI: pick or edit a scenario in the browser, start
//! it, watch its rows live, stop it, download its CSV. One run at a time; the
//! bots run here, the browser only drives them: closing the page leaves the run
//! going, and opening it again picks the run up. Scenarios live in the browser's
//! storage; this server keeps the last few runs in memory.
//!
//! A run that holds its bots until stopped (--max with --hold 0, e.g. a demo
//! crowd) is also written to loadtest-logs/active-run.json and started again when
//! this server restarts, until someone stops it.
//!
//! Environment:
//!   LOADTEST_PORT    port to listen on (default 3100)
//!   LOADTEST_TOKEN   the UI asks for it; without one a random token is made and printed
//!   LOADTEST_TARGET  server the UI suggests when a scenario names none
//!   HEALTH_TOKEN     the target's /api/health token (never sent to the browser)
//!   OLLAMA_URL       Ollama for --chat-source ai, e.g. http://10.0.0.223:11434
//!   OLLAMA_MODEL     its model (default llama3.1:8b)

use crate::ai::DEFAULT_MODEL;
use crate::options::{COMMAND, OPTION_SPECS, OptionSpec, UsageError, parse_options};
use crate::rundb::Row;
use crate::run::{Reporter, run_blocking};
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post};
use daystar::dotenv;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::watch;

const MAX_RUNS: usize = 20;
const MAX_EVENTS: usize = 5000;
pub const TEMPLATES: &str = include_str!("../../loadtest-web/templates.json");

#[derive(Clone, Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum Event {
    Log { t: f64, text: String },
    Warn { t: f64, text: String },
    Header { t: f64, text: String },
    Row { t: f64, text: String, values: Row },
}

impl Event {
    fn is_log(&self) -> bool {
        matches!(self, Event::Log { .. } | Event::Warn { .. })
    }
}

#[derive(Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
enum Status {
    Running,
    Stopping,
    Done,
    Stopped,
    Failed,
}

struct Run {
    id: u64,
    name: String,
    /// The command line it amounts to.
    argv: Vec<String>,
    status: Status,
    started_at: f64,
    ended_at: Option<f64>,
    summary: String,
    log: Option<PathBuf>,
    /// Holds its bots until stopped.
    endless: bool,
    /// Started again after a restart of this server: when it first started.
    resumed_from: Option<f64>,
    events: Vec<Event>,
    /// Events dropped from the front when a run gets long.
    dropped: usize,
    stop: watch::Sender<bool>,
}

impl Run {
    fn push(&mut self, event: Event) {
        self.events.push(event);
        if self.events.len() > MAX_EVENTS {
            // Keep the table: drop the oldest log lines first.
            let i = self.events.iter().position(Event::is_log).unwrap_or(0);
            self.events.remove(i);
            self.dropped += 1;
        }
    }

    fn going(&self) -> bool {
        matches!(self.status, Status::Running | Status::Stopping)
    }

    /// The run, and its events from `since` on (None: without events).
    fn view(&self, since: Option<usize>) -> Value {
        let mut v = json!({
            "id": self.id,
            "name": self.name,
            "command": format!("{COMMAND} {}", crate::options::describe(&self.argv)).trim(),
            "status": self.status,
            "startedAt": self.started_at,
            "endedAt": self.ended_at,
            "summary": self.summary,
            "endless": self.endless,
            "resumedFrom": self.resumed_from,
            "hasCsv": self.log.as_ref().is_some_and(|p| p.is_file()),
            "next": self.dropped + self.events.len(),
        });
        if let Some(since) = since {
            let from = since.saturating_sub(self.dropped).min(self.events.len());
            v["events"] = serde_json::to_value(&self.events[from..]).unwrap_or_default();
        }
        v
    }
}

struct Server {
    token: String,
    runs: Mutex<Vec<Arc<Mutex<Run>>>>,
    next_id: Mutex<u64>,
    /// Set while this server shuts down: its endless run is to come back, not be forgotten.
    shutting_down: AtomicBool,
    dir: PathBuf,
}

/// The endless run to start again after a restart (see above).
fn active_file() -> PathBuf {
    crate::root().join("loadtest-logs/active-run.json")
}

/// Options the UI may set: everything but the command-line-only ones (and the health token, which stays here).
fn ui_options() -> Vec<&'static OptionSpec> {
    OPTION_SPECS.iter().filter(|o| !o.cli_only && o.name != "health-token").collect()
}

/// The UI's form, as a command line; unknown options and odd values are refused.
fn to_argv(options: &Value) -> Result<Vec<String>, UsageError> {
    let Some(map) = options.as_object() else { return Err(UsageError("options must be an object".into())) };
    if let Some(name) = map.keys().find(|k| !ui_options().iter().any(|o| o.name == k.as_str())) {
        return Err(UsageError(format!("unknown option \"{name}\"")));
    }
    let mut argv = Vec::new();
    // In the options' own order: the same form is always the same command.
    for spec in ui_options() {
        let (name, Some(value)) = (spec.name, map.get(spec.name)) else { continue };
        match spec.kind {
            crate::options::Kind::Boolean => match value {
                Value::Bool(true) => argv.push(format!("--{name}")),
                Value::Bool(false) | Value::Null => {}
                _ => return Err(UsageError(format!("--{name} is on or off"))),
            },
            crate::options::Kind::String => match value {
                Value::Null => {}
                Value::String(s) if s.is_empty() => {}
                Value::String(s) if s.chars().count() <= 300 => {
                    argv.push(format!("--{name}"));
                    argv.push(s.trim().to_string());
                }
                _ => return Err(UsageError(format!("--{name} must be text"))),
            },
        }
    }
    Ok(argv)
}

/// Collects a run's output as events.
struct Collector(Arc<Mutex<Run>>);

impl Collector {
    fn push(&self, event: Event) {
        self.0.lock().unwrap().push(event);
    }
}

impl Reporter for Collector {
    fn log(&self, text: &str) {
        self.push(Event::Log { t: crate::now_ms(), text: text.into() });
    }
    fn warn(&self, text: &str) {
        self.push(Event::Warn { t: crate::now_ms(), text: text.into() });
    }
    fn header(&self, text: &str) {
        self.push(Event::Header { t: crate::now_ms(), text: text.into() });
    }
    fn row(&self, text: &str, values: &Row) {
        self.push(Event::Row { t: crate::now_ms(), text: text.into(), values: values.clone() });
    }
}

impl Server {
    fn current(&self) -> Option<Arc<Mutex<Run>>> {
        self.runs.lock().unwrap().iter().find(|r| r.lock().unwrap().going()).cloned()
    }

    fn find(&self, id: u64) -> Option<Arc<Mutex<Run>>> {
        self.runs.lock().unwrap().iter().find(|r| r.lock().unwrap().id == id).cloned()
    }

    fn start(self: &Arc<Self>, name: &str, argv: &[String], resumed_from: Option<f64>) -> Result<Arc<Mutex<Run>>, UsageError> {
        let mut opts = parse_options(argv, false)?;
        opts.name = Some(name.into());
        let endless = opts.max.is_some() && opts.hold == 0;
        let id = {
            let mut next = self.next_id.lock().unwrap();
            *next += 1;
            *next - 1
        };
        let (stop_tx, stop) = watch::channel(false);
        let run = Arc::new(Mutex::new(Run {
            id,
            name: name.into(),
            argv: opts.argv.clone(),
            status: Status::Running,
            started_at: crate::now_ms(),
            ended_at: None,
            summary: String::new(),
            log: opts.log.clone(),
            endless,
            resumed_from,
            events: Vec::new(),
            dropped: 0,
            stop: stop_tx,
        }));
        {
            let mut runs = self.runs.lock().unwrap();
            runs.push(run.clone());
            while runs.len() > MAX_RUNS {
                let Some(i) = runs.iter().position(|r| !r.lock().unwrap().going()) else { break };
                runs.remove(i);
            }
        }
        let out = Arc::new(Collector(run.clone()));
        if let Some(from) = resumed_from {
            out.log(&format!("Resumed after the load test server restarted (first started {}Z)", crate::options::iso_stamp(from)));
        }
        if endless {
            let saved = json!({ "name": name, "argv": opts.argv, "startedAt": resumed_from.unwrap_or(run.lock().unwrap().started_at) });
            let _ = std::fs::create_dir_all(active_file().parent().expect("a folder"));
            let _ = std::fs::write(active_file(), saved.to_string() + "\n");
        }
        let (server, run2) = (self.clone(), run.clone());
        // Each run on its own threads (see run_blocking).
        std::thread::spawn(move || {
            let result = run_blocking(opts, out.clone(), stop);
            let mut r = run2.lock().unwrap();
            match result {
                Ok(done) => {
                    r.summary = done.summary;
                    r.status = if done.stopped { Status::Stopped } else { Status::Done };
                }
                Err(e) => {
                    r.summary = e.clone();
                    r.status = Status::Failed;
                    r.push(Event::Warn { t: crate::now_ms(), text: e });
                }
            }
            r.ended_at = Some(crate::now_ms());
            // Over for good (stopped, or failed): do not bring it back on the next start.
            if endless && !server.shutting_down.load(Ordering::SeqCst) {
                let _ = std::fs::remove_file(active_file());
            }
        });
        Ok(run)
    }
}

fn json_reply(status: StatusCode, body: Value) -> Response {
    (status, [(header::CACHE_CONTROL, "no-store")], axum::Json(body)).into_response()
}

fn error(status: StatusCode, message: &str) -> Response {
    json_reply(status, json!({ "error": message }))
}

fn authorized(s: &Server, headers: &HeaderMap) -> bool {
    let given = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("Bearer ")).unwrap_or("");
    daystar::ticket::constant_time_eq(given.as_bytes(), s.token.as_bytes())
}

async fn guard(State(s): State<Arc<Server>>, req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    if !authorized(&s, req.headers()) {
        return error(StatusCode::UNAUTHORIZED, "Wrong or missing token");
    }
    next.run(req).await
}

async fn meta(State(s): State<Arc<Server>>) -> Response {
    let templates: Value = serde_json::from_str(TEMPLATES).unwrap_or_default();
    json_reply(
        StatusCode::OK,
        json!({
            "options": ui_options(),
            "templates": templates,
            "target": dotenv::var("LOADTEST_TARGET").unwrap_or_default(),
            "healthToken": dotenv::var("HEALTH_TOKEN").is_some(),
            "ai": dotenv::var("OLLAMA_URL").map(|url| json!({ "url": url, "model": dotenv::var("OLLAMA_MODEL").unwrap_or(DEFAULT_MODEL.into()) })),
            "current": s.current().map(|r| r.lock().unwrap().id),
        }),
    )
}

async fn list(State(s): State<Arc<Server>>) -> Response {
    let runs: Vec<Value> = s.runs.lock().unwrap().iter().rev().map(|r| r.lock().unwrap().view(None)).collect();
    json_reply(StatusCode::OK, Value::Array(runs))
}

async fn create(State(s): State<Arc<Server>>, body: Bytes) -> Response {
    if s.current().is_some() {
        return error(StatusCode::CONFLICT, "A run is already going; stop it first.");
    }
    let Ok(body) = serde_json::from_slice::<Value>(&body) else { return error(StatusCode::BAD_REQUEST, "Expected JSON") };
    let name = body["name"].as_str().map(str::trim).filter(|n| !n.is_empty()).map_or("Untitled".to_string(), |n| n.chars().take(80).collect());
    let started = to_argv(&body["options"]).and_then(|argv| s.start(&name, &argv, None));
    match started {
        Ok(run) => json_reply(StatusCode::CREATED, run.lock().unwrap().view(Some(0))),
        Err(UsageError(m)) => error(StatusCode::BAD_REQUEST, &m),
    }
}

async fn show(State(s): State<Arc<Server>>, Path(id): Path<u64>, Query(q): Query<HashMap<String, String>>) -> Response {
    let Some(run) = s.find(id) else { return error(StatusCode::NOT_FOUND, "No such run (only the last few are kept)") };
    let since = q.get("since").and_then(|v| v.parse().ok()).unwrap_or(0);
    json_reply(StatusCode::OK, run.lock().unwrap().view(Some(since)))
}

async fn stop(State(s): State<Arc<Server>>, Path(id): Path<u64>) -> Response {
    let Some(run) = s.find(id) else { return error(StatusCode::NOT_FOUND, "No such run (only the last few are kept)") };
    let mut r = run.lock().unwrap();
    if r.status == Status::Running {
        r.status = Status::Stopping;
        let _ = r.stop.send(true);
    }
    json_reply(StatusCode::OK, r.view(Some(usize::MAX)))
}

async fn csv(State(s): State<Arc<Server>>, Path(id): Path<u64>) -> Response {
    let Some(run) = s.find(id) else { return error(StatusCode::NOT_FOUND, "No such run (only the last few are kept)") };
    let path = run.lock().unwrap().log.clone();
    let Some((path, bytes)) = path.and_then(|p| std::fs::read(&p).ok().map(|b| (p, b))) else { return error(StatusCode::NOT_FOUND, "Not found") };
    let file = path.file_name().and_then(|n| n.to_str()).unwrap_or("run.csv").replace('"', "");
    ([(header::CONTENT_TYPE, "text/csv; charset=utf-8".to_string()), (header::CONTENT_DISPOSITION, format!("attachment; filename=\"{file}\""))], bytes)
        .into_response()
}

async fn static_file(State(s): State<Arc<Server>>, uri: axum::http::Uri) -> Response {
    let (file, kind) = match uri.path() {
        "/" => ("index.html", "text/html; charset=utf-8"),
        "/app.js" => ("app.js", "text/javascript; charset=utf-8"),
        "/style.css" => ("style.css", "text/css; charset=utf-8"),
        _ => return (StatusCode::NOT_FOUND, "Not found").into_response(),
    };
    match std::fs::read(s.dir.join(file)) {
        Ok(bytes) => ([(header::CONTENT_TYPE, kind), (header::CACHE_CONTROL, "no-cache")], bytes).into_response(),
        Err(_) => (StatusCode::NOT_FOUND, "Not found").into_response(),
    }
}

fn router(s: Arc<Server>) -> Router {
    Router::new()
        .route("/api/meta", get(meta))
        .route("/api/runs", get(list).post(create))
        .route("/api/runs/{id}", get(show))
        .route("/api/runs/{id}/stop", post(stop))
        .route("/api/runs/{id}/csv", get(csv))
        .route("/api/{*rest}", any(|| async { error(StatusCode::NOT_FOUND, "Not found") }))
        // Every route above checks the token first.
        .route_layer(axum::middleware::from_fn_with_state(s.clone(), guard))
        .route("/healthz", get(|| async { "ok" }))
        .fallback(static_file)
        .with_state(s)
}

/// Serves the UI until SIGTERM or Ctrl+C, which stop the run (its bots and any
/// spawned server go too) but keep an endless one to resume.
pub async fn serve() -> Result<(), String> {
    let port: u16 = dotenv::var("LOADTEST_PORT").and_then(|p| p.parse().ok()).unwrap_or(3100);
    let token = dotenv::var("LOADTEST_TOKEN").unwrap_or_else(|| {
        let token = daystar::auth::jwt::b64url(rand::random::<[u8; 18]>());
        println!("No LOADTEST_TOKEN set; this run's token: {token}");
        token
    });
    let server = Arc::new(Server {
        token,
        runs: Mutex::new(Vec::new()),
        next_id: Mutex::new(1),
        shutting_down: AtomicBool::new(false),
        dir: crate::root().join("tools/loadtest-web"),
    });
    let listener = tokio::net::TcpListener::bind(("0.0.0.0", port)).await.map_err(|e| format!("port {port}: {e}"))?;
    println!("Load test UI on http://localhost:{port}");

    // An endless run that was going when this server last stopped: start it again.
    if let Ok(text) = std::fs::read_to_string(active_file()) {
        let saved: Value = serde_json::from_str(&text).unwrap_or_default();
        let argv: Option<Vec<String>> = saved["argv"].as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(Into::into)).collect());
        match (saved["name"].as_str(), argv) {
            (Some(name), Some(argv)) => match server.start(name, &argv, saved["startedAt"].as_f64()) {
                Ok(run) => {
                    let r = run.lock().unwrap();
                    println!("Resumed run #{} \"{name}\": {COMMAND} {}", r.id, crate::options::describe(&r.argv));
                }
                Err(e) => {
                    eprintln!("Could not resume {}: {e}", active_file().display());
                    let _ = std::fs::remove_file(active_file());
                }
            },
            _ => {
                eprintln!("Could not resume {}: not a saved run", active_file().display());
                let _ = std::fs::remove_file(active_file());
            }
        }
    }

    let s = server.clone();
    let shutdown = async move {
        #[cfg(unix)]
        {
            let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("signal handler");
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
        }
        #[cfg(not(unix))]
        let _ = tokio::signal::ctrl_c().await;
        s.shutting_down.store(true, Ordering::SeqCst);
        if let Some(run) = s.current() {
            let _ = run.lock().unwrap().stop.send(true);
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
            while run.lock().unwrap().ended_at.is_none() && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        }
    };
    axum::serve(listener, router(server)).with_graceful_shutdown(shutdown).await.map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_form_becomes_a_command_line() {
        let argv = to_argv(&json!({ "max": "300", "keep-going": true, "no-log": false, "room": "", "theme": " a b " })).unwrap();
        assert_eq!(argv, ["--max", "300", "--keep-going", "--theme", "a b"]);
        assert!(to_argv(&json!({ "log": "x.csv" })).unwrap_err().0.contains("unknown option"));
        assert!(to_argv(&json!({ "health-token": "x" })).unwrap_err().0.contains("unknown option"));
        assert!(to_argv(&json!({ "max": 3 })).unwrap_err().0.contains("text"));
        assert!(to_argv(&json!([])).is_err());
    }

    #[test]
    fn templates_use_known_options() {
        let templates: Value = serde_json::from_str(TEMPLATES).unwrap();
        for t in templates.as_array().unwrap() {
            let options = t["options"].clone();
            let argv = to_argv(&options).unwrap_or_else(|e| panic!("{}: {e}", t["id"]));
            // Rooms left empty for the user to fill in are fine; everything else parses.
            if t["options"]["room"].is_null() {
                parse_options(&[argv, vec!["--no-db".into(), "--no-log".into()]].concat(), false).unwrap_or_else(|e| panic!("{}: {e}", t["id"]));
            }
        }
    }
}
