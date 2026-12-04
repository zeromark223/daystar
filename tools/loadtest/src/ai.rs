//! AI chat for load test bots (--chat-source ai): a local LLM (Ollama, at
//! OLLAMA_URL, model OLLAMA_MODEL) writes short group conversations ("scenes")
//! ahead of time, and a director plays them in each room, casting guests as the
//! speakers and sending each line when a person would have finished typing it.
//!
//! Bots never wait for the model: scenes are made into a buffer in the background
//! (kept topped up), saved to a cache file for later runs, and when the buffer is
//! empty the director reuses cached scenes or falls back to single static lines.

use crate::crowd::chat_line;
use daystar::constants::MAX_CHAT_LENGTH;
use rand::RngExt;
use rand::seq::SliceRandom;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::watch;

/// Text-only and 5 GB: on the 12 GB RTX 4070 it was tried on, it answered 27 of 30
/// in ~2.6 s, where gemma4 (9.6 GB with its vision and audio parts) failed 13 of 30
/// for lack of memory and qwen3 could not do structured output.
pub const DEFAULT_MODEL: &str = "llama3.1:8b";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Line {
    pub speaker: String,
    pub text: String,
}

/// One conversation: who says what, speakers as letters (cast to bots when played).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Scene {
    pub topic: String,
    pub lines: Vec<Line>,
}

const SPEAKERS: [&str; 3] = ["A", "B", "C"];
/// Scenes kept ready, and when to make more.
const BUFFER_TARGET: usize = 24;
const BUFFER_LOW: usize = 16;
/// Scenes kept in the cache file (newest).
const CACHE_MAX: usize = 2000;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(90);

const TOPICS: &[&str] = &[
    "guessing how many people are in the room",
    "someone asks where the stage is",
    "comparing what time it is where everyone is",
    "someone's audio keeps cutting out and others help",
    "reacting to the talk that is going on right now",
    "the speaker made a joke and people react",
    "someone missed the start and asks what they missed",
    "asking whether the session is recorded",
    "how pretty the sun in the middle looks",
    "the colors of people's planets",
    "someone just figured out how to move and is flying around",
    "trying the emoji reactions",
    "someone raised their hand and waits to ask a question",
    "ideas for questions to ask the speaker",
    "the last poll and what people voted",
    "the moment the host pulled everyone into orbit around the sun",
    "joining from a phone and using the joystick",
    "what everyone does for work",
    "where people are joining from",
    "planning to grab food after the session",
    "coffee and snacks while watching",
    "someone's internet is slow",
    "comparing this to video calls with a grid of faces",
    "who else came to the last meetup",
    "a pet walking across someone's keyboard",
    "late night or early morning for some people",
    "sharing a tip they learned in the talk",
    "asking for the slides",
    "finding friends in the crowd",
    "how many people can fit in one room",
    "the next talk on the schedule",
    "small talk about the weather where they are",
    "someone is new and others welcome them",
    "a side project someone is working on",
    "favorite part of the event so far",
];
const MOODS: &[&str] = &["upbeat", "dry humor", "curious", "a bit tired but friendly", "excited", "chill", "playful"];

fn system_prompt(language: &str) -> String {
    format!(
        "You write the group chat of real people attending a live online event in Daystar, a web app where each attendee shows up as a little glowing star or planet avatar they move around a shared sun. Speakers talk from a stage ring near the sun; the host can pull everyone into orbit around it; there are emoji reactions, raised hands, and polls you answer by flying your avatar to a planet.
The people are ordinary humans at a meetup: they talk about the event, the talks, their lives and the app itself. They are not stars and do not role-play as space objects.
Write like a busy group chat: short and casual, often lowercase, now and then a typo or half sentence, sometimes two messages in a row from one person. Each message under 90 characters. At most two emoji in the whole exchange. No greetings unless the topic is about arriving.
The speakers are the letters given. Names: to mention someone write {{A}}, {{B}} or {{C}} exactly like that, braces included, and never a bare letter. No other names, no brands, no links. Friendly and safe for work. Write in {language}."
    )
}

