//! Daystar's game server: rooms, voice relay, accounts and the built web client,
//! all from one process.
//!
//!   cargo run --release -p daystar
//!   cargo run --release -p daystar -- healthcheck   # exit 0 when /healthz answers
//!
//! Environment (see example.env): PORT (3000), HOST (0.0.0.0), RS_THREADS (0 =
//! all cores), ROOM_SECRET, DEV_TOKEN, HEALTH_TOKEN, PUBLIC_URL,
//! EGRESS_BUDGET_MBPS, CLIENT_DIR (client/dist), TLS_CERT + TLS_KEY, LOG_STATS,
//! and for accounts OIDC_* / AUTH_* / PG*.

use daystar::auth::Auth;
use daystar::auth::config::origin_of;
use daystar::http::{self, AppState};
use daystar::{host_key, overcharge, registry, stats};
use rand::RngExt;
use std::path::PathBuf;
use std::sync::Arc;

/// mimalloc: frames, snapshots and their Bytes are allocated and freed by the
/// thousand every tick, across threads; it beats the system allocator at that.
#[global_allocator]
static ALLOC: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

/// Every socket is a file descriptor, and shells often start processes with a soft
/// limit of 1024: raise it to the hard limit so the server is not stuck at ~1,000
/// players. Returns the limit now in force (Unix only).
#[cfg(unix)]
fn raise_fd_limit() -> Option<u64> {
    let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
        return None;
    }
    if limit.rlim_cur < limit.rlim_max {
        // macOS reports an unlimited hard limit but refuses more than OPEN_MAX (10,240).
        for target in [limit.rlim_max, limit.rlim_max.min(10_240)] {
            let wanted = libc::rlimit { rlim_cur: target, rlim_max: limit.rlim_max };
            if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &wanted) } == 0 {
                limit.rlim_cur = target;
                break;
            }
        }
    }
    Some(limit.rlim_cur as u64)
}

/// `daystar healthcheck`: exit 0 when GET /healthz on PORT answers 200 (for
/// container health checks; slim images have no curl or wget). Plain HTTP only.
fn healthcheck() -> ! {
    use std::io::{Read, Write};
    let port = env("PORT").unwrap_or_else(|| "3000".into());
    let ok = (|| {
        let mut s = std::net::TcpStream::connect(("127.0.0.1", port.parse().ok()?)).ok()?;
        s.set_read_timeout(Some(std::time::Duration::from_secs(2))).ok()?;
        s.write_all(b"GET /healthz HTTP/1.0\r\nHost: localhost\r\n\r\n").ok()?;
        let mut reply = String::new();
        s.read_to_string(&mut reply).ok()?;
        (reply.split_whitespace().nth(1) == Some("200")).then_some(())
    })();
    std::process::exit(if ok.is_some() { 0 } else { 1 })
}

/// The token that unlocks developer chat commands (/dev <token>): DEV_TOKEN, or
/// when unset a random one for this run, printed so it can still be used.
fn dev_token_from_env() -> String {
    env("DEV_TOKEN").unwrap_or_else(|| {
        let token = daystar::auth::jwt::b64url(rand::rng().random::<[u8; 24]>());
        println!("DEV_TOKEN is not set; developer token for this run: {token}");
        token
    })
}

/// Optional HTTPS, e.g. to test voice from a phone on the LAN (browsers only allow
/// the microphone and WebCodecs on secure pages): TLS_CERT and TLS_KEY are paths
/// to PEM files. In production the proxy (Coolify) terminates TLS.
fn tls_from_env() -> Result<Option<tokio_rustls::TlsAcceptor>, String> {
    use rustls_pki_types::pem::PemObject;
    use rustls_pki_types::{CertificateDer, PrivateKeyDer};
    let (cert, key) = match (env("TLS_CERT"), env("TLS_KEY")) {
        (None, None) => return Ok(None),
        (Some(c), Some(k)) => (c, k),
        _ => return Err("set both TLS_CERT and TLS_KEY (or neither)".into()),
    };
    let certs = CertificateDer::pem_file_iter(&cert)
        .and_then(|it| it.collect::<Result<Vec<_>, _>>())
        .map_err(|e| format!("TLS_CERT {cert}: {e}"))?;
    let key = PrivateKeyDer::from_pem_file(&key).map_err(|e| format!("TLS_KEY {key}: {e}"))?;
    let config = tokio_rustls::rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| format!("TLS: {e}"))?;
    Ok(Some(tokio_rustls::TlsAcceptor::from(Arc::new(config))))
}

