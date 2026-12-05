//! The bots: each a task that joins through /api/join like the web client,
//! walks within the world's real limits (sun and edge), sends positions at the
//! client rate, chats now and then, and rejoins by itself when its socket drops.
//! With --speakers each room also gets a host and speakers who hold a
//! conversation with real Opus frames (tools/voice/*.ogg).
//!
//! With --gather each room's host gathers everyone into orbit (and with
//! --release-every lets them go and gathers them again, over and over).
//!
//! Only a share of bots (--measure-share) times moves, snapshot gaps, chat and
//! voice; the rest only count frames, in place, which keeps bots cheap.

use crate::hist::Histogram;
use bytes::Bytes;
use daystar::constants::{APPEARANCE_COUNT, MOVE_SPEED, TICK_RATE};
use daystar::protocol::{
    ClientMessage, Dir, Role, SNAPSHOT_ENTRY_BYTES as ENTRY, ServerMessage, decode_server, encode_client, op, quantize,
};
use daystar::space::{can_be_at, constrain};
use rand::RngExt;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};
use crate::rawws::RawWs;

/// The client's voice frame length: frame k covers [epoch + 20k, epoch + 20(k+1)) ms.
pub const VOICE_FRAME_MS: f64 = 20.0;
/// Positions travel in quarter pixels.
const POSITION_SCALE: f64 = 4.0;
/// Average walk burst; idle stretches are sized so walking takes `ratio` of the time.
const WALK_MS: f64 = 3000.0;
/// A bot with no welcome this long after starting to connect closes and rejoins.
const JOIN_TIMEOUT: Duration = Duration::from_secs(15);
/// With --release-every: how long a host waits after a release before gathering again.
const REGATHER_MS: f64 = 5000.0;
/// A host does not repeat a gather or release sooner than this (its answer may be on the way).
const STEER_RETRY_MS: f64 = 2000.0;
/// After the players and the tick's time (UInt32) comes the voice count.
const VOICE_COUNT_AFTER_PLAYERS: usize = 4;

const DIRS: [(f64, f64, Dir); 8] = [
    (1.0, 0.0, Dir::East),
    (-1.0, 0.0, Dir::West),
    (0.0, 1.0, Dir::South),
    (0.0, -1.0, Dir::North),
    (0.707, 0.707, Dir::South),
    (-0.707, 0.707, Dir::South),
    (0.707, -0.707, Dir::North),
    (-0.707, -0.707, Dir::North),
];

fn random() -> f64 {
    rand::rng().random::<f64>()
}

fn walk_ms() -> f64 {
    WALK_MS * (1.0 / 3.0 + random() * 4.0 / 3.0) // 1-5 s
}

fn idle_ms(ratio: f64) -> f64 {
    WALK_MS * (1.0 - ratio) / ratio * (0.5 + random())
}