fn pick<T: Copy>(items: &[T]) -> T {
    items[rand::rng().random_range(0..items.len())]
}

/// A JavaScript `\w` character.
fn word(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// Bare speaker letters used as names ("thanks A", "B, idk") as {A}, {B}: small
/// models forget the braces. B and C alone are always names; "A" only where it
/// cannot be the article.
pub fn brace_names(text: &str) -> String {
    const AFTER: [&str; 10] = ["thanks", "thx", "ty", "hey", "hi", "ask", "you", "and", "with", "like"];
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len() + 8);
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let at = c == '@' && matches!(chars.get(i + 1), Some('A' | 'B' | 'C'));
        let letter_at = if at { i + 1 } else { i };
        let letter = chars[letter_at];
        if !matches!(letter, 'A' | 'B' | 'C') {
            out.push(c);
            i += 1;
            continue;
        }
        let before_ok = i == 0 || !(word(chars[i - 1]) || chars[i - 1] == '{');
        let after_ok = chars.get(letter_at + 1).is_none_or(|&n| !(word(n) || n == '}'));
        // "A" after a word like "thanks" (one space between), or ahead of punctuation or the end.
        let after_word = letter == 'A' && !at && i > 0 && chars[i - 1].is_whitespace() && {
            let end = chars[..i].iter().rposition(|c| !c.is_whitespace()).map_or(0, |p| p + 1);
            let start = chars[..end].iter().rposition(|c| !word(*c)).map_or(0, |p| p + 1);
            AFTER.contains(&chars[start..end].iter().collect::<String>().to_ascii_lowercase().as_str())
        };
        let punct = chars[letter_at + 1..].iter().find(|c| !c.is_whitespace()).is_none_or(|c| matches!(c, ',' | ':' | '!' | '?'));
        let as_name = before_ok && after_ok && (letter != 'A' || at || after_word || punct);
        if as_name && after_word {
            out.truncate(out.trim_end().len());
            out.push(' ');
        }
        if as_name {
            out.push('{');
            out.push(letter);
            out.push('}');
        } else {
            out.extend(&chars[i..=letter_at]);
        }
        i = letter_at + 1;
    }
    out
}

/// Text without links (http(s)://… up to the next space).
fn strip_links(text: &str) -> String {
    text.split(' ').filter(|w| !(w.starts_with("http://") || w.starts_with("https://"))).collect::<Vec<_>>().join(" ")
}

fn collapse_spaces(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A scene from the model's answer, or None if it is not usable.
pub fn clean_scene(topic: &str, raw: &Value) -> Option<Scene> {
    let mut lines = Vec::new();
    for l in raw.get("lines")?.as_array()? {
        let (Some(speaker), Some(text)) = (l.get("speaker").and_then(Value::as_str), l.get("text").and_then(Value::as_str)) else { continue };
        if !SPEAKERS.contains(&speaker) {
            continue;
        }
        // Links and stray markup have no place in a crowd's chat.
        let text = brace_names(&collapse_spaces(&strip_links(&collapse_spaces(text))));
        if text.is_empty() || text.chars().count() > 160 {
            continue;
        }
        lines.push(Line { speaker: speaker.into(), text });
    }
    let speakers: HashSet<&str> = lines.iter().map(|l| l.speaker.as_str()).collect();
    (lines.len() >= 3 && speakers.len() >= 2).then(|| Scene { topic: topic.into(), lines })
}

#[derive(Clone, Copy, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AiStats {
    pub ready: usize,
    pub made: usize,
    pub failed: usize,
    pub reused: usize,
    pub fallback: usize,
    pub avg_ms: u64,
}

pub type Say = Arc<dyn Fn(&str) + Send + Sync>;

pub struct SourceOptions {
    pub url: String,
    pub model: String,
    pub theme: String,
    pub language: String,
    pub cache_file: PathBuf,
    pub log: Say,
    pub warn: Say,
}

