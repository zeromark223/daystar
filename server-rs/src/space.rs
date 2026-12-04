//! The shape of the world (shared/src/space.ts): players live in the ring
//! between the sun and the edge of the disc.

use crate::constants::*;
use rand::RngExt;

/// Allowance for positions rounded to the wire grid.
const EPSILON: f64 = 0.5;
/// Constrained positions stay this far inside the limits.
const MARGIN: f64 = 1.0;

/// Whether a player may be at (x, y): outside the sun, inside the world.
/// Squared distances: this runs on every move.
pub fn can_be_at(x: f64, y: f64) -> bool {
    if !x.is_finite() || !y.is_finite() {
        return false;
    }
    let (dx, dy) = (x - WORLD_CENTER.0, y - WORLD_CENTER.1);
    let r2 = dx * dx + dy * dy;
    r2 >= (SUN_RADIUS - EPSILON).powi(2) && r2 <= (WORLD_RADIUS + EPSILON).powi(2)
}

/// The nearest allowed position; players slide along the sun and the edge.
pub fn constrain(x: f64, y: f64) -> (f64, f64) {
    let (dx, dy) = (x - WORLD_CENTER.0, y - WORLD_CENTER.1);
    let r = dx.hypot(dy);
    let limit = if r > WORLD_RADIUS - MARGIN {
        WORLD_RADIUS - MARGIN
    } else if r < SUN_RADIUS + MARGIN {
        SUN_RADIUS + MARGIN
    } else {
        return (x, y);
    };
    // Exactly at the center there is no direction to push along; pick one.
    let (ux, uy) = if r == 0.0 { (1.0, 0.0) } else { (dx / r, dy / r) };
    (WORLD_CENTER.0 + ux * limit, WORLD_CENTER.1 + uy * limit)
}

/// Near a random player already in the room, or on a ring around the sun.
pub fn spawn_point(others: &[(f64, f64)]) -> (f64, f64) {
    let mut rng = rand::rng();
    let angle = rng.random::<f64>() * std::f64::consts::TAU;
    if !others.is_empty() {
        let near = others[rng.random_range(0..others.len())];
        let d = SPAWN_NEAR.0 + rng.random::<f64>() * (SPAWN_NEAR.1 - SPAWN_NEAR.0);
        return constrain(near.0 + angle.cos() * d, near.1 + angle.sin() * d);
    }
    let d = SPAWN_RING.0 + rng.random::<f64>() * (SPAWN_RING.1 - SPAWN_RING.0);
    (WORLD_CENTER.0 + angle.cos() * d, WORLD_CENTER.1 + angle.sin() * d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sun_and_the_edge_are_off_limits() {
        assert!(!can_be_at(5_000.0, 5_000.0));
        assert!(!can_be_at(5_000.0, 5_150.0));
        assert!(can_be_at(5_000.0, 5_300.0));
        assert!(can_be_at(5_000.0, 9_999.0));
        assert!(!can_be_at(5_000.0, 10_100.0));
        assert!(!can_be_at(f64::NAN, 5_000.0));
    }

    #[test]
    fn spawn_and_constrain_stay_in_the_world() {
        for _ in 0..1_000 {
            let (x, y) = spawn_point(&[(5_000.0, 5_250.0)]);
            assert!(can_be_at(x, y), "{x},{y}");
            let (x, y) = spawn_point(&[]);
            assert!(can_be_at(x, y), "{x},{y}");
        }
        for (x, y) in [(5_000.0, 5_000.0), (5_000.0, 5_100.0), (0.0, 0.0), (20_000.0, 5_000.0)] {
            let (cx, cy) = constrain(x, y);
            assert!(can_be_at(cx, cy), "{x},{y} -> {cx},{cy}");
        }
        assert_eq!(constrain(6_000.0, 5_000.0), (6_000.0, 5_000.0));
    }
}
