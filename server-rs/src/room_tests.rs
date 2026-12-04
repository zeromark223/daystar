//! Room rules, driven through the wire protocol like real clients.

use super::*;
use crate::aoi::{cell_of, in_view};
use crate::poll::poll_zones;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// Stand-in peer: records what the room sends.
#[derive(Default)]
struct FakePeer {
    received: Mutex<Vec<ServerMessage>>,
    /// Like a socket past its backpressure limit: frames to it are dropped.
    dropping: AtomicBool,
    closed: AtomicBool,
}

impl Peer for FakePeer {
    fn send(&self, data: Bytes) -> Sent {
        if self.dropping.load(Ordering::Relaxed) {
            return Sent::Dropped;
        }
        self.received.lock().unwrap().push(decode_server(&data).expect("valid frame"));
        Sent::Queued { depth: 0 }
    }
    fn close(&self) {
        self.closed.store(true, Ordering::Relaxed);
    }
}

/// A cheap peer for filling big rooms: counts frames instead of decoding them.
#[derive(Default)]
struct CountingPeer(AtomicUsize);

impl Peer for CountingPeer {
    fn send(&self, _: Bytes) -> Sent {
        self.0.fetch_add(1, Ordering::Relaxed);
        Sent::Queued { depth: 0 }
    }
    fn close(&self) {}
}

#[derive(Clone)]
struct Client {
    conn: ConnId,
    peer: Arc<FakePeer>,
    me: PlayerInfo,
}

impl Client {
    fn take(&self) -> Vec<ServerMessage> {
        std::mem::take(&mut *self.peer.received.lock().unwrap())
    }
    fn received(&self) -> Vec<ServerMessage> {
        self.peer.received.lock().unwrap().clone()
    }
    fn id(&self) -> u16 {
        self.me.id
    }
}

const HOST_KEY: &str = "secret-key";
const T0: f64 = 1_764_000_000_000.0;

struct T {
    room: Room,
    now: f64,
    next_conn: ConnId,
}

/// Newcomers appear together (in each other's view) unless a test wants the emptiest spot.
fn together() -> Box<dyn FnMut() -> (f64, f64) + Send> {
    Box::new(|| {
        let mut rng = rand::rng();
        (quantize(6_200.0 + rng.random::<f64>() * 200.0), quantize(5_000.0 + rng.random::<f64>() * 200.0))
    })
}

impl T {
    fn new(opts: RoomOptions) -> T {
        T { room: Room::new(opts), now: T0, next_conn: 1 }
    }
    /// A room with a host key, players spawning together.
    fn hosted() -> T {
        T::new(RoomOptions { is_host_key: Box::new(|k| k == HOST_KEY), spawn: Some(together()), ..Default::default() })
    }
    fn connect(&mut self, peer: Arc<dyn Peer>, account: Option<TicketUser>, reconnect: bool) -> ConnId {
        let conn = self.next_conn;
        self.next_conn += 1;
        self.room.accept(conn, peer, account, reconnect);
        conn
    }
    fn join_as(&mut self, name: &str, host_key: &str, account: Option<TicketUser>, reconnect: bool) -> Client {
        let peer = Arc::new(FakePeer::default());
        let conn = self.connect(peer.clone(), account, reconnect);
        let join = ClientMessage::Join { name: name.into(), appearance: 0, host_key: host_key.into() };
        self.room.message(conn, &encode_client(&join), self.now);
        let me = peer
            .received
            .lock()
            .unwrap()
            .iter()
            .find_map(|m| match m {
                ServerMessage::Welcome { self_id, players, .. } => players.iter().find(|p| p.id == *self_id).cloned(),
                _ => None,
            })
            .expect("welcome");
        Client { conn, peer, me }
    }
    fn join(&mut self, name: &str) -> Client {
        self.join_as(name, "", None, false)
    }
    fn host(&mut self, name: &str) -> Client {
        self.join_as(name, HOST_KEY, None, false)
    }
    fn deliver(&mut self, c: &Client, msg: ClientMessage) {
        self.room.message(c.conn, &encode_client(&msg), self.now);
    }
    fn close(&mut self, c: &Client) {
        self.room.close(c.conn, self.now);
    }
    /// A tick `later` ms from now.
    fn tick_in(&mut self, later: f64) {
        self.room.tick(self.now + later);
    }
    fn tick(&mut self) {
        self.tick_in(0.0);
    }
    /// Drain what everyone got so far, including joins waiting for the next snapshot.
    fn everyone(&mut self, clients: &[&Client]) {
        self.tick();
        for c in clients {
            c.take();
        }
    }
    fn step(&mut self, c: &Client, dx: f64) {
        let msg = ClientMessage::Move { x: c.me.x + dx, y: c.me.y, dir: Dir::East, moving: true };
        self.deliver(c, msg);
    }
}

/// Three players, Ann, Ben and Cat, together; their joins already drained.
fn setup() -> (T, Vec<Client>) {
    let mut t = T::new(RoomOptions { spawn: Some(together()), ..Default::default() });
    let clients: Vec<Client> = ["Ann", "Ben", "Cat"].iter().map(|n| t.join(n)).collect();
    t.everyone(&clients.iter().collect::<Vec<_>>());
    (t, clients)
}

fn snapshots(msgs: &[ServerMessage]) -> Vec<&ServerMessage> {
    msgs.iter().filter(|m| matches!(m, ServerMessage::Snapshot { .. })).collect()
}

fn kinds(msgs: &[ServerMessage]) -> Vec<&'static str> {
    msgs.iter()
        .map(|m| match m {
            ServerMessage::Welcome { .. } => "welcome",
            ServerMessage::Snapshot { .. } => "snapshot",
            ServerMessage::Error { .. } => "error",
            ServerMessage::Notice { .. } => "notice",
            ServerMessage::Role { .. } => "role",
            ServerMessage::Rate { .. } => "rate",
            ServerMessage::View { .. } => "view",
            ServerMessage::Poll { .. } => "poll",
            ServerMessage::Orbit { .. } => "orbit",
            ServerMessage::Correction { .. } => "correction",
            ServerMessage::Chat { .. } => "chat",
            ServerMessage::Players { .. } => "players",
            _ => "other",
        })
        .collect()
}

