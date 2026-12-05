//! A run: spawn a server (or use --target), ramp the bots up in steps (or
//! continuously with --max), and measure each row: the bots' own timings plus
//! the server's /api/health samples, judged against the targets.

use crate::ai::{Director, SceneSource, SourceOptions};
use crate::bots::{Config, Crowd, Part};
use crate::crowd::person_name;
use crate::health::{HealthClient, HealthError, Sample};
use crate::hist::Histogram;
use crate::options::{COMMAND, Names, Options, describe, iso_stamp};
use crate::rundb::{Row, RunLog, RunMeta, Warn};
use daystar::constants::TICK_RATE;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncBufReadExt;
use tokio::sync::watch;

/// Where a run's output goes: the terminal, or the web UI.
pub trait Reporter: Send + Sync {
    fn log(&self, text: &str);
    fn warn(&self, text: &str);
    /// A row: the terminal's table line, and its values by CSV column.
    fn row(&self, line: &str, values: &Row);
    /// The table's heading (the terminal prints it once).
    fn header(&self, line: &str);
}

pub struct Console;

impl Reporter for Console {
    fn log(&self, text: &str) {
        println!("{text}");
    }
    fn warn(&self, text: &str) {
        eprintln!("{text}");
    }
    fn row(&self, line: &str, _: &Row) {
        println!("{line}");
    }
    fn header(&self, line: &str) {
        println!("{line}");
    }
}

pub struct RunResult {
    pub summary: String,
    /// CSV log written, or None.
    pub log: Option<PathBuf>,
    pub stopped: bool,
}

const CSV_COLUMNS: &[&str] = &[
    "time_s", "bots", "joined", "rooms", "snap_hz", "srv_players", "srv_cpu", "load", "out_mbps", "loop_p99_ms", "late_p99_ms", "tick_p99_ms", "rss_mb",
    "move_p50_ms", "move_p99_ms", "gap_p50_ms", "gap_p99_ms", "gap_max_ms", "chat_p50_ms", "chat_p99_ms", "voice_p50_ms", "voice_p99_ms",
    "join_p50_ms", "join_p99_ms",
    "voice_rx_pct", "people_voice_fps", "in_mb_s", "corrections", "drops", "close_codes", "rejoins", "verdict",
];

const HEADER: &str = "bots | rooms | snap Hz | srv players | srv CPU | load | out Mbps | loop p99 | late p99 | tick p99 | RSS MB | move p50/p99 ms | snap gap p50/p99/max ms | chat p50/p99 ms | voice p50/p99 ms | join p50/p99 ms | voice rx | people voice/s | in MB/s | corr | drops | rejoin | verdict";

/// Runs on a runtime of its own with `opts.workers` threads (0 = every core),
/// so bots never compete with whoever started the run; blocks until it ends.
pub fn run_blocking(opts: Options, out: Arc<dyn Reporter>, stop: watch::Receiver<bool>) -> Result<RunResult, String> {
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    if opts.workers > 0 {
        builder.worker_threads(opts.workers);
    }
    let runtime = builder.enable_all().build().map_err(|e| e.to_string())?;
    let result = runtime.block_on(run(opts, out, stop));
    // Bots still winding down are dropped with the runtime.
    runtime.shutdown_timeout(Duration::from_secs(2));
    result
}

/// The server binary next to this one (cargo builds both into the same target directory), or DAYSTAR_BIN.
fn server_binary() -> Result<PathBuf, String> {
    if let Some(bin) = daystar::dotenv::var("DAYSTAR_BIN") {
        return Ok(bin.into());
    }
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let sibling = exe.with_file_name(if cfg!(windows) { "daystar.exe" } else { "daystar" });
    if sibling.is_file() {
        Ok(sibling)
    } else {
        let profile = exe.parent().and_then(|p| p.file_name()).and_then(|n| n.to_str()).unwrap_or("release");
        let flag = if profile == "release" { " --release" } else { "" };
        Err(format!("no server to spawn at {}: build it (cargo build{flag} -p daystar), set DAYSTAR_BIN, or use --target", sibling.display()))
    }
}