/// 0.5, 1, 2, 4 ... up to 30 s, with jitter so a crowd does not come back all at once.
fn backoff(attempt: u32) -> Duration {
    Duration::from_secs_f64((500.0 * 2f64.powi(attempt.min(10) as i32)).min(30_000.0) * (0.5 + random()) / 1000.0)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Part {
    Host,
    Speaker,
    Guest,
}

#[derive(Clone)]
pub struct Config {
    /// The server's HTTP bases (several addresses of one server): bot i uses the (i mod n)-th.
    pub base_urls: Vec<String>,
    /// --gather: ms after the host joins before it gathers everyone (orbit).
    pub gather_ms: Option<f64>,
    /// --release-every: ms in orbit before the host releases everyone.
    pub release_every_ms: Option<f64>,
    pub chat_every_ms: f64,
    pub moving_ratio: f64,
    /// Shared clock for voice (Unix ms at the start of the run): frame k is sent
    /// with seq = k & 0xffff, like the client's mic-time seq, so any bot can tell
    /// when a frame was spoken.
    pub voice_epoch: f64,
    pub measure_every: usize,
}

/// What the bots saw since the last row.
#[derive(Default)]
pub struct Window {
    pub snapshots: u64,
    pub bytes_in: u64,
    pub bytes_out: u64,
    pub corrections: u64,
    pub closes: u64,
    pub errors: u64,
    pub rejoins: u64,
    pub voice_rx: u64,
    /// Voice frames of other speakers (people, e.g. you hosting) received by measured bots.
    pub other_voice: u64,
    /// Unexpected socket closes by WebSocket close code (1006: dropped without a close frame; "timeout": no welcome in time).
    pub close_codes: HashMap<String, u64>,
    pub gaps: Histogram,
    pub chat: Histogram,
    /// Move sent -> own position seen in a snapshot.
    pub moves: Histogram,
    /// Connecting -> welcome, every bot's every join (orbit seats newcomers).
    pub joins: Histogram,
    /// Frame spoken (end of its 20 ms) -> received by a bot, through the server.
    pub voice: Histogram,
    /// Voice frames sent by the talkers, per room.
    pub voice_sent: HashMap<String, u64>,
    pub joined: usize,
    pub measured_in: usize,
    /// Lowest snapshot rate the server announced to a bot (Hz), 0 if none yet.
    pub snapshot_hz: u8,
}

#[derive(Default)]
struct Counters {
    snapshots: AtomicU64,
    bytes_in: AtomicU64,
    bytes_out: AtomicU64,
    corrections: AtomicU64,
    closes: AtomicU64,
    errors: AtomicU64,
    rejoins: AtomicU64,
    voice_rx: AtomicU64,
    other_voice: AtomicU64,
}

#[derive(Default)]
struct Measured {
    close_codes: HashMap<String, u64>,
    gaps: Histogram,
    chat: Histogram,
    moves: Histogram,
    joins: Histogram,
    voice: Histogram,
    voice_sent: HashMap<String, u64>,
}

/// What other tasks need from a bot: whether it is in, as whom, and its socket's outbox.
struct Live {
    joined: bool,
    id: u16,
    role: Role,
    out: Option<mpsc::UnboundedSender<Bytes>>,
    chat_sent_at: f64,
    snapshot_hz: u8,
    /// When it last got a welcome (ms).
    joined_at: f64,
    /// The room is in orbit, as of the last ORBIT frame, and since when (ms).
    orbiting: bool,
    orbit_since: f64,
    /// A host's last gather or release (ms).
    steered_at: f64,
}

impl Default for Live {
    fn default() -> Live {
        Live {
            joined: false,
            id: 0,
            role: Role::Guest,
            out: None,
            chat_sent_at: 0.0,
            snapshot_hz: 0,
            joined_at: 0.0,
            orbiting: false,
            orbit_since: 0.0,
            steered_at: 0.0,
        }
    }
}

pub struct Bot {
    room: String,
    /// Which of the server's addresses it connects to.
    base: usize,
    name: String,
    part: Part,
    host_key: String,
    /// Talkers: which voice sample, and the next packet in it.
    voice: usize,
    voice_pos: AtomicU64,
    measured: bool,
    live: Mutex<Live>,
}

/// One room's conversation: one talker at a time in turns of 2-6 s with short
/// pauses, and now and then a second one cutting in for a moment.
#[derive(Default)]
struct Conversation {
    talkers: Vec<Arc<Bot>>,
    current: usize,
    speak_from: f64,
    turn_until: f64,
    overlap: Option<(usize, f64, f64)>,
    /// Last voice frame index handled (frames are numbered from the shared epoch).
    last_frame: i64,
}

impl Conversation {
    /// Who talks during the frame ending at `t` (ms).
    fn talkers_at(&mut self, t: f64) -> Vec<usize> {
        let n = self.talkers.len();
        let other = |from: usize| (from + 1 + rand::rng().random_range(0..n - 1)) % n;
        if t >= self.turn_until {
            if n > 1 {
                self.current = other(self.current);
            }
            self.speak_from = t + 300.0 + random() * 700.0;
            let turn = 2000.0 + random() * 4000.0;
            self.turn_until = self.speak_from + turn;
            self.overlap = None;
            if n > 1 && random() < 0.25 {
                let from = self.speak_from + random() * (turn - 1000.0).max(0.0);
                self.overlap = Some((other(self.current), from, from + 800.0 + random() * 1200.0));
            }
        }
        let mut out = Vec::new();
        if t >= self.speak_from {
            out.push(self.current);
        }
        if let Some((who, from, until)) = self.overlap
            && t >= from
            && t < until
        {
            out.push(who);
        }
        out
    }
}

/// Voice frames of the samples, loaded once when needed.
fn voice_samples() -> &'static Vec<Vec<Bytes>> {
    static SAMPLES: OnceLock<Vec<Vec<Bytes>>> = OnceLock::new();
    SAMPLES.get_or_init(|| {
        (0..3)
            .map(|n| crate::ogg::read_opus_packets(&crate::root().join(format!("tools/voice/speaker-{n}.ogg"))).expect("voice samples in tools/voice"))
            .collect()
    })
}

/// The crowd: every bot, the rooms' conversations, and what they measured.
pub struct Crowd {
    cfg: Config,
    http: reqwest::Client,
    counters: Counters,
    measured: Mutex<Measured>,
    bots: RwLock<Vec<Arc<Bot>>>,
    conversations: Mutex<HashMap<String, Conversation>>,
    /// Ids of the talkers that are in, for measured bots to know whose voice they can time.
    talkers: RwLock<HashSet<u16>>,
    stop: watch::Receiver<bool>,
    started: Instant,
}

impl Crowd {
    pub fn start(cfg: Config, stop: watch::Receiver<bool>) -> Arc<Crowd> {
        let crowd = Arc::new(Crowd {
            cfg,
            http: reqwest::Client::builder().timeout(Duration::from_secs(20)).build().expect("http client"),
            counters: Counters::default(),
            measured: Mutex::new(Measured::default()),
            bots: RwLock::new(Vec::new()),
            conversations: Mutex::new(HashMap::new()),
            talkers: RwLock::new(HashSet::new()),
            stop,
            started: Instant::now(),
        });
        tokio::spawn(crowd.clone().speak());
        if crowd.cfg.gather_ms.is_some() {
            tokio::spawn(crowd.clone().steer());
        }
        crowd
    }

