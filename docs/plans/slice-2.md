# Slice 2: running behind CloudFront and a load balancer

Slice 1 made the proxy a gate. Slice 2 makes it something a CDN, a load balancer, systemd, Docker or Kubernetes can
run: the visitor's address behind CloudFront, health checks, restarts when it stalls, a drain that cuts nothing, and
a key that can be filled in or rotated without a restart. Install keys (SPEC section 11) are slice 3.

## What it adds

1. **The origin secret** (SPEC section 12): `STILEBASE_ORIGIN_SECRETS`, a current and a next value (comma-separated),
   each at least 32 characters. A request whose `X-Stilebase-Origin` matches one (constant-time comparison) comes
   from a trusted peer, like one from `STILEBASE_TRUSTED_PROXIES`: its IP header is read, and its
   `X-Forwarded-Proto` kept. `CloudFront-Viewer-Address` (port dropped, as `header_address` already does) is the IP
   header CloudFront's guide sets; `CloudFront-Forwarded-Proto` stands for `X-Forwarded-Proto` when present.
   `X-Stilebase-Origin` is removed before `decide` and before the site, whatever its value. A request without the
   secret is still decided, by its peer's address, so a rotation never takes the site down. Forwarding headers a
   visitor writes (`X-Forwarded-Host`, `X-Forwarded-Port`, `Forwarded`) are dropped from untrusted peers once the
   secret tells the CDN's connections apart (the TODO item from slice 1's review).
2. **Health checks** on their own port (`STILEBASE_HEALTH_PORT`, 8081), served by their own thread and runtime, never
   on the site's port:
   - `/healthz/live`: `200` while the event loop's heartbeat is under 5 s old, nothing else. It keeps a spare file
     descriptor to free when descriptors run out.
   - `/healthz/ready`: `503` while draining or when the heartbeat is stale.
   - `/healthz`: also a request to the proxy's own listener (1 s deadline), so a listener that can't accept shows `503`.
   - `/healthz/upstream`: also the upstream reached by the health thread (TCP and TLS, at most every 5 s, cached),
     `503` after 3 failures in a row, `200` at the first success.
   - Each body says `key` (`ok`, `missing`, `refused`), `stilebase` (`ok`, `failing`, `unknown`) and `connected`;
     none of it changes the status: a gate is never taken out because Stilebase is down or the key isn't in yet.
   - `stilebase-gate health --live` (and `--ready`, `--upstream`): the check from inside the container, exit 0 or 1;
     the image's `HEALTHCHECK` uses it (`FROM scratch` has no shell or curl).
3. **The watchdog:** a thread outside the runtime expects the loop's heartbeat (every second) and ends the process
   after 10 s without one, so whatever restarts it does. With `NOTIFY_SOCKET` set (systemd), the loop sends
   `READY=1` once listening and `WATCHDOG=1` with each heartbeat; `STOPPING=1` when the drain starts. With
   `STILEBASE_HEARTBEAT_FILE`, the loop touches that file each heartbeat (the CloudFront instances' timer reads it).
4. **The drain in full** (the plan's section 2): on `SIGTERM`, the readiness checks answer `503` (`/healthz/live`
   stays `200`), every answer carries `Connection: close`, idle connections are left for the client to close for
   `STILEBASE_DRAIN_IDLE_S` (65 by default; `0` for a single gate: no idle wait, and its checks stay `200`); then the
   listener stops, idle connections close, requests in flight finish within the paid budget, and the process exits.
   `STILEBASE_IDLE_TIMEOUT_S` (150) replaces slice 1's fixed 150 s, and is checked to cover a kept-alive connection
   waiting for its next request, not only the first request's headers.
5. **The key from a file:** `STILEBASE_KEY_FILE`, re-read every 30 s while no key works and every 60 s otherwise, and at
   once on a `401` from Stilebase; a key filled in after start, or changed after **Rotate**, is picked up within a
   minute. A changed key drops what the gate held for the old one (settings, remembered passes, the breaker). The
   file's content never reaches a log. `STILEBASE_KEY` still works and wins when both are set (with a warning).
   Secrets Manager (`STILEBASE_KEY_SECRET_ARN`) waits for slice 3 with install keys.
6. **The hold budget's default:** a quarter of the memory: the cgroup's limit (v2 `memory.max`, v1
   `memory.limit_in_bytes`) when there is one, the host's otherwise; `STILEBASE_HOLD_BUDGET_BYTES` still overrides.

## Tests

Against the fake Stilebase and fake site, as in slice 1:
- the origin secret: current, next, wrong, missing, and removed before both;
- `CloudFront-Viewer-Address` and `CloudFront-Forwarded-Proto` read only with the secret;
- each health check's status and body: no key, Stilebase down, draining, a stalled loop (a test hook blocks a
  runtime thread), an upstream refused then back;
- `health --live` exit codes;
- the watchdog ending a process whose loop is stalled (a subprocess test);
- `sd_notify` messages read from a test socket;
- the drain: no request cut, `Connection: close` on answers, idle connections closed after the idle wait, `0` keeping
  the checks `200`;
- the key file: empty at start then filled, changed, removed, and re-read at once after a `401`;
- the cgroup default from a test directory.

## Not in this slice

- Install keys, `STILEBASE_DOMAIN(S)`, Secrets Manager: slice 3.
- WebSockets, TLS to the origin by the site's name, `STILEBASE_UPSTREAM_HEADERS`, the CI job running the nginx and
  Caddy configs, the release workflow: slice 4.

About a week. Same process: a branch, 2-3 review cycles, a PR.