macro_rules! each_snapshot {
    ($msgs:expr, $field:ident) => {
        $msgs.iter().flat_map(|m| match m {
            ServerMessage::Snapshot { $field, .. } => $field.clone(),
            _ => vec![],
        })
    };
}

fn joined_in(msgs: &[ServerMessage]) -> Vec<u16> {
    each_snapshot!(msgs, joined).map(|p| p.id).collect()
}
fn left_in(msgs: &[ServerMessage]) -> Vec<u16> {
    each_snapshot!(msgs, left).collect()
}
fn moved_ids(msgs: &[ServerMessage]) -> Vec<u16> {
    each_snapshot!(msgs, players).map(|p| p.state.id).collect()
}
fn voice_in(msgs: &[ServerMessage]) -> Vec<(u16, u16)> {
    each_snapshot!(msgs, voice).map(|v| (v.id, v.seq)).collect()
}
fn sorted(mut v: Vec<u16>) -> Vec<u16> {
    v.sort();
    v
}
fn voice(seq: u16, len: usize) -> ClientMessage {
    ClientMessage::Voice { seq, data: Bytes::from(vec![1u8; len]) }
}

// ------------------------------------------------------------ snapshots

#[test]
fn snapshots_carry_only_players_that_moved() {
    let (mut t, c) = setup();
    t.step(&c[0], 1.0);
    t.tick();
    for s in &c {
        let got = s.take();
        assert_eq!(snapshots(&got).len(), 1);
        assert_eq!(moved_ids(&got), [c[0].id()]);
    }
}

#[test]
fn no_snapshot_is_sent_while_everyone_is_idle() {
    let (mut t, c) = setup();
    t.step(&c[0], 1.0);
    t.tick();
    c.iter().for_each(|s| drop(s.take()));
    t.tick();
    t.tick();
    for s in &c {
        assert!(s.take().is_empty());
    }
}

#[test]
fn a_player_who_stops_is_sent_once_more_with_moving_false() {
    let (mut t, c) = setup();
    t.step(&c[0], 1.0);
    t.tick();
    let stop = ClientMessage::Move { x: c[0].me.x + 1.0, y: c[0].me.y, dir: Dir::East, moving: false };
    t.deliver(&c[0], stop);
    t.tick();
    let got = c[1].take();
    let Some(ServerMessage::Snapshot { players, .. }) = snapshots(&got).last().copied() else { panic!() };
    assert_eq!(players.len(), 1);
    assert!(!players[0].state.moving);
}

#[test]
fn a_newcomer_gets_welcome_now_and_everyone_sees_the_join_in_the_next_snapshot() {
    let (mut t, c) = setup();
    let late = t.join("Dan");
    assert_eq!(kinds(&late.take()), ["welcome"]);
    for s in &c {
        assert!(s.take().is_empty());
    }
    t.tick();
    // The newcomer hears its own join too; clients skip ids they already know.
    for s in c.iter().chain([&late]) {
        assert_eq!(joined_in(&s.take()), [late.id()]);
    }
}

#[test]
fn joins_and_leaves_in_one_tick_share_a_frame_and_a_join_and_leave_within_it_cancel() {
    let (mut t, c) = setup();
    let dan = t.join("Dan");
    let eve = t.join("Eve");
    let fay = t.join("Fay");
    t.close(&fay);
    t.close(&c[2]);
    t.tick();
    let got = c[0].take();
    assert_eq!(got.len(), 1);
    assert_eq!(sorted(joined_in(&got)), sorted(vec![dan.id(), eve.id()]));
    assert_eq!(left_in(&got), [c[2].id()]);
    t.close(&dan);
    t.close(&eve);
    t.tick();
    assert_eq!(sorted(left_in(&c[0].take())), sorted(vec![dan.id(), eve.id()]));
}

#[test]
fn an_empty_room_says_so_when_its_last_connection_closes() {
    let (mut t, c) = setup();
    assert!(t.room.ticking);
    assert!(!t.room.close(c[0].conn, t.now));
    assert!(!t.room.close(c[1].conn, t.now));
    assert!(t.room.close(c[2].conn, t.now));
    assert!(!t.room.ticking);
    assert_eq!(t.room.player_count(), 0);
}

#[test]
fn an_invalid_name_is_refused_and_closed() {
    let mut t = T::hosted();
    let peer = Arc::new(FakePeer::default());
    let conn = t.connect(peer.clone(), None, false);
    let join = ClientMessage::Join { name: "   ".into(), appearance: 0, host_key: String::new() };
    t.room.message(conn, &encode_client(&join), t.now);
    assert_eq!(kinds(&peer.received.lock().unwrap()), ["error"]);
    assert!(peer.closed.load(Ordering::Relaxed));
    assert_eq!(t.room.player_count(), 0);
}

#[test]
fn names_are_trimmed_and_cut_like_the_client_does() {
    let mut t = T::hosted();
    let c = t.join_as("  An extremely long name for anyone  ", "", None, false);
    assert_eq!(c.me.name, "An extremely long na");
}

// ------------------------------------------------------------ roles and voice

#[test]
fn the_host_key_makes_the_host_who_sits_in_the_sun_and_cannot_move() {
    let mut t = T::hosted();
    let host = t.host("Hana");
    let guest = t.join_as("Gus", "wrong-key", None, false);
    assert_eq!(host.me.role, Role::Host);
    assert_eq!((host.me.x, host.me.y), (5_000.0, 5_000.0));
    assert_eq!(guest.me.role, Role::Guest);
    t.everyone(&[&host, &guest]);
    let msg = ClientMessage::Move { x: 5_000.0, y: 5_300.0, dir: Dir::South, moving: true };
    t.deliver(&host, msg);
    t.tick_in(100.0);
    assert!(guest.take().is_empty());
}

#[test]
fn only_the_host_chooses_speakers_and_everyone_hears_about_it() {
    let mut t = T::hosted();
    let (host, a, b) = (t.host("Hana"), t.join("Ann"), t.join("Ben"));
    t.everyone(&[&host, &a, &b]);
    t.deliver(&a, ClientMessage::SetRole { id: b.id(), role: Role::Speaker });
    assert_eq!(kinds(&a.take()), ["error"]);
    assert!(b.take().is_empty());
    t.deliver(&host, ClientMessage::SetRole { id: b.id(), role: Role::Speaker });
    for s in [&host, &a, &b] {
        assert_eq!(s.take(), [ServerMessage::Role { id: b.id(), role: Role::Speaker }]);
    }
    // Nobody can take the host role away through set_role.
    t.deliver(&host, ClientMessage::SetRole { id: host.id(), role: Role::Guest });
    assert!(a.take().is_empty());
}

