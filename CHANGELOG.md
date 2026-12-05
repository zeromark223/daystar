# Changelog

Notable changes to Daystar. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow
[Semantic Versioning](https://semver.org/). Earlier history is in `git log`.

## [Unreleased]

### Added

- **The account reaches the room:** `/api/join` signs the signed-in account into
  the WebSocket ticket (the agent's player ticket in a cluster, a new 30 s join
  ticket standalone), migration tickets carry it over, and the game server keeps
  it on the player, server-side only. Guests join exactly as before.
- The client refreshes the session before joining or reconnecting when it is
  about to expire, so the ticket carries the account.
- **Hosts and speakers keep their seat by account:** for 10 minutes after
  leaving, a signed-in host or speaker gets the role back on rejoining, after a
  dropped connection, a reload or from another device (the old one steps down to
  guest; a demoted speaker is told why). Automatic reconnects (`reconnect` in
  `/api/join`) never take a seat held live on another device. Lost when the host
  demotes them or someone else becomes the host.
- **"Rejoin?" on another device:** signed in on the home page while holding a
  seat in a live room, the lobby offers to go back (`GET /api/rooms/mine`); on
  the room's own page the button reads "Rejoin as host / speaker".
- **Load test runs in Postgres:** every run (command line and web UI) is logged
  to `loadtest_runs` and its rows to `loadtest_rows` (migration 002), next to
  the CSV; on when `PGHOST` is set, `--no-db` to skip, never blocking a run.
  `bun run loadtest:runs [id]` lists runs or shows one.
- Load test: bots that only count frames use a raw WebSocket client over
  `Bun.connect` (`tools/rawws.ts`), handing each frame over in place without a
  `MessageEvent` and `ArrayBuffer` per frame; measured bots keep Bun's WebSocket
  (`--bot-socket ws` for all of them). At 12,000 bots in one room of 1,000: the
  bots' JavaScript time -28%, their total CPU -11%.
- Load test: Ctrl+C stops a run cleanly (summary written, run saved as
  `stopped`); a second Ctrl+C quits at once.
- WebSocket upgrades from another site's page are refused (`Origin` must be the
  server's own host or `PUBLIC_URL`; no `Origin` passes).
- docs/todo.md: seats by account across a cluster (they work per server today).
- docs/todo.md: rooms limited to an email domain (deferred), and the
  `email_verified` question to settle first.

- README, Capacity: the Rust server's figures (the Coolify VM, the laptop and the
  desktop; one room, many rooms, a room in orbit).
- README, Capacity: many rooms and the cluster (one core with rooms of 100; a
  4-server cluster with one spanning room, and with rooms of 100 and 1,000, on the
  laptop and an i7-13700K desktop).
- docs/todo.md: cluster v2 with shards (under consideration), one clock for all
  of a server's rooms, and the mesh cluster's overload behaviour.
- Load test: `--gather <s>` has each room's host gather everyone into orbit, and
  `--release-every <s>` releases and gathers them again over and over; a
  `join p50/p99` column times connecting to the welcome, over each step's ramp
  and hold; `--target` takes several
  addresses of one server and shares the bots out over them (one machine opens
  at most ~28,000 connections to one address).

### Changed

- **Server performance** (one commit each, measured as the server's CPU holding
  8,000 bots in rooms of 1,000 at 20 Hz on two P-core threads; 87% before):
  - mimalloc as the allocator: 82%.
  - FxHash for the room's maps of player ids, and Vecs indexed by map cell for
    its viewers and grid: 74%.
  - One idle check per socket instead of a timeout around every read: no change
    measurable here (bots send little), 74-78% before and after.
  - Rooms tally what they send and report it once a second, instead of every
    frame adding to shared atomic counters: 76-77% on two threads (the shared
    cache line costs more with more threads).
  - Each cell's viewers keep their peer and snapshot group, so flush looks no
    player up per viewer: 77%, no change after FxHash.
  - The game socket's WebSocket done by hand (`ws.rs`, instead of
    tokio-tungstenite): rooms write frames straight to the socket, and a socket's
    task only writes what the socket could not take at once; one task per socket,
    no lock between reading and writing, a read buffer never zeroed. 75% -> 62%.
    Frames are no longer cut into 8 KB fragments (that kept the library's write
    buffer small).
- **Overcharge by what players feel, room by room:** the server slows rooms
  down when room ticks start late (p95 over 10 ms) or the runtime's threads are
  busy (over 92%), not by process CPU and the loop probe; it sets a budget per
  room just under the costliest room's share of a thread, and each room times its
  ticks and jumps to the rate that fits (small rooms keep 20 Hz). `/api/health`
  adds `tickLateP95Ms`, `tickLateP99Ms`, `tickLateMaxMs`, `busy`, `roomBudget`,
  `snapshotHzMin`; the load test adds a `late p99` column and judges by it. Rooms of
  1,000 on a Ryzen AI 7 350: two P-core threads meet every target at 16,000
  players; one thread, like Bun on two cores, at 10,000.