#[derive(Default)]
struct SourceState {
    buffer: Vec<Scene>,
    cache: Vec<Scene>,
    made: usize,
    failed: usize,
    reused: usize,
    total_ms: u128,
}

/// Makes scenes with the model into a buffer, and keeps the cache file.
pub struct SceneSource {
    state: Mutex<SourceState>,
    opts: SourceOptions,
    http: reqwest::Client,
}

impl SceneSource {
    /// Starts filling at once, until `stop` turns true.
    pub fn start(opts: SourceOptions, stop: watch::Receiver<bool>) -> Arc<SceneSource> {
        let source = Arc::new(SceneSource {
            state: Mutex::new(SourceState::default()),
            opts,
            http: reqwest::Client::builder().timeout(REQUEST_TIMEOUT).build().expect("http client"),
        });
        source.load_cache();
        {
            // Start at once from earlier runs' scenes while the first new ones are made.
            let mut s = source.state.lock().unwrap();
            let mut seed = s.cache.clone();
            seed.shuffle(&mut rand::rng());
            s.buffer = seed.into_iter().take(BUFFER_LOW).collect();
        }
        tokio::spawn(source.clone().fill(stop));
        source
    }

    pub fn stats(&self) -> AiStats {
        let s = self.state.lock().unwrap();
        AiStats {
            ready: s.buffer.len(),
            made: s.made,
            failed: s.failed,
            reused: s.reused,
            fallback: 0,
            avg_ms: if s.made > 0 { (s.total_ms / s.made as u128) as u64 } else { 0 },
        }
    }

    /// A scene to play: a fresh one, else one from the cache, else None.
    pub fn take(&self) -> Option<Scene> {
        let mut s = self.state.lock().unwrap();
        if !s.buffer.is_empty() {
            return Some(s.buffer.remove(0));
        }
        if s.cache.is_empty() {
            return None;
        }
        s.reused += 1;
        Some(s.cache[rand::rng().random_range(0..s.cache.len())].clone())
    }

    fn load_cache(&self) {
        let Ok(text) = std::fs::read_to_string(&self.opts.cache_file) else { return };
        let mut cache: Vec<Scene> = text
            .lines()
            .filter(|l| !l.trim().is_empty())
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .filter_map(|v| clean_scene(v.get("topic")?.as_str()?, &v))
            .collect();
        let skip = cache.len().saturating_sub(CACHE_MAX);
        cache.drain(..skip);
        (self.opts.log)(&format!("AI chat: {} cached scenes in {}", cache.len(), self.opts.cache_file.display()));
        self.state.lock().unwrap().cache = cache;
    }

