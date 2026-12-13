# TODO

What's known and not yet done, each with why it waits. Review findings that aren't blocking
(`.claude/rules/development-workflow.md`) go here.

## Before the first release

The proxy itself: everything in SPEC.md, section 12 included, with the conformance cases run against the real binary.
Then the image's `HEALTHCHECK` (`stilebase-gate health --live`), the release workflow (the image to GHCR, the binaries
with their SHA-256 on the GitHub release, on tags `v*`), and the install guide for each setup.

## Still to build (each in its own pull request)

- **Section 12 in full:** failures before `pass` other than reading the request pass; WebSocket upgrades (a paid one
  `503`).
- **A test of a held payment settling with its site after the gate moved to another** (an install key's site
  changing while a paid answer is held): the hold keeps its site (`Hold.site`), but no end-to-end test makes the
  move happen mid-hold yet.
- **Capture** (SPEC section 9, AgentView): ignored until then, as SPEC allows.
- **Upstream TLS:** the server name and certificate name from the site's host (`STILEBASE_UPSTREAM_TLS_NAME`);
  `STILEBASE_UPSTREAM_HEADERS`.
- **Health, later:** an opt-in restarter for Docker and Compose (a frozen process stops its own watchdog), and a test
  that runs the binary out of file descriptors.
- **A watchdog that tells a stalled loop from a busy one** (slice 4): the self-exit is opt-in (`STILEBASE_WATCHDOG_EXIT`)
  because a heartbeat queued behind a flood of requests looks the same as a stalled loop. Later: judge by progress
  (connections accepted, answers finished) before ending the process, then consider it on by default.
- **What the health checks say to anyone:** their body (the key's state, Stilebase's) answers whoever reaches the
  port. Load balancers and orchestrators check from other hosts, and the install check reads the body, so the port
  stays open by default; `STILEBASE_HEALTH_LISTEN` binds it to a private address. Later: the details only to local
  or listed callers.