fn notices(c: &Client) -> Vec<String> {
    c.take()
        .into_iter()
        .filter_map(|m| match m {
            ServerMessage::Notice { text } => Some(text),
            ServerMessage::Chat { message } => Some(format!("chat: {}", message.text)),
            _ => None,
        })
        .collect()
}

#[test]
fn chat_commands_answer_the_sender_alone_and_help_lists_only_what_the_player_may_use() {
    let mut t = T::new(RoomOptions {
        is_host_key: Box::new(|k| k == HOST_KEY),
        is_dev_token: Box::new(|t| t == "dev-token"),
        health: Some(Box::new(|| "Server: fine".into())),
        spawn: Some(together()),
        ..Default::default()
    });
    let (host, guest) = (t.host("Host"), t.join("Gus"));
    t.everyone(&[&host, &guest]);
    let chat = |t: &mut T, c: &Client, text: &str| t.deliver(c, ClientMessage::Chat { text: text.into() });

    chat(&mut t, &host, "/health");
    assert_eq!(notices(&host), ["Server: fine"]);
    assert!(notices(&guest).is_empty());
    chat(&mut t, &guest, "/HEALTH now");
    assert_eq!(notices(&guest), ["Only the host can see the server's health."]);
    chat(&mut t, &guest, "/help");
    assert_eq!(notices(&guest), ["Commands: /help (this list), /ping (round trip to the server)."]);
    chat(&mut t, &host, "/help");
    assert_eq!(notices(&host), ["Commands: /help (this list), /ping (round trip to the server), /health (server load)."]);
    chat(&mut t, &guest, "/ping");
    assert_eq!(notices(&guest), [PONG]);
    chat(&mut t, &guest, "/dance");
    assert_eq!(notices(&guest), ["Unknown command /dance. Type /help for the list."]);

    // (Commands count against the chat rate limit: a fresh player for the rest.)
    let dev = t.join("Dev");
    t.everyone(&[&host, &guest, &dev]);
    // Developer commands look like unknown ones until /dev with the right token.
    chat(&mut t, &dev, "/host");
    assert_eq!(notices(&dev), ["Unknown command /host. Type /help for the list."]);
    chat(&mut t, &dev, "/dev wrong");
    assert_eq!(notices(&dev), ["Unknown command /dev. Type /help for the list."]);
    chat(&mut t, &dev, "/dev dev-token");
    assert_eq!(notices(&dev), ["Developer commands unlocked. Type /help for the list."]);
    chat(&mut t, &dev, "/help");
    assert_eq!(
        notices(&dev),
        ["Commands: /help (this list), /ping (round trip to the server), /health (server load), /host (become the host)."]
    );
    assert!(notices(&host).is_empty());

    // /host: the old host steps down, the developer goes to the sun.
    t.now += CHAT_WINDOW_MS; // past the rate limit by now
    chat(&mut t, &dev, "/host");
    let got = dev.take();
    let mut roles: Vec<String> = got
        .iter()
        .filter_map(|m| match m {
            ServerMessage::Role { id, role } => Some(format!("{}: {role:?}", if *id == dev.id() { "dev" } else { "old host" })),
            _ => None,
        })
        .collect();
    roles.sort();
    assert_eq!(roles, ["dev: Host", "old host: Guest"]);
    assert!(!kinds(&got).contains(&"notice"), "no extra notice");
    assert!(got.contains(&ServerMessage::Correction { x: WORLD_CENTER.0, y: WORLD_CENTER.1 }));
    chat(&mut t, &dev, "/host");
    assert_eq!(notices(&dev), ["You are the host already."]);
}

#[test]
fn chat_is_broadcast_kept_for_newcomers_and_rate_limited() {
    let mut t = T::hosted();
    let (a, b) = (t.join("Ann"), t.join("Ben"));
    t.everyone(&[&a, &b]);
    for i in 0..6 {
        t.deliver(&a, ClientMessage::Chat { text: format!("  hi {i} ") });
    }
    assert_eq!(notices(&b), ["chat: hi 0", "chat: hi 1", "chat: hi 2", "chat: hi 3", "chat: hi 4"]);
    assert_eq!(kinds(&a.take()).last(), Some(&"error"));
    let late = t.join("Cat");
    let Some(ServerMessage::Welcome { chat, .. }) = late.take().into_iter().next() else { panic!() };
    assert_eq!(chat.len(), 5);
    assert_eq!(chat[0].player_id, a.id());
}

#[test]
fn voice_from_the_host_and_speakers_rides_the_next_snapshot_and_guests_are_muted() {
    let mut t = T::hosted();
    let (host, a, b) = (t.host("Hana"), t.join("Ann"), t.join("Ben"));
    t.deliver(&host, ClientMessage::SetRole { id: a.id(), role: Role::Speaker });
    t.everyone(&[&host, &a, &b]);
    t.deliver(&host, voice(1, 3));
    t.deliver(&a, voice(7, 3));
    t.deliver(&b, voice(9, 3)); // a guest: dropped
    t.tick_in(100.0);
    for s in [&host, &a, &b] {
        assert_eq!(voice_in(&s.take()), [(host.id(), 1), (a.id(), 7)]);
    }
    // Back to guest: the next frame is dropped.
    t.deliver(&host, ClientMessage::SetRole { id: a.id(), role: Role::Guest });
    t.deliver(&a, voice(8, 3));
    t.tick_in(100.0);
    assert!(voice_in(&b.take()).is_empty());
}

#[test]
fn oversized_and_too_frequent_voice_frames_are_dropped() {
    let mut t = T::hosted();
    let (host, a) = (t.host("Hana"), t.join("Ann"));
    t.everyone(&[&host, &a]);
    t.deliver(&host, voice(1, 513));
    t.tick_in(100.0);
    assert!(voice_in(&a.take()).is_empty());
    // 8000 B/s budget: 500 B frames sent at once, only 16 get through.
    for i in 0..40 {
        t.deliver(&host, voice(i, 500));
    }
    t.tick_in(100.0);
    assert_eq!(voice_in(&a.take()).len(), 16);
}

