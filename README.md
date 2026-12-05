# Daystar

A tiny meeting app that plays like a game: every person is a glowing star or planet
drifting around a shared sun in a 10,000 px disc of space. Move freely, chat, and
listen: whoever creates a room is its host (the sun itself) and chooses who may speak.
The world is drawn entirely in code with PixiJS (no image assets).

## Quick start

The server is Rust ([rustup](https://rustup.rs), 1.88 or newer); the web client is
TypeScript built with [Node.js](https://nodejs.org) 24 or newer.

```bash
git clone https://github.com/zeromark223/daystar && cd daystar
npm install          # client dependencies (Vite, PixiJS, TypeScript)
npm run build        # builds the web client into client/dist
npm start            # cargo run --release -p daystar: http://localhost:3000
```

The built client is not committed, so `npm start` on a fresh clone without
`npm run build` shows an "Almost there" page instead of the game.

## Stack

- **Client:** PixiJS v8 + Vite (TypeScript)
- **Server:** Rust (tokio, axum, its own WebSocket), in `server-rs/`; it also
  serves the built client. Each room is a task of its own, so rooms and sockets
  use every core. Moved from Bun to Rust in December 2026 (see "Rust port").
- **Tools:** the load test, its web UI and run history are Rust too
  (`tools/loadtest/`); only the smoothness probe stays TypeScript, since it replays
  the client's own drawing code. TypeScript runs on Node (tests: `node --test`).
- **Transport:** WebSocket only, binary frames throughout — a schema-driven encoder
  (`shared/src/binary/schema.ts`) lays out every message; see `shared/src/protocol.ts`

## Develop

```bash
npm install
npm run dev          # server on :3000 (cargo run) + Vite on :5173 (proxies /ws)
npm test             # client and protocol tests (node --test), then cargo test
```

The server reads `.env` from the working directory (see [example.env](example.env)).
Open http://localhost:5173 and create a room: you become its host and land on
`/r/<room-id>`. Share that URL to invite others. Add `?debug` to expose the game,
voice player and microphone objects in the console.

### Testing voice from a phone

Browsers only allow the microphone and WebCodecs on secure pages (HTTPS or
`localhost`), so `http://<your-lan-ip>:3000` on a phone gets no voice. Serve HTTPS
with a self-signed certificate instead (standalone mode only):

```bash
openssl req -x509 -newkey rsa:2048 -nodes -days 30 -subj "/CN=daystar-dev" \
  -addext "subjectAltName=IP:192.168.1.20" -keyout dev-key.pem -out dev-cert.pem
npm run build
TLS_CERT=dev-cert.pem TLS_KEY=dev-key.pem npm start
```

Replace the IP with your machine's LAN IP, open `https://<that-ip>:3000` on the phone
and accept the certificate warning. (Chrome also has the
`chrome://flags/#unsafely-treat-insecure-origin-as-secure` flag for a quick test.)

## Cluster

**Postponed.** The cluster (an agent plus game servers meshed together, rooms
spanning servers, overloaded servers handing players over) belonged to the Bun
server and was dropped in the move to Rust; we will build it again later. The
design and what was measured stay for that: [docs/cluster.md](docs/cluster.md), the
overview [docs/architecture/index.html](docs/architecture/index.html), Capacity,
"Many rooms, and the cluster", and the shard-based idea in docs/todo.md. Meanwhile
one server uses every core of its machine.

## Layout

```
server-rs/      game server: rooms (room.rs), protocol.rs (the wire format's source of truth),
                http.rs (routes, WebSockets), registry.rs (a task per room), auth/, migrations/
shared/src/     protocol, appearances, world rules for the client (TypeScript)
shared/protocol.fixtures.json   frames written by the Rust tests, checked by the TS tests
client/src/     lobby, chat UI, Pixi game (camera, avatars, input)
tools/loadtest/ load test, its web UI server and run history (Rust)
tools/          loadtest-web/ (the UI's page), voice/ (Opus samples), smoothness.ts
```

## The world

- A disc of radius 5,000 px around the sun; players cannot enter the sun (radius 200)
  and slide along it and along the edge (`shared/src/space.ts`).
- Brightness falls off beyond 60% of the radius and reaches zero at the edge, where a
  player is invisible to others (you still see a faint ring around yourself). This is
  visual only: positions are still sent to everyone.
- Appearance: eleven kinds of body (star, planet, ringed planet, comet, moon, gas giant,
  black hole, binary star, pulsar, planet with a moon, UFO) in one of eight colors; one
  byte on the wire. Bodies are painted in code (`client/src/game/bodies.ts`) and
  animated with transforms only; most wear a face that blinks, looks where it goes and
  opens its mouth with the speaker's voice.
- Newcomers appear where the room is emptiest (of 24 random spots in the bright
  part of the map, the one with the fewest players in view), which spreads the
  room out and keeps snapshots small.
- Sky, nebulae, sun, glows and trails are generated at startup (canvas gradients and
  PixiJS graphics); the minimap and wheel / `+` `-` zoom help finding people.
- On touch screens, dragging anywhere brings up a thumbstick under the finger (slower
  near its center); a tap still walks to the tapped point and two fingers pinch to zoom.

## Roles and voice

- **Host:** creates the room (`POST /api/rooms` hands out a host key), is drawn as the
  sun, and taps a player (or uses the People panel) to make them a speaker or a guest.
- **Speakers** (up to 8) and the host can turn their mic on; **guests** listen.
- Voice is Opus (WebCodecs) over the same WebSocket, only while someone is talking,
  relayed inside the 20 Hz snapshot. Details: [docs/voice.md](docs/voice.md).
- Voice works in Chrome and Safari on phones, and Chrome, Edge and Firefox on
  computers (not yet Firefox on Android). It needs HTTPS.

## Accounts (in progress)

Optional, and never needed by guests: log in with [Authentik](https://goauthentik.io)
(OIDC code flow with PKCE), which handles passwords, social logins and SSO;
Daystar keeps its own sessions in Postgres. Off unless `OIDC_ISSUER` is set; the
variables are in [example.env](example.env), and the server applies the
database migrations (`server-rs/migrations/`, built into the binary) at startup.

- **Sessions:** a short-lived access JWT (`ds_at`, 15 min) and a refresh token
  (`ds_rt`, 30 days, only its hash stored), both HttpOnly cookies.
  `POST /api/auth/refresh` swaps both; a refresh token used twice (outside 10 s,
  for tabs racing) revokes every token of that login. `POST /api/auth/logout`
  revokes them and returns Authentik's end-session URL.
- **In the room:** `/api/join` reads the access cookie and signs the account
  (`{ id, ev }`) into a 30 s join ticket for the WebSocket, signed with
  `ROOM_SECRET` (guests get none and connect as before). The server keeps it on the player, never sending
  it to anyone; the client refreshes the session first when it is about to expire.
- **Hosts and speakers keep their seat:** a room remembers the role each
  signed-in account holds (host or speaker) while it is connected and for 10
  minutes after it leaves. The account gets it back when it rejoins: after a
  dropped connection, a reload, or from another device, whose old connection
  then steps down to guest (as with the host key). A client that reconnects by
  itself does not take a seat its account holds live on another device. The seat
  is gone once the host demotes them or someone else becomes the host.
- **"Rejoin?"** On the home page, a signed-in account that holds a seat in a live
  room is offered to go back (`GET /api/rooms/mine`); opening the room's link
  asks nothing, and its join button reads "Rejoin as host" or "as speaker".
- **WebSocket Origin check:** an upgrade whose `Origin` is neither the server's
  own host nor `PUBLIC_URL` is refused (403), so another site's page cannot open
  a socket as its visitor. No `Origin` (bots, tools) passes.
- **Tests** run against a fake OIDC provider (`server-rs/src/auth/tests.rs`) and
  the database in `.env`, each in a throwaway schema; without `PGHOST` the
  database tests are skipped.

## Audience

- **Reactions:** 👏 ❤️ 😂 😮 🎉 👍 (buttons, or keys 1-6) float up from the player and
  make its face open its mouth. Rate-limited per player and capped at 64 per
  snapshot, they ride the next snapshot like joins and leaves, so a room-wide burst
  of applause costs no extra messages.
- **Raised hands:** guests raise a hand (button or H) to ask for the floor. The host
  sees the hands oldest first in People and invites one to speak or lowers it;
  becoming a speaker lowers it too.
- **Polls you answer by flying:** the host asks a question with 2 to 4 answers, each
  answer becomes a planet on a ring around the sun, and players vote by flying to
  one. The server counts from positions it already has (twice a second, sent only
  when counts change). Only players who moved since the poll started count, so
  nobody votes by spawning inside a planet. The host ends the poll to show the result.
- **Gather (orbit mode):** the host gathers everyone around the sun. The server
  gives each player a seat (speakers on a stage ring next to the sun, everyone else
  on rings outward, outer rings turning slower) and the moment it started; where a
  seat is at any time is one shared function (`shared/src/orbit.ts`), so every
  screen shows the same sky and the server sends no positions while it lasts:
  moves are ignored and snapshots carry only voice and events (plus the seats of
  newcomers and new speakers).
  - **Corona** (the default): everyone is seated at once, hidden, while a reverse
    big bang plays at the sun (a flash and a shock wave, 120 streams whirling round
    it, then stretching out like a corona); as the sun flares, with a second shock
    wave, they burst out from beside the sun to their seats with white-hot trails.
    It costs the same whatever the room size: the streams are rope meshes sharing
    one texture that holds their core and glow (a frame only moves points), and the
    trails are computed from each path and drawn the same way, at most 500 at once.
  - **Fly in**: players spiral in towards the sun, whirl around it in a ring of
    light, then the sun flares and they fly out to their seats (trails traced along
    the true path between frames, so they stay curved at any frame rate). Heavier:
    it draws every player's trail.

  While in orbit everyone sees it as the host does: the camera looks at the sun
  with every ring in view (wheel or pinch still zoom), instead of following the
  player round the sun. ⚙ Settings or
  `?gather=corona|flight` picks the effect, and every gather logs its frame rate
  (`[gather] corona, 301 players: 60 fps avg, p95 17 ms`, also in
  `window.daystarGatherStats`). Names are hidden in orbit unless the viewer turns
  them on in ⚙ Settings. Player trails are rope meshes too (resampled to 24
  points each frame so the taper in their texture spans the whole trail): drawn
  as Graphics rebuilt every frame they had to be limited to the 60 nearest
  players (301 players in orbit ran at 28 fps with all of them, the fly-in at
  35); now all 301 have one and everything runs at 60 fps, with a budget of 400
  left for very big rooms
  (desktop Chrome). Nobody steers until the host releases them. Then everyone goes
  back to where it was before the gather (newcomers to where they arrived), so the
  room is as spread out as before instead of crowding the host's part of the map;
  each client gets a fresh view of who is around its own spot (area of interest,
  not the whole room). On screen the release plays in two acts, timed the same on
  every client: players vanish from their seats one by one (a flash and an opening
  ring each), in an order a seed from the server gives, until the rings stand
  empty; the camera goes home; then everyone appears where it was, one by one in
  another order from the same seed, with a flash where each lands. You can steer
  again when you appear. Pooled sprites, at most 200 at once and only on screen:
  a 301-player release runs at 60 fps in desktop Chrome. Polls are
  off meanwhile; the orbit stays if the host leaves.
- **Tutorial:** a short guided tour the first time someone joins as a guest, becomes a
  speaker or hosts, with a spotlight on each control. Skip or finish it and the
  browser remembers (local storage); ⚙ Settings → Replay tutorial shows it again.

## Capacity

The Rust server's figures come first; the older ones were measured with the Bun
(TypeScript) server on one core each.

### The Rust server (December 2026)

Scenario as everywhere here: a host and two speakers talking in turns with real
Opus frames, listeners walking 20% of the time, no chat, steps held 60 s (the
second half measured). Runs 64-74 are in the load test database.

**On the Coolify VM** (8 threads of a Xeon E5-2680 v4 on Proxmox, behind
Coolify's Traefik; bots on a separate machine over a 1 Gbit LAN):

| Rooms | Stable (every target met) | Fails at |
|---|---|---|
| One room | **4,000** (CPU 87%, tick p99 70 ms, move p99 98 ms, voice p99 153 ms) | 6,000: the room's ticks (p99 112 ms) |
| Rooms of 4,000 | 6,000 (CPU 123%, voice p99 165 ms) | 8,000: voice p99 ~1 s |
| Rooms of 2,000, ramping up | **8,000**, just (CPU 161%, tick p99 56 ms, voice p99 166 ms) | 8,000 when everyone arrives at once |

- **About 6,000-8,000 players on this VM, a room up to ~4,000.** Rooms of 2,000
  do better than rooms of 4,000 at the same total (voice p99 166 ms against
  973 ms at 8,000, ~30% less bandwidth).
- **A room is one task, so one thread.** Its ticks cost 8-10x more per player
  here than on the desktop below: an older core in a VM, where system calls are
  dear (kernel mitigations), and every socket write crosses Docker's veth and
  bridge to Traefik on the room's own thread.
- **From 8,000 to 14,000 players egress stays flat at ~520-540 Mbit/s** while
  the server uses only 1.7-2.1 of its 8 cores and the LAN has carried
  ~930 Mbit/s: a shared ceiling outside the server, most likely Traefik (or
  Docker's NAT, or the VM's NIC) on the same VM. Not chased further.
- Against the Bun server on one core of this VM (2,800 in one room, below): 4,000
  in one room, and the other cores take more rooms.

**On faster machines, server and bots on the same machine over loopback** (rooms
of 1,000):

| Machine | Server threads | Highest step meeting every target |
|---|---|---|
| Laptop (Ryzen AI 7 350) | 2 (P-cores) | **24,000** (26,000 fails: late ticks) |
| Desktop (i7-13700K, RPS on loopback) | 4 | **40,000** (42,000 fails: late ticks) |

**One room of everyone, desktop, 4 threads:**

| Room | Holds | Then |
|---|---|---|
| Free to walk | **20,000** (tick p99 39 ms, voice p99 128 ms, 6.3 Gbit/s out) | 25,000 fails: everyone near everyone, ~7 Gbit/s |
| Gathered in orbit (`--gather`) | **25,000** with joins under 60 ms p99; 40,000 still delivers every voice frame (CPU 70%, ~1 Gbit/s, voice p99 230 ms) | from 30,000 a newcomer waits seconds for the welcome (all N players and N seats) |
| In orbit, released every 30 s (`--release-every 30`) | under 10,000 | each release costs the tick ~6 ms per 1,000 players (59 ms at 10,000, 170 ms at 25,000) |

- An orbit is cheap once gathered: the server sends no positions, only voice.
- What costs is changing it: a release sends everyone back at once, and the
  welcome a newcomer gets lists every player and seat. Both are where a very big
  room would be made faster next.

### The Bun server, one core (before December 2026)

**2,800 CCU stable in one room on one core of a Xeon E5-2680 v4** (a Coolify VM on
Proxmox), with area of interest, using ~200 Mbps of egress. Bots ran on a separate
wired machine over the LAN, through Coolify's Traefik only, with kernel mitigations
off. Scenario: one room, a host and two speakers talking in turns, listeners walking
20% of the time, no chat.

At 2,800: server CPU 68%, event loop p99 37 ms, move p99 100 ms, voice p99 135 ms,
all voice frames delivered. At 3,000-3,200 only the server's event loop passed its
50 ms target (CPU ~75%); what players saw was still fine (move p99 ~100 ms, voice
p99 ~137 ms). The single core is now the limit, not bandwidth; cluster mode spreads a
room over more cores.

| Setup | Stable (all targets met) |
|---|---|
| Internet (Cloudflare), mitigations on (default) | 800 CCU |
| Internet, `mitigations=off` on the Proxmox host and in the VM | 1,000 CCU (limited by the test network) |
| LAN (Traefik only), mitigations off | 1,600 CCU |
| + snapshot groups | 2,200 CCU (limited by the ~740 Mbps test network) |
| + overcharge and area of interest | **2,800 CCU at ~200 Mbps** |

- `mitigations=off` removes protections against Spectre/Meltdown-class attacks:
  only on a host where you trust every VM and container.
- The same load costs the server more over the internet than on a LAN (congested
  paths back up sockets), so size production from internet measurements, and mind
  the proxy: through Cloudflare, new connections started failing with HTTP 502 at
  about 2,000 concurrent sockets.
- Area of interest helps when people spread out; a crowd standing in one spot
  costs what it did before.
- On a faster core the same build goes much further: **~7,000 CCU in one room on one
  core of a Ryzen AI 7 350** (dev laptop, server and bots on the same machine over
  loopback): CPU 65%, event loop p99 40 ms, move p99 85 ms, voice p99 133 ms. Up to
  10,000 what players saw stayed within targets (move p99 134 ms, voice p99 183 ms)
  while the event loop hovered around its 50 ms limit at ~1.2 Gbps out. Test the
  server's own port: the Vite dev server's proxy capped the same run at ~5,000.

### Long run: the demo server

The public demo server, behind Cloudflare, after **19 days 21 hours** without a
restart (Bun 1.4.2, one room, 301 players, as of November 2026):

| CPU | Loop p99 | Tick p99 | Memory | Egress | Snapshots | Load |
|---|---|---|---|---|---|---|
| 20% | 2.5 ms | 3.39 ms | 76 MB (heap 10 MB) | 4.5 Mbit/s | 20/s | 0.21 |

- No restart in that time, and memory stays small: a 10 MB heap after almost
  three weeks.
- The failures in its logs are mostly Cloudflare closing WebSockets (its edge
  restarts and redeploys drop open connections); clients reconnect. A speaker who
  reconnects comes back as a guest, though (see docs/todo.md, "Voice follow-ups").

### Many rooms, and the cluster (November 2026)

Rooms of a fixed size instead of one room, then the same on a local 4-server
cluster, each server pinned to its own core (its SMT sibling left idle), bots on
other cores, over loopback. Scenario as above (20% walking, no chat), with real
Opus voice in every room. Runs 3-5 are in the load test database
(`npm run loadtest:runs`).

**One server, one core** (laptop, Ryzen AI 7 350, Linux; rooms of 100, a host and
a speaker talking in turns; steps of 30 s):

| CCU | Snapshots | Server CPU | Loop p99 | Move p99 | Voice p99 | |
|---|---|---|---|---|---|---|
| 6,000 | 20/s | 72% | 27 ms | 58 ms | 79 ms | **highest meeting every target** |
| 7,000-9,000 | 18 → 10/s | 73-75% | 63-96 ms | 76-91 ms | 120-149 ms | fail (event loop only) |
| 10,000 | 10/s | 75% | 45 ms | 106 ms | 164 ms | ok once the rate settles |
| 12,000 | 10/s | 74% | 101 ms | 148 ms | 215 ms | fail |

**Four servers, one room spanning them** (laptop; a host and two speakers;
`SERVER_CAPACITY=4000`): **12,000 CCU** (~3,000 per server), about 1.7x one server
alone (~7,000) on 4x the cores. Every server must take in the moves and voice of
the whole room over the mesh, which costs about half a core however few players
it serves. Past that it goes badly: from 14,000 every server is above its hard
limit and the agent keeps moving players between full servers (300+
migrations), and at 20,000 the servers' event loops stall for over 3 s, the agent
takes them for dead and the cluster collapses.

**Four servers, rooms that each fit on one server** (no mesh traffic):

| Machine | Room size | 20/s | ~14/s | 10/s (peak) | Per server at peak |
|---|---|---|---|---|---|
| Laptop (Ryzen AI 7 350) | 100 | 12,000 | - | ~20,000 (24,000 borderline) | ~5,000 |
| Desktop (i7-13700K, Ubuntu 26, P-cores, RPS on) | 100 (host talking) | 14,000 | 18,000 | **28,000** | ~7,000 |
| Desktop | 1,000 (host talking) | 14,000 | 20,000 | **32,000** | ~8,000 |

- **Rooms that fit on one server are what scale.** The same 4 cores serve
  ~20,000-28,000 players in many rooms against 12,000 in one shared room, and
  degrade gradually instead of collapsing.
- **Not quite 4x one core.** The laptop drops from 4.74 to 4.22 GHz with four cores
  busy, and the cluster's loop p99 is the worst of the four servers each second,
  so one hiccup fails a row (each server alone stayed at 23-38 ms at 16,000).
- **On the desktop the process gets the whole core:** total server CPU reaches
  ~410% (laptop: ~73% per core), most likely because Receive Packet Steering moves
  loopback's network processing off the servers' cores (not verified with
  `/proc/softirqs`). Past the peak CPU stays flat and only latency grows: the
  limit is plain CPU.
- **Many small rooms cost more than fewer big ones.** At 28,000 the 1,000-player
  rooms used ~80% of a core less than the 100-player rooms (330% against 408%,
  loop p99 15 ms against 40 ms), and ran without transient failures. Likely
  causes: a ticker per room (480 rooms x 20 Hz against 48), a snapshot encoded
  per area-of-interest cell serving few sockets in a sparse room, snapshot groups
  (alternate halves of the room per tick) only from 200 players, and ten times
  more talkers sending voice. One server-wide clock spreading the rooms over the
  tick period is the obvious next step (docs/todo.md).
- Transient failures while the rate steps down (20 → 14 → 10/s) show up in every
  run with small rooms: the overcharge changing the rate, not a lack of capacity.

### Operating system matters more than the chip

Same build and command (one room, a host and two speakers, 20% walking), server and
bots on the same machine:

| Machine | OS | Stable in one room | At 5,000 players |
|---|---|---|---|
| Ryzen AI 7 350 (laptop) | Linux, native | **~7,000** (9,000 still within targets: CPU 80%, loop p99 46 ms) | CPU 60%, 870 Mbps out, loop p99 31 ms |
| i7-13700K (desktop) | Linux in WSL2 | ~7,000 (CPU 92%, loop p99 47 ms; 9,000 fails at 103% CPU) | CPU 68%, 887 Mbps out, loop p99 37 ms |
| i7-13700K (desktop) | Windows, native | **under 5,000** | CPU 97%, only 215 Mbps out, loop p99 135 ms |

- **Bun on Windows is much slower for this server.** At 5,000 players it saturated
  the core while sending about a quarter of the data Linux sent, roughly 6x the CPU
  per message; past that the server stopped answering. The server's cost is mostly
  socket sends, which Bun (uWebSockets) optimizes for Linux. Host on Linux; use
  Windows for development only.
- **WSL2 is a virtual machine**: better than native Windows, but every socket send
  crosses the virtualization layer and Windows may run its vCPUs on the
  13700K's efficiency cores, so it is not a fair chip comparison (on single-core
  benchmarks the two chips are roughly on par). Under WSL2, raise `ulimit -n` (the
  default stopped the server at ~2,000 sockets) and run the bots inside WSL too:
  connecting from Windows to `localhost` goes through WSL's forwarding relay.
- In virtual machines generally (WSL2, Proxmox), the kernel mitigations inside the
  guest cost the most; see the `mitigations=off` results above.

## Rust port: how much does the language matter?

In October 2026 the standalone server was ported to Rust (tokio) as a benchmark;
in December 2026 it became the server, caught up with every feature (raised hands,
reactions, polls, orbit, seats by account, accounts) and the Bun server was
retired. The comparison that led there (the Rust server of October). Same laptop (Ryzen AI 7 350,
Linux), same load test (one room, a host and two speakers, 20% walking, area of
interest, 10 Hz per player from 2,000 players), bots on the same machine:

| Players | Bun (TypeScript) | Rust, 1 thread | Rust, 4 threads |
|---|---|---|---|
| 3,000 | CPU 42%, loop p99 17 ms | CPU 35%, loop p99 15 ms | CPU 50%, loop p99 2 ms |
| 5,000 | 59%, 32 ms | 50%, 25 ms | 81%, 2 ms |
| 7,000 | 71%, 48 ms, move p99 86 ms | 58%, 34 ms, move p99 88 ms | 105%, 2 ms, move p99 78 ms |
| 9,000 | 81%, 54 ms: **fails** (event loop) | 71%, 36 ms, move p99 121 ms | 132%, 2 ms, move p99 79 ms |
| 11,000 | fails (move p99 175 ms) | fails (move p99 311 ms) | 157%, 3 ms, move p99 82 ms |
| Memory at 9,000 | 145 MB | 296 MB | 232 MB |
| **Stable** | **~7,000** | **~9,000** | **~11,000+** (then the bots, on the same laptop, give out) |

- **One thread against one thread, Rust uses 15-20% less CPU** for the same load,
  which is worth ~30% more players (7,000 -> 9,000). Not the 2-3x one might expect:
  Bun's heaviest work, writing to thousands of sockets, already runs in native code
  (uWebSockets, C++); Rust saves the JavaScript around it (encoding, area of
  interest, ticks, GC).
- **The real gain is threads.** With 4 threads the room logic stays on one core
  while framing and socket writes spread over the others: the event loop stays at
  ~2 ms and latency barely moves up to 11,000 players. Bun gets there only with
  cluster mode (several processes and the mesh).
- Past ~9,000 players the laptop itself is the limit: the server's thread waits
  for a core (CPU under 80% while the loop lags) because the bots use the rest.
- **On the Coolify VM** (one core of the Xeon E5-2680 v4, over the LAN through
  Traefik, both servers with the same optimizations), one thread each:

  | Run | Bun | Rust, 1 thread |
  |---|---|---|
  | Steps (`--hold 40`) | ~2,500-3,000: 2,000 at 46% CPU; 3,000 fails on the event loop only (54 ms), players' latency fine to ~3,200 | **3,500**: 2,000 at 39% CPU; 3,500 at 71%, loop 47 ms; fails at 4,000 |
  | `--max 5000 --ramp 50`, a row every 5 s | last row meeting every target at **2,250** | last row meeting every target at **2,750** |

  Rust holds ~15-25% more players on the same core and moves more data at the same
  count (427 vs 356 Mbps at 3,000 in the ramp). The fast ramp finds a lower knee
  than steps: bots arriving at 50 per second have not spread out yet (area of
  interest saves less), every join brings a whole-room welcome, and 5-second rows
  catch spikes that longer holds average out. It is the "everyone joins at once"
  case; a slower `--ramp` or steps around the knee give the steady capacity.
- **Why the single thread "stops at ~73% CPU".** Pinned to one core at 11,000
  players, that core was 100% busy: 31% our code, 38% system calls (socket sends,
  receives, epoll) and 31% softirq. The softirq part is the kernel's network
  processing, much of it the bots' receiving side, which on loopback runs on the
  sender's core and is not counted in the process's CPU time. On a real network
  that share moves to the clients. Profiling also showed glibc's `hypot` taking a
  third of the server's time in the area-of-interest checks; squared distances
  (now in both servers) gave the single thread ~25% more throughput.
- Rust uses about twice the memory of Bun here (~25-35 KB per socket: a task, a
  channel and WebSocket buffers per connection, against uWebSockets' compact
  per-socket state).

## The road from 550 to 2,800 CCU

Daystar started as a small Node.js server. Every number below comes from
`tools/loadtest.ts` against the same Coolify VM (one core of a Xeon E5-2680 v4).
The scenario got harder along the way, from rooms of 20 to a single room, and from
chat to a host and two speakers talking, so the real gain is larger than the
numbers suggest.

| Step | Change | Result |
|---|---|---|
| 0 | Node.js + `ws`, a 20 Hz snapshot of every player, binary schema protocol | ~550-600 CCU in rooms of 20 with everyone walking; ~37 µs per sent message on this host (6 µs on a laptop) |
| 1 | Delta snapshots: only players that changed | ~1,000 CCU in rooms of 20 with 20% walking |
| 2 | Bun: native WebSockets and topic pub/sub (one call fans a frame out) | laptop: 5,000 CCU vs ~3,000-4,000 on Node; Coolify: ~1,000 in one room with chat off (~21 µs per message) |
| 3 | Roles and voice; voice rides the snapshots that go out anyway | 800 CCU stable in one room with three people talking, over the internet |
| 4 | `mitigations=off` on the Proxmox host, then in the VM | server CPU -35%; 1,000 CCU end to end, now limited by the test network |
| 5 | Testing over the LAN (Traefik only) | 1,600 CCU; the same load costs less CPU without congested paths |
| 6 | Snapshot groups: each tick serves half the room | 2,200 CCU; at 1,800 players CPU -37%, event loop p99 -60%, egress -43% |
| 7 | Overcharge: the snapshot rate follows the load in 2 Hz steps | rooms keep the highest rate that fits (1,800 players at 14-18 Hz instead of 10) |
| 8 | Area of interest: only players within 1,500 px, with fog on the client | **2,800 CCU at ~200 Mbps**; bandwidth is no longer the limit |

What we learned:

- **Count messages, not bytes.** On this host each send costs ~21 µs (a VM, Docker,
  PTI), so what mattered was sending fewer frames: delta snapshots, voice inside the
  snapshot, one frame per player per tick. Compression did not help (LZ4 saved 0%
  on the packed binary).
- **Measure the tester too.** The first runs hit the laptop's Wi-Fi (~21 MB/s),
  later the LAN (~740 Mbps). When latency rose while the server's CPU and event loop
  stayed flat, the bottleneck was outside the server.
- **One room is quadratic.** Every snapshot carries the 20% who move and goes to
  everyone, so bandwidth grows with N²: from 1,800 to 2,400 players (+33%), egress
  went up 69%. Only area of interest breaks that.
- **Spread the burst.** Event loop latency follows the biggest burst of sends, not
  the average. Serving half the room per tick at twice the tick rate halved the
  event loop p99 for the same per-player rate (local A/B, GC unchanged).
- **Kernel mitigations matter in VMs.** PTI makes every syscall dearer; turning it
  off inside the VM gave most of the 35%.
- **Trade CPU for bandwidth on purpose.** Area of interest roughly doubled the CPU
  per player and cut egress by 45-75%. The core is the limit again, and cluster mode
  (one room over several processes) is the next step.

## Networking

- Every frame is binary: an opcode byte plus a body described by a schema
  (`shared/src/binary/schema.ts`, a port of an older BinaryBuilder/BinaryParser).
  Positions are UInt16 in 1/4 px steps; with its id, motion and age a player costs
  8 bytes in a snapshot.
- Client moves locally (instant response) and sends its position at 20 Hz.
- Server validates speed and the world limits, sends a `correction` if a move is invalid,
  and broadcasts a binary snapshot at 20 Hz when anything changed.
- **Smooth remote players** (`client/src/game/timeline.ts`): each snapshot carries the
  server's time at the tick, and each player the age of its position (when the move
  reached the server), so every position has a server timestamp. Clients draw others
  on the server's timeline, behind by one snapshot interval + one send + the
  measured jitter (95th percentile over 4 s), and adjust that delay as slower or
  faster playback (5-10%), never a jump; a moving player whose next position is late
  keeps going for up to 80 ms. Stamping positions on arrival, as before, made people
  speed up and stall: with 80 ms of network jitter 64% of frames were off by more
  than a quarter, with jumps of 4.5x a frame's move; now 1-2% and 1.1x
  (`tools/smoothness.ts`).
- **Snapshot groups:** from 200 players on one server, a room splits them in two
  groups served on alternate ticks and ticks at 40 Hz, so everyone still gets 20 Hz
  but each tick's burst of sends covers half the room (event loop p99 halved in a
  local A/B at 2,000 players, GC unchanged, about 10% more CPU).
- **Area of interest** (`shared/src/aoi.ts`): players only get the moves of others
  within 1,500 px; the host and speakers are always in view, and the room-wide roster,
  chat and roles are unchanged. The server keeps a 375 px grid and sends one snapshot
  per occupied cell (built from per-player parts encoded once per tick), so each
  player still gets one message per tick. Entering a new cell brings a `view` message
  with everyone in the strip that just came into view, idle players included. Clients
  fade others out between 1,100 and 1,450 px (fog) and show the view radius on the
  minimap. Measured locally (one room, bots spread by random walks), at 1,000 bots and
  20 Hz: 135 Mbps out instead of ~250 (-45%), for 28% of a core instead of 15%. The
  saving grows as more players spread out (about -75% at 3,000); a crowd standing in
  one spot gains nothing.
- **Joins and leaves ride the snapshot:** instead of one `player_joined` /
  `player_left` broadcast per event, a room queues them and appends them to each
  group's next snapshot (a join and a leave in the same tick cancel out). Fifty joins
  per second in a 5,000-player room used to be 250,000 extra sends per second; now
  they add a few bytes to the frames each player gets anyway. A newcomer's welcome
  still goes out at once.
- **Overcharge** (`server-rs/src/overcharge.rs`): when the server runs hot, rooms
  send fewer snapshots per player (20 down to 10 a second), the costliest rooms
  first. The server watches what players feel rather than CPU: how late room ticks
  start (p95, weighted by the players each serves; hot above 10 ms), how busy the
  runtime's threads are (tokio's busy time; hot above 92%) and, if
  `EGRESS_BUDGET_MBPS` is set, outgoing traffic (hot above 90% of it). After 2 hot
  seconds it sets a **room budget** just under the share of a thread the costliest
  room's ticks use; after 10 calm seconds it raises the budget by a quarter. Each
  room times its own ticks and, since their cost is about proportional to the
  rate, picks the even rate that fits the budget at once (a 20 Hz room over budget
  can drop straight to 12), climbing back 2 Hz at a time. Small rooms cost little
  and keep 20 Hz while a big one slows. Rooms of 2,000+ players stay capped at
  10 Hz. The client's drawing delay follows the snapshot rate (see above).
  `/api/health` reports `tickLateP95Ms`/`tickLateP99Ms`, `busy`, `roomBudget` and
  the player-weighted `snapshotHz`; the load test judges a server by its late ticks
  (`late p99` over 50 ms) when it reports them, by the loop probe otherwise.
  Ryzen AI 7 350, rooms of 1,000 (a host and a speaker each, 20% walking, no chat,
  60 s per step, bots on the other cores; December 2026): Rust with one thread on
  one P-core and Bun on two (its JavaScript thread plus GC) both meet every target
  up to 10,000 players and fail at 12,000; Rust with two threads on two P-cores
  still meets every target at 16,000 (10 Hz, move p99 86 ms, voice p99 115 ms,
  CPU 136%).
- Rooms live in memory and disappear when the last socket closes; each keeps the
  last 100 chat messages.
- **Missed joins:** when a socket stops reading (a phone in the background, a weak
  network) and its outbox holds 512 frames waiting, the server drops further
  frames to it while the connection stays open. A dropped snapshot can hold a join,
  and that player would then move around in later snapshots unnamed and unseen. The
  client spots ids it does not know in snapshots and `view`s and asks the server
  (`who`, batched, at most every 250 ms); the answer (`players`) carries their info,
  and lists ids that are gone so a missed leave is undone too. Reproduced end to end
  with a frozen client and 2,000 bots joining: 25 players unseen without it, none
  with it.

## Load testing

```bash
cargo build --release -p daystar      # the server the load test spawns
npm run loadtest -- --steps 500,1000,2000 --room-size 20
```

Spawns a server, ramps up bot players that walk non-stop and chat, and prints per
step: server players, CPU, event loop utilization and delay (read from the server's
`/api/health`), snapshot arrival gaps, chat round-trip and bandwidth. `--room-size 0` puts everyone in one
room. `npm run loadtest -- --help` lists all options (`npm run loadtest` is
`cargo run --release -p loadtest --`). It spawns `daystar` from the same `target/`
folder (or `DAYSTAR_BIN`); `--target` tests a running server instead. Bots are
tasks on `--workers` threads (default: every core).

To fill a room you host (e.g. to try Gather with a crowd), give its invite link or
id: `npm run loadtest -- --target https://meet.example.com --room https://meet.example.com/r/<room> --max 200 --moving 0.2 --chat-every 0`.

`--max` finds the knee faster than steps: bots keep arriving at `--ramp` per second
up to the maximum, then stay `--hold` seconds, with a row every `--report-every`
seconds (default 5) and a closing summary of the last row that met every target:

```bash
npm run loadtest -- --target https://meet.example.com --max 5000 --ramp 50 --hold 60 \
  --report-every 5 --room-size 0 --moving 0.2 --chat-every 0 --speakers 3
```

Both modes also write the rows to `loadtest-logs/<time>-<host>.csv` (git-ignored;
`--log <file>` to choose, `--no-log` to skip), headed by the command, the target and
the start time, so runs can be compared in a spreadsheet.

With a database configured (`PGHOST`..., see [example.env](example.env)) every run
is also logged to Postgres, from the command line and the web UI alike: the run
(command, target, server runtime, the machine running the bots, status, summary,
highest passing and first failing bot count) in `loadtest_runs`, and each row in
`loadtest_rows` (the CSV's columns in a `metrics` JSON column). `--no-db` skips it;
an unreachable database only prints a warning. Ctrl+C stops a run cleanly (it is
saved as `stopped`); a second Ctrl+C quits at once.

```bash
npm run loadtest:runs        # the 25 latest runs
npm run loadtest:runs 12     # the rows of run 12
```

To test a deployed server from this machine, point it at the public URL. Server
columns come from its `/api/health`; if the server sets `HEALTH_TOKEN`, pass it:

```bash
npm run loadtest -- --target https://meet.example.com --health-token $TOKEN --steps 200,500,1000 --room-size 20
npm run loadtest -- --last               # same options again
npm run loadtest -- --last --hold 60     # same, with one option changed
```

`close codes` says how dropped bots were dropped: `1006` is a connection lost without a close frame
(network, proxy), `timeout` a bot that got no welcome within 15 s of opening its
socket (a stalled handshake; it closes and retries, as the client does after 10 s),
other codes are the server (or a proxy) closing it. Bots stand
still while the host has everyone in orbit, as the client does.

`tick p99` is the time a room tick spends encoding and sending its snapshot (the budget at 20 Hz is 50 ms).

Bots are kept cheap so they can share a machine with the server: only one in ten
(`--measure-share`, default 0.1) times its moves, snapshot gaps and voice, the rest
only count frames (scanning snapshots in place), and none of them decodes the whole
room in `welcome`. They speak WebSocket through a minimal client of their own
(`tools/loadtest/src/rawws.rs`), and a bot standing still sleeps until it next has
something to send. Holding 6,000 bots in rooms of 1,000, they use about two thirds
of a core.

With server and bots on one machine, the `srv CPU` column understates a busy
server: loopback network processing runs as softirq on the server's core and is not
part of its CPU time (a core can be saturated while the column reads ~70%).

`--last` reads `.loadtest-last.json` (git-ignored; it stores the token in plain text). Instead of `--health-token`, you can put `HEALTH_TOKEN=…` in a
git-ignored `.env` file at the repo root; the load test reads it.

Bots use rooms named `<room-prefix>-all` / `<room-prefix>-0..n` (default `load`).

`--speakers 3` makes each room a meeting: the load test creates the rooms with
`POST /api/rooms`, the first bot of each room joins as host and promotes two
speakers, and the three hold a conversation in turns with real Opus frames
(`tools/voice/*.ogg`, synthetic speech from espeak-ng). The invite links are printed
so you can join and listen. `voice p50/p99` is the time from the end of a spoken
frame to a bot receiving it through the server (before the client's playout delay);
`voice rx` is the share of expected frames that arrived. `--chat-every 0` turns chat off.

`--gather 10` has each room's host gather everyone into orbit 10 s after joining
and keep them there (bots in orbit send no moves, like the client);
`--release-every 30` also releases them after 30 s in orbit, so everyone goes back
to their place at once, and gathers them again 5 s later. `join p50/p99` is the
time from a bot starting to connect to its welcome, over the whole step, ramp
included (a newcomer to a room in orbit is seated and gets every seat; it learns
of the orbit from the welcome, like the client).

One machine opens at most ~28,000 connections to one address. For more, give the
server's addresses comma separated and the bots are shared out over them:
`--target http://127.0.0.1:3300,http://127.0.0.2:3300` (Linux answers on all of
127.0.0.0/8).

```bash
npm run loadtest -- --target https://meet.example.com --health-token $TOKEN \
  --steps 200,400,600,800 --room-size 0 --moving 0.2 --chat-every 0 --speakers 3
```

By default every bot walks non-stop (worst case). `--moving 0.2` makes each bot walk
20% of the time and stand still (sending nothing) otherwise, closer to a real meeting.
`move p50/p99` is the time from a bot sending a position to seeing it echoed back in
a snapshot, which is the lag other players see; it stays meaningful with idle bots,
unlike snapshot gaps (a room where nobody moves gets no snapshots at all).

### Web UI

The same load test can run as a small web app: pick a scenario in the browser, start
it, watch the rows and charts live, stop it, download its CSV.

```bash
LOADTEST_TOKEN=pick-a-secret npm run loadtest:web    # http://localhost:3100
```

Built-in templates cover the usual runs (smoke test, step ramp, continuous ramp,
finding the ceiling, small rooms, voice rooms, filling your own room, a quiet
audience soak). They are read-only; **Clone to edit** copies one into *My
templates*, kept in the browser's `localStorage` along with the Target and the
token. The form is generated from the command-line options, and the command it
amounts to is shown under it, so a run from the UI can be repeated in a terminal.

One run at a time; the bots run where the UI server runs, the browser only drives
them, so closing the page leaves the run going and opening it again picks it up.
The server keeps the last 20 runs in memory.

**Demo crowd.** `--max N --hold 0` keeps N bots in until stopped, and bots always
reconnect by themselves when their socket drops or the server restarts (backing off
up to 30 s, with jitter). The *Demo crowd* template uses it for a room that looks
alive: 300 bots with first names (`--names people`), a third of them walking at any
time, chatting ordinary lines every few minutes each. Such a run is also saved to
`loadtest-logs/active-run.json` and started again when the UI server restarts, until
someone presses Stop; on Coolify, mount a volume at `/app/loadtest-logs` to keep it
across redeploys. If the UI server dies, its bots go with it (no orphaned bots).

**AI chat.** `--chat-source ai` has bots chat in conversations written by a local
LLM through [Ollama](https://ollama.com) (`OLLAMA_URL`, e.g. `http://10.0.0.223:11434`;
`OLLAMA_MODEL`, default `llama3.1:8b`): small groups of guests talk about the event,
the talk, the app, where they are from, at the rate `--chat-every` sets for the room.
`--theme` says what the event is and `--chat-language` which language they use. The
conversations are made ahead into a buffer, so bots never wait for the model, and saved
to `loadtest-logs/ai-scenes.jsonl` for later runs; while the model is away, cached
conversations and then ready-made lines fill in. The *Demo with AI chat* template is
the demo crowd with it. `llama3.1:8b` was the most dependable on a 12 GB RTX 4070
(27/30 answers, ~2.6 s each, 5 GB); `gemma4` wrote a little better but needs ~10 GB
and failed for lack of memory, and `qwen3` could not do structured output there.

| Variable | |
| --- | --- |
| `LOADTEST_TOKEN` | the UI asks for it (without one, a random token is made and printed at start) |
| `LOADTEST_PORT` | default 3100 |
| `LOADTEST_TARGET` | server the UI suggests as Target |
| `HEALTH_TOKEN` | the target's `/api/health` token, for the server columns (never sent to the browser) |

To run it on Coolify, build from `Dockerfile.loadtest` (it has its own
`Dockerfile.loadtest.dockerignore`; `Dockerfile` is the game server's), expose port
3100 and set the variables above as secrets. Bots are cheap but not free: give it its own server, or at least other
cores than the game server it tests.

## Deploy (Coolify)

Build from the `Dockerfile` (the web client built with Node, the server with Rust;
the image holds only the server binary and the client). The container listens on `PORT` (default 3000) and
exposes `GET /healthz` (plain liveness) and `GET /api/health` (JSON load stats: rooms,
players, CPU, event loop, memory, last 5 minutes of 1 s samples). Set `HEALTH_TOKEN`
to require `Authorization: Bearer <token>` on `/api/health` in production. WebSockets go through the normal HTTP proxy on `/ws`.
Set `DEV_TOKEN` to unlock developer chat commands with `/dev <token>` (e.g. `/host` takes the
host); when unset, each start generates one and prints it in the log.
Set `EGRESS_BUDGET_MBPS` to the outgoing bandwidth the server may use (e.g. a bit under
the link's capacity) so the overcharge lowers snapshot rates before the link saturates.
Set `ROOM_SECRET` (any long random string) so hosts keep their rooms across restarts
The server uses every core (`RS_THREADS` to cap it). With accounts on, Postgres
is reached without TLS (`PGSSLMODE` disable or prefer): keep it on a private
network. The microphone needs HTTPS.

## License

Code is released under the [MIT License](LICENSE).
