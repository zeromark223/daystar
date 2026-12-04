//! The world's numbers. The browser client has the same ones in
//! shared/src/constants.ts; the protocol fixtures test checks the ones on the wire.

/// The world is a disc of WORLD_RADIUS around the sun at WORLD_CENTER.
pub const WORLD_CENTER: (f64, f64) = (5_000.0, 5_000.0);
pub const WORLD_RADIUS: f64 = 5_000.0;
/// Players cannot get closer to the center than this (the sun).
pub const SUN_RADIUS: f64 = 200.0;

/// Movement speed in map pixels per second, shared by everyone.
pub const MOVE_SPEED: f64 = 400.0;

/// Newcomers appear this far from a random player already in the room...
pub const SPAWN_NEAR: (f64, f64) = (120.0, 320.0);
/// ...or, in an empty room, on this ring around the sun.
pub const SPAWN_RING: (f64, f64) = (900.0, 1_600.0);

/// Server snapshot rate and client position send rate.
pub const TICK_RATE: u32 = 20;

/// Snapshot groups: from this many players a room splits them in two groups
/// served on alternate ticks and ticks twice as often; below
/// SNAPSHOT_GROUPS_OFF_BELOW it goes back to one group.
pub const SNAPSHOT_GROUPS_AT: usize = 200;
pub const SNAPSHOT_GROUPS_OFF_BELOW: usize = 150;
/// A room this big gets at most 10 snapshots per second per player, whatever the load reads.
pub const OVERCHARGE_FORCE_AT: usize = 2_000;

/// Area of interest: players get the moves of others within AOI_RADIUS (the host
/// and speakers are always in view), on a grid of AOI_CELL squares.
pub const AOI_RADIUS: f64 = 1_500.0;
pub const AOI_CELL: f64 = 375.0;

pub const MAX_NAME_LENGTH: usize = 20;
pub const MAX_CHAT_LENGTH: usize = 280;
pub const CHAT_HISTORY_SIZE: usize = 100;
/// The server's notice answering /ping; the client times it for the round trip.
pub const PONG: &str = "Pong.";

/// The host may choose at most this many speakers at once.
pub const MAX_SPEAKERS: usize = 8;
/// Largest Opus frame accepted from a client (24 kbps x 20 ms is ~60 B).
pub const MAX_VOICE_FRAME_BYTES: usize = 512;
/// In a room where nobody moves, voice waits this long and goes out in its own frame.
pub const VOICE_FLUSH_MS: f64 = 100.0;
/// Voice bytes a speaker may send per second before frames are dropped (~64 kbps).
pub const VOICE_BYTES_PER_SEC: f64 = 8_000.0;

/// Body kinds x palette colors (shared/src/appearance.ts); one byte on the wire.
pub const APPEARANCE_COUNT: u8 = 11 * 8;

/// Largest client frame accepted; real ones are tens of bytes.
pub const MAX_FRAME_BYTES: usize = 4 * 1024;

/// Rooms are addressed as /r/<room-id>: 1 to 32 of a-z, 0-9 and "-".
pub fn valid_room_id(room: &str) -> bool {
    (1..=32).contains(&room.len()) && room.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}