#[test]
fn the_number_of_speakers_is_capped() {
    let mut t = T::hosted();
    let host = t.host("Hana");
    let guests: Vec<Client> = (0..9).map(|i| t.join(&format!("G{i}"))).collect();
    t.everyone(&[&host]);
    for g in &guests {
        t.deliver(&host, ClientMessage::SetRole { id: g.id(), role: Role::Speaker });
    }
    let msgs = host.take();
    assert_eq!(kinds(&msgs).iter().filter(|k| **k == "role").count(), 8);
    assert_eq!(kinds(&msgs).last(), Some(&"error"));
}

#[test]
fn a_second_host_tab_takes_over_and_the_first_leaves_the_sun_as_a_guest() {
    let mut t = T::hosted();
    let first = t.host("Hana");
    t.everyone(&[&first]);
    let second = t.host("Hana");
    assert_eq!(second.me.role, Role::Host);
    let got = first.take();
    let Some(ServerMessage::Correction { x, y }) = got.iter().find(|m| matches!(m, ServerMessage::Correction { .. })) else {
        panic!("no correction")
    };
    assert!((x - 5_000.0).hypot(y - 5_000.0) > 200.0);
    assert!(got.contains(&ServerMessage::Role { id: first.id(), role: Role::Guest }));
}

#[test]
fn a_join_announced_in_the_next_snapshot_carries_the_role_given_since() {
    let mut t = T::hosted();
    let (host, a) = (t.host("Hana"), t.join("Ann"));
    t.everyone(&[&host, &a]);
    let b = t.join("Ben");
    t.deliver(&host, ClientMessage::SetRole { id: b.id(), role: Role::Speaker });
    t.tick();
    let joined: Vec<_> = each_snapshot!(a.take(), joined).map(|p| (p.id, p.role)).collect();
    assert_eq!(joined, [(b.id(), Role::Speaker)]);
}

#[test]
fn idle_rooms_batch_voice_every_100_ms_and_a_snapshot_carries_it_at_once() {
    let mut t = T::hosted();
    let (host, a) = (t.host("Hana"), t.join("Ann"));
    t.everyone(&[&host, &a]);
    t.deliver(&host, voice(1, 1));
    t.tick_in(20.0);
    t.tick_in(40.0);
    assert!(a.take().is_empty()); // nobody moved: still waiting
    t.deliver(&host, voice(2, 1));
    t.tick_in(100.0);
    assert_eq!(voice_in(&a.take()), [(host.id(), 1), (host.id(), 2)]);
    // Someone moves: the pending frame goes out with that tick's snapshot.
    t.deliver(&host, voice(3, 1));
    t.step(&a, 1.0);
    t.tick();
    let got = a.take();
    assert_eq!(got.len(), 1);
    assert_eq!(voice_in(&got), [(host.id(), 3)]);
}

// ------------------------------------------------------------ snapshot groups

/// A room with `n` players: `a` (the host) and `b` (decoded) land in groups 0 and 1.
fn big_room(n: usize) -> (T, Client, Client, Vec<ConnId>) {
    let mut t = T::hosted();
    let a = t.host("Ann");
    let b = t.join("Ben");
    let crowd = (0..n - 2)
        .map(|i| {
            let conn = t.connect(Arc::new(CountingPeer::default()), None, false);
            let join = ClientMessage::Join { name: format!("c{i}"), appearance: 0, host_key: String::new() };
            t.room.message(conn, &encode_client(&join), t.now);
            conn
        })
        .collect();
    (t, a, b, crowd)
}

#[test]
fn from_200_players_the_room_ticks_at_40_hz_in_two_groups_still_20_hz_per_player() {
    let (mut t, a, b, _) = big_room(200);
    assert_eq!(t.room.snapshot_hz(), 20);
    assert_eq!(t.room.tick_hz(), 40);
    // The players' rate did not change, so nobody is told anything.
    assert!(!kinds(&a.received()).contains(&"rate"));
    let late = t.join("Late");
    let Some(ServerMessage::Welcome { snapshot_hz, .. }) = late.take().into_iter().next() else { panic!() };
    assert_eq!(snapshot_hz, 20);
    a.take();
    b.take();
    t.step(&b, 1.0);
    t.tick();
    // One group per tick (a and b are in different groups).
    let first = [snapshots(&a.take()).len(), snapshots(&b.take()).len()];
    assert_eq!(first[0] + first[1], 1);
    t.tick();
    // The other group gets the same move one tick later.
    let second = [a.take(), b.take()];
    let later = &second[if first[0] == 1 { 1 } else { 0 }];
    assert_eq!(snapshots(later).len(), 1);
    assert_eq!(moved_ids(later), [b.id()]);
}

#[test]
fn overcharge_a_lower_rate_is_announced_and_keeps_the_two_groups() {
    let (mut t, a, b, _) = big_room(200);
    t.room.set_rate(16);
    assert_eq!(t.room.snapshot_hz(), 16);
    assert_eq!(t.room.tick_hz(), 32);
    for s in [&a, &b] {
        assert!(s.take().contains(&ServerMessage::Rate { snapshot_hz: 16 }));
    }
    t.room.set_rate(20);
    assert_eq!(t.room.snapshot_hz(), 20);
    assert!(a.take().contains(&ServerMessage::Rate { snapshot_hz: 20 }));
}

#[test]
fn in_two_groups_voice_reaches_each_group_at_its_own_next_tick() {
    let (mut t, a, b, _) = big_room(200);
    t.room.set_rate(10); // 100 ms between a group's snapshots: voice rides every one
    a.take();
    b.take();
    t.deliver(&a, voice(1, 1));
    t.tick();
    let first = [voice_in(&a.take()).len(), voice_in(&b.take()).len()];
    assert_eq!(first[0] + first[1], 1);
    t.tick();
    let second = [voice_in(&a.take()).len(), voice_in(&b.take()).len()];
    assert_eq!([first[0] + second[0], first[1] + second[1]], [1, 1]);
}

