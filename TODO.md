# TODO

What's known and not yet done, each with why it waits. Review findings that aren't blocking
(`.claude/rules/development-workflow.md`) go here.

## Before the first release

The proxy itself: everything in SPEC.md, section 12 included, with the conformance cases run against the real binary.
Then the image's `HEALTHCHECK` (`stilebase-gate health --live`), the release workflow (the image to GHCR, the binaries
with their SHA-256 on the GitHub release, on tags `v*`), and the install guide for each setup.

## Still to build (each in its own pull request)

- **The origin secret:** for a CDN whose addresses are shared (CloudFront), the IP header (`CloudFront-Viewer-Address`)
  read from connections carrying a secret the CDN adds, compared in constant time and removed (SPEC section 12). Until
  then, behind such a CDN, the gate sees the CDN's address.
- **Health and lifecycle:** `/healthz/live`, `/healthz/ready`, `/healthz`, `/healthz/upstream` on their own port; the
  watchdog; `sd_notify`; `stilebase-gate health --live` and the image's `HEALTHCHECK`.
- **Section 12 in full:** failures before `pass` other than reading the request pass; WebSocket upgrades (a paid one
  `503`).
- **An idle limit on uploads:** the upstream timeout starts once the upload is sent; a visitor who stops mid-upload
  holds the connection until the site gives up.
- **Install keys** (`sbi_…`, SPEC section 11), `STILEBASE_DOMAIN`, `STILEBASE_KEY_FILE` re-read, Secrets Manager.
- **Capture** (SPEC section 9, AgentView): ignored until then, as SPEC allows.
- **Upstream TLS:** the server name and certificate name from the site's host (`STILEBASE_UPSTREAM_TLS_NAME`);
  `STILEBASE_UPSTREAM_HEADERS`.
- **The idle timeout:** hyper's `header_read_timeout` (150 s) stands in for it; check it covers a kept-alive connection
  waiting for its next request.
