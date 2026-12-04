//! The binary wire protocol. Every frame is one opcode byte, then the message's
//! fields in order, little-endian: strings and byte strings carry a UInt16 byte
//! length, lists a UInt8 or UInt16 count.
//!
//! This file is the protocol's source of truth. The browser client has its own
//! codec (shared/src/protocol.ts); `fixtures()` below is written to
//! shared/protocol.fixtures.json by `cargo test`, and the client's test suite
//! decodes and re-encodes every case there, so neither side can drift alone.
//!
//! The serde forms (tag `t`, camelCase fields, lowercase enums) are the client's
//! message objects, so a fixture is the same JSON on both sides.

use crate::audience::is_reaction_kind;
use crate::constants::APPEARANCE_COUNT;
use crate::poll::POLL_MAX_OPTIONS;
use bytes::Bytes;
use serde::{Deserialize, Serialize};

/// Positions travel as UInt16 in 1/POSITION_SCALE px steps (max 16383 px).
pub const POSITION_SCALE: f64 = 4.0;
/// `view.from` for a whole new view (after a release): anyone not listed is out of view.
pub const FRESH_VIEW: u16 = 0xffff;
/// At most this many ids per "who" (and players per answer).
pub const MAX_WHO_IDS: usize = 255;
/// Bytes of one player in a snapshot: id, x, y, motion, age.
pub const SNAPSHOT_ENTRY_BYTES: usize = 8;
/// Snapshot entries say how old their state is in ms, up to this.
pub const MAX_SNAPSHOT_AGE: f64 = 255.0;

/// JavaScript's Math.round (halves round up), so both ends land on the same grid.
pub fn js_round(v: f64) -> f64 {
    (v + 0.5).floor()
}

/// The wire grid the client snaps its own position to.
pub fn quantize(v: f64) -> f64 {
    js_round(v * POSITION_SCALE) / POSITION_SCALE
}

fn to_wire(v: f64) -> u16 {
    js_round(v * POSITION_SCALE).clamp(0.0, 65_535.0) as u16
}

fn from_wire(v: u16) -> f64 {
    v as f64 / POSITION_SCALE
}

// ------------------------------------------------------------------ types

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Dir {
    South = 0,
    West = 1,
    East = 2,
    North = 3,
}

