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

One static binary or a small image (`FROM scratch`, amd64 and arm64), configured with environment variables:
`STILEBASE_KEY` (your install key or site key) and `STILEBASE_UPSTREAM` (where your site is), and the rest documented
here as it's built.

## License

MIT