    fn save(&self, scene: &Scene) {
        let mut s = self.state.lock().unwrap();
        s.cache.push(scene.clone());
        let path = &self.opts.cache_file;
        // The cache is a convenience; the run goes on without it.
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if s.cache.len() > CACHE_MAX * 5 / 4 {
            let skip = s.cache.len() - CACHE_MAX;
            s.cache.drain(..skip);
            let all: String = s.cache.iter().filter_map(|c| serde_json::to_string(c).ok()).map(|l| l + "\n").collect();
            let _ = std::fs::write(path, all);
        } else if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(f, "{}", serde_json::to_string(scene).unwrap_or_default());
        }
    }

    /// Keep the buffer topped up, one request at a time, backing off while the model fails.
    async fn fill(self: Arc<Self>, mut stop: watch::Receiver<bool>) {
        let mut backoff = Duration::ZERO;
        let mut warned = false;
        let mut last_error = String::new();
        while !*stop.borrow() {
            if self.state.lock().unwrap().buffer.len() >= BUFFER_TARGET {
                let _ = tokio::time::timeout(Duration::from_millis(500), stop.changed()).await;
                continue;
            }
            let t0 = Instant::now();
            let made = tokio::select! {
                r = self.generate() => r,
                _ = stop.changed() => return,
            };
            match made {
                Ok(scene) => {
                    let ms = t0.elapsed().as_millis();
                    let first = {
                        let mut s = self.state.lock().unwrap();
                        s.total_ms += ms;
                        s.made += 1;
                        s.buffer.push(scene.clone());
                        s.made == 1
                    };
                    self.save(&scene);
                    if warned {
                        (self.opts.log)(&format!("AI chat: {} answers again", self.opts.model));
                    }
                    if first {
                        (self.opts.log)(&format!("AI chat: first scene from {} in {ms} ms", self.opts.model));
                    }
                    backoff = Duration::ZERO;
                    warned = false;
                }
                Err(message) => {
                    self.state.lock().unwrap().failed += 1;
                    if !warned || message != last_error {
                        (self.opts.warn)(&format!(
                            "AI chat: {} at {} failed ({message}); playing cached and static lines meanwhile",
                            self.opts.model, self.opts.url
                        ));
                        warned = true;
                        last_error = message;
                    }
                    backoff = if backoff.is_zero() { Duration::from_secs(2) } else { (backoff * 2).min(Duration::from_secs(60)) };
                    let _ = tokio::time::timeout(backoff, stop.changed()).await;
                }
            }
        }
    }

    async fn generate(&self) -> Result<Scene, String> {
        let topic = pick(TOPICS);
        let n = if rand::rng().random::<f64>() < 0.45 { 2 } else { 3 };
        let count = 5 + rand::rng().random_range(0..5);
        let user = format!(
            "Event: {}. Speakers: {}. Mood: {}. Topic: {topic}. Write {count} messages.",
            self.opts.theme,
            SPEAKERS[..n].join(", "),
            pick(MOODS)
        );
        let schema = json!({
            "type": "object",
            "properties": {
                "lines": {
                    "type": "array", "minItems": 4, "maxItems": 12,
                    "items": {
                        "type": "object",
                        "properties": { "speaker": { "type": "string", "enum": SPEAKERS }, "text": { "type": "string" } },
                        "required": ["speaker", "text"],
                    },
                },
            },
            "required": ["lines"],
        });
        let body = json!({
            "model": self.opts.model,
            "stream": false,
            "think": false,
            "keep_alive": "30m",
            "format": schema,
            // A scene needs ~600 tokens of context; a small one keeps the model's memory down.
            "options": { "temperature": 1.0, "num_ctx": 2048, "num_predict": 700 },
            "messages": [
                { "role": "system", "content": system_prompt(&self.opts.language) },
                { "role": "user", "content": user },
            ],
        });
        let res = self
            .http
            .post(format!("{}/api/chat", self.opts.url.trim_end_matches('/')))
            .json(&body)
            .send()
            .await
            .map_err(|e| if e.is_timeout() { "timed out".to_string() } else { e.to_string() })?;
        let status = res.status();
        let answer: Value = res.json().await.unwrap_or_default();
        let content = answer["message"]["content"].as_str().filter(|_| status.is_success());
        let Some(content) = content else {
            return Err(answer["error"].as_str().map_or(format!("HTTP {}", status.as_u16()), Into::into));
        };
        let raw: Value = serde_json::from_str(content).map_err(|_| "unusable answer".to_string())?;
        clean_scene(topic, &raw).ok_or("unusable answer".into())
    }
}

/// A guest the director can cast.
#[derive(Clone)]
struct Guest {
    index: usize,
    name: String,
}

struct Playing {
    scene: Scene,
    cast: HashMap<String, Guest>,
    next: usize,
    at: f64,
}

#[derive(Default)]
struct DirectedRoom {
    guests: Vec<Guest>,
    playing: Vec<Playing>,
    next_start: f64,
}

/// About how many lines a scene plays per second (typing time and pauses).
const SCENE_LINES_PER_S: f64 = 0.2;
const MAX_SCENES_PER_ROOM: usize = 8;

pub type SayAs = Arc<dyn Fn(usize, &str) + Send + Sync>;

