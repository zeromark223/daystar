//! Polls answered by flying (shared/src/poll.ts): each answer is a planet on a
//! ring around the sun, and a player's vote is the planet it is in.

use crate::constants::WORLD_CENTER;
use std::f64::consts::PI;

pub const POLL_MIN_OPTIONS: usize = 2;
pub const POLL_MAX_OPTIONS: usize = 4;
pub const POLL_QUESTION_MAX: usize = 100;
pub const POLL_OPTION_MAX: usize = 32;
/// Answer planets sit this far from the center of the sun...
pub const POLL_RING: f64 = 1_000.0;
/// ...and count everyone within this radius of their center.
pub const POLL_ZONE_RADIUS: f64 = 300.0;
/// How often the server recounts (players only get new counts when they change).
pub const POLL_COUNT_MS: f64 = 500.0;

/// Centers of the answer planets for `n` options: the first at the top, then clockwise.
pub fn poll_zones(n: usize) -> Vec<(f64, f64)> {
    (0..n)
        .map(|i| {
            let a = -PI / 2.0 + i as f64 * 2.0 * PI / n as f64;
            (WORLD_CENTER.0 + a.cos() * POLL_RING, WORLD_CENTER.1 + a.sin() * POLL_RING)
        })
        .collect()
}

/// The answer planet at (x, y) for a poll with `n` options.
pub fn poll_zone_at(x: f64, y: f64, n: usize) -> Option<usize> {
    let r2 = POLL_ZONE_RADIUS * POLL_ZONE_RADIUS;
    poll_zones(n).iter().position(|&(zx, zy)| (x - zx).powi(2) + (y - zy).powi(2) <= r2)
}

/// The first `max` UTF-16 code units of `s`, as JavaScript's slice(0, max) cuts
/// (the client counts the same way); a surrogate pair cut in half is dropped.
pub fn js_slice(s: &str, max: usize) -> &str {
    let mut units = 0;
    for (i, c) in s.char_indices() {
        units += c.len_utf16();
        if units > max {
            return &s[..i];
        }
    }
    s
}

/// JavaScript's String.prototype.trim (Unicode whitespace and line terminators).
pub fn js_trim(s: &str) -> &str {
    s.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
}

/// Trimmed question and options if they make a valid poll.
pub fn clean_poll(question: &str, options: &[String]) -> Option<(String, Vec<String>)> {
    let q = js_slice(js_trim(question), POLL_QUESTION_MAX);
    let opts: Vec<String> =
        options.iter().map(|o| js_slice(js_trim(o), POLL_OPTION_MAX).to_string()).filter(|o| !o.is_empty()).collect();
    if q.is_empty() || !(POLL_MIN_OPTIONS..=POLL_MAX_OPTIONS).contains(&opts.len()) {
        return None;
    }
    Some((q.to_string(), opts))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zones_start_at_the_top_and_count_who_is_inside() {
        let zones = poll_zones(2);
        assert!((zones[0].1 - 4_000.0).abs() < 1e-9 && (zones[1].1 - 6_000.0).abs() < 1e-9);
        assert_eq!(poll_zone_at(5_000.0, 6_100.0, 2), Some(1));
        assert_eq!(poll_zone_at(5_000.0, 5_000.0, 2), None);
    }

    #[test]
    fn polls_are_trimmed_and_checked() {
        let opts = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(clean_poll("  Tea?  ", &opts(&["Yes", " ", "No"])), Some(("Tea?".into(), opts(&["Yes", "No"]))));
        assert_eq!(clean_poll("", &opts(&["a", "b"])), None);
        assert_eq!(clean_poll("Q", &opts(&["a"])), None);
        assert_eq!(clean_poll("Q", &opts(&["a", "b", "c", "d", "e"])), None);
    }

    #[test]
    fn slices_count_utf16_units_like_javascript() {
        assert_eq!(js_slice("héllo", 2), "hé");
        assert_eq!(js_slice("😀😀", 3), "😀");
        assert_eq!(js_slice("ab", 5), "ab");
        assert_eq!(js_trim("\u{a0} x \n"), "x");
    }
}