    fn stopped(&self) -> bool {
        *self.stop.borrow()
    }

    /// Bot `index` (the next number) joins `room`; talkers (host, speakers) join its conversation.
    pub fn add(self: &Arc<Self>, index: usize, room: &str, name: &str, part: Part, host_key: &str, voice: usize) {
        let bot = Arc::new(Bot {
            room: room.into(),
            base: index % self.cfg.base_urls.len(),
            name: name.into(),
            part,
            host_key: host_key.into(),
            voice,
            voice_pos: AtomicU64::new(rand::rng().random_range(0..200)),
            measured: index % self.cfg.measure_every == 0,
            live: Mutex::new(Live::default()),
        });
        {
            // Bots are numbered in the order they are added.
            let mut bots = self.bots.write().unwrap();
            debug_assert_eq!(bots.len(), index);
            bots.push(bot.clone());
        }
        if part != Part::Guest {
            let mut convs = self.conversations.lock().unwrap();
            let c = convs.entry(room.into()).or_insert_with(|| Conversation { last_frame: -1, ..Default::default() });
            // The host talks first.
            if part == Part::Host { c.talkers.insert(0, bot.clone()) } else { c.talkers.push(bot.clone()) }
        }
        tokio::spawn(self.clone().run(bot));
    }

    /// --chat-source ai: the director's line for bot `index`.
    pub fn say(&self, index: usize, text: &str) {
        let Some(bot) = self.bots.read().unwrap().get(index).cloned() else { return };
        let mut live = bot.live.lock().unwrap();
        if !live.joined {
            return;
        }
        let frame = encode_client(&ClientMessage::Chat { text: text.into() });
        if let Some(out) = &live.out
            && out.send(frame.clone()).is_ok()
        {
            live.chat_sent_at = crate::now_ms();
            self.counters.bytes_out.fetch_add(frame.len() as u64, Relaxed);
        }
    }

    /// What happened since the last call; also refreshes who the talkers are.
    pub fn take_window(&self) -> Window {
        let c = &self.counters;
        let take = |a: &AtomicU64| a.swap(0, Relaxed);
        let mut m = self.measured.lock().unwrap();
        let mut w = Window {
            snapshots: take(&c.snapshots),
            bytes_in: take(&c.bytes_in),
            bytes_out: take(&c.bytes_out),
            corrections: take(&c.corrections),
            closes: take(&c.closes),
            errors: take(&c.errors),
            rejoins: take(&c.rejoins),
            voice_rx: take(&c.voice_rx),
            other_voice: take(&c.other_voice),
            close_codes: std::mem::take(&mut m.close_codes),
            gaps: m.gaps.take(),
            chat: m.chat.take(),
            moves: m.moves.take(),
            joins: m.joins.take(),
            voice: m.voice.take(),
            voice_sent: std::mem::take(&mut m.voice_sent),
            ..Default::default()
        };
        drop(m);
        let mut talkers = HashSet::new();
        for bot in self.bots.read().unwrap().iter() {
            let live = bot.live.lock().unwrap();
            if !live.joined {
                continue;
            }
            w.joined += 1;
            w.measured_in += usize::from(bot.measured);
            if live.snapshot_hz > 0 && (w.snapshot_hz == 0 || live.snapshot_hz < w.snapshot_hz) {
                w.snapshot_hz = live.snapshot_hz;
            }
            if bot.part != Part::Guest {
                talkers.insert(live.id);
            }
        }
        *self.talkers.write().unwrap() = talkers;
        w
    }

    /// Like the web client: ask the server where to connect, until it answers
    /// (backing off up to 30 s): bots come back by themselves after the server
    /// restarts or the network drops. None once the run stops.
    async fn place(&self, bot: &Bot) -> Option<String> {
        let (room, base_url) = (&bot.room, &self.cfg.base_urls[bot.base]);
        let mut attempt = 0;
        loop {
            if self.stopped() {
                return None;
            }
            let res = self.http.post(format!("{base_url}/api/join")).json(&serde_json::json!({ "room": room })).send().await;
            if let Ok(res) = res
                && res.status().is_success()
                && let Ok(body) = res.json::<serde_json::Value>().await
                && let Some(ws_url) = body["wsUrl"].as_str()
            {
                if !ws_url.starts_with('/') {
                    return Some(ws_url.to_string());
                }
                let base = url::Url::parse(base_url).ok()?;
                let scheme = if base.scheme() == "https" { "wss" } else { "ws" };
                let host = base.host_str().unwrap_or("");
                return Some(format!("{scheme}://{}{ws_url}", base.port().map_or(host.to_string(), |p| format!("{host}:{p}"))));
            }
            if attempt >= 2 {
                self.counters.errors.fetch_add(1, Relaxed);
            }
            let mut stop = self.stop.clone();
            let _ = tokio::time::timeout(backoff(attempt), stop.changed()).await;
            attempt += 1;
        }
    }

