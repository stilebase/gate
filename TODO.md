# TODO

What's known and not yet done, each with why it waits. Review findings that aren't blocking
(`.claude/rules/development-workflow.md`) go here.

## Before installs are offered

Released: `v0.1.1` (`v0.1.0` before it; the release workflow first ran on `v0.1.0-rc.1`; the image is public on `ghcr.io/stilebase/gate`).
Left: the install guide for each setup (Docker, Compose, Kubernetes, systemd, CloudFront).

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
- **nginx's idle connections to the gate:** `upstream stilebase_gate` keeps `keepalive 16` a worker; under hundreds
  of requests at once the rest are opened and closed each time, and at high steady rates the ephemeral ports to the
  gate can run out (502, sent around the gate). Raise `keepalive` (e.g. 256) in examples/nginx, tested by `ci/setups`.
  Waits: a change to the example's config, not its comment.
- **A held paid answer's memory:** it grows in a `BytesMut` whose capacity doubles, while the hold budget counts the
  bytes read, so real memory under many large paid answers could approach twice the budget (from reading the code;
  paid holds weren't load tested). Count capacity, or reserve `max_bytes` up front. Waits: measured first.
- **The watchdog on by default:** it now ends the process only when no answer finished for 10 s. Whether that's safe as the default is decided after a load test of the proxy.
- **A crash handling Stilebase's answer is 503, not a pass** (decided in slice 4a's review): the gate's own code
  while deciding, Stilebase's answer included, answers `503` when it crashes, so a request crafted to crash it never
  gets a page free. The cost: a gate bug triggered by an answer Stilebase sends would answer `503` until fixed.
  Telling the two apart needs the crash caught inside the decision, around the reading of Stilebase's answer alone;
  worth it only if such a crash is ever seen.
- **A connection being read counts as one file, a WebSocket as two, but each takes a whole connection's room**
  (`STILEBASE_MAX_CONNECTIONS`, sized for three files): sites with many idle keep-alive connections could serve more
  at once. Waits: a measure of a busy site's mix.
- **Kernel socket buffers aren't capped:** the 128 KiB a connection is sized for covers what's usual; a slow reader
  of a large page can grow a socket's buffers past it (the kernel's autotuning). Waits: a slow-reader test watching
  memory.stat's `sock`.
- **Caddy takes out a gate too busy to answer its check** (`/healthz`, whose self-check allows 1 s): during
  a flood, requests then reach the site without the gate. The proxy plan accepts this (its "Overload": never breaking
  the site wins; a rate limit in front is the answer, and `examples/caddy/Caddyfile` says so). Worth revisiting with
  the load test: a check that a busy gate still passes, and only a stalled one fails.
- **What the health checks say to anyone:** their body (the key's state, Stilebase's) answers whoever reaches the
  port. Load balancers and orchestrators check from other hosts, and the install check reads the body, so the port
  stays open by default; `STILEBASE_HEALTH_LISTEN` binds it to a private address. Later: the details only to local
  or listed callers.
