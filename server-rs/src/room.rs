//! One room's state and rules: players, roles, chat, voice relay, reactions,
//! hands, polls, orbit mode, snapshot groups and the area of interest.
//!
//! A `Room` is a plain state machine. The runtime (registry.rs) owns one per room
//! in its own task, feeds it connections, frames and ticks, and gives it a `Peer`
//! per connection to send through. Time comes in as an argument (Unix ms), so
//! tests drive a room exactly.

use crate::aoi::{CELLS, cell_fully_in_view, cell_near, cell_of, cells_in_view, in_view};
use crate::audience::{MAX_REACTIONS_PER_SNAPSHOT, REACTION_BURST, REACTIONS_PER_SEC, hand_ticket};
use crate::constants::*;
use crate::orbit::{NO_SLOT, STAGE_SLOTS, free_slot, orbit_position};
use crate::poll::{POLL_COUNT_MS, clean_poll, js_slice, js_trim, poll_zone_at};
use crate::protocol::*;
use crate::space::{can_be_at, spawn_point};
use crate::stats::Stats;
use crate::ticket::TicketUser;
use bytes::Bytes;
use indexmap::{IndexMap, IndexSet};
use rand::RngExt;
use rustc_hash::{FxBuildHasher, FxHashMap, FxHashSet};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

/// Player ids and cells are small integers the room hands out itself: a fast
/// hash beats the default SipHash, which guards against keys an attacker picks.
type FxIndexMap<K, V> = IndexMap<K, V, FxBuildHasher>;
type FxIndexSet<K> = IndexSet<K, FxBuildHasher>;

/// Extra distance tolerated per move to absorb network jitter.
const MOVE_SLACK: f64 = 24.0;
const CHAT_BURST: usize = 5;
const CHAT_WINDOW_MS: f64 = 5_000.0;
/// Newcomers: spots tried for the emptiest one, between these distances from the sun.
const SPAWN_SAMPLES: usize = 24;
const SPAWN_MIN_R: f64 = 700.0;
const SPAWN_MAX_R: f64 = 2_800.0;
/// A player may ask "who" this often.
const WHO_MIN_MS: f64 = 250.0;
/// Fresh views sent per tick after a release (the rest follow on the next ticks).
const FRESH_VIEWS_PER_TICK: usize = 250;
/// Voice frames held for one tick at most (a tick normally carries 2-3 per speaker).
const MAX_PENDING_VOICE: usize = 200;
/// How long a signed-in host or speaker who left keeps the role for their account.
pub const SEAT_GRACE_MS: f64 = 10.0 * 60_000.0;

/// A connection's identity, unique per server.
pub type ConnId = u64;

/// What became of a frame handed to a peer.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Sent {
    /// Queued behind `depth` frames.
    Queued { depth: usize },
    /// The client is not keeping up: its outbox is full.
    Dropped,
}

/// What a room sent since it last reported, kept in the room (no shared
/// counters touched per frame) and handed to the server's stats once a second.
#[derive(Clone, Copy, Debug, Default)]
pub struct Tally {
    pub egress_bytes: u64,
    pub sends: u64,
    pub depth_sum: u64,
    pub dropped: u64,
}

/// Where a room sends a connection's frames.
pub trait Peer: Send + Sync {
    /// Queue a frame for the client (dropped when the client is not keeping up).
    fn send(&self, data: Bytes) -> Sent;
    /// Close the connection; the runtime then reports it closed.
    fn close(&self);
}

pub struct RoomOptions {
    /// Whether a key presented on join is this room's host key.
    pub is_host_key: Box<dyn Fn(&str) -> bool + Send>,
    /// Whether a /dev token unlocks developer commands.
    pub is_dev_token: Box<dyn Fn(&str) -> bool + Send>,
    /// The server's load in one line, for the host's /health.
    pub health: Option<Box<dyn Fn() -> String + Send>>,
    /// Where newcomers appear instead of the emptiest spot (tests that want players together).
    pub spawn: Option<Box<dyn FnMut() -> (f64, f64) + Send>>,
    /// Snapshots per second per player the overcharge allows.
    pub rate: u32,
    /// How long a seat outlives its holder's connection.
    pub seat_grace_ms: f64,
    pub stats: Option<Arc<Stats>>,
}

impl Default for RoomOptions {
    fn default() -> Self {
        RoomOptions {
            is_host_key: Box::new(|_| false),
            is_dev_token: Box::new(|_| false),
            health: None,
            spawn: None,
            rate: TICK_RATE,
            seat_grace_ms: SEAT_GRACE_MS,
            stats: None,
        }
    }
}

struct Player {
    id: u16,
    peer: Arc<dyn Peer>,
    /// Snapshot group (0 or 1).
    group: usize,
    /// Map cell the player views from (area of interest).
    cell: u16,
    /// Map cell the player is filed under in the room's grid.
    grid_cell: u16,
    name: String,
    appearance: u8,
    x: f64,
    y: f64,
    dir: Dir,
    moving: bool,
    role: Role,
    /// Raised hand ticket, or 0.
    hand: u32,
    last_move_at: f64,
    /// When the server last got the player's state; snapshots carry its age.
    moved_at: f64,
    chat_times: VecDeque<f64>,
    who_at: f64,
    react_budget: f64,
    react_at: f64,
    voice_budget: f64,
    voice_at: f64,
    /// Unlocked developer commands with /dev (until the socket closes).
    dev: bool,
    /// The signed-in account behind the player (from its ticket); never sent to anyone.
    account: Option<TicketUser>,
}

impl Player {
    fn state(&self) -> PlayerState {
        PlayerState { id: self.id, x: self.x, y: self.y, dir: self.dir, moving: self.moving }
    }
    fn info(&self) -> PlayerInfo {
        PlayerInfo {
            id: self.id,
            name: self.name.clone(),
            appearance: self.appearance,
            x: self.x,
            y: self.y,
            dir: self.dir,
            moving: self.moving,
            role: self.role,
            hand: self.hand,
        }
    }
}

/// Changes, voice, joins and leaves a snapshot group has not been sent yet.
#[derive(Default)]
struct Pending {
    changed: FxIndexSet<u16>,
    voice: Vec<VoiceFrame>,
    /// When the oldest frame in `voice` arrived.
    voice_since: f64,
    /// Players who joined (described as they are at flush time) and ids that left.
    joined: FxIndexSet<u16>,
    left: Vec<u16>,
    reactions: Vec<Reaction>,
    hands: FxIndexMap<u16, u32>,
    poll_counts: Option<Vec<u16>>,
    /// Orbit mode: seats given since the last snapshot.
    slots: FxIndexMap<u16, u16>,
}