fn sleep_or_stop(d: Duration, stop: &watch::Receiver<bool>) -> impl Future<Output = ()> + use<> {
    let mut stop = stop.clone();
    async move {
        if *stop.borrow() {
            return;
        }
        let _ = tokio::time::timeout(d, stop.wait_for(|s| *s)).await;
    }
}

/// Run a load test; `stop` ends it early (bots and a spawned server are cleaned up either way).
pub async fn run(opts: Options, out: Arc<dyn Reporter>, stop: watch::Receiver<bool>) -> Result<RunResult, String> {
    let mut run_log: Option<RunLog> = None;
    let result = orchestrate(&opts, out.clone(), &stop, &mut run_log).await;
    if let (Err(e), Some(log)) = (&result, run_log.as_mut()) {
        log.end("failed", e, None, None).await;
    }
    result
}

async fn orchestrate(opts: &Options, out: Arc<dyn Reporter>, stop: &watch::Receiver<bool>, run_log: &mut Option<RunLog>) -> Result<RunResult, String> {
    let max_bots = opts.max.unwrap_or(*opts.steps.last().expect("steps"));
    let (room_size, speakers) = (opts.room_size, opts.speakers);

    // Either spawn a local server or use the remote one; both report through /api/health.
    let (ws_url, http_url) = match &opts.target {
        Some(t) => (t.ws.clone(), t.http.clone()),
        None => (format!("ws://127.0.0.1:{}{}", opts.port, daystar::http::WS_PATH), format!("http://127.0.0.1:{}", opts.port)),
    };
    // Killed when dropped: at the end of the run, however it ends.
    let mut server = None;
    if opts.target.is_none() {
        let mut child = tokio::process::Command::new(server_binary()?)
            .current_dir(crate::root())
            .env("PORT", opts.port.to_string())
            .env("HOST", "0.0.0.0")
            .env("HEALTH_TOKEN", &opts.health_token)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| format!("spawning the server: {e}"))?;
        let stderr = child.stderr.take().expect("piped");
        let warn = out.clone();
        tokio::spawn(async move {
            let mut lines = tokio::io::BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                warn.warn(&line);
            }
        });
        server = Some(child);
    }
    let health = HealthClient::new(&http_url, &opts.health_token);
    let mut runtime_label = "unknown runtime".to_string();
    // A protected remote server without --health-token: run on the bots' own measurements.
    let mut no_server_stats = false;
    let ready = async {
        health.wait_ready(if opts.target.is_some() { Duration::ZERO } else { Duration::from_secs(60) }).await?;
        health.fetch(crate::now_ms()).await
    };
    match ready.await {
        Ok(r) => runtime_label = r.runtime.unwrap_or(runtime_label),
        Err(HealthError::NeedsToken(m)) if opts.target.is_some() && opts.health_token.is_empty() => {
            no_server_stats = true;
            out.warn(&format!("{m}; continuing without server columns"));
        }
        Err(e) => return Err(e.to_string()),
    }
    if !opts.more_targets.is_empty() {
        out.log(&format!("Bots shared out in turn over {http_url} and {}", opts.more_targets.iter().map(|t| t.http.as_str()).collect::<Vec<_>>().join(", ")));
    }
    out.log(&if opts.target.is_some() { format!("Target {ws_url} ({runtime_label})") } else { format!("Spawned {runtime_label} server on port {}", opts.port) });
    out.log(&format!("Bots walk {}% of the time{}", (opts.moving_ratio * 100.0).round(), if opts.chat_every_ms > 0.0 { "" } else { ", no chat" }));
    if let (Some(max), 0) = (opts.max, opts.hold) {
        out.log(&format!("Keeps {max} bots in until stopped; dropped bots reconnect by themselves"));
    }

    // With --speakers the server creates the rooms, and hands out their host keys.
    let room_count = if room_size > 0 { max_bots.div_ceil(room_size) } else { 1 };
    let mut created: Vec<(String, String)> = Vec::new();
    if speakers > 0 {
        let http = reqwest::Client::new();
        for _ in 0..room_count {
            let res = http.post(format!("{http_url}/api/rooms")).send().await;
            let body = match res {
                Ok(r) if r.status().is_success() => r.json::<Value>().await.ok(),
                Ok(r) => return Err(format!("{http_url}/api/rooms failed ({}); --speakers needs a server with roles", r.status().as_u16())),
                Err(_) => None,
            };
            let room = body.as_ref().and_then(|b| Some((b["room"].as_str()?.to_string(), b["hostKey"].as_str()?.to_string())));
            created.push(room.ok_or(format!("{http_url}/api/rooms failed (unreachable); --speakers needs a server with roles"))?);
        }
        out.log(&format!("Each room: a host + {} speaker(s) talking in turns; the rest listen", speakers - 1));
        if let Some(g) = opts.gather_s {
            out.log(&format!(
                "The host gathers everyone (orbit) {g} s after joining{}",
                opts.release_every_s.map_or(String::new(), |r| format!(", releases them after {r} s in orbit and gathers again 5 s later"))
            ));
        }
        let shown: Vec<String> = created.iter().take(3).map(|(r, _)| format!("{http_url}/r/{r}")).collect();
        let more = if created.len() > 3 { format!("  (+{} more)", created.len() - 3) } else { String::new() };
        out.log(&format!("Invite link{}: {}{more}", if created.len() > 1 { "s" } else { "" }, shown.join("  ")));
    } else {
        let rooms = match &opts.room {
            Some(r) => r.clone(),
            None if room_size > 0 => format!("{0}-0 .. {0}-{1}", opts.room_prefix, room_count - 1),
            None => format!("{}-all", opts.room_prefix),
        };
        out.log(&format!("Rooms: /r/{rooms}"));
    }

    let crowd = Crowd::start(
        Config {
            base_urls: std::iter::once(http_url.clone()).chain(opts.more_targets.iter().map(|t| t.http.clone())).collect(),
            gather_ms: opts.gather_s.map(|s| s * 1000.0),
            release_every_ms: opts.release_every_s.map(|s| s * 1000.0),
            // With AI chat the director says who talks when; bots do not chat on their own.
            chat_every_ms: if opts.ai.is_some() { 0.0 } else { opts.chat_every_ms },
            moving_ratio: opts.moving_ratio,
            voice_epoch: crate::now_ms(),
            measure_every: opts.measure_every,
        },
        stop.clone(),
    );

    let started_at = crate::now_ms();
    let time_col = opts.max.is_some();
    out.header(&format!("{}{HEADER}", if time_col { "   t s | " } else { "" }));

    // CSV log: what was run, then one line per row.
    let mut csv = match &opts.log {
        Some(path) => {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
            }
            let mut f = std::fs::File::create(path).map_err(|e| format!("{}: {e}", path.display()))?;
            let _ = write!(
                f,
                "# {COMMAND} {}\n# target {ws_url} ({runtime_label})\n# started {}Z\n{}\n",
                describe(&opts.argv),
                iso_stamp(started_at),
                CSV_COLUMNS.join(",")
            );
            out.log(&format!("Log: {}", path.display()));
            Some(f)
        }
        None => None,
    };
    if opts.db && daystar::db::configured() {
        let meta = RunMeta { name: opts.name.clone(), command: format!("{COMMAND} {}", describe(&opts.argv)).trim().into(), target: ws_url.clone(), runtime: runtime_label.clone() };
        let warn_to = out.clone();
        let warn: Warn = Arc::new(move |t| warn_to.warn(t));
        *run_log = RunLog::open_from_env(&meta, warn).await;
        if let Some(log) = run_log {
            out.log(&format!("Database: run {} (cargo run -p loadtest --bin loadtest-runs {})", log.id, log.id));
        }
    }

    // AI chat: scenes made in the background, played among each room's guests.
    let (ai_stop_tx, ai_stop) = watch::channel(false);
    let director = match &opts.ai {
        Some(ai) if opts.chat_every_ms > 0.0 => {
            // Stops with the run, or when this run ends (ai_stop_tx dropped).
            let mut both = ai_stop.clone();
            let mut run_stop = stop.clone();
            let (tx, rx) = watch::channel(false);
            tokio::spawn(async move {
                tokio::select! {
                    _ = run_stop.wait_for(|s| *s) => {}
                    _ = both.changed() => {}
                }
                let _ = tx.send(true);
            });
            let (log_to, warn_to) = (out.clone(), out.clone());
            let source = SceneSource::start(
                SourceOptions {
                    url: ai.url.clone(),
                    model: ai.model.clone(),
                    theme: ai.theme.clone(),
                    language: ai.language.clone(),
                    cache_file: crate::root().join("loadtest-logs/ai-scenes.jsonl"),
                    log: Arc::new(move |t| log_to.log(t)),
                    warn: Arc::new(move |t| warn_to.warn(t)),
                },
                rx.clone(),
            );
            let say_to = crowd.clone();
            out.log(&format!("AI chat: {} at {}, {}, about \"{}\"", ai.model, ai.url, ai.language, ai.theme));
            Some(Director::start(source, opts.chat_every_ms, Arc::new(move |index, text| say_to.say(index, text)), rx))
        }
        _ => None,
    };

    let mut m = Measure {
        opts,
        out: out.clone(),
        crowd: crowd.clone(),
        health: &health,
        no_server_stats,
        server_from: None,
        step_joins: Histogram::default(),
        members: HashMap::new(),
        started_at,
        time_col,
        csv: csv.as_mut(),
        run_log: run_log.as_mut(),
        director: director.clone(),
    };
    // Health samples since the last row (server clock).
    if !no_server_stats {
        m.server_from = health.fetch(crate::now_ms()).await.ok().map(|r| r.now);
    }

    let room_index = |i: usize| if room_size > 0 { i / room_size } else { 0 };
    let room_for = |i: usize| match &opts.room {
        Some(r) => r.clone(),
        None if speakers > 0 => created[room_index(i)].0.clone(),
        None if room_size > 0 => format!("{}-{}", opts.room_prefix, room_index(i)),
        None => format!("{}-all", opts.room_prefix),
    };
    let mut total = 0usize;
    let add_bots = |count: usize, total: &mut usize, members: &mut HashMap<String, usize>| {
        for _ in 0..count {
            let i = *total;
            let room = room_for(i);
            let seat = if room_size > 0 { i % room_size } else { i };
            if seat >= speakers {
                let name = match opts.names {
                    Names::People => person_name(i),
                    Names::Guest => format!("Guest {i}"),
                };
                if let Some(d) = &director {
                    d.add_guest(&room, i, &name);
                }
                crowd.add(i, &room, &name, Part::Guest, "", 0);
            } else if seat == 0 {
                crowd.add(i, &room, "Host", Part::Host, &created[room_index(i)].1, 0);
            } else {
                crowd.add(i, &room, &format!("Speaker {seat}"), Part::Speaker, "", seat);
            }
            *members.entry(room).or_default() += 1;
            *total += 1;
        }
    };
    // Highest bot count of a row that met every target, and the first row that did not.
    let (mut best_ok, mut first_fail) = (0usize, None::<usize>);
    let track = |best_ok: &mut usize, first_fail: &mut Option<usize>, target: usize, ok: bool| {
        if first_fail.is_none() {
            if ok {
                *best_ok = (*best_ok).max(target);
            } else {
                *first_fail = Some(target);
            }
        }
    };
    let batch = ((opts.ramp as f64 / 10.0) + 0.5).floor().max(1.0) as usize;
    let stopped = || *stop.borrow();

    if let Some(max) = opts.max {
        // Continuous ramp: bots keep arriving at --ramp per second; a row every --report-every seconds.
        let mut row_from = crate::now_ms();
        let mut max_reached_at: Option<f64> = None;
        crowd.take_window();
        while !stopped() {
            if total < max {
                add_bots((max - total).min(batch), &mut total, &mut m.members);
                if total >= max {
                    max_reached_at = Some(crate::now_ms());
                }
            }
            sleep_or_stop(Duration::from_millis(100), stop).await;
            if stopped() {
                break;
            }
            let now = crate::now_ms();
            if now - row_from >= opts.report_every as f64 * 1000.0 {
                // Joins take a moment: only expect everyone a few seconds after the last one was added.
                let full = max_reached_at.is_some_and(|t| now - t > 5000.0);
                let ok = m.row(row_from, now, total, full).await;
                track(&mut best_ok, &mut first_fail, total, ok);
                row_from = now;
            }
            // --hold 0: stay until stopped (bots that drop come back by themselves).
            if opts.hold > 0 && max_reached_at.is_some_and(|t| now - t >= opts.hold as f64 * 1000.0) {
                break;
            }
        }
    } else {
        for &target in &opts.steps {
            // Ramp up at a fixed connection rate.
            while total < target && !stopped() {
                add_bots((target - total).min(batch), &mut total, &mut m.members);
                sleep_or_stop(Duration::from_millis(100), stop).await;
            }
            let half = Duration::from_secs_f64(opts.hold as f64 / 2.0);
            sleep_or_stop(half, stop).await;
            if stopped() {
                break;
            }
            // Measure the second half of the hold: bot reports plus the server's own samples
            // (and every join of the step).
            m.step_joins = crowd.take_window().joins;
            if !no_server_stats {
                m.server_from = health.fetch(crate::now_ms()).await.ok().map(|r| r.now).or(m.server_from);
            }
            let t0 = crate::now_ms();
            sleep_or_stop(half, stop).await;
            if stopped() {
                break;
            }
            let ok = m.row(t0, crate::now_ms(), target, true).await;
            track(&mut best_ok, &mut first_fail, target, ok);
            if !ok && !opts.keep_going {
                break;
            }
        }
    }

    let stopped = stopped();
    let summary = format!(
        "{}{}",
        if stopped { "Stopped early. " } else { "" },
        match first_fail {
            None if best_ok == 0 => "Summary: no rows measured".to_string(),
            None => format!("Summary: every row met the targets, up to {best_ok} bots"),
            Some(f) => format!("Summary: last row meeting every target at {best_ok} bots; first failing row at {f} bots"),
        }
    );
    out.log(&summary);
    drop(m);
    if let Some(f) = csv.as_mut() {
        let _ = writeln!(f, "# {summary}");
    }
    if let Some(log) = run_log.as_mut() {
        let as_i32 = |n: usize| i32::try_from(n).ok();
        log.end(if stopped { "stopped" } else { "done" }, &summary, as_i32(best_ok).filter(|n| *n > 0), first_fail.and_then(as_i32)).await;
    }
    drop(ai_stop_tx);
    drop(server);
    Ok(RunResult { summary, log: opts.log.clone(), stopped })
}