    /// The bot's life: join, play until the socket drops, rejoin after a pause
    /// that grows while the server stays unreachable.
    async fn run(self: Arc<Self>, bot: Arc<Bot>) {
        let mut walk = Walk::new(&bot, &self.cfg);
        let mut retries = 0u32;
        let mut first = true;
        while let Some(url) = self.place(&bot).await {
            if !first {
                self.counters.rejoins.fetch_add(1, Relaxed);
            }
            first = false;
            let closed = self.session(&bot, &url, &mut walk, &mut retries).await;
            {
                let mut live = bot.live.lock().unwrap();
                live.joined = false;
                live.out = None;
            }
            let Some(code) = closed else { return };
            self.counters.closes.fetch_add(1, Relaxed);
            *self.measured.lock().unwrap().close_codes.entry(code).or_default() += 1;
            let pause = if retries == 0 { Duration::from_secs_f64(random()) } else { backoff(retries) };
            retries += 1;
            let mut stop = self.stop.clone();
            if tokio::time::timeout(pause, stop.changed()).await.is_ok() && self.stopped() {
                return;
            }
        }
    }

    /// One socket, until it closes: how it closed (a close code, "1006" when
    /// dropped, "timeout" with no welcome in time), or None when the run stopped.
    async fn session(&self, bot: &Arc<Bot>, url: &str, walk: &mut Walk, retries: &mut u32) -> Option<String> {
        let join_by = tokio::time::Instant::now() + JOIN_TIMEOUT;
        walk.connecting = Some(Instant::now());
        let mut stop = self.stop.clone();
        let connected = tokio::select! {
            c = tokio::time::timeout_at(join_by, RawWs::connect(url)) => c,
            _ = stop.changed() => return None,
        };
        let mut ws = match connected {
            Ok(Ok(ws)) => ws,
            Ok(Err(_)) => {
                self.counters.errors.fetch_add(1, Relaxed);
                return Some("1006".into());
            }
            Err(_) => return Some("timeout".into()),
        };
        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Bytes>();
        bot.live.lock().unwrap().out = Some(out_tx.clone());
        let join = encode_client(&ClientMessage::Join { name: bot.name.clone(), appearance: walk.appearance, host_key: bot.host_key.clone() });
        self.counters.bytes_out.fetch_add(join.len() as u64, Relaxed);
        if ws.send(&join).await.is_err() {
            return Some("1006".into());
        }
        walk.pending.clear();
        walk.last_snapshot = None;
        // Each bot sends once per tick, at its own phase so the crowd does not send in
        // bursts; a bot with nothing to send sleeps until it has (see Walk::idle_until).
        let period = Duration::from_secs_f64(1.0 / TICK_RATE as f64);
        let mut next_tick = tokio::time::Instant::now() + period.mul_f64(random());
        // Made once, not on every turn of the loop: a crowd's timers add up.
        let tick_timer = tokio::time::sleep_until(next_tick);
        let join_timer = tokio::time::sleep_until(join_by);
        let stopped = stop.changed();
        tokio::pin!(tick_timer, join_timer, stopped);
        loop {
            let joined = bot.live.lock().unwrap().joined;
            tokio::select! {
                read = ws.fill() => {
                    if read.is_err() {
                        return Some("1006".into());
                    }
                    let drained = ws.drain(|data| self.receive(bot, walk, data, retries));
                    // Pongs (and the reply to a close) go out right away.
                    let flushed = ws.flush().await;
                    if let Err(code) = drained {
                        return Some(code);
                    }
                    if flushed.is_err() {
                        return Some("1006".into());
                    }
                }
                Some(frame) = out_rx.recv() => {
                    // Voice and the host's commands, with whatever else is waiting.
                    ws.queue(&frame);
                    while let Ok(more) = out_rx.try_recv() {
                        ws.queue(&more);
                    }
                    if ws.flush().await.is_err() {
                        return Some("1006".into());
                    }
                }
                _ = &mut tick_timer, if joined => {
                    let now = crate::now_ms();
                    for frame in walk.tick(bot, &self.cfg, now) {
                        self.counters.bytes_out.fetch_add(frame.len() as u64, Relaxed);
                        ws.queue(&frame);
                    }
                    if ws.flush().await.is_err() {
                        return Some("1006".into());
                    }
                    // The next tick on this bot's own grid, at or after it has something to do.
                    let idle = Duration::from_secs_f64((walk.idle_until(now) - now).max(0.0) / 1000.0);
                    next_tick += period * (1 + (idle.as_secs_f64() / period.as_secs_f64()).floor() as u32);
                    let late = tokio::time::Instant::now();
                    if next_tick < late {
                        next_tick = late + period;
                    }
                    tick_timer.as_mut().reset(next_tick);
                }
                _ = &mut join_timer, if !joined => return Some("timeout".into()),
                _ = &mut stopped => {
                    ws.close().await;
                    return None;
                }
            }
        }
    }

