//! Area of interest on a grid of AOI_CELL squares (shared/src/aoi.ts). Each
//! cell's viewers get the moves of everyone close enough to the cell's center
//! that they might be within AOI_RADIUS of a viewer anywhere in the cell.

use crate::constants::{AOI_CELL, AOI_RADIUS};
use std::sync::OnceLock;

/// Cells per row in a key; the 10,000 px world needs 27.
const ROW: u16 = 64;
const ROWS: u16 = 32;
/// Map cells there are: a cell's key is below this, so per-cell tables are Vecs.
pub const CELLS: usize = (ROW * ROWS) as usize;

/// Map cell of a position (clamped into the grid).
pub fn cell_of(x: f64, y: f64) -> u16 {
    let cx = ((x / AOI_CELL).floor().max(0.0) as u16).min(ROW - 1);
    let cy = ((y / AOI_CELL).floor().max(0.0) as u16).min(ROWS - 1);
    cy * ROW + cx
}

fn center(cell: u16) -> (f64, f64) {
    (((cell % ROW) as f64 + 0.5) * AOI_CELL, ((cell / ROW) as f64 + 0.5) * AOI_CELL)
}

/// From a cell's center: AOI_RADIUS plus the farthest a viewer can be inside the cell.
pub const VIEW_REACH: f64 = AOI_RADIUS + AOI_CELL * std::f64::consts::FRAC_1_SQRT_2;
const REACH_SQ: f64 = VIEW_REACH * VIEW_REACH;
const MEET: f64 = VIEW_REACH + AOI_CELL * std::f64::consts::FRAC_1_SQRT_2;

/// Whether a player at (x, y) is in view of the viewers of `cell`.
pub fn in_view(x: f64, y: f64, cell: u16) -> bool {
    let c = center(cell);
    let (dx, dy) = (x - c.0, y - c.1);
    dx * dx + dy * dy <= REACH_SQ
}

/// Cheap pre-check: whether any point of `other` can be in view of `cell`.
pub fn cells_meet(cell: u16, other: u16) -> bool {
    let (a, b) = (center(cell), center(other));
    let (dx, dy) = (a.0 - b.0, a.1 - b.1);
    dx * dx + dy * dy <= MEET * MEET
}

/// Whether every point of `other` is in view of `cell` (its farthest corner is).
pub fn cell_fully_in_view(other: u16, cell: u16) -> bool {
    let (c, o) = (center(cell), center(other));
    let dx = (o.0 - c.0).abs() + AOI_CELL / 2.0;
    let dy = (o.1 - c.1).abs() + AOI_CELL / 2.0;
    dx * dx + dy * dy <= REACH_SQ
}

struct Table {
    lists: Vec<Vec<u16>>,
    /// One bit per (cell, other): cells_in_view as a set.
    bits: Vec<u64>,
}

fn table() -> &'static Table {
    static TABLE: OnceLock<Table> = OnceLock::new();
    TABLE.get_or_init(|| {
        let span = ((VIEW_REACH + AOI_CELL) / AOI_CELL).ceil() as i32;
        let words = CELLS.div_ceil(64);
        let mut bits = vec![0u64; CELLS * words];
        let lists = (0..CELLS as u16)
            .map(|c| {
                let (cx, cy) = ((c % ROW) as i32, (c / ROW) as i32);
                let mut list = Vec::new();
                for y in (cy - span).max(0)..=(cy + span).min(ROWS as i32 - 1) {
                    for x in (cx - span).max(0)..=(cx + span).min(ROW as i32 - 1) {
                        let other = (y as u16) * ROW + x as u16;
                        if cells_meet(c, other) {
                            list.push(other);
                            bits[c as usize * words + other as usize / 64] |= 1 << (other % 64);
                        }
                    }
                }
                list
            })
            .collect();
        Table { lists, bits }
    })
}

/// Every cell with a point possibly in view of `cell` (itself included).
pub fn cells_in_view(cell: u16) -> &'static [u16] {
    &table().lists[cell as usize]
}

/// Whether `other` is one of cells_in_view(`cell`).
pub fn cell_near(cell: u16, other: u16) -> bool {
    let words = CELLS.div_ceil(64);
    table().bits[cell as usize * words + other as usize / 64] & (1 << (other % 64)) != 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::space::can_be_at;
    use rand::RngExt;

    #[test]
    fn everyone_within_the_radius_is_in_view_of_the_viewers_cell() {
        let mut rng = rand::rng();
        for _ in 0..5_000 {
            let (vx, vy) = (rng.random_range(500.0..9_500.0), rng.random_range(500.0..9_500.0));
            let a = rng.random::<f64>() * std::f64::consts::TAU;
            let d = rng.random::<f64>() * AOI_RADIUS;
            let (px, py) = (vx + a.cos() * d, vy + a.sin() * d);
            if !can_be_at(vx, vy) || !can_be_at(px, py) {
                continue;
            }
            let cell = cell_of(vx, vy);
            assert!(in_view(px, py, cell));
            assert!(cells_in_view(cell).contains(&cell_of(px, py)));
            assert!(cell_near(cell, cell_of(px, py)));
        }
        assert!(!in_view(9_000.0, 9_000.0, cell_of(1_000.0, 1_000.0)));
    }

    #[test]
    fn a_cell_fully_in_view_has_every_point_in_view() {
        let viewer = cell_of(5_000.0, 5_000.0);
        for &other in cells_in_view(viewer) {
            if !cell_fully_in_view(other, viewer) {
                continue;
            }
            let (ox, oy) = ((other % ROW) as f64 * AOI_CELL, (other / ROW) as f64 * AOI_CELL);
            for (fx, fy) in [(0.0, 0.0), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)] {
                assert!(in_view(ox + fx * AOI_CELL, oy + fy * AOI_CELL, viewer));
            }
        }
    }

    #[test]
    fn the_set_matches_the_list() {
        for cell in [0u16, 5 * 64 + 5, 13 * 64 + 13, 26 * 64 + 26] {
            let n = (0..CELLS as u16).filter(|&o| cell_near(cell, o)).count();
            assert_eq!(n, cells_in_view(cell).len());
        }
    }
}
