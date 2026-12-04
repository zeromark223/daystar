//! Daystar's load test: crowds of bots against a server (bots.rs), ramped and
//! judged by the orchestrator (run.rs), driven from the command line or a web UI
//! (web.rs), with runs kept in Postgres (rundb.rs) next to the CSV logs.

pub mod ai;
pub mod bots;
pub mod crowd;
pub mod health;
pub mod hist;
pub mod ogg;
pub mod options;
pub mod rawws;
pub mod run;
pub mod rundb;
pub mod web;

use std::path::PathBuf;

/// The repository: tools/voice, loadtest-logs and the web UI's files live under it.
/// LOADTEST_ROOT overrides it (a container with the files elsewhere).
pub fn root() -> PathBuf {
    if let Some(r) = daystar::dotenv::var("LOADTEST_ROOT") {
        return PathBuf::from(r);
    }
    let built = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."));
    if built.join("tools/voice").is_dir() { built.canonicalize().unwrap_or(built) } else { std::env::current_dir().unwrap_or_default() }
}

/// Unix time in milliseconds.
pub fn now_ms() -> f64 {
    daystar::stats::epoch_ms()
}
