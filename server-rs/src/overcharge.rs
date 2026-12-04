//! Overcharge: when the server runs hot, rooms send fewer snapshots per player
//! (20 down to 10 a second), the costliest rooms first.
//!
//! Two halves:
//!
//! - **The server** ([`Overcharge`]) watches what players feel, not a proxy for
//!   it: how late room ticks start (a tick waiting for a thread is a snapshot
//!   arriving late), how busy the runtime's threads are, and outgoing traffic
//!   against `EGRESS_BUDGET_MBPS`. When it runs hot it sets a **room budget**: the
//!   share of a thread one room's ticks may use, just under what the costliest
//!   room uses now. When it has been calm for a while it raises the budget again.
//! - **Each room** ([`Pacer`]) times its own ticks. Their cost is close to
//!   proportional to the snapshot rate, so a room works out the rate that fits
//!   the budget directly (`budget / cost per Hz`) instead of feeling its way in
//!   small steps. Small rooms cost little and keep 20 Hz while a big one slows.

use crate::constants::TICK_RATE;
use std::time::Duration;

pub const MIN_HZ: u32 = 10;
pub const MAX_HZ: u32 = TICK_RATE;
const STEP_HZ: u32 = 2;

/// Hot when this share of players' ticks starts later than this (p95, ms):
/// a fifth of a 20 Hz period.
const LATE_HOT_MS: f64 = 10.0;
/// Calm enough to climb back below this.
const LATE_CALM_MS: f64 = 3.0;
/// The runtime's threads are saturated at this average busy share...
const BUSY_HOT: f64 = 0.92;
/// ...and have room to spare below this (after the predicted climb).
const BUSY_CALM: f64 = 0.8;
/// Egress over this share of its budget is hot; a climb must stay under the second.
const EGRESS_HOT: f64 = 0.9;
const EGRESS_CALM: f64 = 0.75;
/// Seconds in a row before acting: slow down quickly, speed up slowly.
const HOT_SEC: u32 = 2;
const CALM_SEC: u32 = 10;
/// A hot server sets the budget this far under the costliest room's share...
const CUT: f64 = 0.85;
/// ...and a calm one raises it by this factor.
const RAISE: f64 = 1.25;

/// One room's last second, as its pacer reported it.
#[derive(Clone, Copy, Debug)]
pub struct RoomLoad {
    /// Share of a thread its ticks took (0.3 = 300 ms of tick work a second).
    pub share: f64,
    /// Snapshots per second its players get.
    pub hz: u32,
    pub players: usize,
}

/// One second of the whole server.
#[derive(Clone, Debug, Default)]
pub struct Load {
    /// p95 of how late ticks started, weighted by the players each tick serves (ms).
    pub late_p95_ms: f64,
    /// Average busy share of the runtime's threads (0..1).
    pub busy: f64,
    pub egress_mbps: f64,
    pub rooms: Vec<RoomLoad>,
}

pub struct Overcharge {
    /// The share of a thread one room may use; infinite: no limit.
    pub budget: f64,
    /// Load score: 1.0 is the hot threshold (the highest of lateness, busy and egress).
    pub score: f64,
    egress_budget_mbps: Option<f64>,
    hot: u32,
    calm: u32,
}

impl Overcharge {
    pub fn new(egress_budget_mbps: Option<f64>) -> Overcharge {
        Overcharge { budget: f64::INFINITY, score: 0.0, egress_budget_mbps, hot: 0, calm: 0 }
    }

    /// Feed one second; returns the new room budget when it changed.
    pub fn observe(&mut self, load: &Load) -> Option<f64> {
        let egress = self.egress_budget_mbps.map_or(0.0, |b| load.egress_mbps / b);
        self.score = (load.late_p95_ms / LATE_HOT_MS).max(load.busy / BUSY_HOT).max(egress / EGRESS_HOT);
        // Rooms that can still slow down, and the costliest of them.
        let costliest = load.rooms.iter().filter(|r| r.hz > MIN_HZ).map(|r| r.share).fold(0.0, f64::max);
        let capped = self.budget.is_finite();

        if self.score >= 1.0 {
            self.calm = 0;
            // Nothing left to slow down: wait for the load to change instead.
            self.hot = if costliest > 0.0 { self.hot + 1 } else { 0 };
        } else {
            self.hot = 0;
            let calm = load.late_p95_ms < LATE_CALM_MS && load.busy * RAISE < BUSY_CALM && egress * RAISE < EGRESS_CALM;
            self.calm = if capped && calm { self.calm + 1 } else { 0 };
        }
        if self.hot >= HOT_SEC {
            return Some(self.set(self.budget.min(costliest) * CUT));
        }
        if self.calm >= CALM_SEC {
            let raised = self.budget * RAISE;
            // One room runs on one thread at a time: past a whole one there is no limit left.
            return Some(self.set(if raised >= 1.0 { f64::INFINITY } else { raised }));
        }
        None
    }

    fn set(&mut self, budget: f64) -> f64 {
        self.budget = budget;
        self.hot = 0;
        self.calm = 0;
        budget
    }
}

/// A room's own controller: times its ticks and picks its snapshot rate for
/// the server's budget, once a second.
pub struct Pacer {
    /// Per-player snapshot rate the room was given.
    pub rate: u32,
    tick_time: Duration,
    /// Seconds in a row a higher rate would have fitted.
    room_to_climb: u32,
}

