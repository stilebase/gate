# Connections at once: a gate that never falls over, scaled out by adding gates

**Status:** built on `feature/raise-nofile`, December 15, 2026. Release 0.1.2. It replaces the first plan (approved
December 14), built through five review cycles that didn't converge.

**As built, where it differs:** 0.1.2 is 0.1.1 with its open-files limit raised at start to what its memory holds
(`limits.rs`: an estimate of 192 KiB and six files a request, after twice the hold budget: about 1,200 at once for
512 MiB; a soft limit set higher is kept, never lowered), the gate's own needs kept working at the ceiling (the key
file, the heartbeat file and systemd's socket kept open, a self-check failing while out of files counted as full,
not broken), the load on `/metrics` and in `/healthz`'s body, the examples keeping connections open to the gate (nginx 256 per worker, Caddy 1,024; Caddy's default 32 used up its own ports on a burst),
the README's "Running more than one gate", and the load cases (`ci/setups/load.sh`). The gate never makes a request
wait: past its ceiling it fails as 0.1.1 did (requests pass or go around), later; scaling out (the user's decision:
"as the proxy we have no choice, that's why we will have scaling") keeps traffic below it.

How it got there, each step measured or reviewed:
- A cap on connections (section 1 below) deadlocked behind nginx and Caddy: the connections back in their idle pools
  held every place while their next requests waited behind them (58 of 302 sent around the gate in the burst case).
- A cap on requests in flight (connections apart, at four times it) passed every load case, but its review found
  ten ways a request kept waiting goes wrong: live-update streams (SSE) and slow clients holding turns for good; a
  form still queued after the proxy gave up, sent anyway (an order placed twice); a site fetching its own URLs
  deadlocking; a paid request's wait outside its budget; requests waiting when the gate stops, never answered.
- Its review found the 64 KiB header limit sent agents around the gate behind Caddy (the 431 lost to a reset) and the
  4,096 listen queue made a stalled gate fail slower: both left out, 0.1.1's kept.
- Without a ceiling at all, its next review found nothing bounds a gate's memory (ALB, CloudFront and Kubernetes have
  no setting, nginx's is large; a Caddy `max_conns_per_host` made requests wait in Caddy instead): a flood would get
  the gate killed with paid requests in flight. The ceiling sized to memory answers that without any waiting.
- Its last review found that lowering a soft limit set higher broke sites that had followed 0.1.1's README (many
  WebSockets), that the gate's own files (key, heartbeat, systemd, self-check) failed at the ceiling, and that the
  hold budget was under-counted: raise-only, those kept working, twice the budget counted. The memory a request
  takes over TLS and with large headers isn't measured yet (TODO.md).
- A cap that makes requests wait stays on TODO.md, for a design that answers those ten.

## What went wrong with the first plan

It tried to make **one gate** survive any load by itself: closing connections to make room, a cap on the calls to
Stilebase, a health check that fails when the gate is full. Every one of those is the gate deciding something under
overload, and each decision had a way to go wrong:

| Mechanism | What the reviews found |
| --- | --- |
| Closing idle connections to make room | Closes one as its request arrives: the proxy in front sends that request around the gate |
| A cap on calls to Stilebase | A request with no turn passes unasked: 300 requests at once read free. A hung Stilebase no longer opens the breaker. Slow paid checks hold every turn |
| `/healthz` fails when full | Stays failed after one burst; the proxy in front then sends everything around a gate that's fine. With several gates, taking a full one out fills the others |

## The idea now

**With autoscaling, a gate doesn't have to survive overload. It has to do three things:**

1. **Never fall over.** A fixed cap on connections, sized to its memory. Past it, connections wait; nothing else
   changes. No request is ever treated differently because the gate is busy.
2. **Say how full it is.** A number the autoscaler reads, so more gates come before the cap is reached.
3. **Leave cleanly** when the autoscaler removes it: finish what's in flight, lose nothing.

Everything the gate did *about* overload goes. Below the cap a 0.1.2 gate behaves exactly as 0.1.1 does: every
request is asked about, the breaker counts as before. The cap is only the wall that the open-files limit was by
accident, put at the right height (2,688 connections for 512 MiB, where 0.1.1 has about 340) and made of something
that doesn't break.

**What gives when every gate is full and new ones haven't started yet:** connections wait in the listener's queue;
when the proxy in front gives up waiting, it does what the owner configured it to do when the gate can't be reached
(the way around, for page reads). That's what 0.1.1 does past 340 requests, now past the whole fleet's capacity and
only until the autoscaler catches up. It's stated in the README, not hidden.

## Design

### 1. The cap (kept from the branch)

- Sized once at start from the memory (`limits.rs`), `STILEBASE_MAX_CONNECTIONS` overrides, logged at start.
- Each connection takes a place before it's accepted; past the cap, connections wait in the listener's queue (sized
  to the cap).