fn main() {
    // Before any thread starts: set_var is only safe then.
    let dotenv = unsafe { daystar::dotenv::load() };
    if std::env::args().nth(1).as_deref() == Some("healthcheck") {
        healthcheck();
    }
    if let Some(path) = dotenv {
        println!("environment from {}", path.display());
    }
    #[cfg(unix)]
    match raise_fd_limit() {
        Some(n) if n < 20_000 => {
            eprintln!("warning: only {n} file descriptors (one per player socket); raise the hard limit (ulimit -Hn) for bigger rooms")
        }
        Some(n) => println!("file descriptor limit: {n}"),
        None => {}
    }
    // Rooms run on any thread: all cores by default.
    let threads: usize = env("RS_THREADS").and_then(|v| v.parse().ok()).unwrap_or(0);
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    let workers = if threads == 0 { cores } else { threads };
    let runtime = if workers == 1 {
        tokio::runtime::Builder::new_current_thread().enable_all().build()
    } else {
        tokio::runtime::Builder::new_multi_thread().worker_threads(workers).enable_all().build()
    }
    .expect("tokio runtime");
    let label = if workers == 1 { "rust, 1 thread".to_string() } else { format!("rust, {workers} threads") };
    if let Err(e) = runtime.block_on(serve(label)) {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

async fn serve(label: String) -> Result<(), String> {
    let port = env("PORT").and_then(|v| v.parse().ok()).unwrap_or(3000u16);
    let host = env("HOST").unwrap_or_else(|| "0.0.0.0".into());
    let client_dir = env("CLIENT_DIR").map(PathBuf::from).unwrap_or_else(|| {
        ["client/dist", "../client/dist"].iter().map(PathBuf::from).find(|p| p.join("index.html").exists()).unwrap_or("client/dist".into())
    });
    let tls = tls_from_env()?;
    let public_origin = match env("PUBLIC_URL") {
        Some(u) => Some(origin_of(&u).ok_or(format!("PUBLIC_URL is not a URL: {u}"))?),
        None => None,
    };
    let auth = Auth::from_env().await?;
    let secret: Arc<str> = host_key::secret_from_env().into();
    let stats = Arc::new(stats::Stats::new(label.clone()));
    let registry = registry::Registry::new(stats.clone(), secret.clone(), dev_token_from_env().into());
    let egress_budget = env("EGRESS_BUDGET_MBPS").and_then(|v| v.parse().ok()).filter(|v: &f64| *v > 0.0);
    stats::start(stats.clone(), overcharge::Overcharge::new(egress_budget));

    let state = AppState {
        registry,
        stats,
        secret,
        health_token: env("HEALTH_TOKEN").map(Into::into),
        client_dir: Arc::new(client_dir.clone()),
        auth,
        public_origin: public_origin.map(Into::into),
    };
    let app = http::router(state);
    let listener = tokio::net::TcpListener::bind((host.as_str(), port)).await.map_err(|e| format!("listening on {host}:{port}: {e}"))?;
    let scheme = if tls.is_some() { "https" } else { "http" };
    println!("daystar on {scheme}://{host}:{port} ({label}, client from {})", client_dir.display());
    http::warn_if_client_missing(&client_dir);

    loop {
        let (tcp, _) = tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok(a) => a,
                Err(e) => {
                    // Out of file descriptors and the like: wait a moment rather than spin.
                    eprintln!("accept: {e}");
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    continue;
                }
            },
            _ = shutdown() => return Ok(()),
        };
        // Small frames go out at once; Nagle would hold them for tens of milliseconds.
        let _ = tcp.set_nodelay(true);
        let app = app.clone();
        let tls = tls.clone();
        tokio::spawn(async move {
            match tls {
                Some(acceptor) => {
                    if let Ok(stream) = acceptor.accept(tcp).await {
                        serve_connection(stream, app).await;
                    }
                }
                None => serve_connection(tcp, app).await,
            }
        });
    }
}

async fn serve_connection<S>(stream: S, app: axum::Router)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let io = hyper_util::rt::TokioIo::new(stream);
    let service = hyper_util::service::TowerToHyperService::new(app);
    let _ = hyper::server::conn::http1::Builder::new().serve_connection(io, service).with_upgrades().await;
}

/// Ctrl+C, or SIGTERM from a container runtime.
async fn shutdown() {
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
}