#[test]
fn below_150_players_the_room_goes_back_to_one_group_flushing_both_backlogs() {
    let (mut t, a, b, crowd) = big_room(200);
    t.tick(); // the groups' backlogs now differ
    for &conn in &crowd[..51] {
        t.room.close(conn, t.now);
    }
    assert_eq!(t.room.player_count(), 149);
    assert_eq!(t.room.tick_hz(), 20);
    a.take();
    b.take();
    t.step(&b, 1.0);
    t.tick();
    assert_eq!(snapshots(&a.take()).len(), 1);
    assert_eq!(snapshots(&b.take()).len(), 1);
}

#[test]
fn from_2000_players_everyone_gets_at_most_10_snapshots() {
    let (t, ..) = big_room(2_000);
    assert_eq!(t.room.snapshot_hz(), 10);
}

// ------------------------------------------------------------ area of interest

/// A room where players join at chosen spots.
fn aoi_room(spots: &[(f64, f64)]) -> (T, Vec<Client>) {
    let spots: Arc<Mutex<VecDeque<(f64, f64)>>> = Arc::new(Mutex::new(spots.iter().copied().collect()));
    let next = spots.clone();
    let mut t = T::new(RoomOptions {
        is_host_key: Box::new(|k| k == HOST_KEY),
        spawn: Some(Box::new(move || next.lock().unwrap().pop_front().unwrap_or((6_000.0, 5_000.0)))),
        ..Default::default()
    });
    let n = spots.lock().unwrap().len();
    let clients = (0..n).map(|i| t.join(&format!("P{i}"))).collect::<Vec<_>>();
    t.everyone(&clients.iter().collect::<Vec<_>>());
    (t, clients)
}

#[test]
fn aoi_moves_reach_players_in_view_not_those_across_the_map() {
    let (mut t, c) = aoi_room(&[(2_000.0, 5_000.0), (2_300.0, 5_000.0), (8_000.0, 5_000.0)]);
    t.step(&c[0], 1.0);
    t.tick_in(100.0);
    assert_eq!(moved_ids(&c[1].take()), [c[0].id()]);
    assert!(moved_ids(&c[2].take()).is_empty());
}

#[test]
fn aoi_the_host_and_speakers_are_in_view_wherever_they_are_voice_included() {
    let (mut t, c) = aoi_room(&[(1_500.0, 5_000.0), (8_200.0, 5_000.0)]);
    let host = t.host("Hana");
    let (a, spk) = (&c[0], &c[1]);
    t.deliver(&host, ClientMessage::SetRole { id: spk.id(), role: Role::Speaker });
    t.everyone(&[&host, a, spk]);
    t.step(spk, 1.0);
    t.deliver(spk, voice(1, 1));
    t.tick_in(100.0);
    let got = a.take();
    assert_eq!(moved_ids(&got), [spk.id()]);
    assert_eq!(voice_in(&got), [(spk.id(), 1)]);
}

#[test]
fn aoi_entering_another_cell_sends_who_just_came_into_view_idle_players_included() {
    // 1874.5 is just left of a cell edge (5 x 375 = 1875).
    let (mut t, c) = aoi_room(&[(1_874.5, 5_000.0), (1_874.5 + 1_500.0 + 300.0, 5_000.0), (2_300.0, 5_000.0), (8_000.0, 5_000.0)]);
    let (a, idle, seen, far) = (&c[0], &c[1], &c[2], &c[3]);
    t.step(a, 1.0);
    let got = a.take();
    let ids: Vec<u16> = got
        .iter()
        .find_map(|m| match m {
            ServerMessage::View { players, .. } => Some(players.iter().map(|p| p.id).collect()),
            _ => None,
        })
        .expect("a view");
    assert!(ids.contains(&idle.id()));
    assert!(!ids.contains(&seen.id()));
    assert!(!ids.contains(&far.id()));
    assert!(!ids.contains(&a.id()));
    // Moving inside the same cell sends no view.
    t.step(a, 1.5);
    assert!(!kinds(&a.take()).contains(&"view"));
}

#[test]
fn moves_too_far_or_into_the_sun_are_corrected() {
    let (mut t, c) = aoi_room(&[(6_000.0, 5_000.0), (6_100.0, 5_000.0)]);
    t.step(&c[0], 100.0);
    assert_eq!(c[0].take(), [ServerMessage::Correction { x: 6_000.0, y: 5_000.0 }]);
    // Given time, a longer step is fine.
    t.now += 500.0;
    t.step(&c[0], 100.0);
    assert!(c[0].take().is_empty());
}

// ------------------------------------------------------------ reactions, hands, polls

#[test]
fn reactions_ride_the_next_snapshot_five_in_a_burst_at_most() {
    let mut t = T::hosted();
    let (a, b) = (t.join("Ann"), t.join("Ben"));
    t.everyone(&[&a, &b]);
    for i in 0..8 {
        t.deliver(&a, ClientMessage::React { kind: i % 6 });
    }
    assert!(b.take().is_empty());
    t.tick();
    let got: Vec<_> = each_snapshot!(b.take(), reactions).map(|r| (r.id, r.kind)).collect();
    assert_eq!(got, (0..5).map(|k| (a.id(), k)).collect::<Vec<_>>());
}

#[test]
fn guests_raise_hands_in_order_the_host_lowers_them_and_inviting_a_speaker_does_too() {
    let mut t = T::hosted();
    let (host, a, b) = (t.host("Hana"), t.join("Ann"), t.join("Ben"));
    t.everyone(&[&host, &a, &b]);
    t.deliver(&a, ClientMessage::Hand { id: a.id(), up: true });
    t.deliver(&b, ClientMessage::Hand { id: b.id(), up: true });
    t.deliver(&host, ClientMessage::Hand { id: host.id(), up: true }); // the host has the floor already
    t.tick();
    let hands: Vec<_> = each_snapshot!(host.take(), hands).collect();
    assert_eq!(hands.iter().map(|h| h.id).collect::<Vec<_>>(), [a.id(), b.id()]);
    assert!(hands.iter().all(|h| h.hand > 0));
    t.everyone(&[&a, &b]);

    // A newcomer sees raised hands in its welcome.
    let late = t.join("Cat");
    let Some(ServerMessage::Welcome { players, .. }) = late.take().into_iter().next() else { panic!() };
    assert!(players.iter().find(|p| p.id == a.id()).unwrap().hand > 0);

    // Only the host may lower someone else's hand.
    t.deliver(&a, ClientMessage::Hand { id: b.id(), up: false });
    t.deliver(&host, ClientMessage::Hand { id: a.id(), up: false });
    t.deliver(&host, ClientMessage::SetRole { id: b.id(), role: Role::Speaker });
    t.tick();
    let lowered: Vec<_> = each_snapshot!(late.take(), hands).collect();
    assert_eq!(lowered, [HandChange { id: a.id(), hand: 0 }, HandChange { id: b.id(), hand: 0 }]);
    // A speaker cannot raise a hand.
    t.deliver(&b, ClientMessage::Hand { id: b.id(), up: true });
    t.tick();
    assert_eq!(each_snapshot!(late.take(), hands).count(), 0);
}

