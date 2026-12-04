//! Daystar's game server: rooms and their rules, the binary protocol, accounts,
//! and the HTTP / WebSocket front that serves the web client.

pub mod aoi;
pub mod audience;
pub mod auth;
pub mod constants;
pub mod db;
pub mod dotenv;
pub mod host_key;
pub mod http;
pub mod orbit;
pub mod overcharge;
pub mod poll;
pub mod protocol;
pub mod registry;
pub mod room;
pub mod space;
pub mod stats;
pub mod ticket;
pub mod ws;