impl Dir {
    fn from_bits(bits: u8) -> Dir {
        match bits & 3 {
            0 => Dir::South,
            1 => Dir::West,
            2 => Dir::East,
            _ => Dir::North,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Guest = 0,
    Speaker = 1,
    Host = 2,
}

impl Role {
    /// Only the host and speakers may send voice.
    pub fn can_speak(self) -> bool {
        self != Role::Guest
    }
    pub fn from_index(i: u8) -> Option<Role> {
        match i {
            0 => Some(Role::Guest),
            1 => Some(Role::Speaker),
            2 => Some(Role::Host),
            _ => None,
        }
    }
}

fn pack_motion(dir: Dir, moving: bool) -> u8 {
    dir as u8 | if moving { 4 } else { 0 }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PlayerState {
    pub id: u16,
    pub x: f64,
    pub y: f64,
    pub dir: Dir,
    pub moving: bool,
}

/// A player in a snapshot, and how long before the snapshot's tick the server
/// got that state (ms, capped at 255): clients place it at `time - age`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SnapshotPlayer {
    #[serde(flatten)]
    pub state: PlayerState,
    pub age: u8,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PlayerInfo {
    pub id: u16,
    pub name: String,
    pub appearance: u8,
    pub x: f64,
    pub y: f64,
    pub dir: Dir,
    pub moving: bool,
    pub role: Role,
    /// Raised hand: when it went up (see hand_ticket), or 0.
    pub hand: u32,
}

impl PlayerInfo {
    pub fn state(&self) -> PlayerState {
        PlayerState { id: self.id, x: self.x, y: self.y, dir: self.dir, moving: self.moving }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatMessage {
    pub id: u32,
    pub player_id: u16,
    pub name: String,
    pub text: String,
    /// Unix epoch milliseconds.
    pub ts: f64,
}

/// Byte strings as arrays of numbers in JSON (the client's Uint8Array).
mod byte_array {
    use bytes::Bytes;
    use serde::{Deserialize, Deserializer, Serializer};
    pub fn serialize<S: Serializer>(b: &Bytes, s: S) -> Result<S::Ok, S::Error> {
        s.collect_seq(b.iter())
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Bytes, D::Error> {
        Ok(Bytes::from(Vec::<u8>::deserialize(d)?))
    }
}

/// One Opus frame from a host or speaker.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VoiceFrame {
    /// The speaking player.
    pub id: u16,
    /// Per-speaker counter (wraps at 65536); gaps mean silence or dropped frames.
    pub seq: u16,
    #[serde(with = "byte_array")]
    pub data: Bytes,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Reaction {
    pub id: u16,
    pub kind: u8,
}

/// A player's hand changed: its new ticket, or 0 when lowered.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct HandChange {
    pub id: u16,
    pub hand: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Poll {
    pub id: u32,
    pub question: String,
    pub options: Vec<String>,
    /// False once the host ended it; `counts` are then the final result.
    pub open: bool,
    pub counts: Vec<u16>,
}

/// A player's seat in orbit mode; NO_SLOT for none.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct SlotChange {
    pub id: u16,
    pub slot: u16,
}

/// Orbit mode on the wire: when it started and the server's time now (both Unix
/// ms modulo 2^32), and every seat.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OrbitState {
    pub start: u32,
    pub now: u32,
    pub slots: Vec<SlotChange>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case", rename_all_fields = "camelCase")]
pub enum ClientMessage {
    /// `host_key` is empty for guests; the room's host key makes the sender the host.
    Join { name: String, appearance: u8, host_key: String },
    Chat { text: String },
    Move { x: f64, y: f64, dir: Dir, moving: bool },
    /// Host only: make a player a speaker or a guest again.
    SetRole { id: u16, role: Role },
    /// Host and speakers only: one encoded frame from the microphone.
    Voice {
        seq: u16,
        #[serde(with = "byte_array")]
        data: Bytes,
    },
    /// An emoji reaction (index into the reactions).
    React { kind: u8 },
    /// Raise or lower our own hand; the host may also lower anyone's.
    Hand { id: u16, up: bool },
    /// Host only: ask the room a question, answered by flying to a planet.
    PollStart { question: String, options: Vec<String> },
    /// Host only: close the poll and show the result.
    PollEnd,
    /// Players seen in snapshots whose join never arrived (dropped frames).
    Who { ids: Vec<u16> },
    /// Host only: gather everyone around the sun (orbit mode), or let them go.
    Gather,
    Release,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case", rename_all_fields = "camelCase")]
pub enum ServerMessage {
    /// `snapshot_hz`: how often this client gets snapshots.
    Welcome {
        self_id: u16,
        players: Vec<PlayerInfo>,
        chat: Vec<ChatMessage>,
        snapshot_hz: u8,
        poll: Option<Poll>,
        orbit: Option<OrbitState>,
    },
    PlayerJoined { player: PlayerInfo },
    PlayerLeft { id: u16 },
    Chat { message: ChatMessage },
    Correction { x: f64, y: f64 },
    Error { message: String },
    /// A line for the System tab, only to this player (e.g. a chat command's answer).
    Notice { text: String },
    /// Once per tick: players that changed, voice since the last one, who joined
    /// (full info) or left, reactions, hands, new poll counts and new seats.
    /// `time` is the server's clock at the tick (Unix ms modulo 2^32).
    Snapshot {
        time: u32,
        players: Vec<SnapshotPlayer>,
        voice: Vec<VoiceFrame>,
        joined: Vec<PlayerInfo>,
        left: Vec<u16>,
        reactions: Vec<Reaction>,
        hands: Vec<HandChange>,
        poll_counts: Vec<u16>,
        slots: Vec<SlotChange>,
    },
    Role { id: u16, role: Role },
    /// The room's snapshot rate changed.
    Rate { snapshot_hz: u8 },
    /// Area of interest: the view moved from map cell `from` to `to`; `players` is
    /// everyone in the part of the map that just came into view.
    View { from: u16, to: u16, players: Vec<PlayerState> },
    /// Reconnect elsewhere (kept in the protocol for a future cluster; not sent).
    Migrate,
    /// The host started a poll, or ended it (`open` false, with the final counts).
    Poll { poll: Poll },
    /// Answer to "who": the players the server has, and the ids it has not.
    Players { players: Vec<PlayerInfo>, missing: Vec<u16> },
    /// The host gathered everyone (`active`, with every seat) or let them go
    /// (`now` is the moment of release; `seed` orders the teleports).
    Orbit { active: bool, seed: u32, start: u32, now: u32, slots: Vec<SlotChange> },
}

pub mod op {
    // client -> server
    pub const JOIN: u8 = 1;
    pub const CHAT: u8 = 2;
    pub const MOVE: u8 = 3;
    pub const SET_ROLE: u8 = 4;
    pub const VOICE: u8 = 5;
    pub const REACT: u8 = 6;
    pub const HAND: u8 = 7;
    pub const POLL_START: u8 = 8;
    pub const POLL_END: u8 = 9;
    pub const WHO: u8 = 22;
    pub const GATHER: u8 = 24;
    pub const RELEASE: u8 = 25;
    // server -> client
    pub const WELCOME: u8 = 10;
    pub const PLAYER_JOINED: u8 = 11;
    pub const PLAYER_LEFT: u8 = 12;
    pub const SERVER_CHAT: u8 = 13;
    pub const CORRECTION: u8 = 14;
    pub const ERROR: u8 = 15;
    pub const SNAPSHOT: u8 = 16;
    pub const MIGRATE: u8 = 17;
    pub const ROLE: u8 = 18;
    pub const RATE: u8 = 19;
    pub const VIEW: u8 = 20;
    pub const POLL: u8 = 21;
    pub const PLAYERS: u8 = 23;
    pub const ORBIT: u8 = 26;
    pub const NOTICE: u8 = 27;
}

// ------------------------------------------------------------------ writing

/// A frame being written. Counts and lengths past their field's maximum are
/// cut to it (they cannot happen: ids, rooms and caps keep them small).
pub struct W(pub Vec<u8>);

impl W {
    pub fn new(op: u8, capacity: usize) -> W {
        let mut v = Vec::with_capacity(capacity + 1);
        v.push(op);
        W(v)
    }
    fn u8(&mut self, v: u8) -> &mut Self {
        self.0.push(v);
        self
    }
    fn u16(&mut self, v: u16) -> &mut Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    fn u32(&mut self, v: u32) -> &mut Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    fn f64(&mut self, v: f64) -> &mut Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    fn bytes(&mut self, b: &[u8]) -> &mut Self {
        let len = b.len().min(0xffff);
        self.u16(len as u16);
        self.0.extend_from_slice(&b[..len]);
        self
    }
    fn str(&mut self, s: &str) -> &mut Self {
        // Never cut inside a character.
        let mut end = s.len().min(0xffff);
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        self.bytes(&s.as_bytes()[..end])
    }
    fn count8(&mut self, n: usize) -> usize {
        let n = n.min(0xff);
        self.u8(n as u8);
        n
    }
    fn count16(&mut self, n: usize) -> usize {
        let n = n.min(0xffff);
        self.u16(n as u16);
        n
    }
    fn state(&mut self, p: &PlayerState) -> &mut Self {
        self.u16(p.id).u16(to_wire(p.x)).u16(to_wire(p.y)).u8(pack_motion(p.dir, p.moving))
    }
    fn info(&mut self, p: &PlayerInfo) -> &mut Self {
        self.u16(p.id).u16(to_wire(p.x)).u16(to_wire(p.y)).u8(pack_motion(p.dir, p.moving));
        self.str(&p.name).u8(p.appearance).u8(p.role as u8).u32(p.hand)
    }
    fn infos16(&mut self, list: &[PlayerInfo]) {
        let n = self.count16(list.len());
        list[..n].iter().for_each(|p| {
            self.info(p);
        });
    }
    fn chat(&mut self, c: &ChatMessage) -> &mut Self {
        self.u32(c.id).u16(c.player_id).str(&c.name).str(&c.text).f64(c.ts)
    }
    fn poll(&mut self, p: &Poll) {
        self.u32(p.id).str(&p.question);
        let n = self.count8(p.options.len());
        p.options[..n].iter().for_each(|o| {
            self.str(o);
        });
        self.u8(p.open as u8);
        self.u16s8(&p.counts);
    }
    fn u16s8(&mut self, list: &[u16]) {
        let n = self.count8(list.len());
        list[..n].iter().for_each(|&v| {
            self.u16(v);
        });
    }
    fn u16s16(&mut self, list: &[u16]) {
        let n = self.count16(list.len());
        list[..n].iter().for_each(|&v| {
            self.u16(v);
        });
    }
    fn slots(&mut self, list: &[SlotChange]) {
        let n = self.count16(list.len());
        list[..n].iter().for_each(|s| {
            self.u16(s.id).u16(s.slot);
        });
    }
    fn orbit(&mut self, start: u32, now: u32, slots: &[SlotChange]) {
        self.u32(start).u32(now).slots(slots);
    }
    pub fn done(self) -> Bytes {
        Bytes::from(self.0)
    }
}

pub fn encode_client(msg: &ClientMessage) -> Bytes {
    use ClientMessage as C;
    let mut w;
    match msg {
        C::Join { name, appearance, host_key } => {
            w = W::new(op::JOIN, 8 + name.len() + host_key.len());
            w.str(name).u8(*appearance).str(host_key);
        }
        C::Chat { text } => {
            w = W::new(op::CHAT, 2 + text.len());
            w.str(text);
        }
        C::Move { x, y, dir, moving } => {
            w = W::new(op::MOVE, 5);
            w.u16(to_wire(*x)).u16(to_wire(*y)).u8(pack_motion(*dir, *moving));
        }
        C::SetRole { id, role } => {
            w = W::new(op::SET_ROLE, 3);
            w.u16(*id).u8(*role as u8);
        }
        C::Voice { seq, data } => {
            w = W::new(op::VOICE, 4 + data.len());
            w.u16(*seq).bytes(data);
        }
        C::React { kind } => {
            w = W::new(op::REACT, 1);
            w.u8(*kind);
        }
        C::Hand { id, up } => {
            w = W::new(op::HAND, 3);
            w.u16(*id).u8(*up as u8);
        }
        C::PollStart { question, options } => {
            w = W::new(op::POLL_START, 64);
            w.str(question);
            let n = w.count8(options.len());
            options[..n].iter().for_each(|o| {
                w.str(o);
            });
        }
        C::PollEnd => w = W::new(op::POLL_END, 0),
        C::Who { ids } => {
            w = W::new(op::WHO, 1 + ids.len() * 2);
            w.u16s8(ids);
        }
        C::Gather => w = W::new(op::GATHER, 0),
        C::Release => w = W::new(op::RELEASE, 0),
    }
    w.done()
}

pub fn encode_server(msg: &ServerMessage) -> Bytes {
    use ServerMessage as S;
    let mut w;
    match msg {
        S::Welcome { self_id, players, chat, snapshot_hz, poll, orbit } => {
            w = W::new(op::WELCOME, 8 + players.len() * 28 + chat.len() * 64);
            w.u16(*self_id).infos16(players);
            let n = w.count8(chat.len());
            chat[..n].iter().for_each(|c| {
                w.chat(c);
            });
            w.u8(*snapshot_hz);
            w.u8(poll.is_some() as u8);
            if let Some(p) = poll {
                w.poll(p);
            }
            w.u8(orbit.is_some() as u8);
            if let Some(o) = orbit {
                w.orbit(o.start, o.now, &o.slots);
            }
        }
        S::PlayerJoined { player } => {
            w = W::new(op::PLAYER_JOINED, 32);
            w.info(player);
        }
        S::PlayerLeft { id } => {
            w = W::new(op::PLAYER_LEFT, 2);
            w.u16(*id);
        }
        S::Chat { message } => {
            w = W::new(op::SERVER_CHAT, 24 + message.name.len() + message.text.len());
            w.chat(message);
        }
        S::Correction { x, y } => {
            w = W::new(op::CORRECTION, 4);
            w.u16(to_wire(*x)).u16(to_wire(*y));
        }
        S::Error { message } => {
            w = W::new(op::ERROR, 2 + message.len());
            w.str(message);
        }
        S::Notice { text } => {
            w = W::new(op::NOTICE, 2 + text.len());
            w.str(text);
        }
        S::Snapshot { time, players, voice, joined, left, reactions, hands, poll_counts, slots } => {
            let entries: Vec<_> = players.iter().map(|p| snapshot_entry(&p.state, p.age as f64)).collect();
            let tail = snapshot_tail(&SnapshotTail {
                time: *time,
                voice,
                joined,
                left,
                reactions,
                hands,
                poll_counts,
                slots,
            });
            return assemble_snapshot(entries.iter().map(|e| e.as_slice()), entries.len(), &tail);
        }
        S::Role { id, role } => {
            w = W::new(op::ROLE, 3);
            w.u16(*id).u8(*role as u8);
        }
        S::Rate { snapshot_hz } => {
            w = W::new(op::RATE, 1);
            w.u8(*snapshot_hz);
        }
        S::View { from, to, players } => {
            w = W::new(op::VIEW, 6 + players.len() * 7);
            w.u16(*from).u16(*to);
            let n = w.count16(players.len());
            players[..n].iter().for_each(|p| {
                w.state(p);
            });
        }
        S::Migrate => w = W::new(op::MIGRATE, 0),
        S::Poll { poll } => {
            w = W::new(op::POLL, 64);
            w.u8(1);
            w.poll(poll);
        }
        S::Players { players, missing } => {
            w = W::new(op::PLAYERS, 2 + players.len() * 28 + missing.len() * 2);
            let n = w.count8(players.len());
            players[..n].iter().for_each(|p| {
                w.info(p);
            });
            w.u16s8(missing);
        }
        S::Orbit { active, seed, start, now, slots } => {
            w = W::new(op::ORBIT, 15 + slots.len() * 4);
            w.u8(*active as u8).u32(*seed);
            w.orbit(*start, *now, slots);
        }
    }
    w.done()
}

// ------------------------------------------------------------ snapshots by parts

/// One player's snapshot entry, encoded once per tick and copied into the
/// snapshot of every map cell that sees the player; `age` in ms.
pub fn snapshot_entry(p: &PlayerState, age: f64) -> [u8; SNAPSHOT_ENTRY_BYTES] {
    let (id, x, y) = (p.id.to_le_bytes(), to_wire(p.x).to_le_bytes(), to_wire(p.y).to_le_bytes());
    let age = js_round(age).clamp(0.0, MAX_SNAPSHOT_AGE) as u8;
    [id[0], id[1], x[0], x[1], y[0], y[1], pack_motion(p.dir, p.moving), age]
}

/// Everything after the players in a snapshot; the same for every cell.
pub struct SnapshotTail<'a> {
    pub time: u32,
    pub voice: &'a [VoiceFrame],
    pub joined: &'a [PlayerInfo],
    pub left: &'a [u16],
    pub reactions: &'a [Reaction],
    pub hands: &'a [HandChange],
    pub poll_counts: &'a [u16],
    pub slots: &'a [SlotChange],
}

pub fn snapshot_tail(t: &SnapshotTail) -> Vec<u8> {
    let cap = 16
        + t.voice.iter().map(|f| 6 + f.data.len()).sum::<usize>()
        + t.joined.len() * 28
        + t.left.len() * 2
        + t.reactions.len() * 3
        + t.hands.len() * 6
        + t.slots.len() * 4;
    let mut w = W(Vec::with_capacity(cap));
    w.u32(t.time);
    let n = w.count8(t.voice.len());
    t.voice[..n].iter().for_each(|f| {
        w.u16(f.id).u16(f.seq).bytes(&f.data);
    });
    w.infos16(t.joined);
    w.u16s16(t.left);
    let n = w.count16(t.reactions.len());
    t.reactions[..n].iter().for_each(|r| {
        w.u16(r.id).u8(r.kind);
    });
    let n = w.count16(t.hands.len());
    t.hands[..n].iter().for_each(|h| {
        w.u16(h.id).u32(h.hand);
    });
    w.u16s8(t.poll_counts);
    w.slots(t.slots);
    w.0
}

pub fn assemble_snapshot<'a>(entries: impl Iterator<Item = &'a [u8]>, count: usize, tail: &[u8]) -> Bytes {
    let count = count.min(0xffff);
    let mut out = Vec::with_capacity(3 + count * SNAPSHOT_ENTRY_BYTES + tail.len());
    out.push(op::SNAPSHOT);
    out.extend_from_slice(&(count as u16).to_le_bytes());
    for e in entries.take(count) {
        out.extend_from_slice(e);
    }
    out.extend_from_slice(tail);
    Bytes::from(out)
}

// ------------------------------------------------------------------ reading

/// Reads a frame; every getter returns None past the end.
pub struct R<'a> {
    b: &'a [u8],
    pos: usize,
}

impl<'a> R<'a> {
    pub fn new(b: &'a [u8], pos: usize) -> R<'a> {
        R { b, pos }
    }
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let s = self.b.get(self.pos..self.pos.checked_add(n)?)?;
        self.pos += n;
        Some(s)
    }
    pub fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }
    pub fn u16(&mut self) -> Option<u16> {
        let s = self.take(2)?;
        Some(u16::from_le_bytes([s[0], s[1]]))
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    fn f64(&mut self) -> Option<f64> {
        Some(f64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
    fn bytes(&mut self) -> Option<&'a [u8]> {
        let len = self.u16()? as usize;
        self.take(len)
    }
    fn str(&mut self) -> Option<String> {
        Some(String::from_utf8_lossy(self.bytes()?).into_owned())
    }
    fn list<T>(&mut self, wide: bool, mut item: impl FnMut(&mut Self) -> Option<T>) -> Option<Vec<T>> {
        let n = if wide { self.u16()? as usize } else { self.u8()? as usize };
        let mut out = Vec::with_capacity(n.min(1024));
        for _ in 0..n {
            out.push(item(self)?);
        }
        Some(out)
    }
    fn state(&mut self) -> Option<PlayerState> {
        let id = self.u16()?;
        let (x, y) = (from_wire(self.u16()?), from_wire(self.u16()?));
        let motion = self.u8()?;
        Some(PlayerState { id, x, y, dir: Dir::from_bits(motion), moving: motion & 4 != 0 })
    }
    fn info(&mut self) -> Option<PlayerInfo> {
        let s = self.state()?;
        let name = self.str()?;
        let appearance = self.u8()?;
        let role = Role::from_index(self.u8()?)?;
        let hand = self.u32()?;
        (appearance < APPEARANCE_COUNT).then_some(PlayerInfo {
            id: s.id,
            name,
            appearance,
            x: s.x,
            y: s.y,
            dir: s.dir,
            moving: s.moving,
            role,
            hand,
        })
    }
    fn chat(&mut self) -> Option<ChatMessage> {
        Some(ChatMessage { id: self.u32()?, player_id: self.u16()?, name: self.str()?, text: self.str()?, ts: self.f64()? })
    }
    fn poll(&mut self) -> Option<Poll> {
        let id = self.u32()?;
        let question = self.str()?;
        let options = self.list(false, R::str)?;
        let open = self.u8()? == 1;
        let counts = self.list(false, R::u16)?;
        Some(Poll { id, question, options, open, counts })
    }
    fn slots(&mut self) -> Option<Vec<SlotChange>> {
        self.list(true, |r| Some(SlotChange { id: r.u16()?, slot: r.u16()? }))
    }
    fn orbit(&mut self) -> Option<OrbitState> {
        Some(OrbitState { start: self.u32()?, now: self.u32()?, slots: self.slots()? })
    }
    /// Frames with trailing bytes are malformed.
    fn end(&self) -> Option<()> {
        (self.pos == self.b.len()).then_some(())
    }
}

/// None for malformed or unknown frames (client input is untrusted).
pub fn decode_client(frame: &[u8]) -> Option<ClientMessage> {
    use ClientMessage as C;
    let (&opcode, _) = frame.split_first()?;
    let mut r = R::new(frame, 1);
    let msg = match opcode {
        op::JOIN => {
            let (name, appearance, host_key) = (r.str()?, r.u8()?, r.str()?);
            if appearance >= APPEARANCE_COUNT {
                return None;
            }
            C::Join { name, appearance, host_key }
        }
        op::CHAT => C::Chat { text: r.str()? },
        op::MOVE => {
            let (x, y, motion) = (from_wire(r.u16()?), from_wire(r.u16()?), r.u8()?);
            if motion > 7 {
                return None;
            }
            C::Move { x, y, dir: Dir::from_bits(motion), moving: motion & 4 != 0 }
        }
        op::SET_ROLE => {
            let id = r.u16()?;
            match Role::from_index(r.u8()?)? {
                Role::Host => return None,
                role => C::SetRole { id, role },
            }
        }
        op::VOICE => C::Voice { seq: r.u16()?, data: Bytes::copy_from_slice(r.bytes()?) },
        op::REACT => {
            let kind = r.u8()?;
            if !is_reaction_kind(kind) {
                return None;
            }
            C::React { kind }
        }
        op::HAND => {
            let (id, up) = (r.u16()?, r.u8()?);
            if up > 1 {
                return None;
            }
            C::Hand { id, up: up == 1 }
        }
        op::POLL_START => {
            let question = r.str()?;
            let options = r.list(false, R::str)?;
            if options.len() > POLL_MAX_OPTIONS {
                return None;
            }
            C::PollStart { question, options }
        }
        op::POLL_END => C::PollEnd,
        op::WHO => C::Who { ids: r.list(false, R::u16)? },
        op::GATHER => C::Gather,
        op::RELEASE => C::Release,
        _ => return None,
    };
    r.end()?;
    Some(msg)
}

/// None for malformed or unknown frames (for the load test's bots and tests).
pub fn decode_server(frame: &[u8]) -> Option<ServerMessage> {
    use ServerMessage as S;
    let (&opcode, _) = frame.split_first()?;
    let mut r = R::new(frame, 1);
    let msg = match opcode {
        op::WELCOME => {
            let self_id = r.u16()?;
            let players = r.list(true, R::info)?;
            let chat = r.list(false, R::chat)?;
            let snapshot_hz = r.u8()?;
            let poll = r.list(false, R::poll)?.into_iter().next();
            let orbit = r.list(false, R::orbit)?.into_iter().next();
            S::Welcome { self_id, players, chat, snapshot_hz, poll, orbit }
        }
        op::PLAYER_JOINED => S::PlayerJoined { player: r.info()? },
        op::PLAYER_LEFT => S::PlayerLeft { id: r.u16()? },
        op::SERVER_CHAT => S::Chat { message: r.chat()? },
        op::CORRECTION => S::Correction { x: from_wire(r.u16()?), y: from_wire(r.u16()?) },
        op::ERROR => S::Error { message: r.str()? },
        op::NOTICE => S::Notice { text: r.str()? },
        op::SNAPSHOT => {
            let players = r.list(true, |r| Some(SnapshotPlayer { state: r.state()?, age: r.u8()? }))?;
            let time = r.u32()?;
            let voice = r.list(false, |r| Some(VoiceFrame { id: r.u16()?, seq: r.u16()?, data: Bytes::copy_from_slice(r.bytes()?) }))?;
            let joined = r.list(true, R::info)?;
            let left = r.list(true, R::u16)?;
            let reactions = r.list(true, |r| Some(Reaction { id: r.u16()?, kind: r.u8()? }))?;
            let hands = r.list(true, |r| Some(HandChange { id: r.u16()?, hand: r.u32()? }))?;
            let poll_counts = r.list(false, R::u16)?;
            let slots = r.slots()?;
            let reactions = reactions.into_iter().filter(|x| is_reaction_kind(x.kind)).collect();
            S::Snapshot { time, players, voice, joined, left, reactions, hands, poll_counts, slots }
        }
        op::MIGRATE => S::Migrate,
        op::ROLE => S::Role { id: r.u16()?, role: Role::from_index(r.u8()?)? },
        op::RATE => match r.u8()? {
            0 => return None,
            snapshot_hz => S::Rate { snapshot_hz },
        },
        op::VIEW => S::View { from: r.u16()?, to: r.u16()?, players: r.list(true, R::state)? },
        op::POLL => S::Poll { poll: r.list(false, R::poll)?.into_iter().next()? },
        op::PLAYERS => S::Players { players: r.list(false, R::info)?, missing: r.list(false, R::u16)? },
        op::ORBIT => {
            let active = r.u8()? == 1;
            let seed = r.u32()?;
            let o = r.orbit()?;
            S::Orbit { active, seed, start: o.start, now: o.now, slots: o.slots }
        }
        _ => return None,
    };
    r.end()?;
    Some(msg)
}

// ------------------------------------------------------------------ fixtures

/// Cases for the cross-language test: every message, with values chosen to
/// exercise each field (quarter pixels, UTF-8, empty and full lists).
pub fn fixtures() -> (Vec<ClientMessage>, Vec<ServerMessage>, Vec<&'static str>) {
    let info = |id: u16, role: Role, hand: u32| PlayerInfo {
        id,
        name: if id == 1 { "Ann".into() } else { "Bé 🌟".into() },
        appearance: (id * 7 % 88) as u8,
        x: 1_234.25,
        y: 5_678.75,
        dir: Dir::West,
        moving: id % 2 == 0,
        role,
        hand,
    };
    let state = |id: u16, dir: Dir| PlayerState { id, x: 6_000.5, y: 4_999.0, dir, moving: true };
    let chat = ChatMessage { id: 77, player_id: 2, name: "Bé 🌟".into(), text: "hello, world ✨".into(), ts: 1_764_000_000_123.0 };
    let poll = Poll {
        id: 0xdead_beef,
        question: "Tea or coffee?".into(),
        options: vec!["Tea".into(), "Coffee".into(), "Neither".into()],
        open: true,
        counts: vec![3, 0, 12],
    };
    let slots = vec![SlotChange { id: 2, slot: 0 }, SlotChange { id: 3, slot: 8 }];
    let client = vec![
        ClientMessage::Join { name: "Ann".into(), appearance: 87, host_key: "k3y_-A".into() },
        ClientMessage::Join { name: "Bé 🌟".into(), appearance: 0, host_key: String::new() },
        ClientMessage::Chat { text: "hi ✨".into() },
        ClientMessage::Move { x: 5_123.25, y: 4_321.5, dir: Dir::North, moving: true },
        ClientMessage::Move { x: 0.0, y: 9_999.75, dir: Dir::South, moving: false },
        ClientMessage::SetRole { id: 513, role: Role::Speaker },
        ClientMessage::SetRole { id: 2, role: Role::Guest },
        ClientMessage::Voice { seq: 65_535, data: Bytes::from_static(&[1, 2, 3, 250]) },
        ClientMessage::React { kind: 5 },
        ClientMessage::Hand { id: 9, up: true },
        ClientMessage::Hand { id: 9, up: false },
        ClientMessage::PollStart { question: "Q?".into(), options: vec!["a".into(), "b".into()] },
        ClientMessage::PollEnd,
        ClientMessage::Who { ids: vec![1, 300, 65_535] },
        ClientMessage::Gather,
        ClientMessage::Release,
    ];
    let server = vec![
        ServerMessage::Welcome {
            self_id: 2,
            players: vec![info(1, Role::Host, 0), info(2, Role::Guest, 4_000_000_000)],
            chat: vec![chat.clone()],
            snapshot_hz: 20,
            poll: Some(poll.clone()),
            orbit: Some(OrbitState { start: 4_000_000_000, now: 5, slots: slots.clone() }),
        },
        ServerMessage::Welcome { self_id: 1, players: vec![], chat: vec![], snapshot_hz: 10, poll: None, orbit: None },
        ServerMessage::PlayerJoined { player: info(3, Role::Speaker, 0) },
        ServerMessage::PlayerLeft { id: 3 },
        ServerMessage::Chat { message: chat },
        ServerMessage::Correction { x: 4_800.25, y: 5_200.0 },
        ServerMessage::Error { message: "Only the host can choose speakers.".into() },
        ServerMessage::Notice { text: "Pong.".into() },
        ServerMessage::Snapshot {
            time: 123_456_789,
            players: vec![
                SnapshotPlayer { state: state(1, Dir::East), age: 0 },
                SnapshotPlayer { state: state(2, Dir::North), age: 255 },
            ],
            voice: vec![VoiceFrame { id: 1, seq: 7, data: Bytes::from_static(&[9, 8, 7]) }],
            joined: vec![info(4, Role::Guest, 0)],
            left: vec![5, 6],
            reactions: vec![Reaction { id: 1, kind: 0 }, Reaction { id: 2, kind: 5 }],
            hands: vec![HandChange { id: 2, hand: 17_640_000 }, HandChange { id: 3, hand: 0 }],
            poll_counts: vec![1, 2],
            slots: slots.clone(),
        },
        ServerMessage::Snapshot {
            time: 0,
            players: vec![],
            voice: vec![],
            joined: vec![],
            left: vec![],
            reactions: vec![],
            hands: vec![],
            poll_counts: vec![],
            slots: vec![],
        },
        ServerMessage::Role { id: 2, role: Role::Speaker },
        ServerMessage::Rate { snapshot_hz: 16 },
        ServerMessage::View { from: 5 * 64 + 5, to: FRESH_VIEW, players: vec![state(1, Dir::South), state(9, Dir::West)] },
        ServerMessage::Migrate,
        ServerMessage::Poll { poll: Poll { open: false, ..poll } },
        ServerMessage::Players { players: vec![info(1, Role::Guest, 0)], missing: vec![9_999] },
        ServerMessage::Orbit { active: true, seed: 0, start: 1_000, now: 2_500, slots },
        ServerMessage::Orbit { active: false, seed: 3_000_000_000, start: 1_000, now: 9_000, slots: vec![] },
    ];
    let bad_client = vec![
        "",           // nothing
        "ff",         // unknown opcode
        "0200",       // chat: truncated length
        "0203004142", // chat: string shorter than its length
        "03000000000008", // move: motion out of range
        "0400000200", // set_role: host
        "0606",       // react: kind out of range
        "060100",     // react: trailing byte
        "06",         // react: missing kind
        "0700000002", // hand: up out of range
        "0900",       // poll_end: trailing byte
        "010000580000", // join: appearance out of range
        "0800000500000000000000000000", // poll_start: five options
    ];
    (client, server, bad_client)
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub fn unhex(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 {
        return None;
    }
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../shared/protocol.fixtures.json");

    fn generated() -> Value {
        let (client, server, bad) = fixtures();
        let case = |m: Value, b: Bytes| json!({ "message": m, "hex": hex(&b) });
        json!({
            "note": "Written by `cargo test` from server-rs/src/protocol.rs (UPDATE_FIXTURES=1 rewrites it). The client's tests check its codec against every case.",
            "client": client.iter().map(|m| case(serde_json::to_value(m).unwrap(), encode_client(m))).collect::<Vec<_>>(),
            "server": server.iter().map(|m| case(serde_json::to_value(m).unwrap(), encode_server(m))).collect::<Vec<_>>(),
            "badClient": bad,
        })
    }

    #[test]
    fn every_message_round_trips() {
        let (client, server, _) = fixtures();
        for m in &client {
            assert_eq!(decode_client(&encode_client(m)).as_ref(), Some(m), "{m:?}");
        }
        for m in &server {
            assert_eq!(decode_server(&encode_server(m)).as_ref(), Some(m), "{m:?}");
        }
    }

    #[test]
    fn malformed_client_frames_are_rejected() {
        for case in fixtures().2 {
            assert_eq!(decode_client(&unhex(case).unwrap()), None, "{case}");
        }
    }

    #[test]
    fn fixtures_file_is_up_to_date() {
        let fresh = serde_json::to_string_pretty(&generated()).unwrap() + "\n";
        if std::env::var("UPDATE_FIXTURES").is_ok() {
            std::fs::write(FIXTURES, &fresh).unwrap();
            return;
        }
        let on_disk = std::fs::read_to_string(FIXTURES).unwrap_or_default();
        assert!(
            on_disk == fresh,
            "shared/protocol.fixtures.json is stale: run `UPDATE_FIXTURES=1 cargo test -p daystar protocol` and update the client's codec to match"
        );
    }

    #[test]
    fn positions_snap_to_the_grid_like_javascript() {
        assert_eq!(quantize(10.125), 10.25);
        assert_eq!(quantize(10.1), 10.0);
        assert_eq!(to_wire(-5.0), 0);
        assert_eq!(to_wire(1e9), 65_535);
    }
}
