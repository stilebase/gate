# Connections at once: a cap that can't be held full, and the open files to match

**Status:** built on `feature/raise-nofile` (approved December 14, 2026), without reclaiming (decided the same day,
after three review cycles). Release 0.1.2.

**As built, where it differs:**
- **No reclaiming (section 2's "Reclaiming" and "Timeouts tightened under pressure" left out).** Three reviews showed
  each way of closing connections to make room either loses a request already on its way (a front proxy then sends
  it around the gate) or lets connections hold the gate full. Without it, connections that do nothing can hold
  every place until their timeouts (`STILEBASE_IDLE_TIMEOUT_S`); then `/healthz` fails after 10 s full
  (`"overloaded"`), so a proxy that checks it routes around the gate, the site staying up: what a gate out of files
  did before the cap, but never out of memory. Reclaiming waits for a load-test rig (TODO.md).
- The listener's queue is sized to the cap (`limits::backlog`), within `net.core.somaxconn`.
- Only decisions wait for a turn: settings, enrolling and settling never do (a few a site; settles are payments
  already made, bounded by the hold budget). A decision that ran out of the time its wait for a turn left it never
  counts against Stilebase; one that failed (refused, unreadable) does.
- The health checks time a connection accepted and waiting for a place: connections wait "without a break" until one
  finds a place free at once, so places freeing one by one under a steady queue still count as full, and a gate
  whose places are held while nobody waits (a proxy's idle pooled connections) is never called overloaded.
- The file reserve counts what can be open: two files for each call, never more calls than connections, and the
  health port's usual 64 checks, so a hard limit of 1,024 holds 166 connections.
- The site client keeps hyper's own buffer limit: a 64 KiB one broke answers with large headers.
- A low open-files limit (the usual 1,024 hard) still gets 64 connections, below the reserve's worst case, with the
  warning at start.
- `STILEBASE_MAX_CALLS` sets the call cap (256).

## Why

A gate 0.1.1 has no cap on the connections it serves at once. The open-files limit (often 1,024) acts as one by
accident:
- Past a few hundred requests at once, its calls to Stilebase and its connections to the site fail. Requests then go
  around the gate: through nginx's `@stilebase_unreachable`, Caddy's health check, or a CDN's failover.
- Raising the limit alone, as the README advised, swaps that for running out of memory. The gate is then killed with
  every request in flight, paid ones included.

A plain cap, tried on `feature/raise-nofile`, isn't enough either:
- **Idle connections can hold it full.** A connection that sends nothing keeps its place for 150 s, and an open
  WebSocket keeps it until it closes. A few thousand such connections stop the gate taking any new one.
- **The health check waits in the same queue.** Caddy's `/healthz` self-check queues behind everyone, so Caddy takes
  a working gate out.

nginx solves this with `worker_connections` plus reclaiming idle connections when it runs short. The gate needs the
same.

## Design

### 1. A budget, worked out once at start (`limits.rs`)

**Memory.**
- The memory counted is `min(cgroup limit, host)`. With no limit, it's a quarter of the host's (the site shares it).
- From that, take a fixed baseline (32 MiB: runtime, binary, caches) and the Stilebase calls' share (`MAX_CALLS` ×
  64 KiB).
- Take the hold budget, counted up to half of what's left.
- The rest goes to connections at **128 KiB each**. That covers at most 64 KiB of headers (`431` past it), the site
  client's buffers (also capped at 64 KiB, `http1_max_buf_size`), and usual socket buffers.
- The cap is bounded to 64–65,536 connections. `STILEBASE_MAX_CONNECTIONS` overrides it.

**Open files.**
- Needed: three per connection, plus the health port's worst case (2 × 256), plus `MAX_CALLS` × 2 Stilebase sockets,
  plus 64 for everything else.
- The soft limit is raised to that, never above the hard limit and never lowered.
- When the hard limit holds less, the cap shrinks to fit and the log says how to raise it.

**The log at start.** One line with the memory counted, the cap, the open files, and why when shrunk.

### 2. Places, and reclaiming idle ones (`proxy.rs`)

**Each connection takes a place before it's accepted.** While every place is taken, new connections wait in the
listener's queue.

**A connection is idle while:**
- it has sent no request yet;
- it's keep-alive between requests;
- it's a WebSocket where nothing moved.

**Reclaiming.** When places run short (under 10% free), the accept loop closes the longest-idle connections, oldest
first, to free places. A request in progress is never closed, and neither is a paid request.

**Timeouts tightened under pressure.**
- A connection's first request must arrive within 10 s while places are short (150 s otherwise, as now).
- An idle keep-alive connection closes at once.

**WebSockets.**
- A WebSocket keeps its HTTP connection's place; it never takes a second one.
- At most half the places may be WebSockets. Past that, a switch is refused before the request reaches the site
  (`503`, `Retry-After`), so the site's handler never opens and is dropped.

**The 101 race.** The place is handed over in the connection's own slot (a `oneshot` the service takes), so a
switch never fails for want of a second place.

### 3. The health check outside the queue (`health.rs`)

**The self-check proves the loop is alive without taking a place.** It goes to a second, internal listener bound to
`127.0.0.1` on an ephemeral port, served by the same runtime and accept loop. It answers the self-check only; it never
proxies.

**What `/healthz` then says.**
- "Every place taken, loop answering" counts as healthy. The gate is busy, not broken, so Caddy keeps it.
- Overload is reported in the body (`connections: full`) for monitoring.

### 4. Calls to Stilebase (`gate.rs`)

**A call's turn is taken within its request's budget, before the background task is spawned.**
- No turn within the budget: the request is decided as when Stilebase can't be reached (fail open; a payment gets
  `503`). Nothing is sent later.
- Waiting for a turn is local queueing. It never counts towards the breaker or marks Stilebase failing.

**The cap.** `MAX_CALLS` = 256 at once per gate, with the idle pool at most `MAX_CALLS`.

## Tests

- **Cap:** a connection past the cap waits and is served when a place frees.
- **Idle connections:**
  - idle connections are closed first under pressure;
  - a request in progress is never closed;
  - a slowloris of N idle connections never stops a real request from being served.
- **WebSockets:**
  - a WebSocket keeps its own place;
  - the WebSocket share is refused before the site sees it.
- **Health:** `/healthz` answers 200 with every place taken.
- **Calls to Stilebase:**
  - a call with no turn within budget fails open, is never sent, and doesn't move the breaker;
  - 300 decides at once with a fast Stilebase never open the breaker.
- **Limits:** headers past 64 KiB get `431`, and the site client's buffer limit holds.
- **Sizing:** the numbers for 128 MiB, 512 MiB, 4 GiB, no limit, and a limit above the host.
- **Load (`ci/setups` or by hand):**
  - a flood of idle connections plus real traffic: real requests served, no request around the gate;
  - a slow-reader test watching memory.

## Not in it (TODO)

- Capping the kernel's socket buffers. That needs a slow-reader measure first.
- Per-address limits on connections. A rate limit in front is the answer for now.

## Steps

1. Build on `feature/raise-nofile`, keeping what's there: the cap, the 431, the open-files raise, the call cap.
2. Two or three review cycles, then the PR.
3. Release 0.1.2.
4. Pin it on the platform's install page.
