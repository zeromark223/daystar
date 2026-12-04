//! Rooms by id, each in its own task. A room is created by its first connection
//! and drops itself when its last connection closes (unless one is arriving at
//! that very moment). Rooms run on any of the runtime's threads; each room's
//! state stays on one task, so it needs no locks.

use crate::host_key::is_host_key;
use crate::overcharge::{Pacer, RoomLoad};
use crate::room::{ConnId, Peer, Room, RoomOptions, Seat};
use crate::stats::{Stats, epoch_ms};
use crate::ticket::{TicketUser, constant_time_eq};
use bytes::Bytes;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};

pub enum Event {
    Open { conn: ConnId, peer: Arc<dyn Peer>, account: Option<TicketUser>, reconnect: bool },
    Frame { conn: ConnId, data: Bytes },
    Close { conn: ConnId },
    /// The seat an account holds in this room, if any.
    SeatOf { account: String, reply: oneshot::Sender<Option<Seat>> },
}

struct Handle {
    events: mpsc::UnboundedSender<Event>,
    /// Connections attached to the room, counted before their Open event arrives.
    conns: Arc<AtomicUsize>,
}

pub struct Registry {
    rooms: Mutex<HashMap<String, Handle>>,
    stats: Arc<Stats>,
    secret: Arc<str>,
    dev_token: Arc<str>,
}

impl Registry {
    pub fn new(stats: Arc<Stats>, secret: Arc<str>, dev_token: Arc<str>) -> Arc<Registry> {
        Arc::new(Registry { rooms: Mutex::new(HashMap::new()), stats, secret, dev_token })
    }

    /// The room's event channel for a new connection (creating the room if needed).
    pub fn acquire(self: &Arc<Self>, room: &str) -> mpsc::UnboundedSender<Event> {
        let mut rooms = self.rooms.lock().unwrap();
        let handle = rooms.entry(room.to_string()).or_insert_with(|| {
            let (tx, rx) = mpsc::unbounded_channel();
            let conns = Arc::new(AtomicUsize::new(0));
            let (id, secret, dev, stats) = (room.to_string(), self.secret.clone(), self.dev_token.clone(), self.stats.clone());
            let health = self.stats.clone();
            let stats_for_room = self.stats.clone();
            let opts = RoomOptions {
                is_host_key: Box::new(move |key| is_host_key(&id, key, &secret)),
                is_dev_token: Box::new(move |token| constant_time_eq(token.as_bytes(), dev.as_bytes())),
                health: Some(Box::new(move || health.health_line())),
                stats: Some(stats),
                ..Default::default()
            };
            tokio::spawn(run(Room::new(opts), room.to_string(), rx, self.clone(), conns.clone(), stats_for_room));
            self.stats.rooms.fetch_add(1, Ordering::Relaxed);
            Handle { events: tx, conns }
        });
        handle.conns.fetch_add(1, Ordering::SeqCst);
        handle.events.clone()
    }

    /// Called by a room whose last connection closed; true when it was removed.
    fn release_if_empty(&self, room: &str, conns: &AtomicUsize) -> bool {
        let mut rooms = self.rooms.lock().unwrap();
        if conns.load(Ordering::SeqCst) != 0 {
            return false;
        }
        rooms.remove(room);
        self.stats.rooms.fetch_sub(1, Ordering::Relaxed);
        true
    }

    /// The live room where an account holds a seat (connected or within the
    /// grace), the latest one taken: (room, seat).
    pub async fn seat_of(&self, account: &str) -> Option<(String, Seat)> {
        let asks: Vec<_> = {
            let rooms = self.rooms.lock().unwrap();
            rooms
                .iter()
                .filter_map(|(id, h)| {
                    let (reply, answer) = oneshot::channel();
                    h.events.send(Event::SeatOf { account: account.to_string(), reply }).ok()?;
                    Some((id.clone(), answer))
                })
                .collect()
        };
        let mut best: Option<(String, Seat)> = None;
        for (room, answer) in asks {
            let Ok(Ok(Some(seat))) = tokio::time::timeout(Duration::from_secs(2), answer).await else { continue };
            if best.as_ref().is_none_or(|(_, b)| seat.since > b.since) {
                best = Some((room, seat));
            }
        }
        best
    }
}

