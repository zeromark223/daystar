//! Orbit mode (shared/src/orbit.ts): the host gathers everyone around the sun.
//! The server gives each player a seat (a slot) and the moment the orbit
//! started; where a slot is at any time is this file's function, so every client
//! draws the same sky without the server sending positions while it lasts.
//!
//! Slots 0..STAGE_SLOTS-1 are the stage ring next to the sun, for speakers; the
//! rest fill rings outward. Outer rings turn slower (period ~ radius^1.5).

use crate::constants::{MAX_SPEAKERS, WORLD_CENTER};
use crate::protocol::Dir;
use std::f64::consts::{PI, TAU};
use std::sync::Mutex;

pub const STAGE_SLOTS: u16 = MAX_SPEAKERS as u16;
pub const STAGE_RADIUS: f64 = 420.0;
pub const FIRST_RING: f64 = 620.0;
pub const RING_GAP: f64 = 80.0;
/// Room along a ring per player (px).
pub const SEAT_SPACING: f64 = 60.0;
/// The stage ring goes round once in this many seconds.
pub const STAGE_PERIOD_S: f64 = 60.0;
pub const NO_SLOT: u16 = 0xffff;

#[derive(Clone, Copy)]
struct Ring {
    radius: f64,
    capacity: u32,
    /// Where this ring's seats start in slot numbers.
    first: u32,
    /// Seats are taken in this order around the ring, so a half-full ring is still even.
    stride: u32,
    phase: f64,
    /// Radians per second.
    speed: f64,
}

fn gcd(a: u32, b: u32) -> u32 {
    if b == 0 { a } else { gcd(b, a % b) }
}

fn ring(radius: f64, capacity: u32, first: u32, index: u32) -> Ring {
    // Math.round in JavaScript: halves round up.
    let mut stride = ((capacity as f64 * 0.618 + 0.5).floor() as u32).max(1);
    while gcd(stride, capacity) != 1 {
        stride += 1;
    }
    let period = STAGE_PERIOD_S * (radius / STAGE_RADIUS).powf(1.5);
    Ring { radius, capacity, first, stride, phase: index as f64 * 0.53, speed: TAU / period }
}

fn ring_for(slot: u16) -> Ring {
    if slot < STAGE_SLOTS {
        return ring(STAGE_RADIUS, STAGE_SLOTS as u32, 0, 0);
    }
    static RINGS: Mutex<Vec<Ring>> = Mutex::new(Vec::new());
    let mut rings = RINGS.lock().unwrap();
    let slot = slot as u32;
    loop {
        if let Some(last) = rings.last() {
            if slot < last.first + last.capacity {
                break;
            }
        }
        let index = rings.len() as u32;
        let radius = FIRST_RING + index as f64 * RING_GAP;
        let capacity = (TAU * radius / SEAT_SPACING).floor() as u32;
        let first = rings.last().map_or(STAGE_SLOTS as u32, |l| l.first + l.capacity);
        rings.push(ring(radius, capacity, first, index + 1));
    }
    *rings.iter().find(|r| slot < r.first + r.capacity).expect("rings cover the slot")
}

/// Facing for a movement vector, favoring the dominant axis (shared/src/direction.ts).
pub fn facing(vx: f64, vy: f64, current: Dir) -> Dir {
    let (ax, ay) = (vx.abs(), vy.abs());
    if ax > ay {
        return if vx > 0.0 { Dir::East } else { Dir::West };
    }
    if ay > ax {
        return if vy > 0.0 { Dir::South } else { Dir::North };
    }
    if ax == 0.0 {
        return current;
    }
    let horizontal = if vx > 0.0 { Dir::East } else { Dir::West };
    let vertical = if vy > 0.0 { Dir::South } else { Dir::North };
    if current == horizontal || current == vertical { current } else { vertical }
}

/// Where seat `slot` is `seconds` after the orbit started, and which way it faces.
pub fn orbit_position(slot: u16, seconds: f64) -> (f64, f64, Dir) {
    let r = ring_for(slot);
    let seat = ((slot as u32 - r.first) * r.stride) % r.capacity;
    let angle = r.phase + 2.0 * PI * seat as f64 / r.capacity as f64 + r.speed * seconds;
    let x = WORLD_CENTER.0 + angle.cos() * r.radius;
    let y = WORLD_CENTER.1 + angle.sin() * r.radius;
    // Moving clockwise on screen: along (-sin, cos).
    (x, y, facing(-angle.sin(), angle.cos(), Dir::South))
}

/// The lowest free seat for a role: the stage for speakers (if one is free), the rings otherwise.
pub fn free_slot(speaker: bool, taken: impl Fn(u16) -> bool) -> u16 {
    if speaker {
        if let Some(s) = (0..STAGE_SLOTS).find(|&s| !taken(s)) {
            return s;
        }
    }
    (STAGE_SLOTS..NO_SLOT).find(|&s| !taken(s)).unwrap_or(NO_SLOT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::space::can_be_at;

    #[test]
    fn seats_are_apart_and_in_the_world() {
        let spots: Vec<_> = (0..400u16).map(|s| orbit_position(s, 12.5)).collect();
        for (i, a) in spots.iter().enumerate() {
            assert!(can_be_at(a.0, a.1));
            for b in &spots[i + 1..] {
                assert!((a.0 - b.0).hypot(a.1 - b.1) > 20.0);
            }
        }
        // The stage is the ring next to the sun.
        let (x, y, _) = orbit_position(3, 0.0);
        assert!(((x - 5_000.0).hypot(y - 5_000.0) - STAGE_RADIUS).abs() < 1e-6);
    }

    #[test]
    fn free_slots_go_to_the_stage_for_speakers_only() {
        assert_eq!(free_slot(true, |s| s < 2), 2);
        assert_eq!(free_slot(false, |_| false), STAGE_SLOTS);
        assert_eq!(free_slot(true, |s| s < STAGE_SLOTS), STAGE_SLOTS);
    }

    #[test]
    fn facing_favors_the_dominant_axis() {
        assert_eq!(facing(1.0, 0.2, Dir::South), Dir::East);
        assert_eq!(facing(0.1, -1.0, Dir::South), Dir::North);
        assert_eq!(facing(0.0, 0.0, Dir::West), Dir::West);
        assert_eq!(facing(1.0, 1.0, Dir::East), Dir::East);
        assert_eq!(facing(1.0, 1.0, Dir::North), Dir::South);
    }
}
