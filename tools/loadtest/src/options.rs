//! The load test's options: the command line's parser and help, and the web
//! UI's form, all come from OPTION_SPECS.

use crate::ai::DEFAULT_MODEL;
use daystar::constants::{MAX_SPEAKERS, valid_room_id};
use daystar::dotenv;
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    String,
    Boolean,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OptionSpec {
    pub name: &'static str,
    #[serde(rename = "type")]
    pub kind: Kind,
    /// Default as typed on the command line; None for none (flags default to off).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<&'static str>,
    /// Placeholder for the value in the help, e.g. "<n>".
    #[serde(skip_serializing_if = "str::is_empty")]
    pub arg: &'static str,
    pub help: &'static str,
    /// Only for the command line (the web UI leaves it out).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub cli_only: bool,
    /// Short group name for the web UI's form.
    pub group: &'static str,
}

const fn opt(name: &'static str, default: Option<&'static str>, arg: &'static str, group: &'static str, help: &'static str) -> OptionSpec {
    OptionSpec { name, kind: Kind::String, default, arg, help, cli_only: false, group }
}

const fn flag(name: &'static str, group: &'static str, help: &'static str) -> OptionSpec {
    OptionSpec { name, kind: Kind::Boolean, default: None, arg: "", help, cli_only: false, group }
}

const fn cli(spec: OptionSpec) -> OptionSpec {
    OptionSpec { cli_only: true, ..spec }
}

pub const OPTION_SPECS: &[OptionSpec] = &[
    opt("steps", Some("50,100,200"), "<n,n,...>", "Load", "total bot counts to ramp through"),
    opt("max", None, "<n>", "Load", "instead of steps: add bots without pause (at --ramp) up to n, then hold --hold seconds; a row every --report-every seconds"),
    opt("hold", Some("20"), "<s>", "Load", "seconds at each step, 2nd half measured (at most 580); with --max, seconds to stay at the maximum, 0 = until stopped"),
    opt("ramp", Some("100"), "<n>", "Load", "new connections per second"),
    opt("report-every", Some("5"), "<s>", "Load", "seconds per row with --max"),
    flag("keep-going", "Load", "continue ramping after a failed step (--max always goes on)"),
    opt("moving", Some("1"), "<0..1>", "Bots", "share of time each bot spends walking; the rest it stands still and sends nothing (1 = everyone always walking)"),
    opt("names", Some("guest"), "<guest|people>", "Bots", "what guests are called: Guest 0, Guest 1 ... or people's first names (for demos)"),
    opt("chat-source", Some("static"), "<static|ai>", "Bots", "what bots chat: ready-made lines, or conversations a local LLM writes (Ollama at OLLAMA_URL, model OLLAMA_MODEL, default llama3.1:8b), played among guests"),
    opt("theme", Some("a community meetup with short talks on stage"), "<text>", "Bots", "with --chat-source ai: what the event is, for the conversations"),
    opt("chat-language", Some("English"), "<language>", "Bots", "with --chat-source ai: the language bots chat in"),
    opt("chat-every", Some("30"), "<s>", "Bots", "seconds between chat messages per bot; 0 = no chat"),
    opt("measure-share", Some("0.1"), "<s>", "Bots", "share of bots that time moves, snapshot gaps and voice; the rest only count frames, which keeps bots cheap"),
    opt("workers", Some("0"), "<n>", "Bots", "threads running the bots; 0 = every core"),
    opt("room-size", Some("0"), "<n>", "Rooms", "bots per room; 0 = everyone in one room"),
    opt("speakers", Some("0"), "<n>", "Rooms", "talkers per room: a host plus n-1 speakers holding a conversation (real Opus frames); rooms are created with POST /api/rooms and printed as invite links"),
    opt("room-prefix", Some("load"), "<s>", "Rooms", "rooms are <prefix>-all or <prefix>-0, -1, ... (not used with --speakers)"),
    opt("gather", Some("0"), "<s>", "Rooms", "with --speakers: each room's host gathers everyone (orbit) s seconds after it joins and keeps them there; 0 = never"),
    opt("release-every", Some("0"), "<s>", "Rooms", "with --gather: after s seconds in orbit the host releases everyone (they go back to their places at once) and gathers them again 5 s later; 0 = never"),
    opt("room", None, "<id|link>", "Rooms", "put every bot in this existing room, e.g. the one you host (its id, or its invite link); not with --room-size or --speakers"),
    opt("target", None, "<url,...>", "Server", "test a running server instead of spawning one, e.g. https://meet.example.com; a room's invite link also puts every bot in that room (like --room). Several addresses of one server, comma separated (http://127.0.0.1:3300,http://127.0.0.2:3300), share the bots out in turn: one machine opens at most ~28,000 connections to one address"),
    opt("health-token", None, "<s>", "Server", "token for the server's /api/health, if it sets HEALTH_TOKEN (default: HEALTH_TOKEN from the environment or .env)"),
    opt("port", Some("3300"), "<n>", "Server", "port for the spawned server"),
    cli(opt("log", None, "<file>", "Output", "also write the rows as CSV (default loadtest-logs/<time>-<host>.csv)")),
    flag("no-log", "Output", "do not write a CSV file"),
    flag("no-db", "Output", "do not log the run to Postgres (on when PGHOST is set; see loadtest-runs)"),
    cli(flag("last", "Output", "reuse the options of the previous run; options given with it override them, e.g. --last --hold 60")),
];