- **Daystar runs on Rust instead of Bun.** The game server is the Rust server
  (`server-rs/`, crate `daystar`), caught up with every feature of the Bun one:
  raised hands, reactions, polls, orbit, seats by account, `/api/rooms/mine`,
  the Origin check, accounts with Authentik (OIDC + PKCE, sessions and refresh
  rotation in Postgres, migrations built into the binary). Rooms are tasks spread
  over every core (`RS_THREADS` caps them); a socket that stops reading loses
  frames past a 512-frame outbox. Optional TLS (`TLS_CERT`/`TLS_KEY`); `.env` is
  read from the working directory. Access tokens and join tickets keep the old
  formats, so sessions carry over.
- **Rust is the protocol's source of truth:** its tests write
  `shared/protocol.fixtures.json` and the client's TypeScript tests check their
  codec against it (`UPDATE_FIXTURES=1 cargo test -p daystar protocol`).
- **The load test is Rust** (`tools/loadtest`, a Cargo workspace member): one
  process, bots are tasks on `--workers` threads (default every core), with the
  same options, CSV, Postgres logging, voice, AI chat (Ollama) and resumable
  endless runs. `loadtest-web` (web UI) and `loadtest-runs` are its other
  binaries. Gone with Bun: worker processes, `--bot-socket`, `--cluster`,
  `--capacity`, and the GC and JavaScript heap columns.
- Client tooling on Node: `npm install`, `npm run dev|build|test|typecheck`
  (`node --test`); `package-lock.json` replaces `bun.lock`. `tools/smoothness.ts`
  runs on Node.
- Docker: `Dockerfile` builds the client with Node and the server with Rust into
  a ~130 MB image (`daystar healthcheck`); `Dockerfile.loadtest` bundles the load
  test binaries and the game server for runs without a target.
- `.env.example` is now `example.env` and documents every variable the server
  reads (server, capacity, cluster, Postgres, accounts). Every line is commented
  out with an explanation, its default and an example: uncomment what you need.

### Removed

- **Cluster mode is postponed:** the agent, mesh, migration and supervisor
  belonged to the Bun server and are not part of the Rust one; it will be built
  again later (README, docs/cluster.md). `CLUSTER_*`, `SERVER_*`,
  `WS_BACKPRESSURE_LIMIT`, `SNAPSHOT_TICK_HZ` and `SNAPSHOT_GROUPS` are no longer
  read.

### Fixed

- Server: closing a socket whose writes were backed up (a client gone slow,
  e.g. bots on a saturated Wi-Fi) queued the close frame's empty payload, and
  writing it wrote nothing, forever, with the socket's outbox locked: one core
  spun at 100% and the room sending to that socket froze for good, its players
  never leaving. Empty payloads are no longer queued, and a write of nothing
  ends the socket.
- Load test: bots spent three quarters of their CPU zero-filling tungstenite's
  128 KB read buffer before every socket read, and on a laptop that also slowed
  the server under test (memory traffic and heat next to it): earlier laptop
  measurements understate both servers. Bots now use their own minimal
  WebSocket client (`tools/loadtest/src/rawws.rs`, ws:// and wss://): bytes read
  into a buffer that is never zeroed, frames parsed in place, a zero mask key,
  a tick's frames in one write, Nagle off like the browser. Idle bots sleep
  until they next have something to send instead of waking 20 times a second.
  Holding 6,000 bots they use 0.67 of a core, against 1.19 for the TypeScript
  bots on Bun (`--bot-socket raw`), and both measure the same server alike.
- Load test: a bot worker crashed (`InvalidStateError` in `promoteSpeakers`) when
  a room's host bot lost its socket under heavy load (seen at ~30,000 bots on a
  4-server cluster) and a speaker rejoined; the host now promotes only while its
  socket is open.

## [0.2.0] - 2026-11-08

### Added

- **Accounts (experiment):** log in with Authentik (OIDC code flow with PKCE,
  state and nonce); off unless `OIDC_ISSUER` is set, and never needed by guests.
  - `/api/auth/login`, `/callback`, `/refresh`, `/logout`, `/me`, served by the
    standalone server or, in a cluster, by the agent.
  - Daystar's own sessions: a 15-minute access JWT and a 30-day refresh token in
    HttpOnly cookies. Each refresh swaps the token; a used token presented again
    (outside 10 s, for tabs racing) revokes every token of that login.
  - Id_tokens checked against Authentik's JWKS: RS256 only, issuer, audience,
    expiry, nonce. Return paths stay on the site; POSTs from other origins are refused.
  - Lobby: a "Log in · Experiment" button, or the account's name with "Log out";
    hidden when the server has no accounts. The client refreshes a minute before
    expiry, one tab at a time (Web Locks), and fills in the name from the account.
- **Postgres:** the first database (`users`, `refresh_tokens`, `rooms`,
  `room_members`), configured with the standard `PG*` variables. Numbered SQL
  migrations, applied at startup under an advisory lock or with `bun run db:migrate`.
- `.env.example` listing every variable.
- Tests against a fake OIDC provider and the database in `.env`, each run in a
  throwaway schema (skipped without `PGHOST`).
- README: the demo server's 20-day run behind Cloudflare.
- docs/todo.md: presenting files (shelved idea, with its security concerns).
- This changelog.