- **Place first, then accept** (as before cycle 4). The gate never holds an accepted connection it can't serve, so a
  shutdown or drain can't drop one.
- Request headers limited to 64 KiB (`431`).
- A WebSocket keeps its connection's place; at most half the places are WebSockets (past that `503` with
  `Retry-After`, before the site sees the switch).

### 2. No cap on calls to Stilebase (removed)

- `STILEBASE_MAX_CALLS`, the turns and the "queued miss" logic all go. `gate.rs` returns to 0.1.1's calls: every
  request that should be asked is asked; every failure counts against the breaker.
- The calls are bounded by the connection cap instead: a connection has one request at a time, so one call. The
  memory and open files are sized for that: **each connection is counted with its call** (128 KiB + 64 KiB, and 4
  files: visitor, site, Stilebase, one spare for a connect still finishing).
- Protecting Stilebase's API from a flood is the API's job (it scales and rate-limits); the gate already handles its
  `429`/`503` (the breaker, fail open).

### 3. Health: alive or not, nothing else

- `/healthz` fails only when the gate's loop doesn't answer (the self-check through the internal listener, kept from
  the branch, so the check never waits behind visitors). **A full gate is healthy.** The "overloaded" failure and
  its timer go.
- The file reserve counts 4 files per health check (the check's connection, the self-check's two ends, the upstream
  check), 64 at once.

### 4. The number for the autoscaler (new, small)

- `/healthz`'s body: `"connections": {"open": 1830, "max": 2688}`.
- `GET /metrics` on the health port, Prometheus text: `stilebase_gate_connections`,
  `stilebase_gate_connections_max`, `stilebase_gate_websockets`. Three gauges, written by hand, no new dependency.
- README, "Running more than one gate":
  - scale out on **connections ÷ max above 60%** (or on CPU where that's all the platform offers);
  - balance by **least connections**, not round robin, so a new gate takes the load at once;
  - scale-in: the platform sends `SIGTERM`; the gate drains (`STILEBASE_DRAIN_S`, already there). Set the platform's
    grace period above it;
  - the proxy's pool of kept-alive connections to each gate must stay well below the gate's cap (they hold places
    while idle);
  - a Kubernetes HPA example and an ECS target-tracking example.

### 5. Idle and slow connections: the proxy in front's job

The gate always runs behind the owner's nginx, Caddy or load balancer (SPEC.md section 12). That proxy opens a
connection to the gate only when it has a request to send, and absorbs slow clients itself. So connections that do
nothing reach the gate only as the proxy's own kept-alive pool, which the owner sizes. The gate closes nothing to
make room. README says so, and that the proxy port must not be reachable from the internet directly.

## Proof: measured, not reviewed on paper

Five reviews argued about races nobody had measured. This time the load cases are part of the build, in
`ci/setups` (real nginx and Caddy from `examples/` in front of the real image, the test site, the fake Stilebase):

| Case | Must hold |
| --- | --- |
| Steady load below the cap, 5 minutes | Every agent request asked about; none reaches the site unasked |
| Burst to 3× the cap for 30 s, then back | The gate stays up, memory within its limit; after the burst `/healthz` is 200 and every request is asked about again within seconds; requests that went around are counted and reported |
| Stilebase hangs under load | The breaker opens within about a second, as on 0.1.1; closes when it's back |
| 1,000 requests at once from one client | All asked about (0.1.1's behaviour); none passes unasked |
| Two gates, one sent `SIGTERM` under load | No request lost, none around the gate |
| A second gate added under load | It takes connections at once (least connections); the first one's count falls |
| Hard open-files limit 1,024 | Starts, warns, holds its cap, no `EMFILE` with health checks running |

The short ones run in CI's `setups` job; the 5-minute one by hand before the release, its numbers in the pull request.

## What's removed from the branch

- `Calls` turns, `STILEBASE_MAX_CALLS`, `call_unqueued`, the queued-miss branch, their two tests.
- `Places::full_for`, `FULL_FOR`, `"overloaded"`.
- `accept_then_place`.

## Not in it (TODO.md)

- Closing idle connections under pressure (only matters for a gate reachable without a proxy in front).
- Per-address limits. A rate limit in front is the answer.
- A readiness check that takes a full gate out of rotation: wrong with one gate, risky with several (all full: all
  out). Least-connections balancing does the job.

## Steps

1. Approve this plan.
2. Cut the branch down (sections 2, 3, "What's removed"), add `/metrics` and the README section.
3. Build the load cases in `ci/setups`; run them; fix what they show.
4. One `/code-review xhigh` on the result. It's a sixth review on this branch: blocking findings come back to the
   user before any more work.
5. Pull request, release 0.1.2, pin it on the install page (each asked first).