impl Default for Pacer {
    fn default() -> Self {
        Pacer { rate: MAX_HZ, tick_time: Duration::ZERO, room_to_climb: 0 }
    }
}

/// Seconds in a row a higher rate must fit before a room climbs a step.
const CLIMB_SEC: u32 = 3;

impl Pacer {
    pub fn record_tick(&mut self, took: Duration) {
        self.tick_time += took;
    }

    /// Close a window of `elapsed`: the room's share of a thread, and its new
    /// rate when it changed. `hz` is what its players got (a room of 2,000+
    /// players is held to 10 Hz whatever its rate).
    pub fn second(&mut self, elapsed: Duration, hz: u32, budget: f64) -> (f64, Option<u32>) {
        let share = self.tick_time.as_secs_f64() / elapsed.as_secs_f64().max(1e-3);
        self.tick_time = Duration::ZERO;
        let fits = if budget.is_finite() && share > 0.0 && hz > 0 {
            // Even rates, as the 2 Hz steps players are used to.
            let per_hz = share / hz as f64;
            ((budget / per_hz) as u32 / STEP_HZ * STEP_HZ).clamp(MIN_HZ, MAX_HZ)
        } else {
            MAX_HZ
        };
        if fits < self.rate {
            self.room_to_climb = 0;
            self.rate = fits;
            return (share, Some(fits));
        }
        if fits > self.rate {
            self.room_to_climb += 1;
            if self.room_to_climb >= CLIMB_SEC {
                self.room_to_climb = 0;
                self.rate = (self.rate + STEP_HZ).min(fits);
                return (share, Some(self.rate));
            }
        } else {
            self.room_to_climb = 0;
        }
        (share, None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rooms(shares: &[(f64, u32)]) -> Vec<RoomLoad> {
        shares.iter().map(|&(share, hz)| RoomLoad { share, hz, players: 1000 }).collect()
    }

    #[test]
    fn late_ticks_cap_the_costliest_room_then_calm_lifts_the_cap() {
        let mut o = Overcharge::new(None);
        let hot = Load { late_p95_ms: 30.0, busy: 0.7, egress_mbps: 0.0, rooms: rooms(&[(0.6, 20), (0.05, 20)]) };
        assert_eq!(o.observe(&hot), None, "one hot second is not enough");
        let budget = o.observe(&hot).unwrap();
        assert!((budget - 0.51).abs() < 1e-9);
        // Still hot: under the costliest room's new share.
        o.observe(&Load { rooms: rooms(&[(0.5, 16), (0.05, 20)]), ..hot.clone() });
        let budget = o.observe(&Load { rooms: rooms(&[(0.5, 16), (0.05, 20)]), ..hot.clone() }).unwrap();
        assert!((budget - 0.425).abs() < 1e-9);

        let calm = Load { late_p95_ms: 1.0, busy: 0.4, egress_mbps: 0.0, rooms: rooms(&[(0.4, 14)]) };
        let mut raised = Vec::new();
        for _ in 0..40 {
            raised.extend(o.observe(&calm));
        }
        assert_eq!(raised.len(), 4);
        assert!(raised[2] < 1.0 && raised[3].is_infinite(), "{raised:?}");
    }

    #[test]
    fn busy_threads_or_egress_are_hot_too_but_rooms_at_the_floor_are_left_alone() {
        let mut o = Overcharge::new(Some(1_000.0));
        let busy = Load { late_p95_ms: 0.0, busy: 0.97, egress_mbps: 0.0, rooms: rooms(&[(0.3, 20)]) };
        o.observe(&busy);
        assert!(o.observe(&busy).is_some());
        let mut o = Overcharge::new(Some(1_000.0));
        let egress = Load { egress_mbps: 950.0, ..Load { rooms: rooms(&[(0.3, 20)]), ..Default::default() } };
        o.observe(&egress);
        assert!(o.observe(&egress).is_some());
        let mut o = Overcharge::new(None);
        let floor = Load { late_p95_ms: 40.0, rooms: rooms(&[(0.9, MIN_HZ)]), ..Default::default() };
        for _ in 0..10 {
            assert_eq!(o.observe(&floor), None);
        }
    }

    #[test]
    fn a_pacer_jumps_to_the_rate_that_fits_and_climbs_back_in_steps() {
        let mut p = Pacer::default();
        let second = Duration::from_secs(1);
        // 600 ms of ticks at 20 Hz: 30 ms per Hz; a 0.4 budget fits 13 Hz, so 12.
        p.record_tick(Duration::from_millis(600));
        assert_eq!(p.second(second, 20, 0.4).1, Some(12));
        // Never below the floor.
        p.record_tick(Duration::from_millis(900));
        assert_eq!(p.second(second, 12, 0.1).1, Some(MIN_HZ));
        // No limit: back up 2 Hz at a time, every few seconds.
        let mut rates = Vec::new();
        for _ in 0..20 {
            p.record_tick(Duration::from_millis(200));
            let hz = p.rate;
            rates.extend(p.second(second, hz, f64::INFINITY).1);
        }
        assert_eq!(rates, [12, 14, 16, 18, 20]);
    }
}