/// Everything a row needs.
struct Measure<'a> {
    opts: &'a Options,
    out: Arc<dyn Reporter>,
    crowd: Arc<Crowd>,
    health: &'a HealthClient,
    no_server_stats: bool,
    server_from: Option<f64>,
    /// Joins from the step's ramp and first half, which the row reports too
    /// (the measured half alone has none once every bot is in).
    step_joins: Histogram,
    /// Bots sent to each room so far: every voice frame should reach all of them.
    members: HashMap<String, usize>,
    started_at: f64,
    time_col: bool,
    csv: Option<&'a mut std::fs::File>,
    run_log: Option<&'a mut RunLog>,
    director: Option<Arc<Director>>,
}

/// A measured number: whole ones as integers (3, not 3.0), not measured as null.
fn num(v: f64) -> Value {
    if !v.is_finite() {
        Value::Null
    } else if v.fract() == 0.0 && v.abs() < 1e15 {
        json!(v as i64)
    } else {
        json!(v)
    }
}

fn round(v: f64, digits: i32) -> f64 {
    let k = 10f64.powi(digits);
    (v * k).round() / k
}

fn pct(h: &Histogram, p: f64) -> f64 {
    h.percentile(p)
}

fn show(v: f64, text: impl FnOnce(f64) -> String) -> String {
    if v.is_nan() { "-".into() } else { text(v) }
}