pub const COMMAND: &str = "cargo run --release -p loadtest --";

/// Bad options: the CLI prints it with the help, the web UI shows the message.
#[derive(Debug)]
pub struct UsageError(pub String);

impl std::fmt::Display for UsageError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for UsageError {}

fn fail<T>(message: impl Into<String>) -> Result<T, UsageError> {
    Err(UsageError(message.into()))
}

/// Word-wrapped help, generated from OPTION_SPECS.
pub fn usage() -> String {
    let mut lines = vec![
        format!("Usage: {COMMAND} [options]"),
        "       cargo run --release -p loadtest --bin loadtest-web   (the same runs from a web UI; see README.md)".into(),
        String::new(),
    ];
    let help = OptionSpec { name: "help", kind: Kind::Boolean, default: None, arg: "", help: "show this help", cli_only: true, group: "" };
    for o in OPTION_SPECS.iter().chain([&help]) {
        let head = format!("  {}{}", if o.name == "help" { "-h, --help".into() } else { format!("--{}", o.name) }, if o.arg.is_empty() { String::new() } else { format!(" {}", o.arg) });
        let text = match o.default {
            Some(d) => format!("{} (default {d})", o.help),
            None => o.help.to_string(),
        };
        let mut wrapped: Vec<String> = Vec::new();
        let mut line = String::new();
        for word in text.split(' ') {
            if !line.is_empty() && line.len() + 1 + word.len() > 58 {
                wrapped.push(std::mem::take(&mut line));
            }
            if !line.is_empty() {
                line.push(' ');
            }
            line.push_str(word);
        }
        wrapped.push(line);
        for (i, t) in wrapped.iter().enumerate() {
            lines.push(format!("{:<23}{t}", if i == 0 { head.as_str() } else { "" }));
        }
    }
    lines.join("\n")
}

/// A remote server: its WebSocket and HTTP bases.
#[derive(Clone, Debug, PartialEq)]
pub struct Target {
    pub ws: String,
    pub http: String,
}