#[test]
fn the_host_runs_a_poll_answered_by_flying_to_a_planet() {
    let [_, no] = poll_zones(2)[..] else { panic!() };
    // Two players start next to "No" (the bottom planet); a third appears inside it.
    let (mut t, c) = aoi_room(&[(no.0, no.1 - 20.0), (no.0, no.1 - 20.0), (no.0, no.1)]);
    let host = t.host("Hana");
    let a = t.join("Ann");
    t.everyone(&[&host, &a, &c[0], &c[1], &c[2]]);
    let start = |q: &str, opts: &[&str]| ClientMessage::PollStart { question: q.into(), options: opts.iter().map(|s| s.to_string()).collect() };
    t.deliver(&a, start("Tea?", &["Yes", "No"]));
    assert_eq!(kinds(&a.take()), ["error"]);
    t.deliver(&host, start("  Tea?  ", &["Yes", " ", "No"]));
    let Some(ServerMessage::Poll { poll }) = a.take().into_iter().find(|m| matches!(m, ServerMessage::Poll { .. })) else {
        panic!()
    };
    assert_eq!((poll.question.as_str(), poll.options.clone(), poll.open), ("Tea?", vec!["Yes".to_string(), "No".into()], true));

    // Two fly into "No"; the one already there without moving does not vote.
    for p in &c[..2] {
        let msg = ClientMessage::Move { x: no.0, y: no.1, dir: Dir::South, moving: false };
        t.deliver(p, msg);
    }
    t.tick_in(POLL_COUNT_MS + 10.0);
    let counts: Vec<Vec<u16>> = a
        .take()
        .into_iter()
        .filter_map(|m| match m {
            ServerMessage::Snapshot { poll_counts, .. } if !poll_counts.is_empty() => Some(poll_counts),
            _ => None,
        })
        .collect();
    assert_eq!(counts, [vec![0, 2]]);

    // A newcomer gets the open poll in its welcome.
    let late = t.join("Cat");
    let Some(ServerMessage::Welcome { poll: Some(open), .. }) = late.take().into_iter().next() else { panic!() };
    assert_eq!(open.id, poll.id);

    t.deliver(&host, ClientMessage::PollEnd);
    let Some(ServerMessage::Poll { poll: ended }) = a.take().into_iter().find(|m| matches!(m, ServerMessage::Poll { .. })) else {
        panic!()
    };
    assert_eq!((ended.open, ended.counts), (false, vec![0, 2]));
}

#[test]
fn snapshots_carry_the_ticks_time_and_how_old_each_position_is() {
    let mut t = T::hosted();
    let (a, b) = (t.join("Ann"), t.join("Ben"));
    t.everyone(&[&a, &b]);
    t.step(&a, 1.0);
    t.tick_in(40.0);
    let got = b.take();
    let Some(ServerMessage::Snapshot { time, players, .. }) = snapshots(&got).last().copied() else { panic!() };
    assert_eq!(*time as u64, (T0 as u64 + 40) % (1 << 32));
    assert_eq!(players.iter().find(|p| p.state.id == a.id()).unwrap().age, 40);
}

#[test]
fn a_socket_that_missed_a_join_can_ask_who_it_is() {
    let (mut t, c) = setup();
    let ann = &c[0];
    ann.peer.dropping.store(true, Ordering::Relaxed); // e.g. a phone in the background
    let dan = t.join("Dan");
    t.tick();
    ann.peer.dropping.store(false, Ordering::Relaxed);
    t.step(&dan, 1.0);
    t.tick();
    let got = ann.take();
    assert!(moved_ids(&got).contains(&dan.id()));
    assert!(joined_in(&got).is_empty()); // the join is gone for good

    t.deliver(ann, ClientMessage::Who { ids: vec![dan.id(), 9_999, dan.id()] });
    let Some(ServerMessage::Players { players, missing }) = ann.take().into_iter().next() else { panic!() };
    assert_eq!(players.iter().map(|p| (p.id, p.name.as_str())).collect::<Vec<_>>(), [(dan.id(), "Dan")]);
    assert_eq!(missing, [9_999]);
    // Asking again right away is ignored (rate limit).
    t.deliver(ann, ClientMessage::Who { ids: vec![dan.id()] });
    assert!(ann.take().is_empty());
}

// ------------------------------------------------------------ orbit mode

#[test]
fn the_host_gathers_everyone_speakers_on_the_stage_guests_on_the_rings_nobody_moves_no_polls() {
    let mut t = T::hosted();
    let (host, a, b) = (t.host("Hana"), t.join("Ann"), t.join("Ben"));
    t.everyone(&[&host, &a, &b]);
    t.deliver(&host, ClientMessage::SetRole { id: b.id(), role: Role::Speaker });
    t.deliver(&host, ClientMessage::PollStart { question: "Tea?".into(), options: vec!["Yes".into(), "No".into()] });
    t.everyone(&[&host, &a, &b]);

    t.deliver(&a, ClientMessage::Gather);
    assert_eq!(kinds(&a.take()), ["error"]);
    t.deliver(&host, ClientMessage::Gather);
    let got = a.take();
    // The open poll ends first.
    assert_eq!(kinds(&got), ["poll", "orbit"]);
    let ServerMessage::Orbit { active: true, slots, .. } = &got[1] else { panic!() };
    let seat = |id: u16| slots.iter().find(|s| s.id == id).map(|s| s.slot);
    assert_eq!(seat(host.id()), None);
    assert!(seat(b.id()).unwrap() < STAGE_SLOTS);
    assert!(seat(a.id()).unwrap() >= STAGE_SLOTS);

    // Moves are ignored (no correction either), polls refused.
    t.step(&a, 1.0);
    t.tick();
    assert!(moved_ids(&b.take()).is_empty());
    assert!(!kinds(&a.take()).contains(&"correction"));
    host.take();
    t.deliver(&host, ClientMessage::PollStart { question: "Q".into(), options: vec!["x".into(), "y".into()] });
    assert_eq!(kinds(&host.take()), ["error"]);
}