/// Most events handled before looking at the clock again. The room does not
/// yield in between on purpose: a yielding room waits behind thousands of socket
/// tasks and falls behind (measured: joins and ticks stalled at 9,000 players).
const BATCH: usize = 1024;

fn period(hz: u32) -> Duration {
    Duration::from_secs_f64(1.0 / hz.max(1) as f64)
}

/// The room's task: events in batches, and ticks on its own clock.
async fn run(
    mut room: Room,
    id: String,
    mut events: mpsc::UnboundedReceiver<Event>,
    registry: Arc<Registry>,
    conns: Arc<AtomicUsize>,
    stats: Arc<Stats>,
) {
    let mut next_tick = tokio::time::Instant::now();
    let mut hz = room.tick_hz();
    let mut pace = Pace { pacer: Pacer::default(), window: tokio::time::Instant::now(), stats };
    loop {
        let event = if room.ticking {
            tokio::select! {
                e = events.recv() => e,
                _ = tokio::time::sleep_until(next_tick) => {
                    tick(&mut room, &mut next_tick, hz, &mut pace);
                    continue;
                }
            }
        } else {
            events.recv().await
        };
        let Some(first) = event else { break };
        // Then whatever else is queued, in one go: under load this is where the time goes.
        let (mut next, mut handled) = (Some(first), 0);
        while let Some(event) = next.take() {
            let was_ticking = room.ticking;
            if handle(&mut room, event, &conns) && registry.release_if_empty(&id, &conns) {
                return;
            }
            // Started ticking, or the rate changed: the next tick is a period from now.
            if (room.ticking && !was_ticking) || room.tick_hz() != hz {
                hz = room.tick_hz();
                next_tick = tokio::time::Instant::now() + period(hz);
            }
            if room.ticking && tokio::time::Instant::now() >= next_tick {
                tick(&mut room, &mut next_tick, hz, &mut pace);
            }
            handled += 1;
            if handled < BATCH {
                next = events.try_recv().ok();
            }
        }
    }
}

/// Handle one event; true when the last connection closed.
fn handle(room: &mut Room, event: Event, conns: &AtomicUsize) -> bool {
    match event {
        Event::Open { conn, peer, account, reconnect } => room.accept(conn, peer, account, reconnect),
        Event::Frame { conn, data } => room.message(conn, &data, epoch_ms()),
        Event::Close { conn } => {
            room.close(conn, epoch_ms());
            return conns.fetch_sub(1, Ordering::SeqCst) == 1;
        }
        Event::SeatOf { account, reply } => {
            let _ = reply.send(room.seat_of(&account, epoch_ms()));
        }
    }
    false
}

/// The room's overcharge: its pacer, the window it is timing, and where it reports.
struct Pace {
    pacer: Pacer,
    window: tokio::time::Instant,
    stats: Arc<Stats>,
}

/// Run a tick and schedule the next; a late room skips ahead instead of bursting.
/// How late it started and how long it took feed the overcharge.
fn tick(room: &mut Room, next_tick: &mut tokio::time::Instant, hz: u32, pace: &mut Pace) {
    let started = tokio::time::Instant::now();
    pace.stats.record_tick_late(started.saturating_duration_since(*next_tick).as_secs_f64() * 1000.0, room.player_count());
    room.tick(epoch_ms());
    let now = tokio::time::Instant::now();
    pace.pacer.record_tick(now - started);
    // Once a second: the room's share of a thread, and the rate that fits the server's budget.
    let elapsed = now - pace.window;
    if elapsed >= Duration::from_secs(1) {
        pace.window = now;
        let (share, rate) = pace.pacer.second(elapsed, room.snapshot_hz(), pace.stats.room_budget());
        if let Some(rate) = rate {
            room.set_rate(rate);
        }
        pace.stats.record_room(RoomLoad { share, hz: room.snapshot_hz(), players: room.player_count() });
        pace.stats.record_tally(room.take_tally());
    }
    *next_tick += period(hz);
    if *next_tick < now {
        *next_tick = now + period(hz);
    }
}