#[derive(Clone, Debug)]
pub struct Ai {
    pub url: String,
    pub model: String,
    pub theme: String,
    pub language: String,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Names {
    Guest,
    People,
}

#[derive(Clone, Debug)]
pub struct Options {
    pub steps: Vec<usize>,
    /// --max: ramp without pause up to this many bots; None for steps.
    pub max: Option<usize>,
    pub report_every: u64,
    /// CSV log path, or None.
    pub log: Option<PathBuf>,
    /// Log the run to Postgres too, when PGHOST is set.
    pub db: bool,
    /// A name for the run in the database (the web UI's); None from the command line.
    pub name: Option<String>,
    pub room_size: usize,
    pub hold: u64,
    pub ramp: usize,
    /// Threads for the bots; 0 = every core.
    pub workers: usize,
    pub chat_every_ms: f64,
    pub moving_ratio: f64,
    pub speakers: usize,
    /// --gather: seconds after the host joins before it gathers everyone; None = never.
    pub gather_s: Option<f64>,
    /// --release-every: seconds in orbit before the host releases (and gathers again).
    pub release_every_s: Option<f64>,
    /// Every n-th bot measures latencies (1 / --measure-share).
    pub measure_every: usize,
    pub port: u16,
    pub room_prefix: String,
    /// --room: every bot joins this room.
    pub room: Option<String>,
    pub keep_going: bool,
    pub names: Names,
    /// --chat-source ai: the model and what to tell it; None for static lines.
    pub ai: Option<Ai>,
    pub health_token: String,
    /// Remote server, or None to spawn a local one.
    pub target: Option<Target>,
    /// Its other addresses (--target a,b,...): bots go to each in turn.
    pub more_targets: Vec<Target>,
    /// The options as given, once each (for the log).
    pub argv: Vec<String>,
}

/// Options of the last successful parse, for --last. Git-ignored.
pub fn last_file() -> PathBuf {
    crate::root().join(".loadtest-last.json")
}

/// Command line for display, with the health token masked.
pub fn describe(argv: &[String]) -> String {
    argv.iter()
        .enumerate()
        .map(|(i, a)| {
            if i > 0 && argv[i - 1] == "--health-token" {
                "***".to_string()
            } else if a.starts_with("--health-token=") {
                "--health-token=***".to_string()
            } else if a.contains([' ', '"', '\'']) || a.is_empty() {
                serde_json::to_string(a).unwrap_or_default()
            } else {
                a.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// What the command line gave: each option once, its last value winning.
fn parse_args(argv: &[String]) -> Result<(BTreeMap<String, Option<String>>, Vec<String>, bool), UsageError> {
    let mut given: Vec<(String, Option<String>)> = Vec::new();
    let mut help = false;
    let mut i = 0;
    while i < argv.len() {
        let a = &argv[i];
        i += 1;
        if a == "-h" || a == "--help" {
            help = true;
            continue;
        }
        let Some(body) = a.strip_prefix("--") else { return fail(format!("Unexpected argument '{a}'")) };
        let (name, inline) = match body.split_once('=') {
            Some((n, v)) => (n, Some(v.to_string())),
            None => (body, None),
        };
        let Some(spec) = OPTION_SPECS.iter().find(|o| o.name == name) else { return fail(format!("Unknown option '--{name}'")) };
        let value = match spec.kind {
            Kind::Boolean => {
                if inline.is_some() {
                    return fail(format!("Option '--{name}' does not take an argument"));
                }
                None
            }
            Kind::String => match inline {
                Some(v) => Some(v),
                None => {
                    let v = argv.get(i).filter(|v| !v.starts_with("--")).ok_or(UsageError(format!("Option '--{name} {}' argument missing", spec.arg)))?;
                    i += 1;
                    Some(v.clone())
                }
            },
        };
        given.retain(|(n, _)| n != name);
        given.push((name.to_string(), value));
    }
    let canonical = given.iter().flat_map(|(n, v)| std::iter::once(format!("--{n}")).chain(v.clone())).collect();
    Ok((given.into_iter().collect(), canonical, help))
}

/// Options from a command line. `cli`: the real command line (--last, --help, and
/// saving for --last); the web UI passes its own argv without it.
pub fn parse_options(input: &[String], cli: bool) -> Result<Options, UsageError> {
    let mut argv = input.to_vec();
    let had_options = !argv.is_empty();
    if cli && argv.iter().any(|a| a == "--last") {
        let path = last_file();
        let text = std::fs::read_to_string(&path).map_err(|_| UsageError(format!("--last: no saved options in {}", path.display())))?;
        let saved = serde_json::from_str::<serde_json::Value>(text.trim_start_matches('\u{feff}'))
            .ok()
            .and_then(|v| v["argv"].as_array().cloned())
            .filter(|a| !a.is_empty() && a.iter().all(|x| x.is_string()));
        let Some(saved) = saved else {
            return fail(format!("--last: {} holds no options (expected {{\"argv\": [\"--steps\", \"…\", …]}})", path.display()));
        };
        println!("Options from {}", path.display());
        // Later occurrences win, so explicit options override the saved ones.
        argv = saved.iter().map(|v| v.as_str().unwrap().to_string()).chain(argv.into_iter().filter(|a| a != "--last")).collect();
    }
    let (given, canonical, help) = parse_args(&argv)?;
    if cli && help {
        println!("{}", usage());
        std::process::exit(0);
    }
    if cli {
        let again = input.iter().any(|a| a == "--last");
        let shown = describe(&canonical);
        println!("{}: {COMMAND} {}", if again { "Re-running" } else { "Running" }, if shown.is_empty() { "(defaults)" } else { &shown });
    }
    let value = |name: &str| -> Option<String> {
        match given.get(name) {
            Some(v) => v.clone(),
            None => OPTION_SPECS.iter().find(|o| o.name == name).and_then(|o| o.default).map(Into::into),
        }
    };
    let text = |name: &str| value(name).unwrap_or_default();
    let on = |name: &str| given.contains_key(name);
    let int = |name: &str, min: u64| -> Result<u64, UsageError> {
        let raw = text(name);
        match raw.trim().parse::<u64>() {
            Ok(n) if n >= min => Ok(n),
            _ => fail(format!("--{name} must be an integer >= {min}, got \"{raw}\"")),
        }
    };
    let ratio = |name: &str| -> Result<f64, UsageError> {
        let raw = text(name);
        match raw.trim().parse::<f64>() {
            Ok(n) if (0.0..=1.0).contains(&n) => Ok(n),
            _ => fail(format!("--{name} must be a number from 0 to 1, got \"{raw}\"")),
        }
    };

    let mut steps = Vec::new();
    for s in text("steps").split(',') {
        match s.trim().parse::<usize>() {
            Ok(n) if n >= 1 => steps.push(n),
            _ => return fail(format!("--steps must be an integer >= 1, got \"{}\"", s.trim())),
        }
    }
    if steps.windows(2).any(|w| w[1] <= w[0]) {
        return fail("--steps must be increasing");
    }
    let prefix = text("room-prefix");
    if !valid_room_id(&format!("{prefix}-all")) {
        return fail("--room-prefix may only use a-z, 0-9 and -");
    }
    // An invite link works too: take the id after /r/. A target that is a room's
    // invite link means that room.
    let room_of = |raw: &str| raw.split_once("/r/").map(|(_, rest)| rest.split(['/', '?', '#']).next().unwrap_or("").to_string());
    let targets_raw: Vec<String> = value("target").unwrap_or_default().split(',').map(|t| t.trim().to_string()).filter(|t| !t.is_empty()).collect();
    let target_raw = targets_raw.first().cloned();
    let linked = target_raw.as_deref().and_then(room_of);
    let named = value("room").filter(|r| !r.is_empty()).map(|r| room_of(&r).unwrap_or(r));
    if let (Some(n), Some(l)) = (&named, &linked)
        && n != l
    {
        return fail(format!("--target links room \"{l}\" but --room says \"{n}\"; give one"));
    }
    let room = named.or(linked);
    let room_size = int("room-size", 0)? as usize;
    let speakers = int("speakers", 0)? as usize;
    if let Some(r) = &room {
        if !valid_room_id(r) {
            return fail(format!("--room: \"{}\" is not a room id or invite link", value("room").or(target_raw.clone()).unwrap_or_default()));
        }
        if room_size > 0 {
            return fail("--room puts every bot in one room; it cannot be combined with --room-size");
        }
        if speakers > 0 {
            return fail("--room joins an existing room as guests; it cannot be combined with --speakers");
        }
    }
    let ai = match text("chat-source").as_str() {
        "static" => None,
        "ai" => Some(Ai {
            url: dotenv::var("OLLAMA_URL").ok_or(UsageError("--chat-source ai needs OLLAMA_URL (e.g. http://10.0.0.223:11434) in the environment".into()))?,
            model: dotenv::var("OLLAMA_MODEL").unwrap_or(DEFAULT_MODEL.into()),
            theme: text("theme").chars().take(200).collect(),
            language: text("chat-language").chars().take(40).collect(),
        }),
        other => return fail(format!("--chat-source is static or ai, got \"{other}\"")),
    };
    let names = match text("names").as_str() {
        "guest" => Names::Guest,
        "people" => Names::People,
        other => return fail(format!("--names is guest or people, got \"{other}\"")),
    };
    let max = if value("max").is_some_and(|m| !m.is_empty()) { Some(int("max", 1)? as usize) } else { None };
    let seconds = |name: &str| -> Result<Option<f64>, UsageError> { Ok(Some(int(name, 0)? as f64).filter(|s| *s > 0.0)) };
    let (gather_s, release_every_s) = (seconds("gather")?, seconds("release-every")?);
    if gather_s.is_some() && speakers == 0 {
        return fail("--gather needs a host: give --speakers 1 or more");
    }
    if release_every_s.is_some() && gather_s.is_none() {
        return fail("--release-every needs --gather");
    }
    let options = Options {
        steps,
        room_size,
        hold: int("hold", 0)?,
        ramp: int("ramp", 1)? as usize,
        workers: int("workers", 0)? as usize,
        chat_every_ms: int("chat-every", 0)? as f64 * 1000.0,
        moving_ratio: ratio("moving")?,
        speakers,
        gather_s,
        release_every_s,
        measure_every: ((1.0 / ratio("measure-share")?.max(0.001)) + 0.5).floor().max(1.0) as usize,
        port: int("port", 1)?.min(65_535) as u16,
        room_prefix: prefix,
        room,
        keep_going: on("keep-going"),
        names,
        ai,
        max,
        report_every: int("report-every", 1)?,
        log: if on("no-log") { None } else { Some(value("log").map(PathBuf::from).unwrap_or_else(|| default_log_path(target_raw.as_deref()))) },
        db: !on("no-db"),
        name: None,
        // .env works too, so HEALTH_TOKEN need not be on the command line.
        health_token: value("health-token").or_else(|| dotenv::var("HEALTH_TOKEN")).unwrap_or_default(),
        target: target_raw.as_deref().map(parse_target).transpose()?,
        more_targets: targets_raw.iter().skip(1).map(|t| parse_target(t)).collect::<Result<_, _>>()?,
        argv: canonical,
    };
    if options.speakers > MAX_SPEAKERS + 1 {
        return fail(format!("--speakers is at most {} (the host plus {MAX_SPEAKERS})", MAX_SPEAKERS + 1));
    }
    let per_room = if options.room_size > 0 { options.room_size } else { usize::MAX };
    let first = options.max.unwrap_or(options.steps[0]);
    if options.speakers > per_room.min(first) {
        return fail("--speakers must fit in a room and in the first step");
    }
    // The server keeps 5 minutes of samples; a longer window would be cut short.
    if options.max.is_none() {
        if options.hold < 2 {
            return fail("--hold must be at least 2 seconds with steps (0, until stopped, needs --max)");
        }
        if options.hold / 2 > 290 {
            return fail("--hold must be at most 580 seconds with steps");
        }
    }
    // A bare run (no options) keeps the saved ones instead of erasing them.
    if cli && had_options {
        let saved = serde_json::json!({ "argv": options.argv, "savedAt": crate::now_ms() });
        let _ = std::fs::write(last_file(), serde_json::to_string_pretty(&saved).unwrap_or_default() + "\n");
    }
    Ok(options)
}

/// loadtest-logs/2026-10-04T12-30-05-meet.example.com.csv (git-ignored).
fn default_log_path(target: Option<&str>) -> PathBuf {
    let host = target
        .and_then(|t| url::Url::parse(&if t.contains("://") { t.to_string() } else { format!("https://{t}") }).ok())
        .and_then(|u| u.host_str().map(|h| u.port().map_or(h.to_string(), |p| format!("{h}:{p}"))))
        .map(|h| h.chars().map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' { c } else { '_' }).collect())
        .unwrap_or_else(|| "local".to_string());
    crate::root().join("loadtest-logs").join(format!("{}-{host}.csv", iso_stamp(crate::now_ms()).replace(':', "-")))
}

/// 2026-10-04T12:30:05 (UTC) for a Unix time in ms.
pub fn iso_stamp(ms: f64) -> String {
    let secs = (ms / 1000.0).floor() as i64;
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}", rem / 3600, rem % 3600 / 60, rem % 60)
}

/// Accepts http(s):// or ws(s):// URLs; the path (e.g. a room link, see --room) is not part of it.
pub fn parse_target(raw: &str) -> Result<Target, UsageError> {
    let full = if raw.contains("://") { raw.to_string() } else { format!("https://{raw}") };
    let url = url::Url::parse(&full).map_err(|_| UsageError(format!("--target is not a valid URL: \"{raw}\"")))?;
    let secure = match url.scheme() {
        "https" | "wss" => true,
        "http" | "ws" => false,
        other => return fail(format!("--target must be http(s) or ws(s), got {other}:")),
    };
    let host = url.host_str().unwrap_or("");
    let host = url.port().map_or(host.to_string(), |p| format!("{host}:{p}"));
    Ok(Target {
        ws: format!("{}://{host}{}", if secure { "wss" } else { "ws" }, daystar::http::WS_PATH),
        http: format!("{}://{host}", if secure { "https" } else { "http" }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Options, UsageError> {
        parse_options(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>(), false)
    }

    #[test]
    fn defaults_and_canonical_argv() {
        let o = parse(&[]).unwrap();
        assert_eq!((o.steps.clone(), o.hold, o.ramp, o.measure_every, o.max), (vec![50, 100, 200], 20, 100, 10, None));
        let o = parse(&["--hold", "10", "--max=300", "--hold", "0", "--no-log"]).unwrap();
        assert_eq!(o.argv, ["--max", "300", "--hold", "0", "--no-log"]);
        assert_eq!((o.max, o.hold, o.log), (Some(300), 0, None));
    }

    #[test]
    fn rooms_from_links() {
        let o = parse(&["--target", "https://meet.example.com/r/calm-orbit-abc234?x"]).unwrap();
        assert_eq!(o.room.as_deref(), Some("calm-orbit-abc234"));
        assert_eq!(o.target, Some(Target { ws: "wss://meet.example.com/ws".into(), http: "https://meet.example.com".into() }));
        assert_eq!(parse(&["--room", "http://x/r/abc"]).unwrap().room.as_deref(), Some("abc"));
        assert!(parse(&["--room", "abc", "--target", "http://x/r/def"]).unwrap_err().0.contains("give one"));
        assert_eq!(parse_target("ws://127.0.0.1:3300").unwrap().http, "http://127.0.0.1:3300");
        let o = parse(&["--target", "http://127.0.0.1:3300/r/abc, http://127.0.0.2:3300"]).unwrap();
        assert_eq!((o.room.as_deref(), o.more_targets[0].http.as_str()), (Some("abc"), "http://127.0.0.2:3300"));
    }

    #[test]
    fn refuses_bad_options() {
        for (args, msg) in [
            (&["--steps", "10,5"][..], "increasing"),
            (&["--moving", "2"], "0 to 1"),
            (&["--bogus"], "Unknown option"),
            (&["--hold"], "argument missing"),
            (&["--room", "x", "--room-size", "5"], "--room-size"),
            (&["--speakers", "10"], "at most"),
            (&["--speakers", "3", "--steps", "2,4"], "fit"),
            (&["--hold", "1"], "at least 2"),
            (&["--names", "x"], "guest or people"),
            (&["--gather", "5"], "needs a host"),
            (&["--speakers", "2", "--release-every", "5"], "needs --gather"),
            (&["--target", "ftp://x"], "http(s) or ws(s)"),
            (&["oops"], "Unexpected argument"),
        ] {
            let err = parse(args).unwrap_err().0;
            assert!(err.contains(msg), "{args:?}: {err}");
        }
    }

    #[test]
    fn masks_the_health_token_and_stamps_times() {
        let argv: Vec<String> = ["--health-token", "s3cret", "--theme", "a b"].iter().map(|s| s.to_string()).collect();
        assert_eq!(describe(&argv), "--health-token *** --theme \"a b\"");
        assert_eq!(iso_stamp(1_764_000_000_000.0), "2025-11-24T16:00:00");
        assert!(usage().contains("--measure-share <s>"));
    }
}