#[test]
fn in_orbit_newcomers_get_a_seat_new_speakers_move_to_the_stage_and_the_host_leaving_changes_nothing() {
    let mut t = T::hosted();
    let (host, a) = (t.host("Hana"), t.join("Ann"));
    t.everyone(&[&host, &a]);
    t.deliver(&host, ClientMessage::Gather);
    t.everyone(&[&host, &a]);

    let late = t.join("Cat");
    let Some(ServerMessage::Welcome { orbit: Some(orbit), .. }) = late.take().into_iter().next() else { panic!() };
    let late_seat = orbit.slots.iter().find(|s| s.id == late.id()).unwrap().slot;
    assert!(late_seat >= STAGE_SLOTS);
    t.tick();
    assert_eq!(each_snapshot!(a.take(), slots).collect::<Vec<_>>(), [SlotChange { id: late.id(), slot: late_seat }]);

    t.deliver(&host, ClientMessage::SetRole { id: a.id(), role: Role::Speaker });
    t.tick();
    assert!(each_snapshot!(late.take(), slots).any(|s| s.id == a.id() && s.slot < STAGE_SLOTS));

    t.close(&host);
    let back = t.host("Hana");
    assert!(matches!(back.take().into_iter().next(), Some(ServerMessage::Welcome { orbit: Some(_), .. })));
}

#[test]
fn release_everyone_goes_back_to_where_they_were_with_a_fresh_view_and_a_shared_seed() {
    let mut t = T::hosted();
    let (host, a, b) = (t.host("Hana"), t.join("Ann"), t.join("Ben"));
    t.everyone(&[&host, &a, &b]);
    let home = (a.me.x, a.me.y);
    t.deliver(&host, ClientMessage::Gather);
    t.everyone(&[&host, &a, &b]);
    // Someone arrives during the orbit: its home is where it arrived, not its seat.
    let late = t.join("Cat");
    late.take();
    t.deliver(&host, ClientMessage::Release);

    let got = a.take();
    assert_eq!(kinds(&got), ["orbit", "view"]);
    let ServerMessage::Orbit { active: false, seed, .. } = got[0] else { panic!() };
    let ServerMessage::View { from, players, .. } = &got[1] else { panic!() };
    assert_eq!(*from, FRESH_VIEW);
    let me = players.iter().find(|p| p.id == a.id()).unwrap();
    assert_eq!((me.x, me.y), home);
    // Every client gets the same seed.
    assert!(late.take().contains(&ServerMessage::Orbit { active: false, seed, start: wire_time(t.now), now: wire_time(t.now), slots: vec![] }));

    // From home a step is accepted (no correction) and seen by others nearby.
    t.step(&a, 2.0);
    t.tick_in(30.0);
    assert!(!kinds(&a.take()).contains(&"correction"));
    let seen = each_snapshot!(b.take(), players).find(|p| p.state.id == a.id()).unwrap();
    assert_eq!((seen.state.x, seen.state.y), (home.0 + 2.0, home.1));
}

#[test]
fn release_a_big_rooms_fresh_views_go_out_a_few_ticks_apart_one_each() {
    let mut t = T::hosted();
    let host = t.host("Hana");
    let mut all = vec![host.clone()];
    all.extend((0..600).map(|i| t.join(&format!("G{i}"))));
    t.everyone(&all.iter().collect::<Vec<_>>());
    t.deliver(&host, ClientMessage::Gather);
    t.everyone(&all.iter().collect::<Vec<_>>());
    t.deliver(&host, ClientMessage::Release);
    let mut views: HashMap<u16, (u16, Vec<PlayerState>)> = HashMap::new();
    let collect = |views: &mut HashMap<u16, (u16, Vec<PlayerState>)>| {
        let mut n = 0;
        for g in &all {
            for m in g.take() {
                if let ServerMessage::View { from: FRESH_VIEW, to, players } = m {
                    assert!(views.insert(g.id(), (to, players)).is_none(), "one fresh view each");
                    n += 1;
                }
            }
        }
        n
    };
    // Not all at once...
    let first = collect(&mut views);
    assert!(first > 0 && first < all.len());
    // ...but all within a few ticks.
    for _ in 0..5 {
        t.tick();
        collect(&mut views);
    }
    assert_eq!(views.len(), all.len());
    // Each view holds its player and the host, and players in one cell get the same one.
    let mut by_cell: HashMap<u16, String> = HashMap::new();
    for (id, (to, players)) in &views {
        let ids: Vec<u16> = players.iter().map(|p| p.id).collect();
        assert!(ids.contains(id) && ids.contains(&host.id()));
        let key = format!("{players:?}");
        assert_eq!(by_cell.entry(*to).or_insert_with(|| key.clone()), &key);
    }
}

#[test]
fn newcomers_appear_where_the_room_is_emptiest() {
    // A crowd all in one spot...
    let crowd: Vec<(f64, f64)> = (0..40).map(|i| (6_200.0 + (i % 8) as f64 * 20.0, 5_000.0 + (i / 8) as f64 * 20.0)).collect();
    let (mut t, _) = aoi_room(&crowd);
    t.room.opts.spawn = None;
    for n in 0..5 {
        let c = t.join(&format!("New {n}"));
        // ...and nobody new anywhere near it.
        assert!(!in_view(6_260.0, 5_040.0, cell_of(c.me.x, c.me.y)), "spawned at {},{}", c.me.x, c.me.y);
    }
}

// ---------------------------------------------------------------- seats by account

