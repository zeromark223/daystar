# daystar (server)

Daystar's game server: rooms and their rules, voice relay, accounts, and the
HTTP / WebSocket front that serves the built web client. One binary; the
repository root is a Cargo workspace (this crate and `tools/loadtest`).

```bash
npm run build                          # the web client, into client/dist
cargo run --release -p daystar         # http://localhost:3000
cargo run --release -p daystar -- healthcheck   # exit 0 when /healthz answers
cargo test -p daystar                  # database tests need PGHOST (else skipped)
```

Configuration is the environment, or `.env` in the working directory; every
variable is in [example.env](../example.env). Every player is a socket, so a file
descriptor: on Linux and macOS the server raises its soft limit (`ulimit -n`,
often 1024) to the hard limit at startup, and warns when that is still under
20,000; raise the hard limit (`ulimit -Hn`, `/etc/security/limits.conf`) for
bigger rooms. The load test's bots need the same.

## Layout

| File | |
| --- | --- |
| `room.rs` | a room as a pure state machine: joins, roles, chat, voice, snapshots, area of interest, reactions, hands, polls, orbit, seats. Time comes in as an argument and players are a `Peer` trait, so `room_tests.rs` runs it deterministically |
| `registry.rs` | rooms by id, each in a task of its own fed by a channel; created by the first connection, gone with the last |
| `http.rs` | routes, the WebSocket upgrade, the static client |
| `ws.rs` | the game socket's WebSocket, done by hand: rooms write frames straight to the socket, a task per socket reads and writes what the socket could not take at once |
| `protocol.rs` | the binary protocol, and the **source of truth** for it (below) |
| `auth/` | accounts: config, JWTs (HS256 access tokens, Authentik's RS256 id_tokens), the OIDC client, sessions in Postgres, routes |
| `db.rs`, `migrations/` | Postgres pool, migrations (built into the binary, applied at startup under an advisory lock), throwaway test schemas |
| `ticket.rs`, `host_key.rs` | join tickets and host keys (HMAC with `ROOM_SECRET`) |
| `stats.rs`, `overcharge.rs` | `/api/health`'s samples, and lowering the snapshot rate when the server runs hot |
| `space.rs`, `aoi.rs`, `orbit.rs`, `poll.rs`, `audience.rs`, `constants.rs` | the world's rules, as in `shared/src` |

## The protocol in two languages

The client stays TypeScript (`shared/src/protocol.ts`), the server is Rust. To
keep them in step without generated code, Rust is the reference: its tests write
example frames of every message (and frames that must be refused) to
`shared/protocol.fixtures.json`, and `shared/src/protocol.fixtures.test.ts`
checks that the TypeScript codec decodes each to the same message and encodes it
back to the same bytes. After changing the protocol:

```bash
UPDATE_FIXTURES=1 cargo test -p daystar protocol   # rewrite the fixtures
npm run test:client                                # does the client agree?
```

Without `UPDATE_FIXTURES`, a stale fixtures file fails `cargo test`.

## Design

- **One task per room** owns all of its state (no locks). Connections send it
  events over a channel; it drains them in batches and ticks on its own clock.
  Rooms spread over every core (`RS_THREADS` caps the threads).
- **Rooms write frames straight to the socket** (a non-blocking write on the
  room's thread; no channel, no writer task woken per frame). What the socket
  will not take at once waits in an outbox of 512 frames for the socket's task
  to write; a client that stops reading loses frames past that (it recovers
  missed players with `who`) rather than holding the room up. Snapshots are
  built once per group and shared (`Bytes` is reference counted). Over TLS the
  task writes every frame.
- Accounts are off without `OIDC_ISSUER`. Access tokens and join tickets use the
  TypeScript server's exact formats, so signed-in sessions carried over.
- Postgres is reached without TLS: `PGSSLMODE` disable or prefer.
- No cluster: it is postponed (see the main README).

## Docker and Coolify

The root `Dockerfile` builds the client (Node) and this server (Rust) into a small
image; see the main README, "Deploy (Coolify)".
