# TODO

What's known and not yet done, each with why it waits. Review findings that aren't blocking
(`.claude/rules/development-workflow.md`) go here.

## Before the first release

The proxy itself: everything in SPEC.md, section 12 included, with the conformance cases run against the real binary.
Then the image's `HEALTHCHECK` (`stilebase-gate health --live`), the release workflow (the image to GHCR, the binaries
with their SHA-256 on the GitHub release, on tags `v*`), and the install guide for each setup.

## Still to build (each in its own pull request)

- **The visitor's address behind a proxy:** today it's the connection's address. To come: the IP header
  (`X-Forwarded-For`, `CloudFront-Viewer-Address`) read only from a trusted peer (`STILEBASE_TRUSTED_PROXIES`, the origin
  secret), as the rules in `src/address.rs` already pass.
- **Health and lifecycle:** `/healthz/live`, `/healthz/ready`, `/healthz`, `/healthz/upstream` on their own port; the
  watchdog; `sd_notify`; the drain on `SIGTERM` (`STILEBASE_DRAIN_IDLE_S`); `stilebase-gate health --live` and the
  image's `HEALTHCHECK`.
- **Limits:** the hold budget (`STILEBASE_HOLD_BUDGET_BYTES`), the paid budget from arrival (`STILEBASE_PAID_BUDGET_MS`).
- **Section 12 in full:** a failure of the gate's own between `pass` and sending upstream is `502` (today `503`);
  failures before `pass` other than reading the request pass; WebSocket upgrades (a paid one `503`).
- **Install keys** (`sbi_…`, SPEC section 11), `STILEBASE_DOMAIN`, `STILEBASE_KEY_FILE` re-read, Secrets Manager.
- **Capture** (SPEC section 9, AgentView): ignored until then, as SPEC allows.
- **Upstream TLS:** the server name and certificate name from the site's host (`STILEBASE_UPSTREAM_TLS_NAME`);
  `STILEBASE_UPSTREAM_HEADERS`.
- **The idle timeout:** hyper's `header_read_timeout` (150 s) stands in for it; check it covers a kept-alive connection
  waiting for its next request.