    /// One server frame.
    fn receive(&self, bot: &Arc<Bot>, walk: &mut Walk, b: &[u8], retries: &mut u32) {
        let c = &self.counters;
        c.bytes_in.fetch_add(b.len() as u64, Relaxed);
        let Some(&opcode) = b.first() else { return };
        // Snapshots are only scanned, never decoded, to keep bots cheap.
        if opcode == op::SNAPSHOT {
            c.snapshots.fetch_add(1, Relaxed);
            let count = u16_at(b, 1).unwrap_or(0) as usize;
            let voice_at = 3 + count * ENTRY + VOICE_COUNT_AFTER_PLAYERS;
            c.voice_rx.fetch_add(b.get(voice_at).copied().unwrap_or(0) as u64, Relaxed);
            if bot.measured {
                self.measure_snapshot(bot, walk, b, count, voice_at);
            }
            return;
        }
        match opcode {
            // Frequent and of no use to a bot.
            op::VIEW | op::PLAYER_JOINED | op::PLAYER_LEFT => {}
            op::WELCOME => {
                let Some(w) = read_welcome(b) else { return };
                walk.x = w.x;
                walk.y = w.y;
                // Joining a room in orbit: seated already, like the client.
                walk.orbiting = w.orbiting;
                if let Some(at) = walk.connecting.take() {
                    self.measured.lock().unwrap().joins.add(at.elapsed().as_secs_f64() * 1000.0);
                }
                {
                    let mut live = bot.live.lock().unwrap();
                    live.id = w.self_id;
                    live.role = w.role;
                    live.snapshot_hz = w.snapshot_hz;
                    live.joined = true;
                    live.joined_at = crate::now_ms();
                    if live.orbiting != w.orbiting {
                        live.orbiting = w.orbiting;
                        live.orbit_since = live.joined_at;
                    }
                }
                *retries = 0;
                if bot.part != Part::Guest {
                    self.promote_speakers(&bot.room);
                }
            }
            // Orbit on or off: only its first field (active) matters to a bot.
            op::ORBIT => {
                walk.orbiting = b.get(1) == Some(&1);
                // Only a host needs to know (to steer), and orbit frames are few.
                if bot.part == Part::Host {
                    let mut live = bot.live.lock().unwrap();
                    if live.orbiting != walk.orbiting {
                        live.orbiting = walk.orbiting;
                        live.orbit_since = crate::now_ms();
                    }
                }
                // The orbit's long silence is not a late snapshot.
                walk.last_snapshot = None;
                walk.pending.clear();
            }
            op::RATE | op::ROLE | op::SERVER_CHAT | op::CORRECTION => match decode_server(b) {
                Some(ServerMessage::Rate { snapshot_hz }) => bot.live.lock().unwrap().snapshot_hz = snapshot_hz,
                Some(ServerMessage::Role { id, role }) => {
                    let mine = {
                        let mut live = bot.live.lock().unwrap();
                        let mine = live.joined && live.id == id;
                        if mine {
                            live.role = role;
                        }
                        mine
                    };
                    if mine && bot.part != Part::Guest {
                        self.promote_speakers(&bot.room);
                    }
                }
                Some(ServerMessage::Chat { message }) => {
                    let mut live = bot.live.lock().unwrap();
                    if message.player_id == live.id && live.chat_sent_at > 0.0 {
                        self.measured.lock().unwrap().chat.add(crate::now_ms() - live.chat_sent_at);
                        live.chat_sent_at = 0.0;
                    }
                }
                Some(ServerMessage::Correction { x, y }) => {
                    walk.x = x;
                    walk.y = y;
                    c.corrections.fetch_add(1, Relaxed);
                }
                _ => {}
            },
            _ => {}
        }
    }

    fn measure_snapshot(&self, bot: &Bot, walk: &mut Walk, b: &[u8], count: usize, voice_at: usize) {
        let now = Instant::now();
        let mut m = self.measured.lock().unwrap();
        // In orbit snapshots only carry voice, batched by design: not a measure of lateness.
        if let Some(last) = walk.last_snapshot
            && !walk.orbiting
        {
            m.gaps.add(now.duration_since(last).as_secs_f64() * 1000.0);
        }
        walk.last_snapshot = Some(now);
        self.read_voice(&mut m, b, voice_at);
        if walk.pending.is_empty() {
            return;
        }
        let id = bot.live.lock().unwrap().id;
        let own = (0..count).map(|i| 3 + i * ENTRY).find(|&o| u16_at(b, o) == Some(id)).and_then(|o| Some((u16_at(b, o + 2)?, u16_at(b, o + 4)?)));
        if let Some((xw, yw)) = own
            && let Some(i) = walk.pending.iter().rposition(|p| p.0 == xw && p.1 == yw)
        {
            m.moves.add(now.duration_since(walk.pending[i].2).as_secs_f64() * 1000.0);
            walk.pending.drain(..=i);
        }
    }

