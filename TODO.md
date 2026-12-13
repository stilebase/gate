# TODO

What's known and not yet done, each with why it waits. Review findings that aren't blocking
(`.claude/rules/development-workflow.md`) go here.

## Before the first release

Done: the proxy (SPEC.md, section 12 included), the image's `HEALTHCHECK`, nginx and Caddy in front of it tested in
CI (`examples/`, `ci/setups/`), the release workflow (`.github/workflows/release.yml`). Left: the install guide for
each setup (Docker, Compose, Kubernetes, systemd, CloudFront), and the first tag.

- **The release workflow has never run:** it runs only on a tag. The first release (or a pre-release tag such as
  `v0.1.0-rc.1`, which publishes only under its own version) is its test. The first push creates the
  `ghcr.io/stilebase/gate` package, private until it's made public in the organization's package settings.

## Still to build (each in its own pull request)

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
- **Caddy takes out a gate too busy to answer its check** (`/healthz/upstream`, whose self-check allows 1 s): during
  a flood, requests then reach the site without the gate. The proxy plan accepts this (its "Overload": never breaking
  the site wins; a rate limit in front is the answer, and `examples/caddy/Caddyfile` says so). Worth revisiting with
  the load test: a check that a busy gate still passes, and only a stalled one fails.
- **What the health checks say to anyone:** their body (the key's state, Stilebase's) answers whoever reaches the
  port. Load balancers and orchestrators check from other hosts, and the install check reads the body, so the port
  stays open by default; `STILEBASE_HEALTH_LISTEN` binds it to a private address. Later: the details only to local
  or listed callers.