/// Plays scenes in each room: enough at once that the room chats at the rate
/// --chat-every asks for (guests / chat-every lines per second), each line sent by
/// the guest cast for its speaker after a typing pause.
pub struct Director {
    rooms: Mutex<HashMap<String, DirectedRoom>>,
    fallback: Mutex<usize>,
    source: Arc<SceneSource>,
    chat_every_ms: f64,
    say: SayAs,
}

/// A line as its guest sends it: no mention of themselves, others by their names.
fn render(text: &str, speaker: &str, cast: &HashMap<String, Guest>) -> String {
    // Nobody mentions themselves ("nice one, {B}" from B): drop those (with a comma before, and a , or : after).
    let own = format!("{{{speaker}}}");
    let mut s = text.to_string();
    while let Some(at) = s.find(&own) {
        let mut start = at;
        let before = &s[..at];
        let trimmed = before.trim_end();
        start -= before.len() - trimmed.len();
        if trimmed.ends_with(',') {
            start -= 1;
        }
        let mut end = at + own.len();
        if s[end..].starts_with([',', ':']) {
            end += 1;
        }
        s.replace_range(start..end, "");
    }
    for letter in SPEAKERS {
        s = s.replace(&format!("{{{letter}}}"), cast.get(letter).map_or("", |g| g.name.as_str()));
    }
    collapse_spaces(&s).trim_start_matches([',', ':', ' ']).trim().to_string()
}

/// How long until the next line: a pause, then typing it (a quick follow-up from the same person comes sooner).
fn typing_ms(text: &str, same_speaker: bool) -> f64 {
    (if same_speaker { 600.0 } else { 1500.0 }) + text.chars().count() as f64 * 55.0 + rand::rng().random::<f64>() * 2500.0
}

impl Director {
    /// Ticks every 200 ms until `stop` turns true.
    pub fn start(source: Arc<SceneSource>, chat_every_ms: f64, say: SayAs, mut stop: watch::Receiver<bool>) -> Arc<Director> {
        let director = Arc::new(Director { rooms: Mutex::new(HashMap::new()), fallback: Mutex::new(0), source, chat_every_ms, say });
        let d = director.clone();
        tokio::spawn(async move {
            let mut every = tokio::time::interval(Duration::from_millis(200));
            loop {
                tokio::select! {
                    _ = every.tick() => d.tick(crate::now_ms()),
                    _ = stop.changed() => if *stop.borrow() { return },
                }
            }
        });
        director
    }

    pub fn add_guest(&self, room: &str, index: usize, name: &str) {
        self.rooms.lock().unwrap().entry(room.into()).or_default().guests.push(Guest { index, name: name.into() });
    }

    pub fn stats(&self) -> AiStats {
        AiStats { fallback: *self.fallback.lock().unwrap(), ..self.source.stats() }
    }

    fn tick(&self, now: f64) {
        let mut said: Vec<(usize, String)> = Vec::new();
        {
            let mut rooms = self.rooms.lock().unwrap();
            for r in rooms.values_mut() {
                if r.guests.len() < 2 {
                    continue;
                }
                let lines_per_s = r.guests.len() as f64 / (self.chat_every_ms / 1000.0);
                let wanted = ((lines_per_s / SCENE_LINES_PER_S + 0.5).floor() as usize).clamp(1, MAX_SCENES_PER_ROOM);
                // Start scenes one at a time, a little apart, so they overlap like real chatter.
                if r.playing.len() < wanted && now >= r.next_start {
                    r.next_start = now + 1500.0 + rand::rng().random::<f64>() * 2500.0;
                    self.begin(r, now, &mut said);
                }
                let mut i = r.playing.len();
                while i > 0 {
                    i -= 1;
                    let p = &mut r.playing[i];
                    if now < p.at {
                        continue;
                    }
                    let line = p.scene.lines[p.next].clone();
                    let guest = &p.cast[&line.speaker];
                    let text = render(&line.text, &line.speaker, &p.cast);
                    if !text.is_empty() {
                        said.push((guest.index, daystar::poll::js_slice(&text, MAX_CHAT_LENGTH).to_string()));
                    }
                    p.next += 1;
                    if p.next >= p.scene.lines.len() {
                        r.playing.remove(i);
                        continue;
                    }
                    let next = &p.scene.lines[p.next];
                    p.at = now + typing_ms(&next.text, next.speaker == line.speaker);
                }
            }
        }
        for (index, text) in said {
            (self.say)(index, &text);
        }
    }