    /// Voice frames in a raw snapshot: after the players and the time, a UInt8 count of {id, seq, len, data}.
    fn read_voice(&self, m: &mut Measured, b: &[u8], voice_at: usize) {
        let Some(&count) = b.get(voice_at) else { return };
        if count == 0 || self.cfg.voice_epoch == 0.0 {
            return;
        }
        let now = crate::now_ms();
        let current = ((now - self.cfg.voice_epoch) / VOICE_FRAME_MS).floor() as i64;
        let talkers = self.talkers.read().unwrap();
        let mut o = voice_at + 1;
        for _ in 0..count {
            let (Some(id), Some(seq), Some(len)) = (u16_at(b, o), u16_at(b, o + 2), u16_at(b, o + 4)) else { return };
            o += 6 + len as usize;
            // Only the load test's own talkers number frames from the epoch; a person's
            // client numbers them from its own clock, so their delay cannot be read here.
            if !talkers.contains(&id) {
                self.counters.other_voice.fetch_add(1, Relaxed);
                continue;
            }
            // Unwrap the 16-bit seq to the latest frame index with those low bits.
            let k = current - (((current & 0xffff) - seq as i64 + 0x10000) & 0xffff);
            m.voice.add(now - (self.cfg.voice_epoch + (k + 1) as f64 * VOICE_FRAME_MS));
        }
    }

    /// The room's host promotes its speakers (again, after one of them rejoined).
    fn promote_speakers(&self, room: &str) {
        let talkers = match self.conversations.lock().unwrap().get(room) {
            Some(c) => c.talkers.clone(),
            None => return,
        };
        let host_out = talkers.iter().find_map(|b| {
            let live = b.live.lock().unwrap();
            (b.part == Part::Host && live.joined && live.role == Role::Host).then(|| live.out.clone()).flatten()
        });
        let Some(out) = host_out else { return };
        for b in talkers.iter().filter(|b| b.part == Part::Speaker) {
            let live = b.live.lock().unwrap();
            if live.joined && live.role != Role::Speaker {
                let _ = out.send(encode_client(&ClientMessage::SetRole { id: live.id, role: Role::Speaker }));
            }
        }
    }

    /// --gather: twice a second, each room's host gathers everyone once it has
    /// been in long enough, and with --release-every releases them after a while
    /// in orbit (gathering again REGATHER_MS later).
    async fn steer(self: Arc<Self>) {
        let (Some(gather_ms), release_ms) = (self.cfg.gather_ms, self.cfg.release_every_ms) else { return };
        let mut every = tokio::time::interval(Duration::from_millis(500));
        let mut stop = self.stop.clone();
        loop {
            tokio::select! {
                _ = every.tick() => {}
                _ = stop.changed() => return,
            }
            let now = crate::now_ms();
            let hosts: Vec<Arc<Bot>> = self.conversations.lock().unwrap().values().filter_map(|c| c.talkers.first().filter(|b| b.part == Part::Host).cloned()).collect();
            for host in hosts {
                let mut live = host.live.lock().unwrap();
                if !live.joined || live.role != Role::Host || now - live.steered_at < STEER_RETRY_MS {
                    continue;
                }
                let msg = if !live.orbiting {
                    let ready = now - live.joined_at >= gather_ms && (live.orbit_since == 0.0 || now - live.orbit_since >= REGATHER_MS);
                    ready.then_some(ClientMessage::Gather)
                } else {
                    release_ms.filter(|r| now - live.orbit_since >= *r).map(|_| ClientMessage::Release)
                };
                if let (Some(msg), Some(out)) = (msg, live.out.as_ref()) {
                    let frame = encode_client(&msg);
                    self.counters.bytes_out.fetch_add(frame.len() as u64, Relaxed);
                    if out.send(frame).is_ok() {
                        live.steered_at = now;
                    }
                }
            }
        }
    }

    /// Every 20 ms: send the frames that just ended, for every room's current talkers.
    async fn speak(self: Arc<Self>) {
        let mut every = tokio::time::interval(Duration::from_millis(VOICE_FRAME_MS as u64));
        let mut stop = self.stop.clone();
        loop {
            tokio::select! {
                _ = every.tick() => {}
                _ = stop.changed() => return,
            }
            let epoch = self.cfg.voice_epoch;
            let ended = ((crate::now_ms() - epoch) / VOICE_FRAME_MS).floor() as i64 - 1;
            let mut sent: Vec<(String, u64, usize)> = Vec::new();
            for (room, c) in self.conversations.lock().unwrap().iter_mut() {
                // After a stall, skip ahead instead of sending a burst of old frames.
                c.last_frame = c.last_frame.max(ended - 10);
                for k in c.last_frame + 1..=ended {
                    for i in c.talkers_at(epoch + (k + 1) as f64 * VOICE_FRAME_MS) {
                        let bot = &c.talkers[i];
                        let live = bot.live.lock().unwrap();
                        let Some(out) = live.out.as_ref().filter(|_| live.joined && live.role != Role::Guest) else { continue };
                        let sample = &voice_samples()[bot.voice % 3];
                        let data = sample[bot.voice_pos.fetch_add(1, Relaxed) as usize % sample.len()].clone();
                        let frame = encode_client(&ClientMessage::Voice { seq: (k & 0xffff) as u16, data });
                        let len = frame.len();
                        if out.send(frame).is_ok() {
                            sent.push((room.clone(), 1, len));
                        }
                    }
                }
                c.last_frame = ended;
            }
            if !sent.is_empty() {
                let mut m = self.measured.lock().unwrap();
                for (room, n, len) in sent {
                    *m.voice_sent.entry(room).or_default() += n;
                    self.counters.bytes_out.fetch_add(len as u64, Relaxed);
                }
            }
        }
    }