impl Measure<'_> {
    /// One row over [t0, t1] ms: the bots' measurements since the last row and the
    /// server's samples. `full`: every bot should have joined by now.
    async fn row(&mut self, t0: f64, t1: f64, target: usize, full: bool) -> bool {
        let mut w = self.crowd.take_window();
        w.joins.merge(&std::mem::take(&mut self.step_joins));
        let elapsed = ((t1 - t0) / 1000.0).max(0.001);
        let mut samples: Vec<Sample> = Vec::new();
        let mut latest: Option<Sample> = None;
        if !self.no_server_stats {
            match self.health.fetch(self.server_from.unwrap_or(t0)).await {
                Ok(r) => {
                    samples = r.samples;
                    latest = r.latest;
                    self.server_from = Some(r.now);
                }
                Err(e) => self.out.warn(&format!("  (server stats unavailable: {e})")),
            }
        }
        let have = !samples.is_empty();
        let mean = |f: &dyn Fn(&Sample) -> f64| samples.iter().map(f).sum::<f64>() / samples.len() as f64;
        let max_of = |f: &dyn Fn(&Sample) -> Option<f64>| {
            if have && f(&samples[0]).is_some() { samples.iter().map(|s| f(s).unwrap_or(0.0)).fold(f64::MIN, f64::max) } else { f64::NAN }
        };
        let cpu = if have { mean(&|s| s.cpu) } else { f64::NAN };
        let load = max_of(&|s| s.load);
        let egress = if have && samples[0].egress_mbps.is_some() { mean(&|s| s.egress_mbps.unwrap_or(0.0)) } else { f64::NAN };
        let loop_p99 = max_of(&|s| Some(s.loop_p99_ms));
        let tick_p99 = max_of(&|s| s.tick_p99_ms);
        let late_p99 = max_of(&|s| s.tick_late_p99_ms);

        let voice_expected: u64 = w.voice_sent.iter().map(|(room, n)| n * *self.members.get(room).unwrap_or(&0) as u64).sum();
        let (gap_p99, chat_p99, move_p99, voice_p99) = (pct(&w.gaps, 0.99), pct(&w.chat, 0.99), pct(&w.moves, 0.99), pct(&w.voice, 0.99));
        let mut problems: Vec<String> = Vec::new();
        if full && w.joined < target {
            problems.push(format!("only {} joined", w.joined));
        }
        // Age of the newest position when a snapshot arrives; does not depend on the snapshot rate.
        if w.moves.total > 0 && move_p99 > 150.0 {
            problems.push("moves slow".into());
        }
        // Big rooms get fewer snapshots per second.
        let interval_ms = 1000.0 / if w.snapshot_hz > 0 { w.snapshot_hz as f64 } else { TICK_RATE as f64 };
        // With idle bots, long gaps are expected (nothing to send), so only judge them when all walk.
        if self.opts.moving_ratio >= 1.0 && w.gaps.total > 0 && gap_p99 > 2.0 * interval_ms {
            problems.push("snapshots late".into());
        }
        if w.chat.total > 0 && chat_p99 > 250.0 {
            problems.push("chat slow".into());
        }
        // While bots are still joining, how much voice they should have had is unknown.
        let voice_share = if full && voice_expected > 0 { w.voice_rx as f64 / voice_expected as f64 } else { f64::NAN };
        // People's voice (not the bots'): frames each measured listener got per second;
        // one speaker heard in full is 50 (a frame per 20 ms).
        let other_fps = if w.other_voice > 0 && w.measured_in > 0 { w.other_voice as f64 / (w.measured_in as f64 * elapsed) } else { f64::NAN };
        if w.voice.total > 0 && voice_p99 > 300.0 {
            problems.push("voice slow".into());
        }
        if voice_share < 0.97 {
            problems.push("voice lost".into());
        }
        // e.g. "1006x3 1001x1": dropped connections vs. the server (or a proxy) closing them.
        let mut codes: Vec<(String, u64)> = w.close_codes.into_iter().collect();
        codes.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        let codes = codes.iter().map(|(c, n)| format!("{c}x{n}")).collect::<Vec<_>>().join(" ");
        if w.closes > 0 {
            problems.push(format!("disconnects {codes}"));
        }
        if w.errors > 0 {
            problems.push(format!("{} socket errors", w.errors));
        }
        // A server that times its room ticks is judged by them: a tick starting
        // 50 ms late is a whole snapshot late. Otherwise by the event loop probe.
        if late_p99.is_finite() {
            if late_p99 > 50.0 {
                problems.push("ticks late".into());
            }
        } else if loop_p99 > 50.0 {
            problems.push("event loop lag".into());
        }
        let verdict = if problems.is_empty() { "ok".to_string() } else { format!("FAIL ({})", problems.join(", ")) };
        let rooms = if self.opts.room_size > 0 { target.div_ceil(self.opts.room_size) } else { 1 };
        let time_s = ((t1 - self.started_at) / 1000.0).round();
        let snap_hz = if w.snapshot_hz > 0 { w.snapshot_hz as f64 } else { f64::NAN };
        let players = latest.as_ref().and_then(|l| l.players).unwrap_or(f64::NAN);
        let rss = latest.as_ref().and_then(|l| l.rss_mb).unwrap_or(f64::NAN);
        let in_mb_s = w.bytes_in as f64 / elapsed / 1e6;

        let values: Vec<Value> = vec![
            num(time_s), json!(target), json!(w.joined), json!(rooms), num(snap_hz), num(players), num(round(cpu, 3)), num(round(load, 2)),
            num(round(egress, 1)), num(round(loop_p99, 1)), num(round(late_p99, 1)), num(round(tick_p99, 2)), num(rss), num(pct(&w.moves, 0.5)), num(move_p99),
            num(pct(&w.gaps, 0.5)), num(gap_p99), num(pct(&w.gaps, 1.0)), num(pct(&w.chat, 0.5)), num(chat_p99), num(pct(&w.voice, 0.5)),
            num(voice_p99), num(pct(&w.joins, 0.5)), num(pct(&w.joins, 0.99)), num(round(voice_share * 100.0, 1)), num(round(other_fps, 1)), num(round(in_mb_s, 1)), json!(w.corrections),
            json!(w.closes), json!(codes), json!(w.rejoins), json!(verdict),
        ];
        let two = |h: &Histogram, a: f64, b: f64| if h.total > 0 { format!("{}/{}", pct(h, a), pct(h, b)) } else { "-".into() };
        let mut cells: Vec<String> = Vec::new();
        if self.time_col {
            cells.push(format!("{time_s:>6}"));
        }
        cells.extend([
            format!("{target:>4}"),
            format!("{rooms:>5}"),
            format!("{:>7}", show(snap_hz, |v| v.to_string())),
            format!("{:>11}", show(players, |v| v.to_string())),
            format!("{:>7}", show(cpu, |v| format!("{:.0}%", v * 100.0))),
            format!("{:>4}", show(load, |v| format!("{v:.2}"))),
            format!("{:>8}", show(egress, |v| format!("{v:.0}"))),
            format!("{:>8}", show(loop_p99, |v| format!("{v:.1}"))),
            format!("{:>8}", show(late_p99, |v| format!("{v:.1}"))),
            format!("{:>8}", show(tick_p99, |v| format!("{v:.2}"))),
            format!("{:>6}", show(rss, |v| v.to_string())),
            format!("{:>15}", two(&w.moves, 0.5, 0.99)),
            format!("{:>23}", if w.gaps.total > 0 { format!("{}/{}/{}", pct(&w.gaps, 0.5), gap_p99, pct(&w.gaps, 1.0)) } else { "-".into() }),
            format!("{:>15}", two(&w.chat, 0.5, 0.99)),
            format!("{:>16}", two(&w.voice, 0.5, 0.99)),
            format!("{:>15}", two(&w.joins, 0.5, 0.99)),
            format!("{:>8}", show(voice_share, |v| format!("{:.1}%", (v * 100.0).min(100.0)))),
            format!("{:>14}", show(other_fps, |v| format!("{v:.1}"))),
            format!("{in_mb_s:>7.1}"),
            format!("{:>4}", w.corrections),
            format!("{:>5}", w.closes),
            format!("{:>6}", w.rejoins),
            verdict.clone(),
        ]);
        let row: Row = CSV_COLUMNS.iter().zip(&values).map(|(c, v)| (c.to_string(), v.clone())).collect();
        self.out.row(&cells.join(" | "), &row);
        if let Some(log) = self.run_log.as_mut() {
            log.row(&row);
        }
        if let Some(d) = &self.director {
            let ai = d.stats();
            self.out.log(&format!(
                "       AI chat: {} scenes ready, {} made (avg {:.1} s), {} failed, {} reused, {} static lines",
                ai.ready,
                ai.made,
                ai.avg_ms as f64 / 1000.0,
                ai.failed,
                ai.reused,
                ai.fallback
            ));
        }
        if let Some(f) = self.csv.as_mut() {
            let line: Vec<String> = values
                .iter()
                .map(|v| match v {
                    Value::Null => String::new(),
                    Value::String(s) => format!("\"{}\"", s.replace('"', "'")),
                    other => other.to_string(),
                })
                .collect();
            let _ = writeln!(f, "{}", line.join(","));
        }
        problems.is_empty()
    }
}
