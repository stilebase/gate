# TODO

What's known and not yet done, each with why it waits. Review findings that aren't blocking
(`.claude/rules/development-workflow.md`) go here.

## Before installs are offered

Released: `v0.1.1` (`v0.1.0` before it; the release workflow first ran on `v0.1.0-rc.1`; the image is public on `ghcr.io/stilebase/gate`).
Left: the install guide for each setup (Docker, Compose, Kubernetes, systemd, CloudFront).

**The AWS install, from its first trial on a real distribution** (December 16, 2026: failover when no gate can be
reached works with `[502, 504]`, the gates' instances stopped; `attach.sh` end to end, an install key enrolling through
the distribution, `--skip`, detach):
- CloudFront waits 60 s for a gate's answer: a hung gate holds its visitor that long before the `504` (the gate's own
  budgets are 25 s). Waits: a paid answer is held and settled before it goes out, so a shorter wait needs the longest
  paid answer measured first.
- `--detach` leaves the behaviors' caching off: the earlier policies are in the file attach saved, which detach could
  read back. Waits: that file leaves out the origins' secret header values, so restoring from it needs care.
- `--skip` isn't remembered: a later run without it sends that path through the gates. Waits: it needs a place to
  keep the choice (a tag on the distribution, say).
- The gates' check says an install key is waiting, not when the gate asks Stilebase again (up to 10 minutes after a
  "waiting" answer). Waits: a line in the check, small.
- The gates' role keeps the SSM agent's reads of documents and associations on `*` (State Manager and patching use
  them): another team's values passed as association parameters or written into a Command document are readable from
  a gate. Try the agent on the trial with `ListAssociations`/`DescribeAssociation`/`GetDocument` scoped, or left out
  where the account doesn't use State Manager; it waits as the far smaller exposure the parameters' was.

## Still to build (each in its own pull request)

- **Capture** (SPEC section 9, AgentView): ignored until then, as SPEC allows.
- **Health, later:** an opt-in restarter for Docker and Compose (a frozen process stops its own watchdog), and a test
  that runs the binary out of file descriptors. What a restarter must get right, from reviewing a written description
  of one: check from outside the container with its own timeout (a frozen gate accepts and never answers; Docker
  neither runs `HEALTHCHECK` nor allows `exec` while paused); count a paused container (`.State.Running` is true,
  `Status` is `paused`) but never one stopped on purpose; restart only a gate whose check passed since it started, or
  a refused health port (not opened, unreachable) restarts a healthy gate forever, and look its address up on each
  check; on `/healthz/live` (which, from 0.1.1, fails only for a stalled gate, not a busy one) fail after a few checks, but wait about a minute on `/healthz` (its self-check through the proxy port fails at about 1 s of lag) and on any gate older than 0.1.1 (0.1.0 fails `/healthz/live` at 5 s of lag); give the restart the full stop time
  plus room for a loop running late; behind nginx, check `/healthz` (through the proxy port), since a gate that
  stopped accepting connections still answers `/healthz/live`. Waits: built and tested as code, not described.
- **A Kubernetes guide:** the gate as an ordinary container in the site's pod (not a native sidecar, which stops after
  the app); the Service's `targetPort` on the gate, the app bound to localhost; `STILEBASE_DRAIN_IDLE_S` for the
  endpoints' delay and a `preStop` on the app so it outlives the gate's drain; the pod's grace at the full stop time
  and the liveness probe's own grace; readiness failing the pod out with its app (nothing goes around the gate); the
  visitor's address through an Ingress (an origin secret from the ingress, `STILEBASE_ORIGIN_SECRETS`, or a NetworkPolicy letting only the ingress reach the gate; never trusting the whole pod range, which lets any pod set the address; `externalTrafficPolicy: Local`); `[::]` on IPv6
  clusters. Waits: tested in a cluster before it's published.
- **The watchdog on by default:** it now ends the process only when no answer finished for 10 s. Whether that's safe as the default is decided after a load test of the proxy.
- **A crash handling Stilebase's answer is 503, not a pass** (decided in slice 4a's review): the gate's own code
  while deciding, Stilebase's answer included, answers `503` when it crashes, so a request crafted to crash it never
  gets a page free. The cost: a gate bug triggered by an answer Stilebase sends would answer `503` until fixed.
  Telling the two apart needs the crash caught inside the decision, around the reading of Stilebase's answer alone;
  worth it only if such a crash is ever seen.
- **A cap that makes requests wait** (docs/plans/connections.md): 0.1.2's ceiling (open files sized to the memory)
  never makes a request wait; past it, requests pass or go around, as on 0.1.1. A cap that queues them instead
  would keep agents asked about past it; the review of one (requests in flight, connections at four times) found
  what waiting breaks: streams (SSE, long polls) and slow clients holding turns for good; a request with a body still queued
  after the proxy gave up, sent anyway; a site fetching its own URLs deadlocking; a paid request's wait outside its
  budget; requests waiting when the gate stops, never answered; `/healthz` not proving the proxy's listener accepts.
  A design: a turn only for the gate's own work (until the site's answer begins), a bounded wait answered `503`
  and never forwarded, nested requests let through. Waits: agents reading free past the ceiling, seen on a site
  that scales.