    pub fn uptime(&self) -> Duration {
        self.started.elapsed()
    }
}

/// A bot's walk, kept across reconnects.
struct Walk {
    appearance: u8,
    x: f64,
    y: f64,
    heading: usize,
    next_turn: f64,
    next_chat: f64,
    last_line: &'static str,
    walking: bool,
    phase_until: f64,
    /// The host gathered everyone (orbit): stand still, like the client, until the release.
    orbiting: bool,
    /// When this socket started connecting, until its welcome.
    connecting: Option<Instant>,
    last_snapshot: Option<Instant>,
    /// Recently sent positions (wire units) awaiting their echo in a snapshot.
    pending: Vec<(u16, u16, Instant)>,
}

fn to_wire(v: f64) -> u16 {
    (v * POSITION_SCALE + 0.5).floor().clamp(0.0, u16::MAX as f64) as u16
}

impl Walk {
    fn new(bot: &Bot, cfg: &Config) -> Walk {
        let now = crate::now_ms();
        let ratio = cfg.moving_ratio;
        // Start at a random point of the walk/idle cycle so the room mixes both;
        // talkers stand still (the host cannot move anyway).
        let (walking, phase_until) = if bot.part != Part::Guest {
            (false, f64::INFINITY)
        } else if ratio <= 0.0 || ratio >= 1.0 {
            (ratio > 0.0, f64::INFINITY)
        } else {
            let walking = random() < ratio;
            (walking, now + random() * if walking { walk_ms() } else { idle_ms(ratio) })
        };
        Walk {
            appearance: rand::rng().random_range(0..APPEARANCE_COUNT),
            x: 0.0,
            y: 0.0,
            heading: rand::rng().random_range(0..DIRS.len()),
            next_turn: 0.0,
            next_chat: if cfg.chat_every_ms > 0.0 && bot.part == Part::Guest { now + random() * cfg.chat_every_ms } else { f64::INFINITY },
            last_line: "",
            walking,
            phase_until,
            orbiting: false,
            connecting: None,
            last_snapshot: None,
            pending: Vec::new(),
        }
    }

    /// One tick: the frames the bot sends (a chat line, a move).
    /// When the bot next has something to send (now while it walks): the end of
    /// its idle stretch or its next chat line, and at least once a second (orbit
    /// mode can end any time, and a welcome changes the walk).
    fn idle_until(&self, now: f64) -> f64 {
        if self.walking && !self.orbiting {
            return now;
        }
        let mut at = (now + 1000.0).min(self.next_chat);
        if !self.orbiting {
            at = at.min(self.phase_until);
        }
        at
    }

    fn tick(&mut self, bot: &Bot, cfg: &Config, now: f64) -> Vec<Bytes> {
        let mut out = Vec::new();
        if now >= self.next_chat {
            self.last_line = crate::crowd::chat_line(self.last_line);
            out.push(encode_client(&ClientMessage::Chat { text: self.last_line.into() }));
            bot.live.lock().unwrap().chat_sent_at = now;
            self.next_chat = now + cfg.chat_every_ms * (0.5 + random());
        }
        // In orbit the client sends no moves (the server would ignore them).
        if self.orbiting {
            return out;
        }
        if now >= self.phase_until {
            self.walking = !self.walking;
            self.phase_until = now + if self.walking { walk_ms() } else { idle_ms(cfg.moving_ratio) };
            if !self.walking {
                // Like the real client: one "stopped" update, then silence.
                out.push(encode_client(&ClientMessage::Move { x: self.x, y: self.y, dir: DIRS[self.heading].2, moving: false }));
            }
        }
        if !self.walking {
            return out;
        }
        if now >= self.next_turn {
            self.heading = rand::rng().random_range(0..DIRS.len());
            self.next_turn = now + 1000.0 + random() * 2000.0;
        }
        let (dx, dy, dir) = DIRS[self.heading];
        let step = MOVE_SPEED / TICK_RATE as f64;
        let (nx, ny) = constrain(self.x + dx * step, self.y + dy * step);
        let (qx, qy) = (quantize(nx), quantize(ny));
        let (nx, ny) = if can_be_at(qx, qy) { (qx, qy) } else { (self.x, self.y) };
        if (nx, ny) == (self.x, self.y) {
            self.next_turn = 0.0; // stuck: turn next tick
        }
        self.x = nx;
        self.y = ny;
        out.push(encode_client(&ClientMessage::Move { x: nx, y: ny, dir, moving: true }));
        if bot.measured {
            self.pending.push((to_wire(nx), to_wire(ny), Instant::now()));
            if self.pending.len() > 20 {
                self.pending.remove(0); // e.g. moves rejected by the server
            }
        }
        out
    }
}

