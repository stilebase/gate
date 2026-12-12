# stilebase-gate

[Stilebase](https://stilebase.com)'s gate as a reverse proxy: put it in front of any site, whatever it's written in,
without changing its code. Every request goes to Stilebase's gate API, as with every Stilebase gate
([`spec/SPEC.md`](spec/SPEC.md)). People reach the site as before. AI agents can be counted, asked to pay per request
with x402 (USDC on Base), or blocked, as the site's owner chooses in Stilebase.

**Status: being built. Not released.** Until the first release, use the
[`@stilebase/sdk`](https://www.npmjs.com/package/@stilebase/sdk) or
[`stilebase-sdk`](https://pypi.org/project/stilebase-sdk/) packages.

## How it will run

```
visitor ─► (your CDN / load balancer / nginx) ─► stilebase-gate ─► your site
                                                       └─► Stilebase: settings, decide, settle
```

One static binary or a small image (`FROM scratch`, amd64 and arm64), configured with environment variables.

## Configuration

| Variable | Default | What it does |
| --- | --- | --- |
| `STILEBASE_UPSTREAM` | (required) | Where your site is: `http://app:3000`, `https://origin.example.com` (a scheme and a host, no path) |
| `STILEBASE_KEY` | | Your site key (`sbk_…`). Without one, every request passes |
| `STILEBASE_LISTEN` | `0.0.0.0:8080` | Where the gate listens |
| `STILEBASE_UPSTREAM_HOST` | the visitor's | The `Host` sent to your site |
| `STILEBASE_UPSTREAM_CONNECT_TIMEOUT_MS` | `2000` | How long to wait for a connection to your site (name, TCP and TLS); past it, the site is unreachable |
| `STILEBASE_UPSTREAM_TIMEOUT_MS` | `25000` | How long your site may go without progress: from the last piece of the request sent to its answer beginning. Keep it below your CDN's or proxy's origin timeout, so the gate answers `503` before they give up and send the request around it |
| `STILEBASE_TRUSTED_PROXIES` | | Your own proxies in front of the gate (`10.0.0.0/8`, `fd00::/8`, separated by commas or spaces). Only from them is the IP header read; never a cloud's or CDN's shared ranges |
| `STILEBASE_IP_HEADER` | `x-forwarded-for` | The header your proxy puts the visitor's address in |
| `STILEBASE_PAID_BUDGET_MS` | `25000` | The most time a request carrying a payment takes in all: below your CDN's origin timeout |
| `STILEBASE_HOLD_BUDGET_BYTES` | `67108864` | The most bytes of paid answers held at once, counted as they're read until each is sent; past it, a paid request gets `503` |
| `STILEBASE_DRAIN_MS` | `30000` | On `SIGTERM`, how long requests under way are given to finish |
| `STILEBASE_API_URL` | `https://stilebase.com` | Where Stilebase is |
| `STILEBASE_DISABLED` | | `1`: every request passes, nothing is asked |
| `STILEBASE_ASSUME_HTTPS` | on | `0`: tell Stilebase the scheme the gate sees, not `https` (your site gets `X-Forwarded-Proto` as a trusted proxy set it, else this same scheme) |
| `STILEBASE_LOG` | `info` | Log level |

**What the gate answers itself** when something fails (SPEC.md section 12):
- `502` with `Stilebase-Gate: unreachable`, only when your site couldn't be reached for a request without a payment.
  A proxy in front of the gate may send that request straight to your site.
- `503` for every other failure, and always for a request carrying a payment.
- Your site's own `502` and `504` go out as `503`, with your status in `X-Stilebase-Upstream-Status`.

## License

MIT
