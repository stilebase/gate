# TODO

What's known and not yet done, each with why it waits. Review findings that aren't blocking
(`.claude/rules/development-workflow.md`) go here.

## Before installs are offered

Released: `v0.1.0` (the release workflow first ran on `v0.1.0-rc.1`; the image is public on `ghcr.io/stilebase/gate`).
Left: the install guide for each setup (Docker, Compose, Kubernetes, systemd, CloudFront).

## Still to build (each in its own pull request)

- **A shared cache, such as Redis, for several gates in front of one site** (added December 14, 2026). Today each
  gate keeps its state in its own memory (`src/gate.rs`): the remembered passes (`cache_max_entries`), the settings,
  the breaker and the decisions in flight. One gate's threads share it, but several replicas (Kubernetes, several
  containers behind a load balancer, autoscaling) each keep their own copy, and a new replica starts empty. So a
  visitor's remembered pass on one replica isn't seen by the next: more requests ask Stilebase (`decide`), people
  wait longer, and Stilebase gets more calls as a site scales out. Wanted: an optional shared store, for example
  `STILEBASE_CACHE_URL=redis://…` (a Rust client such as `redis` or `fred`), memory when unset, the same store the
  SDKs get (SPEC.md and the conformance cases). What the design has to settle:
  - What goes in the store: the remembered passes first; maybe the settings; the breaker and the decisions in flight
    probably stay per replica.
  - A store that fails or is slow never blocks a request and never lets an agent in free: a short budget, then the
    gate goes on as without it (memory, or asking Stilebase); `/healthz` reports the store without failing on it.
  - Keys carry the site, so a gate that moves to another site never reads the old site's passes; the remember key is
    already a SHA-256 hash, so no visitor's address or user agent is stored in clear; TLS and a password for the
    store, kept like the key (`_FILE`, a secret ARN).
  *Waits:* not scheduled; one gate per site covers the first installs.

- **Capture** (SPEC section 9, AgentView): ignored until then, as SPEC allows.
- **Health, later:** an opt-in restarter for Docker and Compose (a frozen process stops its own watchdog), and a test
  that runs the binary out of file descriptors.
- **The watchdog on by default:** it now ends the process only when no answer finished for 10 s. Whether that's safe as the default is decided after a load test of the proxy.
- **A crash handling Stilebase's answer is 503, not a pass** (decided in slice 4a's review): the gate's own code
  while deciding, Stilebase's answer included, answers `503` when it crashes, so a request crafted to crash it never
  gets a page free. The cost: a gate bug triggered by an answer Stilebase sends would answer `503` until fixed.
  Telling the two apart needs the crash caught inside the decision, around the reading of Stilebase's answer alone;
  worth it only if such a crash is ever seen.
- **A cap on joined WebSocket connections:** each holds two sockets until it closes or goes idle
  (`STILEBASE_IDLE_TIMEOUT_S`); no limit on how many at once yet.
- **Caddy takes out a gate too busy to answer its check** (`/healthz`, whose self-check allows 1 s): during
  a flood, requests then reach the site without the gate. The proxy plan accepts this (its "Overload": never breaking
  the site wins; a rate limit in front is the answer, and `examples/caddy/Caddyfile` says so). Worth revisiting with
  the load test: a check that a busy gate still passes, and only a stalled one fails.
- **What the health checks say to anyone:** their body (the key's state, Stilebase's) answers whoever reaches the
  port. Load balancers and orchestrators check from other hosts, and the install check reads the body, so the port
  stays open by default; `STILEBASE_HEALTH_LISTEN` binds it to a private address. Later: the details only to local
  or listed callers.