fn u16_at(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes([*b.get(at)?, *b.get(at + 1)?]))
}

pub struct Welcome {
    pub self_id: u16,
    pub x: f64,
    pub y: f64,
    pub role: Role,
    pub snapshot_hz: u8,
    /// The room is in orbit (a newcomer is seated at once).
    pub orbiting: bool,
}

/// What a bot needs from "welcome" (its own entry, the snapshot rate) without
/// decoding the whole room: entries are id, x, y, motion, name, appearance, role,
/// hand; then the chat history, the rate, the poll if any, and whether the room
/// is in orbit.
pub fn read_welcome(b: &[u8]) -> Option<Welcome> {
    let self_id = u16_at(b, 1)?;
    let count = u16_at(b, 3)? as usize;
    let mut o = 5;
    let (mut x, mut y, mut role) = (0.0, 0.0, Role::Guest);
    for _ in 0..count {
        let id = u16_at(b, o)?;
        let name_end = o + 7 + 2 + u16_at(b, o + 7)? as usize;
        if id == self_id {
            x = u16_at(b, o + 2)? as f64 / POSITION_SCALE;
            y = u16_at(b, o + 4)? as f64 / POSITION_SCALE;
            role = Role::from_index(*b.get(name_end + 1)?).unwrap_or(Role::Guest);
        }
        o = name_end + 6; // appearance, role, hand
    }
    let chats = *b.get(o)?;
    o += 1;
    for _ in 0..chats {
        o += 6; // id, playerId
        o += 2 + u16_at(b, o)? as usize; // name
        o += 2 + u16_at(b, o)? as usize; // text
        o += 8; // ts
    }
    let snapshot_hz = *b.get(o)?;
    o += 1;
    if *b.get(o)? == 1 {
        o += 1 + 4; // flag, id
        o += 2 + u16_at(b, o)? as usize; // question
        let options = *b.get(o)?;
        o += 1;
        for _ in 0..options {
            o += 2 + u16_at(b, o)? as usize;
        }
        o += 1; // open
        o += 1 + 2 * *b.get(o)? as usize; // counts
    } else {
        o += 1;
    }
    Some(Welcome { self_id, x, y, role, snapshot_hz, orbiting: *b.get(o)? == 1 })
}

#[cfg(test)]
mod tests {
    use super::*;
    use daystar::protocol::{ChatMessage, PlayerInfo, encode_server};

    #[test]
    fn reads_its_own_entry_and_the_rate_from_welcome() {
        let player = |id: u16, x: f64, role: Role| PlayerInfo {
            id,
            name: format!("P{id}"),
            appearance: 3,
            x,
            y: 120.25,
            dir: Dir::East,
            moving: false,
            role,
            hand: 0,
        };
        let chat = ChatMessage { id: 1, player_id: 2, name: "Ana".into(), text: "hé 👋".into(), ts: 1.0 };
        let welcome = encode_server(&ServerMessage::Welcome {
            self_id: 7,
            players: vec![player(2, 10.0, Role::Host), player(7, 33.5, Role::Speaker)],
            chat: vec![chat],
            snapshot_hz: 10,
            poll: None,
            orbit: None,
        });
        let w = read_welcome(&welcome).unwrap();
        assert_eq!((w.self_id, w.x, w.y, w.role, w.snapshot_hz, w.orbiting), (7, 33.5, 120.25, Role::Speaker, 10, false));
        assert!(read_welcome(&welcome[..welcome.len() - 30]).is_none());
        // With a poll and an orbit.
        let welcome = encode_server(&ServerMessage::Welcome {
            self_id: 7,
            players: vec![player(7, 33.5, Role::Guest)],
            chat: vec![],
            snapshot_hz: 20,
            poll: Some(daystar::protocol::Poll { id: 3, question: "Lunch?".into(), options: vec!["Phở".into(), "Bún".into()], open: true, counts: vec![4, 1] }),
            orbit: Some(daystar::protocol::OrbitState { start: 1, now: 2, slots: vec![] }),
        });
        let w = read_welcome(&welcome).unwrap();
        assert_eq!((w.snapshot_hz, w.orbiting), (20, true));
    }

    #[test]
    fn conversations_take_turns() {
        let mut c = Conversation::default();
        let bot = |part| Arc::new(Bot {
            room: "r".into(),
            base: 0,
            name: "x".into(),
            part,
            host_key: String::new(),
            voice: 0,
            voice_pos: AtomicU64::new(0),
            measured: false,
            live: Mutex::new(Live::default()),
        });
        c.talkers = vec![bot(Part::Host), bot(Part::Speaker), bot(Part::Speaker)];
        let mut spoke = HashSet::new();
        for t in (0..60_000).step_by(20) {
            spoke.extend(c.talkers_at(t as f64));
        }
        assert_eq!(spoke.len(), 3);
    }
}
