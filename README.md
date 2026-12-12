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
| `STILEBASE_UPSTREAM_CONNECT_TIMEOUT_MS` | `2000` | How long to wait for a connection to your site |
| `STILEBASE_UPSTREAM_TIMEOUT_MS` | `60000` | How long to wait for your site's answer to begin |
| `STILEBASE_API_URL` | `https://stilebase.com` | Where Stilebase is |
| `STILEBASE_DISABLED` | | `1`: every request passes, nothing is asked |
| `STILEBASE_ASSUME_HTTPS` | on | `0`: tell Stilebase the scheme the gate sees, not `https` |
| `STILEBASE_LOG` | `info` | Log level |

**What the gate answers itself** when something fails (SPEC.md section 12):
- `502` with `Stilebase-Gate: unreachable`, only when your site couldn't be reached for a request without a payment.
  A proxy in front of the gate may send that request straight to your site.
- `503` for every other failure, and always for a request carrying a payment.
- Your site's own `502` and `504` go out as `503`, with your status in `X-Stilebase-Upstream-Status`.

## License

MIT
