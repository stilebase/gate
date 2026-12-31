# stilebase-gate

[Stilebase](https://stilebase.com) lets people's AI assistants buy from websites, with the person approving every order (in
early access). It also shows owners which AI agents visit, lets them decide what each may do, and gives their site its
own agent that answers others.

**The gate** is the open-source part that connects a site to Stilebase. This one is a reverse proxy: put it in front of
any site, whatever it's written in, without changing its code. It asks Stilebase about each request and does what the
answer says ([`spec/SPEC.md`](spec/SPEC.md)). People reach the site as before.

Asking agents to pay per request, in the open [x402](https://x402.org) format (USDC on Base), is one of the owner's
options. It's off for new sites, which only watch.

**Released:** the image is `ghcr.io/stilebase/gate`, and the binaries are on the
[releases page](https://github.com/stilebase/gate/releases). To connect from inside your app instead, use
[`@stilebase/sdk`](https://www.npmjs.com/package/@stilebase/sdk) or
[`stilebase-sdk`](https://pypi.org/project/stilebase-sdk/).

## How it runs

```
visitor ─► (your CDN / load balancer / nginx) ─► stilebase-gate ─► your site
                                                       └─► Stilebase: settings, decide, settle
```

One static binary or a small image (`FROM scratch`, amd64 and arm64), configured with environment variables.

## Configuration

| Variable | Default | What it does |
| --- | --- | --- |
| `STILEBASE_UPSTREAM` | (required) | Where your site is: `http://app:3000`, `https://origin.example.com` (a scheme and a host, no path) |
| `STILEBASE_KEY` | | Your install key (`sbi_…`) or site key (`sbk_…`). Without one, every request passes. Set one of `STILEBASE_KEY`, `STILEBASE_KEY_FILE`, `STILEBASE_KEY_SECRET_ARN` |
| `STILEBASE_KEY_FILE` | | A file holding the key, read again every 30 s while no key works, every 60 s otherwise, and at once when Stilebase refuses it: a key filled in later, or rotated, is used within a minute without a restart |
| `STILEBASE_KEY_SECRET_ARN` | | An AWS Secrets Manager secret holding the key (its ARN), read as the file is. Credentials come from where the gate runs (an instance role, an ECS task role, an EKS service account, `AWS_*` variables); the role needs `secretsmanager:GetSecretValue` on the secret (and `kms:Decrypt` for a customer-managed key). While Secrets Manager can't be reached, the key in use stays |
| `STILEBASE_DOMAIN` | | With an install key: your site's domain (`shop.example.com`). The gate reports and proves it, and decides with that domain's own site. Without it, the host of each request is reported, and a host seen only in requests waits for your yes in Stilebase |
| `STILEBASE_DOMAINS` | | With an install key: several sites behind one gate (`a.com,b.com`, at most 50). Each request to a listed domain (or its `www.` twin) is decided with that domain's own site; any other passes, unreported |
| `STILEBASE_LISTEN` | `0.0.0.0:8080` | Where the gate listens |
| `STILEBASE_UPSTREAM_HOST` | the visitor's | The `Host` sent to your site; with an `https` upstream, also the name sent in TLS and checked against its certificate |
| `STILEBASE_UPSTREAM_TLS_NAME` | `STILEBASE_UPSTREAM_HOST`, else the upstream's host | With an `https` upstream, the name sent in TLS and checked against your site's certificate (an origin reached by an address, or a load balancer whose own name its certificate doesn't carry) |
| `STILEBASE_UPSTREAM_HEADERS` | none | Headers added to every request to your site, one `Name: value` per line (an origin that checks a secret header); they replace any the visitor sent, never reach Stilebase or a log line. Not for `Host`, hop-by-hop, `X-Forwarded-*`, payment or `Stilebase-*` headers |
| `STILEBASE_UPSTREAM_HEADERS_FILE` | none | The same, read from a file (for a secret value) |
| `STILEBASE_UPSTREAM_CONNECT_TIMEOUT_MS` | `2000` | How long to wait for a connection to your site (name, TCP and TLS); past it, the site is unreachable |
| `STILEBASE_UPSTREAM_TIMEOUT_MS` | `25000` | How long your site may go without progress: from the last piece of the request sent to its answer beginning. Keep it below your CDN's or proxy's origin timeout, so the gate answers `503` before they give up and send the request around it |
| `STILEBASE_TRUSTED_PROXIES` | | Your own proxies in front of the gate (`10.0.0.0/8`, `fd00::/8`, separated by commas or spaces). Only from them is the IP header read; never a cloud's or CDN's shared ranges |
| `STILEBASE_IP_HEADER` | `x-forwarded-for` | The header your proxy puts the visitor's address in |
| `STILEBASE_PAID_BUDGET_MS` | `25000` | The most time a request carrying a payment takes in all: below your CDN's origin timeout |
| `STILEBASE_HOLD_BUDGET_BYTES` | a quarter of the memory | The most bytes of paid answers held at once, counted as they're read until each is sent; past it, a paid request gets `503` |
| `STILEBASE_ORIGIN_SECRETS` | | For a CDN whose addresses are shared (CloudFront): a current and a next secret (32 to 256 characters, comma-separated) the CDN adds as `X-Stilebase-Origin`. A request carrying one is trusted like one from `STILEBASE_TRUSTED_PROXIES`; the header goes no further. Behind CloudFront, set `STILEBASE_IP_HEADER=CloudFront-Viewer-Address` |
| `STILEBASE_HEALTH_PORT` | `8081` | The health checks' port (below), never your site's; `off` turns them off (and the image's `HEALTHCHECK` then fails) |
| `STILEBASE_WATCHDOG_EXIT` | off | `1`: a gate whose loop stalls for 10 s, finishing no answer, exits to be restarted |
| `STILEBASE_HEALTH_LISTEN` | `STILEBASE_LISTEN`'s | The address the health checks listen on: a private one, where only your load balancer or orchestrator reaches it |
| `STILEBASE_HEARTBEAT_FILE` | | A file the gate writes every second, for a timer outside it |
| `STILEBASE_IDLE_TIMEOUT_S` | `150` | A client connection idle this long is closed: keep it above the keep-alive of whatever is in front |
| `STILEBASE_DRAIN_IDLE_S` | `0` | On `SIGTERM`, how long idle connections are left for the client to close. `0` (a single gate, or a stop that must be quick): no wait, and its checks stay `200`. Several gates behind a load balancer or CDN: the keep-alive in front plus 5 s (65 behind CloudFront), with a stop timeout to match (below) |
| `STILEBASE_API_URL` | `https://stilebase.com` | Where Stilebase is |
| `STILEBASE_DISABLED` | | `1`: every request passes, nothing is asked |
| `STILEBASE_ASSUME_HTTPS` | on | `0`: tell Stilebase the scheme the gate sees, not `https` (your site gets `X-Forwarded-Proto` as a trusted proxy set it, else this same scheme) |
| `STILEBASE_LOG` | `info` | Log level |

**Health checks**, on `STILEBASE_HEALTH_PORT`; none fails because Stilebase is down or the key isn't in yet (their
JSON body says `key`: `missing`, `enrolling` (an install key without a site yet), `ok` or `refused`; `stilebase`;
`connected`; and `sites`, how many sites the gate holds):
- `/healthz/live`: the gate's loop is running. The one to restart or replace a gate on (the image's `HEALTHCHECK`
  runs `stilebase-gate health --live`).
- `/healthz/ready`: also not draining.
- `/healthz`: also the proxy's own port answering (for nginx and Caddy).
- `/healthz/upstream`: also your site reachable (TCP and TLS, at most every 5 s; failing after 3 failures in a row).

A stalled loop shows as `/healthz/live` (and the readiness checks) failing after 5 s in which its heartbeat was late
and it finished no answer for a visitor; with `STILEBASE_WATCHDOG_EXIT=1` the gate also exits after 10 s of that. A
gate only overloaded keeps finishing answers, so both leave it running (a restart would cut the answers under way),
within limits: its readiness checks fail once its heartbeat is 10 s late (every request there waits as long), and
`/healthz/live` once it's 60 s late, answers or not. Off by default for now; the setups we publish turn it on. Under
systemd the gate sends `READY=1`, `WATCHDOG=1` and `STOPPING=1` (`Type=notify`; `WatchdogSec=` restarts it the same
way, so set it generously, or not at all).

**Stopping:** on `SIGTERM`, the readiness checks answer `503`, answers carry `Connection: close`, idle connections are
left `STILEBASE_DRAIN_IDLE_S` to close, then requests under way finish within the paid budget (and 5 s), after which
connections switched to another protocol (WebSockets) are closed. Give the stop at least
`STILEBASE_DRAIN_IDLE_S` + the paid budget + 10 s (+ 35 s with the default budget; Docker's `--stop-timeout`, Compose's
`stop_grace_period`, Kubernetes' `terminationGracePeriodSeconds`): a gate killed mid-request can cut a paid answer after its payment settled.

The health port listens on `STILEBASE_HEALTH_LISTEN` (else `STILEBASE_LISTEN`'s address); publish it only where your
load balancer or orchestrator checks it. It takes at most 4 connections at once from one client (an IPv6 address counts
by its /64), 256 in all, of which public addresses may hold 192; each is closed within 2 s. If the port can't be
opened, the gate says so and serves the site without its checks; a site on the same host on the health port is refused
at start.

**Behind a CDN or proxy**, each header counts only from whoever sets it:
- `CloudFront-*` (`CloudFront-Viewer-Address`, `CloudFront-Forwarded-Proto`, `CloudFront-Viewer-Country`…): only on
  requests carrying the origin secret, even through a load balancer of yours in between (`STILEBASE_IP_HEADER` naming
  one needs `STILEBASE_ORIGIN_SECRETS`).
- `X-Forwarded-For`: from either (each appends its own entry; the gate walks it from the right).
- Any other IP header (`X-Real-IP`…), and `X-Forwarded-Host`, `X-Forwarded-Port`, `X-Forwarded-Ssl`,
  `X-Forwarded-Scheme`, `Forwarded`: only from
  `STILEBASE_TRUSTED_PROXIES`. A CDN passes on whatever a visitor wrote there; behind CloudFront, forward the
  visitor's `Host` (the `AllViewer` origin request policy) instead.

From anyone else, the gate removes them (`X-Real-IP`, `True-Client-IP`, `CF-Connecting-IP`, `X-Client-IP`,
`Fastly-Client-IP` and `X-Cluster-Client-IP` too), or sets the IP header you named to the connection's address; any of
these spelled with underscores (`X_Real_IP`), which some servers read as the dashed name, is always removed. Without
the visitor's address (an IP header the trusted side doesn't set), no answer is remembered for them.

**Install keys** (SPEC.md section 11): one value for every site of your account. The gate reports the host it
serves, answers Stilebase's check of it at `/.well-known/stilebase-verify.txt` itself, and gets that site's key from
Stilebase. Until it has a site, every request passes. A site key rotated or a site archived is followed by itself.

**What the gate answers itself** when something fails (SPEC.md section 12):
- `502` with `Stilebase-Gate: unreachable`, only when your site couldn't be reached for a request without a payment.
  A proxy in front of the gate may send that request straight to your site.
- `503` for every other failure, and always for a request carrying a payment.
- Your site's own `502` and `504` go out as `503`, with your status in `X-Stilebase-Upstream-Status`.

## Checking an install

Where the gate runs, with its settings (`docker exec stilebase-gate /stilebase-gate check …`, `kubectl exec`; under
systemd, with the unit's `EnvironmentFile` read the way systemd reads it, for example `sudo systemd-run --pipe
--wait -p EnvironmentFile=/etc/stilebase-gate.env /usr/local/bin/stilebase-gate check …`), with the public address
of a page that costs something (the one your pages are served at: the check follows no redirect):

```bash
stilebase-gate check https://shop.example.com/listings/42
```

It reads the gate's own health checks (its key accepted, Stilebase reached, connected) and connects to your site
from the gate, then asks the page as a visitor would (the status and headers only: a large page is never downloaded):
a person must get it; Stilebase's test agent (`StilebaseCheck`, asked to pay in watch mode too, with the person's
`Accept` and `Accept-Encoding`) must get the `402`, also right after the person (no cache in front of the gate); a
forged payment must be refused by Stilebase itself (not the same `402` as no payment, which means something in front
removes the payment header); and two spellings a cache or a path rule could take for another page (`;x.css` added, the
path's case changed), each asked as a person first, must get the `402` too, or no page. Each line is `ok` or `fail` with what to do; it exits `0` when every
check passes. Without an address it checks only the gate itself.

## In front of the gate

Your nginx or Caddy (or load balancer) sends traffic to the gate, and your site directly only when the gate can't be
reached, never for a request carrying a payment, and never on an answer. Ready-made configurations, tested in CI
against the real image (`ci/setups/run.sh`: the gate up, stopped, hung, and unable to reach your site):

- [`examples/nginx/stilebase-gate.conf`](examples/nginx/stilebase-gate.conf) (nginx 1.27.3 or later). nginx has no
  health checks of its own: run the gate with `STILEBASE_WATCHDOG_EXIT=1` and a restarter, so a hung gate ends
  itself within 10 s. With slow pages or many visitors at once, raise nginx's `worker_connections` and
  `worker_rlimit_nofile` (the example's comment says how): nginx's defaults take a few hundred requests at once per
  worker, then answer its own error.
- [`examples/caddy/Caddyfile`](examples/caddy/Caddyfile): Caddy checks the gate every 2 s (`/healthz`, on the gate's
  health port, which Caddy must reach: never `STILEBASE_HEALTH_PORT=off` behind Caddy) and stops sending it requests
  when it fails. Only GET and HEAD go around the gate with Caddy: while the gate is down, other methods
  (forms, API writes) get `503` with `Retry-After`. nginx sends those around too when nothing reached the gate.

With either, run the gate with `STILEBASE_WATCHDOG_EXIT=1` and a restarter. Either way, the proxy's own timeouts must be longer than the gate's paid budget (`STILEBASE_PAID_BUDGET_MS`), and
nothing in front of the gate may cache the pages it protects.

**Requests at once.** Each request in flight holds memory and open files (its connection, your site's, the call to
Stilebase, and as many kept idle in the pools: six counted). From 0.1.2 the gate raises its open-files limit at start
to what its memory holds, about 1,200 requests at once for 512 MiB (an estimate of 192 KiB each, after 32 MiB for the
gate and twice the hold budget), and logs it (`requests at once the memory holds`). That's its ceiling: past it, new
connections and calls fail, and requests pass or go around the gate, as they did on 0.1.1 past a few hundred (its
system limit, often 1,024 files). The gate never makes a request wait, and one gate isn't meant to take any flood:
run several and add one when any passes 80% of its memory or CPU (below, "Running more than one gate"). Raise only
the hard limit and let the gate size its own: `docker run --ulimit nofile=1024:1048576`, Compose's `ulimits: { nofile: { soft: 1024, hard: 1048576 } }`, `LimitNOFILE=1024:1048576`
under systemd, or your container runtime's configuration in Kubernetes. A soft limit set higher is kept, never
lowered: set one for many WebSockets (two files each, little memory), knowing that past the memory a flood can then
get the gate killed with every request in flight. If the log warns that the open-files limit holds fewer requests than
the memory would, the hard limit is low: raise it. Give the gate a memory limit (a container's): without one it
counts a quarter of the host's. A burst of new connections can also overflow its listen queue (1,024 waiting
connections, as on 0.1.1): those retried past nginx's `proxy_connect_timeout` (Caddy's `dial_timeout`) go around it.
The examples keep connections open to the gate (nginx's `keepalive 128` per worker, Caddy's
`keepalive_idle_conns_per_host 512` in each of its two handlers, with `keepalive 2m`, below the gate's
`STILEBASE_IDLE_TIMEOUT_S`), so a spike mostly reuses them: measured, a burst of 1,000 at once behind nginx with 16
workers sent under 1% around, 1,500 behind Caddy none. Keep the gate's proxy port reachable only from your proxy.

## Running more than one gate

Gates keep no state between them (each asks Stilebase, and remembers answers for itself), so add gates for more
traffic, behind your load balancer, and let your platform add and remove them:

- **Scale on memory, CPU and requests in flight.** Run at least two gates, each with a memory limit, and add one when
  any passes 80% of its memory or of its CPU, or when its requests in flight pass 60% of its ceiling (logged at
  start as `requests at once`): a gate waiting on a slow site or Stilebase reaches its ceiling with memory and CPU
  to spare. One gate isn't sized to take a flood alone. The health port's `/metrics` (Prometheus' text format) gives
  `stilebase_gate_requests` (in flight), `stilebase_gate_connections` and `stilebase_gate_websockets`; `/healthz`'s
  body has the same under `load`. `stilebase_gate_ceiling` is the most requests at once it holds (logged at start),
  for scaling on a share of it. Two counters, since the gate started, for alarms (on a new release especially):
  `stilebase_gate_undecided_total`, requests Stilebase gave no usable decision for (unreachable, too late, an
  error, the breaker open; passed, or a payment's `503`), and `stilebase_gate_internal_failures_total`, failures
  inside the gate's own code (every panic, wherever it happens), never your site's or Stilebase's.
- **Balance by least connections** (nginx's `least_conn`, Caddy's `lb_policy least_conn`, an ALB's "least outstanding
  requests"), not round robin, so a new gate takes its share at once.
- **List only gates that run.** When Caddy starts (or reloads its configuration) with a gate listed that isn't up, its
  checks need up to 4 s to take it out, and the reads it sends there meanwhile go around the gate: your visitors get
  their pages, and Stilebase isn't asked about them. Start the gates before Caddy.
- **Removing a gate:** your platform sends `SIGTERM`, and the gate drains (above, "Stopping"): its readiness check
  fails, and it keeps serving for `STILEBASE_DRAIN_IDLE_S`. Whatever sends it requests must stop within that time:
  a Kubernetes Service or a load balancer does (it takes the gate out on `SIGTERM`, or on its failed readiness
  check), and so does Caddy (its checks). nginx has no checks: take the gate out of its `upstream` and reload nginx
  before stopping the gate, or requests sent to it after the drain go around it. Set `STILEBASE_DRAIN_IDLE_S` to your
  load balancer's keep-alive plus 5 s (and above any `resolver valid=` time), and the platform's stop time to the
  drain's (`terminationGracePeriodSeconds`, ECS's `stopTimeout`).
- **Readiness:** `/healthz/ready` is what to route by. A busy gate stays ready: taking busy gates out would leave
  the rest busier.

Kubernetes: each gate with its memory and CPU requested (what 80% is measured against) and a memory limit, and a
HorizontalPodAutoscaler on all three (requests in flight through the Prometheus Adapter):

```yaml
      containers:
        - name: stilebase-gate
          image: ghcr.io/stilebase/gate:0.1.3
          resources:
            requests: { cpu: "1", memory: 1Gi }
            limits: { memory: 1Gi }
---
apiVersion: autoscaling/v2
kind: HorizontalPodAutoscaler
metadata:
  name: stilebase-gate
spec:
  scaleTargetRef: { apiVersion: apps/v1, kind: Deployment, name: stilebase-gate }
  minReplicas: 2
  maxReplicas: 20
  metrics:
    - type: Resource
      resource: { name: memory, target: { type: Utilization, averageUtilization: 80 } }
    - type: Resource
      resource: { name: cpu, target: { type: Utilization, averageUtilization: 80 } }
    - type: Pods
      pods:
        metric: { name: stilebase_gate_requests }
        target: { type: AverageValue, averageValue: "1500" } # 60% of a 1 GiB gate's ceiling (2,560)
```

ECS: target tracking on `ECSServiceAverageCPUUtilization` and `ECSServiceAverageMemoryUtilization`, each at 80, and on
`stilebase_gate_requests` published as a CloudWatch metric (the CloudWatch agent's Prometheus scraping).

## When something fails

Your proxy in front of the gate (CloudFront, nginx, Caddy) may send a request around it, straight to your site, on
`502` and `504` only, never on `500` or `503`. The gate keeps those codes for that (SPEC.md section 12):

- `502` (`Stilebase-Gate: unreachable`) only for a request without a payment that never reached your site: your site
  couldn't be connected to, or the gate failed between deciding and sending it on.
- Stilebase failing (unreachable, slow, an error, an answer the gate can't read): the request passes. The gate's own
  failure reading or deciding the request is `503`, never sent around: a request made to make the gate fail gets no
  page.
- After your site got the request, a failure is `503`: it isn't sent twice. Your site's own `502` and `504` go out as
  `503`, with its status in `X-Stilebase-Upstream-Status`.
- A request carrying a payment never gets `502` or `504`.

**WebSockets** are decided like any request, then joined to your site; one where nothing moves for
`STILEBASE_IDLE_TIMEOUT_S` is closed. A paid one is `503` and never reaches your site. A switch to any other protocol
(HTTP/2's `h2c` among them) is dropped and the request goes on as plain HTTP: requests over it would never be decided.

## License

MIT