/// A role an account holds in this room: `holder` is the player holding it now,
/// or None once it left (then the seat lasts until `until`).
#[derive(Clone, Debug, PartialEq)]
pub struct Seat {
    pub role: Role,
    pub holder: Option<u16>,
    pub until: f64,
    /// When the account took the seat, to find its latest room.
    pub since: f64,
}

struct OrbitMode {
    start: f64,
    slots: FxIndexMap<u16, u16>,
    /// Where each player was before the gather (or arrived meanwhile): the release sends them back.
    homes: FxHashMap<u16, (f64, f64, Dir)>,
}

/// A viewer filed under its cell, with what flush needs to send to it (no
/// lookup in `players` per viewer and snapshot).
struct Viewer {
    peer: Arc<dyn Peer>,
    group: usize,
}

struct Conn {
    peer: Arc<dyn Peer>,
    player: Option<u16>,
    account: Option<TicketUser>,
    reconnect: bool,
}

pub struct Room {
    opts: RoomOptions,
    /// The latest time handed in (Unix ms).
    now: f64,
    conns: FxHashMap<ConnId, Conn>,
    players: FxIndexMap<u16, Player>,
    /// Roles held by signed-in accounts (key: users.id).
    seats: HashMap<String, Seat>,
    chat: VecDeque<ChatMessage>,
    next_player_id: u32,
    next_chat_id: u32,
    /// Snapshot groups in use: 1 (everyone every tick) or 2 (alternate ticks).
    groups: u32,
    /// Room ticks per second; each group gets tick_hz / groups snapshots per second.
    tick_hz: u32,
    rate: u32,
    group_sizes: [usize; 2],
    ticks: u64,
    pending: [Pending; 2],
    /// The groups' pending sets differ (after a 2-group tick); they are flushed separately.
    diverged: bool,
    /// Players by the map cell they view from (indexed by cell): one snapshot per cell and group.
    viewers: Vec<FxIndexMap<u16, Viewer>>,
    /// Every player by map cell (indexed by cell, in no order), to find who is in view.
    grid: Vec<Vec<u16>>,
    /// Players still owed a fresh view after a release.
    fresh_views_due: FxIndexSet<u16>,
    poll: Option<Poll>,
    poll_counted_at: f64,
    /// Players who moved since the poll started: only they vote.
    poll_movers: FxHashSet<u16>,
    orbit: Option<OrbitMode>,
    /// Whether the room should tick (someone joined and a connection is open).
    pub ticking: bool,
    /// What it sent since the last report (see Tally).
    tally: std::cell::Cell<Tally>,
}

fn unknown_command(name: &str) -> String {
    format!("Unknown command /{name}. Type /help for the list.")
}

fn send(peer: &Arc<dyn Peer>, msg: &ServerMessage) {
    peer.send(encode_server(msg));
}

fn slot_list(slots: &FxIndexMap<u16, u16>) -> Vec<SlotChange> {
    slots.iter().map(|(&id, &slot)| SlotChange { id, slot }).collect()
}

/// Unix ms modulo 2^32, as times travel.
fn wire_time(ms: f64) -> u32 {
    (ms.max(0.0) as u64 % (1u64 << 32)) as u32
}

/// Commands a player may run, in /help order: name, help text (none keeps it out of /help).
const COMMANDS: [(&str, Option<&str>); 5] = [
    ("help", Some("this list")),
    ("ping", Some("round trip to the server")),
    ("health", Some("server load")),
    ("dev", None),
    ("host", Some("become the host")),
];

impl Room {
    pub fn new(opts: RoomOptions) -> Room {
        let rate = opts.rate;
        Room {
            opts,
            now: 0.0,
            conns: FxHashMap::default(),
            players: FxIndexMap::default(),
            seats: HashMap::new(),
            chat: VecDeque::new(),
            next_player_id: 1,
            next_chat_id: 1,
            groups: 1,
            tick_hz: rate,
            rate,
            group_sizes: [0, 0],
            ticks: 0,
            pending: [Pending::default(), Pending::default()],
            diverged: false,
            viewers: (0..CELLS).map(|_| FxIndexMap::default()).collect(),
            grid: vec![Vec::new(); CELLS],
            fresh_views_due: FxIndexSet::default(),
            poll: None,
            poll_counted_at: 0.0,
            poll_movers: FxHashSet::default(),
            orbit: None,
            ticking: false,
            tally: Default::default(),
        }
    }

    /// What the room sent since the last call.
    pub fn take_tally(&self) -> Tally {
        self.tally.take()
    }

    /// Send a frame to a player's peer, counting it.
    fn deliver(&self, peer: &Arc<dyn Peer>, data: &Bytes) {
        let mut t = self.tally.get();
        t.egress_bytes += data.len() as u64;
        t.sends += 1;
        match peer.send(data.clone()) {
            Sent::Queued { depth } => t.depth_sum += depth as u64,
            Sent::Dropped => t.dropped += 1,
        }
        self.tally.set(t);
    }

    /// Players in the room.
    pub fn player_count(&self) -> usize {
        self.players.len()
    }

    /// Room ticks per second (the runtime's tick period).
    pub fn tick_hz(&self) -> u32 {
        self.tick_hz
    }

    /// Snapshots per second each player receives.
    pub fn snapshot_hz(&self) -> u32 {
        self.tick_hz / self.groups
    }

    /// The overcharge changed the snapshot rate players may get.
    pub fn set_rate(&mut self, rate: u32) {
        self.rate = rate;
        self.apply_schedule(self.players.len());
    }

    /// The account behind a player, if signed in.
    pub fn account_of(&self, id: u16) -> Option<&TicketUser> {
        self.players.get(&id)?.account.as_ref()
    }

    /// The seat an account holds here (held now, or left within the grace).
    pub fn seat_of(&mut self, account_id: &str, now: f64) -> Option<Seat> {
        let seat = self.seats.get(account_id)?;
        if seat.holder.is_some() || seat.until > now {
            return Some(seat.clone());
        }
        self.seats.remove(account_id);
        None
    }

    /// A freshly upgraded connection; it becomes a player once it sends "join".
    /// `account` is the signed-in user from its ticket; `reconnect` when the client
    /// rejoins by itself after losing its connection.
    pub fn accept(&mut self, conn: ConnId, peer: Arc<dyn Peer>, account: Option<TicketUser>, reconnect: bool) {
        self.conns.insert(conn, Conn { peer, player: None, account, reconnect });
    }