- **Reclaiming connections under pressure** (docs/plans/connections.md, left out of 0.1.2): connections that do
  nothing hold their places until `STILEBASE_IDLE_TIMEOUT_S`. Matters only for a gate reachable without a proxy in
  front (README says to keep the port private). Closing them to make room needs care three reviews found hard: never
  close one whose request is on its way (peek the socket for waiting bytes; drop rather than wind down one with
  partial headers), and keep-alive ones only where the client retries. Waits: a gate that must face clients directly.
- **nginx's pool to the gate on small hosts:** `keepalive 128` a worker was load tested with 16 workers only; with
  2 to 4 a burst opens more new connections, which past the gate's listen queue can go around it. Waits: a load case
  with `worker_processes 2`.
- **Caddy goes around when one of several gates is down, though another could answer** (measured December 31, 2026: up to
  4 s of about half the reads after a start with a missing gate). The example's two handlers count a gate's failed
  checks together but each marks it down for itself, so one of them can need more checks than `health_fails`. Trying the
  next gate first (`lb_retries`) would keep those reads on a gate. *Waits:* a try under load, with one gate and with a
  payment (never sent twice).
- **Per-address limits on connections:** one client can take many places. A rate limit in front is the answer for
  now.
- **The site client's buffers:** a fast site's answer to a slow reader is buffered up to hyper's own limit (about
  400 KiB) on the site side, past the 192 KiB a connection is sized for; capping it broke answers with large
  headers. Waits: a separate limit for the body's buffering.
- **Kernel socket buffers aren't capped:** the 192 KiB a connection is sized for covers what's usual; a slow reader
  of a large page can grow a socket's buffers past it (the kernel's autotuning). Waits: a slow-reader test watching
  memory.stat's `sock`.
- **Caddy takes out a gate whose loop is too slow to answer its check** (`/healthz`, 1 s): from 0.1.2 the self-check
  no longer waits behind visitors (a gate with every place busy passes), but a loop slowed by CPU still fails it.
  The proxy plan accepts this (never breaking the site wins; a rate limit in front is the answer). Worth revisiting
  with the load test.
- **One gate's memory under a flood: decided December 15, 2026, scaling is the answer.** Owners run several gates and
  add one at 80% memory or CPU (README); the gate isn't made to survive any flood alone. 0.1.3 tried sizing a gate's
  ceiling to its memory exactly (smaller buffers, the open-files limit lowered to fit) and its review showed open
  files can't bound memory (a slow reader holds two files, not six) while the smaller buffers broke large headers.
  The items below on memory and the ceiling wait on that decision, kept for a site that needs them.
- **0.1.2's ceiling, review findings merged unfixed (the maintainer's decision; waiting, above):**
  - A gate that stays out of open files (long-lived streams or WebSockets filling the ceiling, a leak, a low hard
    limit) passes `/healthz` as "full" for as long as that lasts, so a proxy never takes it out and new requests
    wait in its listen queue instead of going around. Fix: count it full only while it still accepts now and then
    (an accept within about 1 s), else fail as 0.1.1 did.
  - Without a memory limit (plain `docker run`, systemd without `MemoryMax`, a pod without limits) the ceiling is
    always the floor of 256 requests: the default hold budget is a quarter of the host, the same share the ceiling
    counts, and twice it leaves nothing. Fix: count the budget within that share; a test with
    `default_hold_budget`'s own value.
  - Below the memory the floor needs (about 128 MiB), the ceiling is still 256 requests, above the estimate, without
    a warning. Fix: warn at start when the memory holds fewer than the floor.
- **The memory a request takes, measured over TLS and with large headers** (docs/plans/connections.md): the ceiling's
  192 KiB a request was measured on plain HTTP with small headers. The call to Stilebase is TLS, many sites' are
  too, and headers may reach hyper's ~400 KiB (copied into the decide call and the site's request); a flood of
  those could still exceed the memory under the ceiling. Waits: the measurement, then the estimate or a header limit
  that never sends a request around.
- **A cap on joined WebSocket connections:** each holds two sockets until it closes or goes idle
  (`STILEBASE_IDLE_TIMEOUT_S`); none at once yet. From 0.1.2 they count against the open-files ceiling sized to the
  memory (unless the owner set a higher soft limit, which is kept), so many at once take the room of requests. A share of the ceiling
  (a switch past it refused `503`, before the site sees it) waits for a site that needs it.
- **What the health checks say to anyone:** their body (the key's state, Stilebase's, from 0.1.2 the load) and
  `/metrics` (the traffic in flight) answer whoever reaches the
  port. Load balancers and orchestrators check from other hosts, and the install check reads the body, so the port
  stays open by default; `STILEBASE_HEALTH_LISTEN` binds it to a private address. Later: the details only to local
  or listed callers.
