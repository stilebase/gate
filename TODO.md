# TODO

What's known and not yet done, each with why it waits. Review findings that aren't blocking
(`.claude/rules/development-workflow.md`) go here.

## Before the first release

The proxy itself: everything in SPEC.md, section 12 included, with the conformance cases run against the real binary.
Then the image's `HEALTHCHECK` (`stilebase-gate health --live`), the release workflow (the image to GHCR, the binaries
with their SHA-256 on the GitHub release, on tags `v*`), and the install guide for each setup.

## Still to build (each in its own pull request)

- **Capture** (SPEC section 9, AgentView): ignored until then, as SPEC allows.
- **Health, later:** an opt-in restarter for Docker and Compose (a frozen process stops its own watchdog), and a test
  that runs the binary out of file descriptors.
- **The watchdog on by default:** it now ends the process only when nothing moved (no connection accepted, no answer
  finished) for 10 s. Whether that's safe as the default is decided after a load test of the proxy.
- **What the health checks say to anyone:** their body (the key's state, Stilebase's) answers whoever reaches the
  port. Load balancers and orchestrators check from other hosts, and the install check reads the body, so the port
  stays open by default; `STILEBASE_HEALTH_LISTEN` binds it to a private address. Later: the details only to local
  or listed callers.