fn account(id: &str) -> Option<TicketUser> {
    Some(TicketUser { id: id.into(), ev: true })
}

fn seat_room(grace: Option<f64>) -> T {
    T::new(RoomOptions {
        is_host_key: Box::new(|k| k == "key"),
        spawn: Some(together()),
        seat_grace_ms: grace.unwrap_or(SEAT_GRACE_MS),
        ..Default::default()
    })
}

/// The latest role a client heard for a player.
fn role_seen(c: &Client, id: u16) -> Option<Role> {
    c.received()
        .into_iter()
        .filter_map(|m| match m {
            ServerMessage::Role { id: i, role } if i == id => Some(role),
            _ => None,
        })
        .last()
}

#[test]
fn a_signed_in_players_account_stays_on_this_server() {
    let mut t = seat_room(None);
    let ana = t.join_as("Ana", "", account("42"), false);
    let bo = t.join("Bo");
    assert_eq!(t.room.account_of(ana.id()), account("42").as_ref());
    assert_eq!(t.room.account_of(bo.id()), None);
}

#[test]
fn seats_a_speaker_who_drops_comes_back_a_speaker() {
    let mut t = seat_room(None);
    let host = t.join_as("Host", "key", None, false);
    let first = t.join_as("Ana", "", account("1"), false);
    t.deliver(&host, ClientMessage::SetRole { id: first.id(), role: Role::Speaker });
    t.close(&first);
    assert_eq!(t.join_as("Ana", "", account("1"), true).me.role, Role::Speaker);
    // A guest account, or nobody signed in, gets nothing.
    assert_eq!(t.join_as("Bo", "", account("2"), false).me.role, Role::Guest);
    assert_eq!(t.join("Anon").me.role, Role::Guest);
}

#[test]
fn seats_the_host_account_is_the_host_on_any_device_and_the_old_one_steps_down() {
    let mut t = seat_room(None);
    let laptop = t.join_as("Ana", "key", account("1"), false);
    assert_eq!(laptop.me.role, Role::Host);
    let phone = t.join_as("Ana", "", account("1"), false); // no host key on the phone
    assert_eq!(phone.me.role, Role::Host);
    assert_eq!(role_seen(&laptop, laptop.id()), Some(Role::Guest));
}

#[test]
fn seats_a_speaker_moving_to_another_device_is_told_on_the_old_one() {
    let mut t = seat_room(None);
    let host = t.join_as("Host", "key", None, false);
    let laptop = t.join_as("Ana", "", account("1"), false);
    t.deliver(&host, ClientMessage::SetRole { id: laptop.id(), role: Role::Speaker });
    assert_eq!(t.join_as("Ana", "", account("1"), false).me.role, Role::Speaker);
    assert_eq!(role_seen(&laptop, laptop.id()), Some(Role::Guest));
    assert!(laptop.received().iter().any(|m| matches!(m, ServerMessage::Error { message } if message.contains("another device"))));
}

#[test]
fn seats_a_reconnect_does_not_take_a_seat_held_live_on_another_device() {
    let mut t = seat_room(None);
    let laptop = t.join_as("Ana", "key", account("1"), false);
    let phone = t.join_as("Ana", "", account("1"), false);
    // The laptop wakes up and rejoins by itself: the phone stays the host.
    t.close(&laptop);
    assert_eq!(t.join_as("Ana", "", account("1"), true).me.role, Role::Guest);
    assert_eq!(role_seen(&phone, phone.id()), None);
    // But when the phone drops, the next reconnect gets the seat.
    t.close(&phone);
    assert_eq!(t.join_as("Ana", "", account("1"), true).me.role, Role::Host);
}

#[test]
fn seats_are_lost_when_the_host_demotes_them_when_someone_else_hosts_or_after_the_grace() {
    {
        let mut t = seat_room(None);
        let host = t.join_as("Host", "key", None, false);
        let a = t.join_as("Ana", "", account("1"), false);
        t.deliver(&host, ClientMessage::SetRole { id: a.id(), role: Role::Speaker });
        t.deliver(&host, ClientMessage::SetRole { id: a.id(), role: Role::Guest });
        t.close(&a);
        assert_eq!(t.join_as("Ana", "", account("1"), false).me.role, Role::Guest);
    }
    {
        let mut t = seat_room(None);
        let a = t.join_as("Ana", "key", account("1"), false);
        t.close(&a);
        t.join_as("Bo", "key", account("2"), false); // the key moved on while Ana was away
        assert_eq!(t.join_as("Ana", "", account("1"), false).me.role, Role::Guest);
    }
    {
        let mut t = seat_room(None);
        let host = t.join_as("Host", "key", None, false);
        let a = t.join_as("Ana", "", account("1"), false);
        t.deliver(&host, ClientMessage::SetRole { id: a.id(), role: Role::Speaker });
        t.close(&a);
        t.now += SEAT_GRACE_MS + 1.0;
        assert_eq!(t.join_as("Ana", "", account("1"), false).me.role, Role::Guest);
    }
}

#[test]
fn seats_a_returning_speaker_waits_for_a_free_stage() {
    let mut t = seat_room(None);
    let host = t.join_as("Host", "key", None, false);
    let a = t.join_as("Ana", "", account("1"), false);
    t.deliver(&host, ClientMessage::SetRole { id: a.id(), role: Role::Speaker });
    t.close(&a);
    // Meanwhile the host fills every speaker slot.
    for i in 0..8 {
        let g = t.join(&format!("G{i}"));
        t.deliver(&host, ClientMessage::SetRole { id: g.id(), role: Role::Speaker });
    }
    assert_eq!(t.join_as("Ana", "", account("1"), false).me.role, Role::Guest);
}

#[test]
fn seats_the_room_says_where_an_account_holds_one() {
    let mut t = seat_room(Some(1_000.0));
    assert_eq!(t.room.seat_of("1", t.now), None);
    let a = t.join_as("Ana", "key", account("1"), false);
    assert_eq!(t.room.seat_of("1", t.now).map(|s| s.role), Some(Role::Host));
    t.close(&a);
    let seat = t.room.seat_of("1", t.now).expect("within the grace");
    assert_eq!((seat.role, seat.holder), (Role::Host, None));
    assert_eq!(t.room.seat_of("1", t.now + 2_000.0), None);
}