    /// A binary frame from a connection.
    pub fn message(&mut self, conn: ConnId, data: &[u8], now: f64) {
        self.now = now;
        let Some(msg) = decode_client(data) else { return };
        let Some(c) = self.conns.get(&conn) else { return };
        let Some(id) = c.player else {
            if let ClientMessage::Join { name, appearance, host_key } = msg {
                let player = self.join(conn, &name, appearance, &host_key);
                if let Some(c) = self.conns.get_mut(&conn) {
                    c.player = player;
                }
            }
            return;
        };
        match msg {
            ClientMessage::Join { .. } => {}
            ClientMessage::Move { x, y, dir, moving } => self.handle_move(id, x, y, dir, moving),
            ClientMessage::Voice { seq, data } => self.handle_voice(id, seq, data),
            ClientMessage::Chat { text } => self.handle_chat(id, &text),
            ClientMessage::SetRole { id: target, role } => self.handle_set_role(id, target, role),
            ClientMessage::React { kind } => self.handle_react(id, kind),
            ClientMessage::Hand { id: target, up } => self.handle_hand(id, target, up),
            ClientMessage::PollStart { question, options } => self.handle_poll_start(id, &question, &options),
            ClientMessage::PollEnd => self.handle_poll_end(id),
            ClientMessage::Who { ids } => self.handle_who(id, &ids),
            ClientMessage::Gather => self.handle_gather(id),
            ClientMessage::Release => self.handle_release(id),
        }
    }

    /// A connection closed. True when the room has no connection left.
    pub fn close(&mut self, conn: ConnId, now: f64) -> bool {
        self.now = now;
        if let Some(Conn { player: Some(id), .. }) = self.conns.remove(&conn) {
            self.leave(id);
        }
        if self.conns.is_empty() {
            self.ticking = false;
        }
        self.conns.is_empty()
    }

    pub fn connections(&self) -> usize {
        self.conns.len()
    }

    // ------------------------------------------------------------ joining