    fn begin(&self, r: &mut DirectedRoom, now: f64, said: &mut Vec<(usize, String)>) {
        let busy: HashSet<usize> = r.playing.iter().flat_map(|p| p.cast.values().map(|g| g.index)).collect();
        let mut free: Vec<Guest> = r.guests.iter().filter(|g| !busy.contains(&g.index)).cloned().collect();
        let scene = self.source.take();
        let mut speakers: Vec<String> = Vec::new();
        for l in scene.iter().flat_map(|s| &s.lines) {
            if !speakers.contains(&l.speaker) {
                speakers.push(l.speaker.clone());
            }
        }
        let Some(scene) = scene.filter(|_| free.len() >= speakers.len()) else {
            // Nothing to play (or nobody free): one static line from someone.
            *self.fallback.lock().unwrap() += 1;
            let from = if free.is_empty() { &r.guests } else { &free };
            said.push((from[rand::rng().random_range(0..from.len())].index, chat_line("").into()));
            return;
        };
        let mut cast = HashMap::new();
        for s in speakers {
            let g = free.remove(rand::rng().random_range(0..free.len()));
            cast.insert(s, g);
        }
        r.playing.push(Playing { scene, cast, next: 0, at: now + rand::rng().random::<f64>() * 1500.0 });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn braces_bare_speaker_letters() {
        let cases = [
            ("thanks A", "thanks {A}"),
            ("B, idk", "{B}, idk"),
            ("@C did you see", "{C} did you see"),
            ("@A hi", "{A} hi"),
            ("a A grade", "a A grade"),
            ("A great talk", "A great talk"),
            ("same A!", "same {A}!"),
            ("{B} already", "{B} already"),
            ("ABC and BBQ", "ABC and BBQ"),
            ("Thanks   A", "Thanks {A}"),
            ("plan B", "plan {B}"),
        ];
        for (raw, want) in cases {
            assert_eq!(brace_names(raw), want, "{raw}");
        }
    }

    #[test]
    fn cleans_scenes() {
        let raw = json!({ "lines": [
            { "speaker": "A", "text": "look https://x.example/y   here" },
            { "speaker": "B", "text": "thanks A" },
            { "speaker": "Z", "text": "who am I" },
            { "speaker": "A", "text": "" },
            { "speaker": "B", "text": 3 },
            { "speaker": "A", "text": "ok" },
        ]});
        let s = clean_scene("t", &raw).unwrap();
        let texts: Vec<_> = s.lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(texts, ["look here", "thanks {A}", "ok"]);
        // One speaker, or too few lines: not a conversation.
        assert!(clean_scene("t", &json!({ "lines": [{ "speaker": "A", "text": "x" }, { "speaker": "A", "text": "y" }, { "speaker": "A", "text": "z" }] })).is_none());
        assert!(clean_scene("t", &json!({ "nope": 1 })).is_none());
    }

    #[test]
    fn renders_lines_with_names() {
        let cast: HashMap<String, Guest> =
            [("A", "Maya"), ("B", "Leo")].iter().map(|(k, n)| (k.to_string(), Guest { index: 0, name: n.to_string() })).collect();
        assert_eq!(render("nice one, {B}", "B", &cast), "nice one");
        assert_eq!(render("{B}: yes {A}", "B", &cast), "yes Maya");
        assert_eq!(render("hey {A}, {C} said hi", "B", &cast), "hey Maya, said hi");
    }
}
