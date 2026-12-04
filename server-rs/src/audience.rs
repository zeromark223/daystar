//! What the audience can do without the microphone (shared/src/audience.ts):
//! react with an emoji, and raise a hand to ask the host for the floor.

/// Reactions on offer (👏 ❤️ 😂 😮 🎉 👍); one travels as its index.
pub const REACTION_KINDS: u8 = 6;
/// Per player: a burst of REACTION_BURST, then REACTIONS_PER_SEC. Extra ones are dropped.
pub const REACTION_BURST: f64 = 5.0;
pub const REACTIONS_PER_SEC: f64 = 2.0;
/// A snapshot lists at most this many reactions; a room-wide burst beyond that is dropped.
pub const MAX_REACTIONS_PER_SNAPSHOT: usize = 64;

pub fn is_reaction_kind(kind: u8) -> bool {
    kind < REACTION_KINDS
}

/// A raised hand is the moment it went up, in tenths of a second since the epoch
/// (wrapping at 2^32), so the host sees hands in order. 0 means the hand is down.
pub fn hand_ticket(now_ms: f64) -> u32 {
    match ((now_ms / 100.0).floor() as u64 % (1u64 << 32)) as u32 {
        0 => 1,
        t => t,
    }
}