    fn join(&mut self, conn: ConnId, raw_name: &str, appearance: u8, host_key: &str) -> Option<u16> {
        let c = &self.conns[&conn];
        let (peer, account, reconnect) = (c.peer.clone(), c.account.clone(), c.reconnect);
        let name = js_slice(js_trim(raw_name), MAX_NAME_LENGTH).to_string();
        if name.is_empty() || appearance >= APPEARANCE_COUNT {
            send(&peer, &ServerMessage::Error { message: "Invalid name or appearance.".into() });
            peer.close();
            return None;
        }
        let id = self.next_local_id();
        let now = self.now;

        // The host key makes this player the host (the sun); a signed-in account
        // gets back the seat it held here (another device, a reconnect), and its
        // other connection gives the role up, as with the host key.
        let is_host = !host_key.is_empty() && (self.opts.is_host_key)(host_key);
        let mut role = if is_host { Role::Host } else { Role::Guest };
        if let (Some(acc), Role::Guest) = (&account, role) {
            // A client rejoining by itself (a laptop waking up) leaves alone a seat
            // its account now holds on another device; the person joining asks for it.
            let found = self.seat_of(&acc.id, now);
            if let Some(seat) = found.filter(|s| !(reconnect && s.holder.is_some())) {
                self.release_account(&acc.id);
                if seat.role == Role::Host {
                    role = Role::Host;
                } else if self.speaker_count() < MAX_SPEAKERS {
                    role = Role::Speaker;
                }
            }
        }
        if role == Role::Host {
            self.dethrone_hosts(id);
        }

        // The host sits in the sun; others appear where the room is emptiest.
        let (x, y) = if role == Role::Host { WORLD_CENTER } else { self.spawn_for(id) };
        // Newcomers fill the smaller snapshot group.
        let group = if self.group_sizes[0] <= self.group_sizes[1] { 0 } else { 1 };
        let mut player = Player {
            id,
            peer: peer.clone(),
            group,
            cell: cell_of(x, y),
            grid_cell: u16::MAX,
            name,
            appearance,
            x,
            y,
            dir: Dir::South,
            moving: false,
            role,
            hand: 0,
            last_move_at: now,
            moved_at: now,
            chat_times: VecDeque::new(),
            who_at: f64::NEG_INFINITY,
            react_budget: REACTION_BURST,
            react_at: now,
            voice_budget: VOICE_BYTES_PER_SEC,
            voice_at: now,
            dev: false,
            account,
        };

        // Arriving during an orbit: straight to a seat.
        if role != Role::Host {
            if let Some(orbit) = self.orbit.as_mut() {
                let slot = orbit.slots.get(&id).copied();
                seat_player(orbit, &mut self.pending, &mut player, slot, now);
            }
        }
        // Others hear about a change of snapshot rate before the newcomer's welcome carries it.
        self.apply_schedule(self.players.len() + 1);
        let mut players: Vec<PlayerInfo> = self.players.values().map(Player::info).collect();
        players.push(player.info());
        send(
            &peer,
            &ServerMessage::Welcome {
                self_id: id,
                players,
                chat: self.chat.iter().cloned().collect(),
                snapshot_hz: self.snapshot_hz() as u8,
                poll: self.poll.clone(),
                orbit: self.orbit_wire(),
            },
        );
        self.queue_joined(id);
        let cell = player.cell;
        self.players.insert(id, player);
        self.file(id);
        self.group_sizes[group] += 1;
        self.view_from(id, cell);
        self.remember(id);
        self.ticking = true;
        if let Some(stats) = &self.opts.stats {
            stats.players.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        Some(id)
    }

    /// Ids: a per-room counter that skips ids still in use.
    fn next_local_id(&mut self) -> u16 {
        loop {
            if self.next_player_id > 0xffff {
                self.next_player_id = 1;
            }
            let id = self.next_player_id as u16;
            self.next_player_id += 1;
            if !self.players.contains_key(&id) {
                return id;
            }
        }
    }

    /// Newcomers go where the room is emptiest, to spread players over the map:
    /// of SPAWN_SAMPLES random spots in the bright part of the world, the one
    /// with the fewest players in view.
    fn spawn_for(&mut self, id: u16) -> (f64, f64) {
        if let Some(spawn) = self.opts.spawn.as_mut() {
            return spawn();
        }
        let mut rng = rand::rng();
        let mut best = None;
        let mut fewest = usize::MAX;
        for _ in 0..SPAWN_SAMPLES {
            let angle = rng.random::<f64>() * std::f64::consts::TAU;
            // Uniform over the ring's area.
            let r = (SPAWN_MIN_R.powi(2) + rng.random::<f64>() * (SPAWN_MAX_R.powi(2) - SPAWN_MIN_R.powi(2))).sqrt();
            let x = quantize(WORLD_CENTER.0 + angle.cos() * r);
            let y = quantize(WORLD_CENTER.1 + angle.sin() * r);
            if !can_be_at(x, y) {
                continue;
            }
            let here = cell_of(x, y);
            let mut around = 0;
            for cell in cells_in_view(here) {
                let set = &self.grid[*cell as usize];
                around += set.iter().filter(|q| **q != id && self.players.get(*q).is_some_and(|q| in_view(q.x, q.y, here))).count();
                if around >= fewest {
                    break;
                }
            }
            if around < fewest {
                fewest = around;
                best = Some((x, y));
                if around == 0 {
                    break;
                }
            }
        }
        best.unwrap_or_else(|| {
            let others: Vec<_> = self.players.values().filter(|p| p.id != id && p.role != Role::Host).map(|p| (p.x, p.y)).collect();
            spawn_point(&others)
        })
    }

    fn leave(&mut self, id: u16) {
        let Some(p) = self.players.get(&id) else { return };
        // The seat waits a while for its account to come back.
        if let Some(acc) = &p.account {
            if let Some(seat) = self.seats.get_mut(&acc.id).filter(|s| s.holder == Some(id)) {
                seat.holder = None;
                seat.until = self.now + self.opts.seat_grace_ms;
            }
        }
        self.unfile(id);
        self.remove_viewer(id);
        let p = self.players.shift_remove(&id).expect("present");
        self.group_sizes[p.group] -= 1;
        self.fresh_views_due.shift_remove(&id);
        self.forget(id);
        self.queue_left(id);
        self.poll_movers.remove(&id);
        if let Some(o) = self.orbit.as_mut() {
            o.slots.shift_remove(&id);
        }
        self.apply_schedule(self.players.len());
        if let Some(stats) = &self.opts.stats {
            stats.players.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// Groups and tick rate for `count` players: two groups from
    /// SNAPSHOT_GROUPS_AT (back to one below SNAPSHOT_GROUPS_OFF_BELOW), ticking
    /// groups x the per-player rate. Players hear about a change of their rate.
    fn apply_schedule(&mut self, count: usize) {
        let groups = if self.groups == 1 {
            if count >= SNAPSHOT_GROUPS_AT { 2 } else { 1 }
        } else if count < SNAPSHOT_GROUPS_OFF_BELOW {
            1
        } else {
            2
        };
        let per_player = if count >= OVERCHARGE_FORCE_AT { self.rate.min(TICK_RATE / 2) } else { self.rate };
        let before = self.snapshot_hz();
        self.groups = groups;
        self.tick_hz = per_player * groups;
        if self.snapshot_hz() != before {
            self.broadcast(&ServerMessage::Rate { snapshot_hz: self.snapshot_hz() as u8 });
        }
    }

    // ------------------------------------------------------------ pending changes

    /// Joins and leaves go out with each group's next snapshot. The newcomer gets
    /// its own join too; clients ignore players they already have.
    fn queue_joined(&mut self, id: u16) {
        for g in &mut self.pending {
            g.joined.insert(id);
        }
    }

    /// A join this group has not been told about yet cancels out instead.
    fn queue_left(&mut self, id: u16) {
        for g in &mut self.pending {
            if !g.joined.shift_remove(&id) {
                g.left.push(id);
            }
        }
    }

    fn mark_changed(&mut self, id: u16) {
        for g in &mut self.pending {
            g.changed.insert(id);
        }
    }

    fn forget(&mut self, id: u16) {
        for g in &mut self.pending {
            g.changed.shift_remove(&id);
        }
    }

    fn queue_hand(&mut self, id: u16, hand: u32) {
        for g in &mut self.pending {
            g.hands.insert(id, hand);
        }
    }

    fn queue_reaction(&mut self, r: Reaction) {
        for g in &mut self.pending {
            if g.reactions.len() < MAX_REACTIONS_PER_SNAPSHOT {
                g.reactions.push(r);
            }
        }
    }

    fn queue_voice(&mut self, frame: VoiceFrame) {
        for g in &mut self.pending {
            if g.voice.len() >= MAX_PENDING_VOICE {
                continue;
            }
            if g.voice.is_empty() {
                g.voice_since = self.now;
            }
            g.voice.push(frame.clone());
        }
    }

    // ------------------------------------------------------------ seats and roles

    /// Records a player's role as its account's seat (or drops it, for a guest).
    fn remember(&mut self, id: u16) {
        let p = &self.players[&id];
        let (role, account) = (p.role, p.account.as_ref().map(|a| a.id.clone()));
        if role == Role::Host {
            self.forget_host_seats(account.as_deref());
        }
        let Some(account) = account else { return };
        if role == Role::Guest {
            if self.seats.get(&account).is_some_and(|s| s.holder == Some(id)) {
                self.seats.remove(&account);
            }
            return;
        }
        self.seats.insert(account, Seat { role, holder: Some(id), until: f64::INFINITY, since: self.now });
    }

    /// Someone else is the host now: no other account may come back as host.
    fn forget_host_seats(&mut self, except: Option<&str>) {
        self.seats.retain(|id, seat| seat.role != Role::Host || Some(id.as_str()) == except);
    }

    /// The account joins from another connection: this one gives its role up.
    fn release_account(&mut self, account_id: &str) {
        let holders: Vec<(u16, Role)> = self
            .players
            .values()
            .filter(|p| p.role != Role::Guest && p.account.as_ref().is_some_and(|a| a.id == account_id))
            .map(|p| (p.id, p.role))
            .collect();
        for (id, was) in holders {
            self.apply_role(id, Role::Guest);
            // A former host's client explains it already ("The host moved to another device").
            if was == Role::Speaker {
                let msg = ServerMessage::Error { message: "You are speaking from another device now; this one is a guest.".into() };
                send(&self.players[&id].peer, &msg);
            }
        }
    }

    /// Only one host at a time: whoever presented the key last wins (e.g. a second tab).
    fn dethrone_hosts(&mut self, new_host: u16) {
        let hosts: Vec<u16> = self.players.values().filter(|p| p.role == Role::Host && p.id != new_host).map(|p| p.id).collect();
        for id in hosts {
            self.apply_role(id, Role::Guest);
        }
    }

    fn speaker_count(&self) -> usize {
        self.players.values().filter(|p| p.role == Role::Speaker).count()
    }

    fn handle_set_role(&mut self, requester: u16, target: u16, role: Role) {
        if self.players[&requester].role != Role::Host {
            self.error_to(requester, "Only the host can choose speakers.");
            return;
        }
        let Some(t) = self.players.get(&target) else { return };
        if t.role == Role::Host || t.role == role {
            return;
        }
        if role == Role::Speaker && self.speaker_count() >= MAX_SPEAKERS {
            self.error_to(requester, &format!("There can be at most {MAX_SPEAKERS} speakers."));
            return;
        }
        self.apply_role(target, role);
    }

    /// Change a player's role and tell everyone.
    fn apply_role(&mut self, id: u16, role: Role) {
        let now = self.now;
        let p = &self.players[&id];
        if p.role == role {
            return;
        }
        let was_host = p.role == Role::Host;
        self.players[&id].role = role;
        self.remember(id);
        if let Some(orbit) = self.orbit.as_mut() {
            // In orbit: the host goes to the sun, a new speaker to the stage, a guest to the rings.
            if role == Role::Host {
                if orbit.slots.shift_remove(&id).is_some() {
                    queue_slot(&mut self.pending, id, NO_SLOT);
                }
            } else {
                let on_stage = orbit.slots.get(&id).copied().unwrap_or(NO_SLOT) < STAGE_SLOTS;
                if was_host || (role == Role::Speaker) != on_stage {
                    let p = self.players.get_mut(&id).expect("present");
                    seat_player(orbit, &mut self.pending, p, None, now);
                }
            }
        } else if was_host || role == Role::Host {
            // A former host leaves the sun for a spot among the others; a new one goes to it.
            let (x, y) = if role == Role::Host { WORLD_CENTER } else { self.spawn_for(id) };
            let p = self.players.get_mut(&id).expect("present");
            p.x = x;
            p.y = y;
            p.last_move_at = now;
            p.moved_at = now;
            send(&p.peer, &ServerMessage::Correction { x, y });
            self.mark_changed(id);
            self.file(id);
            self.move_viewer(id, true);
        }
        self.broadcast(&ServerMessage::Role { id, role });
        // Invited to speak (or made host): the hand did its job.
        if role != Role::Guest {
            self.set_hand(id, 0);
        }
    }

    // ------------------------------------------------------------ who

    /// A client saw players in snapshots it never got the join of (frames were
    /// dropped to it): tell it who they are, and which of them are gone.
    fn handle_who(&mut self, id: u16, ids: &[u16]) {
        let now = self.now;
        let p = self.players.get_mut(&id).expect("present");
        if now - p.who_at < WHO_MIN_MS {
            return;
        }
        p.who_at = now;
        let mut seen = FxHashSet::default();
        let (mut players, mut missing) = (Vec::new(), Vec::new());
        for &q in ids.iter().filter(|q| seen.insert(**q)) {
            match self.players.get(&q) {
                Some(q) => players.push(q.info()),
                None => missing.push(q),
            }
        }
        send(&self.players[&id].peer, &ServerMessage::Players { players, missing });
    }

    // ------------------------------------------------------------ orbit mode

    /// The host gathers everyone around the sun: speakers on the stage, guests on the rings.
    fn handle_gather(&mut self, requester: u16) {
        if self.players[&requester].role != Role::Host {
            self.error_to(requester, "Only the host can gather everyone.");
            return;
        }
        if self.orbit.is_some() {
            return;
        }
        // A poll needs people to fly to an answer; gathering ends it.
        if let Some(poll) = &self.poll {
            let counts = self.count_votes(poll.options.len());
            let final_poll = Poll { open: false, counts, ..poll.clone() };
            self.end_poll(final_poll);
        }
        let mut slots = FxIndexMap::default();
        let (mut stage, mut ring) = (0u16, STAGE_SLOTS);
        for p in self.players.values().filter(|p| p.role != Role::Host) {
            let slot = if p.role == Role::Speaker && stage < STAGE_SLOTS {
                stage += 1;
                stage - 1
            } else {
                ring += 1;
                ring - 1
            };
            slots.insert(p.id, slot);
        }
        let homes = slots.keys().map(|id| (*id, (self.players[id].x, self.players[id].y, self.players[id].dir))).collect();
        self.orbit = Some(OrbitMode { start: self.now, slots, homes });
        // Fresh views still owed from a release just before: the seats replace them.
        self.fresh_views_due.clear();
        for g in &mut self.pending {
            g.slots.clear();
        }
        let o = self.orbit_wire().expect("orbit");
        self.broadcast(&ServerMessage::Orbit { active: true, seed: 0, start: o.start, now: o.now, slots: o.slots });
    }

    /// Everyone goes back to where they were before the gather (newcomers to where
    /// they arrived). Each player gets a fresh view of who is around its spot;
    /// clients play the teleports in the order `seed` gives.
    fn handle_release(&mut self, requester: u16) {
        if self.players[&requester].role != Role::Host {
            return;
        }
        let Some(orbit) = self.orbit.take() else { return };
        let at = self.now;
        let seed: u32 = rand::rng().random();
        for (&id, &slot) in &orbit.slots {
            let Some(p) = self.players.get_mut(&id) else { continue };
            let home = orbit.homes.get(&id).copied().unwrap_or_else(|| orbit_position(slot, (at - orbit.start) / 1000.0));
            p.x = quantize(home.0);
            p.y = quantize(home.1);
            p.dir = home.2;
            p.moving = false;
            p.last_move_at = at;
            p.moved_at = at;
            self.file(id);
            self.move_viewer(id, false);
        }
        for g in &mut self.pending {
            g.slots.clear();
        }
        self.broadcast(&ServerMessage::Orbit { active: false, seed, start: wire_time(orbit.start), now: wire_time(at), slots: vec![] });
        // Everyone needs a whole new view; a few ticks apart they are done long
        // before clients use them (the first players reappear about a second in).
        self.fresh_views_due = self.players.keys().copied().collect();
        self.send_fresh_views();
    }

    /// Up to FRESH_VIEWS_PER_TICK of the fresh views still due: for each cell,
    /// everyone in view of it and the host and speakers wherever they are, encoded
    /// once and sent to all the players due there.
    fn send_fresh_views(&mut self) {
        if self.fresh_views_due.is_empty() {
            return;
        }
        let mut by_cell: FxIndexMap<u16, Vec<u16>> = FxIndexMap::default();
        let take = self.fresh_views_due.len().min(FRESH_VIEWS_PER_TICK);
        for id in self.fresh_views_due.drain(..take) {
            if let Some(p) = self.players.get(&id) {
                by_cell.entry(p.cell).or_default().push(id);
            }
        }
        let stage: Vec<PlayerState> = self.players.values().filter(|q| q.role != Role::Guest).map(Player::state).collect();
        for (cell, due) in by_cell {
            let mut players = stage.clone();
            for near in cells_in_view(cell) {
                for q in &self.grid[*near as usize] {
                    let q = &self.players[q];
                    if q.role == Role::Guest && in_view(q.x, q.y, cell) {
                        players.push(q.state());
                    }
                }
            }
            let data = encode_server(&ServerMessage::View { from: FRESH_VIEW, to: cell, players });
            for id in due {
                self.deliver(&self.players[&id].peer, &data);
            }
        }
    }

    /// The orbit as clients get it: start and our clock now (both modulo 2^32), and every seat.
    fn orbit_wire(&self) -> Option<OrbitState> {
        let o = self.orbit.as_ref()?;
        Some(OrbitState { start: wire_time(o.start), now: wire_time(self.now), slots: slot_list(&o.slots) })
    }

    // ------------------------------------------------------------ reactions, hands, polls

    fn handle_react(&mut self, id: u16, kind: u8) {
        let now = self.now;
        let p = self.players.get_mut(&id).expect("present");
        p.react_budget = REACTION_BURST.min(p.react_budget + (now - p.react_at) / 1000.0 * REACTIONS_PER_SEC);
        p.react_at = now;
        if p.react_budget < 1.0 {
            return;
        }
        p.react_budget -= 1.0;
        self.queue_reaction(Reaction { id, kind });
    }

    /// Guests raise and lower their own hand; the host may lower anyone's.
    fn handle_hand(&mut self, requester: u16, target: u16, up: bool) {
        let me = &self.players[&requester];
        if target == requester {
            if up && me.role != Role::Guest {
                return;
            }
            if up != (me.hand != 0) {
                self.set_hand(requester, if up { hand_ticket(self.now) } else { 0 });
            }
            return;
        }
        if up || me.role != Role::Host {
            return;
        }
        if self.players.get(&target).is_some_and(|t| t.hand != 0) {
            self.set_hand(target, 0);
        }
    }

    /// Change a player's hand; everyone hears with the next snapshot.
    fn set_hand(&mut self, id: u16, hand: u32) {
        let p = self.players.get_mut(&id).expect("present");
        if p.hand == hand {
            return;
        }
        p.hand = hand;
        self.queue_hand(id, hand);
    }

    fn handle_poll_start(&mut self, requester: u16, question: &str, options: &[String]) {
        if self.players[&requester].role != Role::Host {
            return self.error_to(requester, "Only the host can start a poll.");
        }
        if self.orbit.is_some() {
            return self.error_to(requester, "Polls are off while everyone is gathered.");
        }
        let Some((question, options)) = clean_poll(question, options) else {
            return self.error_to(requester, "A poll needs a question and 2 to 4 answers.");
        };
        // A new poll replaces any open one; counts start from where everyone is now.
        self.poll_movers.clear();
        let counts = self.count_votes(options.len());
        let poll = Poll { id: rand::rng().random(), question, options, open: true, counts };
        self.poll = Some(poll.clone());
        self.poll_counted_at = self.now;
        for g in &mut self.pending {
            g.poll_counts = None;
        }
        self.broadcast(&ServerMessage::Poll { poll });
    }

    fn handle_poll_end(&mut self, requester: u16) {
        if self.players[&requester].role != Role::Host {
            return;
        }
        let Some(poll) = &self.poll else { return };
        let counts = self.count_votes(poll.options.len());
        let final_poll = Poll { open: false, counts, ..poll.clone() };
        self.end_poll(final_poll);
    }

    fn end_poll(&mut self, final_poll: Poll) {
        self.poll = None;
        self.poll_movers.clear();
        for g in &mut self.pending {
            g.poll_counts = None;
        }
        self.broadcast(&ServerMessage::Poll { poll: final_poll });
    }

    /// Votes are positions: everyone who flew since the poll started, by the answer planet they are in.
    fn count_votes(&self, options: usize) -> Vec<u16> {
        let mut counts = vec![0u16; options];
        for id in &self.poll_movers {
            let Some(p) = self.players.get(id).filter(|p| p.role != Role::Host) else { continue };
            if let Some(zone) = poll_zone_at(p.x, p.y, options) {
                counts[zone] += 1;
            }
        }
        counts
    }

    fn recount_poll(&mut self, now: f64) {
        let Some(poll) = &self.poll else { return };
        if now - self.poll_counted_at < POLL_COUNT_MS {
            return;
        }
        self.poll_counted_at = now;
        let counts = self.count_votes(poll.options.len());
        if counts == poll.counts {
            return;
        }
        self.poll.as_mut().expect("open").counts = counts.clone();
        for g in &mut self.pending {
            g.poll_counts = Some(counts.clone());
        }
    }

    // ------------------------------------------------------------ voice, chat, moves

    fn handle_voice(&mut self, id: u16, seq: u16, data: Bytes) {
        let now = self.now;
        let p = self.players.get_mut(&id).expect("present");
        if !p.role.can_speak() || data.is_empty() || data.len() > MAX_VOICE_FRAME_BYTES {
            return;
        }
        p.voice_budget = VOICE_BYTES_PER_SEC.min(p.voice_budget + (now - p.voice_at) / 1000.0 * VOICE_BYTES_PER_SEC);
        p.voice_at = now;
        if p.voice_budget < data.len() as f64 {
            return;
        }
        p.voice_budget -= data.len() as f64;
        self.queue_voice(VoiceFrame { id, seq, data });
    }

    fn handle_chat(&mut self, id: u16, raw: &str) {
        let text = js_slice(js_trim(raw), MAX_CHAT_LENGTH).to_string();
        if text.is_empty() {
            return;
        }
        let now = self.now;
        let p = self.players.get_mut(&id).expect("present");
        while p.chat_times.front().is_some_and(|t| now - t >= CHAT_WINDOW_MS) {
            p.chat_times.pop_front();
        }
        if p.chat_times.len() >= CHAT_BURST {
            return self.error_to(id, "You are sending messages too fast.");
        }
        p.chat_times.push_back(now);
        if text.starts_with('/') {
            return self.handle_command(id, &text);
        }
        let message = ChatMessage { id: self.next_chat_id % 0x100_0000, player_id: id, name: p.name.clone(), text, ts: now };
        self.next_chat_id += 1;
        self.chat.push_back(message.clone());
        if self.chat.len() > CHAT_HISTORY_SIZE {
            self.chat.pop_front();
        }
        self.broadcast(&ServerMessage::Chat { message });
    }

    fn command_allowed(&self, p: &Player, name: &str) -> bool {
        match name {
            "health" => p.role == Role::Host || p.dev,
            "host" => p.dev,
            _ => true,
        }
    }

    /// A chat line starting with "/": answered to the sender alone, never broadcast.
    fn handle_command(&mut self, id: u16, text: &str) {
        let rest = &text[1..];
        let split = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let (name, args) = (&rest[..split], rest[split..].trim_start());
        let key = name.to_lowercase();
        let p = &self.players[&id];
        let answer = match COMMANDS.iter().find(|(n, _)| *n == key) {
            None => Some(unknown_command(name)),
            Some(_) if !self.command_allowed(p, &key) => {
                Some(if key == "health" { "Only the host can see the server's health.".into() } else { unknown_command(name) })
            }
            Some(_) => self.run_command(id, &key, args),
        };
        if let Some(text) = answer {
            send(&self.players[&id].peer, &ServerMessage::Notice { text });
        }
    }

    /// The answer, or None when what happened speaks for itself (a role change).
    fn run_command(&mut self, id: u16, name: &str, args: &str) -> Option<String> {
        let p = &self.players[&id];
        match name {
            "help" => {
                let list: Vec<String> = COMMANDS
                    .iter()
                    .filter_map(|(n, help)| help.filter(|_| self.command_allowed(p, n)).map(|h| format!("/{n} ({h})")))
                    .collect();
                Some(format!("Commands: {}.", list.join(", ")))
            }
            "ping" => Some(PONG.into()),
            "health" => Some(self.opts.health.as_ref().map_or_else(|| "Server health is not available here.".into(), |h| h())),
            // Developers: /dev <token> (DEV_TOKEN) unlocks the commands below.
            "dev" => {
                if p.dev {
                    return Some("Developer commands are unlocked already.".into());
                }
                if !(self.opts.is_dev_token)(args) {
                    return Some(unknown_command("dev"));
                }
                self.players[&id].dev = true;
                Some("Developer commands unlocked. Type /help for the list.".into())
            }
            "host" => {
                if p.role == Role::Host {
                    return Some("You are the host already.".into());
                }
                self.dethrone_hosts(id);
                // Everyone hears of the role change; this player sees "You are the host now."
                self.apply_role(id, Role::Host);
                None
            }
            _ => Some(unknown_command(name)),
        }
    }

    fn handle_move(&mut self, id: u16, x: f64, y: f64, dir: Dir, moving: bool) {
        let now = self.now;
        let p = self.players.get_mut(&id).expect("present");
        // The sun does not move; gathered, everyone follows their orbit.
        if p.role == Role::Host || self.orbit.is_some() {
            return;
        }
        let elapsed = ((now - p.last_move_at) / 1000.0).clamp(0.0, 1.0);
        let max_distance = MOVE_SPEED * elapsed + MOVE_SLACK;
        let (dx, dy) = (x - p.x, y - p.y);
        if dx * dx + dy * dy > max_distance * max_distance || !can_be_at(x, y) {
            send(&p.peer, &ServerMessage::Correction { x: p.x, y: p.y });
            return;
        }
        p.x = x;
        p.y = y;
        p.dir = dir;
        p.moving = moving;
        p.last_move_at = now;
        p.moved_at = now;
        self.file(id);
        self.mark_changed(id);
        self.move_viewer(id, true);
        if self.poll.is_some() {
            self.poll_movers.insert(id);
        }
    }

    // ------------------------------------------------------------ area of interest

    /// File the player under the grid cell of its position.
    fn file(&mut self, id: u16) {
        let p = &self.players[&id];
        let cell = cell_of(p.x, p.y);
        if cell == p.grid_cell {
            return;
        }
        self.unfile(id);
        self.players[&id].grid_cell = cell;
        self.grid[cell as usize].push(id);
    }

    fn unfile(&mut self, id: u16) {
        let cell = self.players[&id].grid_cell as usize;
        // Not filed yet: grid_cell is still u16::MAX.
        if let Some(set) = self.grid.get_mut(cell)
            && let Some(i) = set.iter().position(|&q| q == id)
        {
            set.swap_remove(i);
        }
    }

    fn view_from(&mut self, id: u16, cell: u16) {
        let p = &self.players[&id];
        let viewer = Viewer { peer: p.peer.clone(), group: p.group };
        self.viewers[cell as usize].insert(id, viewer);
    }

    fn remove_viewer(&mut self, id: u16) {
        let cell = self.players[&id].cell;
        self.viewers[cell as usize].shift_remove(&id);
    }

    /// A player moved: entering another cell it switches snapshots and gets
    /// everyone in the part of the map that just came into view, idle players
    /// included. `tell` false: the client already knows who is around (a release).
    fn move_viewer(&mut self, id: u16, tell: bool) {
        let p = &self.players[&id];
        let (cell, from) = (cell_of(p.x, p.y), p.cell);
        if cell == from {
            return;
        }
        self.remove_viewer(id);
        self.players[&id].cell = cell;
        self.view_from(id, cell);
        if !tell {
            return;
        }
        let mut players = Vec::new();
        for &near in cells_in_view(cell) {
            // Cells the old view covered entirely hold nobody new.
            if cell_fully_in_view(near, from) {
                continue;
            }
            for q in &self.grid[near as usize] {
                let q = &self.players[q];
                if q.id != id && in_view(q.x, q.y, cell) && !in_view(q.x, q.y, from) {
                    players.push(q.state());
                }
            }
        }
        send(&self.players[&id].peer, &ServerMessage::View { from, to: cell, players });
    }

    // ------------------------------------------------------------ ticks

    /// Send only the players that changed; idle players cost nothing. Voice rides
    /// the snapshot when there is one; in a room where nobody moves it waits up to
    /// VOICE_FLUSH_MS and goes out alone. Big rooms use two snapshot groups served
    /// on alternate ticks; a group's snapshot holds everything since its last one.
    pub fn tick(&mut self, now: f64) {
        let started = std::time::Instant::now();
        self.now = now;
        self.ticks += 1;
        self.recount_poll(now);
        self.send_fresh_views();
        let sent = if self.groups == 2 {
            self.diverged = true;
            self.flush(&[(self.ticks % 2) as usize], now)
        } else if self.diverged {
            // Just back to one group: each group still has its own backlog.
            self.diverged = false;
            let a = self.flush(&[0], now);
            self.flush(&[1], now) || a
        } else {
            self.flush(&[0, 1], now)
        };
        if sent {
            if let Some(stats) = &self.opts.stats {
                stats.record_tick(started.elapsed().as_secs_f64() * 1000.0);
            }
        }
    }

    /// Send groups whose pending state is identical (the first group's) their
    /// snapshots: one per map cell with viewers, holding the changed players in
    /// view of that cell, the host and speakers wherever they are, and the rest.
    fn flush(&mut self, groups: &[usize], now: f64) -> bool {
        let p = &self.pending[groups[0]];
        let period_ms = 1000.0 / self.snapshot_hz().max(1) as f64;
        let voice_due = !p.voice.is_empty() && (!p.changed.is_empty() || now - p.voice_since + period_ms >= VOICE_FLUSH_MS);
        let extras = !p.joined.is_empty()
            || !p.left.is_empty()
            || !p.reactions.is_empty()
            || !p.hands.is_empty()
            || p.poll_counts.is_some()
            || !p.slots.is_empty();
        if p.changed.is_empty() && !voice_due && !extras {
            return false;
        }
        let voice: &[VoiceFrame] = if voice_due { &p.voice } else { &[] };
        let joined: Vec<PlayerInfo> = p.joined.iter().filter_map(|id| self.players.get(id)).map(Player::info).collect();
        let hands: Vec<HandChange> = p.hands.iter().map(|(&id, &hand)| HandChange { id, hand }).collect();
        // Each part is encoded once and copied into the snapshots of every cell that sees it.
        let tail = snapshot_tail(&SnapshotTail {
            time: wire_time(now),
            voice,
            joined: &joined,
            left: &p.left,
            reactions: &p.reactions,
            hands: &hands,
            poll_counts: p.poll_counts.as_deref().unwrap_or(&[]),
            slots: &slot_list(&p.slots),
        });
        let has_voice = !voice.is_empty();

        // The host and speakers are always in view; everyone else by map cell.
        let mut stage = Vec::new();
        let mut by_cell: FxHashMap<u16, Vec<(f64, f64, [u8; SNAPSHOT_ENTRY_BYTES])>> = FxHashMap::default();
        for id in &p.changed {
            let Some(q) = self.players.get(id) else { continue };
            let entry = snapshot_entry(&q.state(), now - q.moved_at);
            if q.role != Role::Guest {
                stage.push(entry);
            } else {
                by_cell.entry(cell_of(q.x, q.y)).or_default().push((q.x, q.y, entry));
            }
        }

        let mut entries: Vec<&[u8]> = Vec::new();
        for (cell, viewers) in self.viewers.iter().enumerate() {
            if viewers.is_empty() {
                continue;
            }
            let cell = cell as u16;
            let mut counts = [0usize; 2];
            for v in viewers.values() {
                if groups.contains(&v.group) {
                    counts[v.group] += 1;
                }
            }
            if counts == [0, 0] {
                continue;
            }
            entries.clear();
            entries.extend(stage.iter().map(|e| e.as_slice()));
            // Walk whichever is shorter: the cells around this one, or the cells with movers.
            let near = cells_in_view(cell);
            if by_cell.len() < near.len() {
                for (&other, movers) in &by_cell {
                    if cell_near(cell, other) {
                        entries.extend(movers.iter().filter(|m| in_view(m.0, m.1, cell)).map(|m| m.2.as_slice()));
                    }
                }
            } else {
                for other in near {
                    if let Some(movers) = by_cell.get(other) {
                        entries.extend(movers.iter().filter(|m| in_view(m.0, m.1, cell)).map(|m| m.2.as_slice()));
                    }
                }
            }
            if entries.is_empty() && !has_voice && !extras {
                continue;
            }
            let data = assemble_snapshot(entries.iter().copied(), entries.len(), &tail);
            for v in viewers.values() {
                if groups.contains(&v.group) {
                    self.deliver(&v.peer, &data);
                }
            }
        }
        for &g in groups {
            let p = &mut self.pending[g];
            p.changed.clear();
            p.joined.clear();
            p.left.clear();
            p.reactions.clear();
            p.hands.clear();
            p.poll_counts = None;
            p.slots.clear();
            if voice_due {
                p.voice.clear();
            }
        }
        true
    }

    // ------------------------------------------------------------ sending

    fn error_to(&self, id: u16, message: &str) {
        send(&self.players[&id].peer, &ServerMessage::Error { message: message.into() });
    }

    /// Encode once, send to every player.
    fn broadcast(&self, msg: &ServerMessage) {
        if self.players.is_empty() {
            return;
        }
        let data = encode_server(msg);
        for p in self.players.values() {
            self.deliver(&p.peer, &data);
        }
    }
}

/// Give a player a seat (`slot`, or the best free one for its role).
fn seat_player(orbit: &mut OrbitMode, pending: &mut [Pending; 2], p: &mut Player, slot: Option<u16>, now: f64) {
    orbit.slots.shift_remove(&p.id);
    // A newcomer's home is where it arrived; a reseated player keeps its own.
    orbit.homes.entry(p.id).or_insert((p.x, p.y, p.dir));
    let seat = slot.unwrap_or_else(|| {
        let taken: FxHashSet<u16> = orbit.slots.values().copied().collect();
        free_slot(p.role == Role::Speaker, |s| taken.contains(&s))
    });
    orbit.slots.insert(p.id, seat);
    let (x, y, _) = orbit_position(seat, (now - orbit.start) / 1000.0);
    p.x = quantize(x);
    p.y = quantize(y);
    queue_slot(pending, p.id, seat);
}

fn queue_slot(pending: &mut [Pending; 2], id: u16, slot: u16) {
    for g in pending {
        g.slots.insert(id, slot);
    }
}

#[cfg(test)]
#[path = "room_tests.rs"]
mod tests;
