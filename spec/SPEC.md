# How a gate behaves

The spec for `@stilebase/sdk`, `stilebase-sdk`, Stilebase's Cloudflare Worker and a gate in any other language. Check
an implementation against [`conformance/`](conformance).

A gate has **no logic of its own**. It forwards each request to Stilebase, does what the answer says, and lets the
request through when anything goes wrong. Who is an AI agent, the browser checks, prices and payments are all decided
by Stilebase, so they change without a new release, and every language behaves the same.

`<stilebase>` below is the API address, `https://stilebase.com` unless the owner sets `STILEBASE_API_URL`.

## The one rule: never break the site

When Stilebase can't be reached, answers with an error, answers too late or answers something the gate doesn't
understand, **the request goes to the site as usual**. A gate never throws into the app.

One exception, because the alternative might tell an agent it wasn't charged when it was: a request **carrying a
payment** (`PAYMENT-SIGNATURE`, or the v1 `X-PAYMENT`, not empty) that gets no usable answer is answered `503` with
`Retry-After: 5`, and the site's answer to it (if the gate holds one) is not sent.

## 1. The key

The gate reads `STILEBASE_KEY`, the **site key**: `sbk_` + the gateway's id (32 lowercase hex) + `_` + 64 lowercase
hex. Surrounding whitespace is ignored; anything else is not a site key (but may be an install key, `sbi_…`: section 11,
from 0.3). The signing secret is `sbsec_` + those 64 hex.
Without a valid key every request passes, and the gate warns once. The key belongs on the site's server only: it never
goes to visitors, logs or error messages.

`STILEBASE_DISABLED=1` (or the option `disabled`): every request passes and the gate calls nothing.

## 2. Signing calls to Stilebase

Every call is signed with the secret:

| Header | Value |
| --- | --- |
| `Stilebase-Timestamp` | Unix seconds now. Stilebase refuses calls more than five minutes off |
| `Stilebase-Signature` | `v2=` + lowercase hex HMAC-SHA256 of the canonical string, keyed with the whole secret (`sbsec_…`) |
| `Stilebase-Client` | `<package>/<version> gate/<adapter>`, e.g. `@stilebase/sdk/0.3.0 gate/express` |

The canonical string is five lines joined with `\n`:

```
v2
<Stilebase-Timestamp>
<METHOD, e.g. POST>
<the API path, e.g. /v1/gate/sites/<id>/decide>
<lowercase hex SHA-256 of the exact body bytes sent; of the empty string for a GET>
```

A gate keeps its connection to Stilebase open and reuses it.

## 3. The settings

`GET <stilebase>/v1/gate/sites/<gateway id>/settings`, signed over an empty body
([`conformance/settings.example.json`](conformance/settings.example.json) is an example):

| Field | What the gate does with it |
| --- | --- |
| `settings_version` | Runs only on a version it knows (1); any other: everyone passes |
| `enabled` | `false`: everyone passes, nothing is asked (Stilebase's kill switch) |
| `refresh_seconds` | Fetches the settings again this often (300 when missing; never more often than every 30 seconds) |
| `timeout_ms` | The whole budget for a decision, connecting included (1000) |
| `settle_timeout_ms` | The budget for a call about a payment (65000) |
| `breaker` | `failures` in a row open it; it stays open `open_seconds`, then one request tries again |
| `remember_by` | The fields of the remember key, in order (section 6) |
| `cache_max_entries` | The most remembered answers kept; the oldest go first |
| `strip_headers` | Never sent to Stilebase (`cookie`, `authorization`, `proxy-authorization`) |
| `forward_cookies` | The only cookies sent, by name |
| `skip_paths` | `prefixes` and `extensions` passed without asking (section 5) |
| `settle_after.max_bytes` | The largest paid answer the gate holds (section 7) |

**Reading them** (conformance `settings`): `settings_version` must be the integer 1 (not `true`) and `enabled` a
boolean, or everyone passes.
Any other field that's missing, of the wrong type, or (for a number) not a positive integer takes its default:
`refresh_seconds` 300, `timeout_ms` 1000, `settle_timeout_ms` 65000, `breaker` 5 failures / 30 seconds,
`cache_max_entries` 10000, `settle_after.max_bytes` 10485760, `remember_by` `["client_ip", "user-agent", "path"]` (an
empty list takes it too: a key of nothing would let one pass serve everyone), and
empty lists for `strip_headers`, `forward_cookies` and `skip_paths`. `cookie`, `authorization` and
`proxy-authorization` are never sent, whatever `strip_headers` says.

The settings are fetched on the first request (waiting at most 3 seconds in all, however slowly they arrive; meanwhile, and until there are settings,
everyone passes), then in the background every `refresh_seconds`. A failed fetch keeps the last good settings (a 401
after a rotated key, a 5xx, a timeout, a body that isn't a JSON object, `null` included); a **404** (the gateway was removed) drops
them, and everyone passes until a fetch succeeds again.

## 4. The visitor's address

The gate **never trusts a header the visitor can set**: a spoofed address would make an agent look like someone else.
It uses the address the framework gives (Express's `req.ip`, an ASGI server's client address, WSGI's `REMOTE_ADDR`;
owners configure their own proxies there), `CF-Connecting-IP` on Cloudflare Workers, or the header the owner names
(`ipHeader`, for a header their own proxy or CDN sets). Surrounding space is trimmed and `::ffff:1.2.3.4` becomes
`1.2.3.4`. No usable address: `null`.

**Reading the header** (conformance `header_addresses`); a header sent on several lines is one value, its lines joined
with `", "` in order (a proxy such as HAProxy adds its own line after the visitor's):

- **A list** such as `X-Forwarded-For`: the entries are walked **from the right**, skipping those inside the owner's
  **trusted proxies** (the option `trustedProxies`, else `STILEBASE_TRUSTED_PROXIES`: addresses and ranges such as
  `10.0.0.0/8` or `fd00::/8`, in a list or one string separated by commas or spaces; an entry that isn't one, or a
  range too wide (IPv4 wider than `/8`, such as `0.0.0.0/0`; IPv6 wider than `/32`, or than `/8` inside the private
  `fc00::/7`), is left out). Only the owner's **own** proxies' addresses belong there, never a cloud's or a CDN's shared ranges:
  anyone with an address inside them could put any address before theirs. The first entry that isn't trusted is the visitor's (the ones before it are the visitor's to write);
  the leftmost when every one is. Without trusted proxies that's the **last** entry, the one the owner's proxy added.
  So a load balancer and nginx before the app both count as the owner's. IPv4-mapped entries and ranges are IPv4
  (`::ffff:10.0.0.0/104` is `10.0.0.0/8`; a mapped range shorter than `/96` is left out); an IPv6 range never covers
  an IPv4 address.
- **`CloudFront-Viewer-Address`** (any case): `ip:port`, the port dropped: IPv6 without brackets loses its last
  `:<digits>`, and `[ip]:port` is accepted. A value without a port, or with a comma (two lines), gives no address.
  Trusted proxies don't apply.
- **Under WSGI** the header is read from the environ, where a server that keeps header names with underscores puts a
  visitor's `X_Forwarded_For` into the same key as `X-Forwarded-For`. Any proxy middleware reading the environ
  (Werkzeug's `ProxyFix`) reads that same key. So there the owner's front proxy or the server must drop header names
  with underscores (gunicorn 22 and later refuse them).
- **An entry that isn't an address** (`unknown`, `203.0.113.07`: IPv4 octets have no leading zeros) gives no address,
  wherever the walk stopped. Any other header holds one address, read the same way.

## 5. Skipped paths

A request passes without asking when its path matches `skip_paths`. The path is matched **as the site's router will
read it**, so a paid page can't be reached by dressing it up as a file:

1. Take the path without the query (`?…`), exactly as received: **no decoding**. A raw `#` anywhere: **don't skip**.
2. If it contains `%` (any percent-encoding), `;` (matrix parameters, which some servers strip before routing), `\`,
   `..` or a control character, **don't skip**: a router may read it as another page.
3. Lowercase it. It's skipped when it starts with one of `prefixes`, or its last segment ends with one of
   `extensions` and is longer than the extension (`/.css` isn't skipped).

**A header naming another page.** Some servers take the page from `X-Original-URL` or `X-Rewrite-URL` instead of the
address. A request with either (names compared lowercase, every character but letters and digits read as `-`), whose
value isn't exactly the path and query asked for, is **always asked about**: never skipped, never answered from a
remembered pass, its pass never remembered, and its decision never shared with another request (section 6). All the
request's headers count, also those past what `decide` is sent.

Owners are told that agents read skipped paths without paying, and can remove an extension a route of theirs
answers with content (a framework that renders `/articles/1.js` as a page, say).

## 6. Each request

1. **Disabled, no key, no settings, `enabled: false`, or the breaker open:** pass.
2. **Skipped path** (section 5), for a request without a payment: pass.
3. **Remembered:** the remember key is the lowercase hex SHA-256 of the `remember_by` fields joined with `\n`
   (`client_ip`: the address or empty; `user-agent`: the header or empty; `path`: the path with the query). A request
   **without a payment** whose key has an unexpired remembered `pass`: pass.
4. **Ask Stilebase:** `POST <stilebase>/v1/gate/sites/<gateway id>/decide`, signed:

   ```json
   {
     "request": {"method": "GET", "scheme": "https", "path": "/products/1?x=2"},
     "client_ip": "203.0.113.7",
     "headers": [["user-agent", "…"], ["accept", "…"]],
     "cookies": {"stilebase_pass": "…"},
     "edge": {"asn": 16509, "http_protocol": "HTTP/2"}
   }
   ```

   - `scheme`: how the visitor reached the site. Behind a TLS-terminating proxy that's `https`, whatever the app sees
     (the option `assumeHttps`, on by default).
   - `path`: the path with the query, as the framework gives it, with a leading `/` added if it has none; **never the
     host**.
   - `headers`: every header but `strip_headers`, names lowercased, in order, values as received; at most 100.
   - `cookies`: only the `forward_cookies` found in the `Cookie` header (split at `;`, names trimmed).
   - `edge`: only on a platform that reports them (Cloudflare's `request.cf.asn`, `request.cf.httpProtocol`), with only
     the fields known; otherwise left out.
   - `credentials`: `true` when the request carried a `Cookie` or `Authorization` header (which are never sent), so
     Stilebase never asks to capture a signed-in visitor's page (section 9).
   - **Never the request body.**

   The budget is `timeout_ms`, or `settle_timeout_ms` for a request with a payment. Requests with the same remember
   key and no payment that arrive while one is being asked **wait for that answer** instead of asking again (within
   their own budget), and do what it says. A request carrying `Stilebase-Collect` (Stilebase's AgentView collector,
   signed for that one request) never shares an answer, either way: it always asks, and nobody waits on it. Nor does a
   request without an address (`client_ip` null, or a value that isn't an address): visitors without one can't be told
   apart.

   **The connection outlives the budget.** A call past its budget is **not aborted**: the request goes on without
   Stilebase (a failure, as below), and the call runs on in the background, at most 5 seconds in all (on Workers,
   through `waitUntil`), its answer unused. Aborting it would also abort the connection it was opening, so after an
   idle spell every call would start a new TLS handshake, which from far away takes longer than the budget, and lose
   it again: the gate would let every agent through. Idle connections to Stilebase are kept nearly a minute (50
   seconds) where the HTTP client lets the gate choose (over HTTP/1.1, Stilebase's server says `Keep-Alive:
   timeout=60` for the clients that follow it; HTTP/2 has no such header). A synchronous gate that can't leave a call
   running (the Python `SyncGate`) gives each network step (connecting, the TLS handshake, sending, each read) the
   whole budget instead, so a new connection's handshake fits; a request can then wait several budgets when Stilebase
   is slow.
5. **Do what the answer says** (an HTTP 200 with a JSON object):

   | `action` | The gate |
   | --- | --- |
   | `pass` | Lets the request through. With `remember: {"seconds": n}`, stores `pass` under its remember key for `n` seconds (never for a request with a payment) |
   | `pass` + `response_headers` | Lets it through and sets these headers on the site's answer |
   | `pass` + `settle_after` | Holds the site's answer and settles (section 7) |
   | `respond` | Answers with exactly `status`, `headers` and `body` (a UTF-8 string); the site isn't called |
   | `unknown_payment` | Answers `503` with `Retry-After: <retry_after>` |

   Any `pass` may also carry `capture` (section 9).

   **Reading an answer** (conformance `answers`): `respond` needs `status` an integer from 200 to 599; `headers`
   missing or `null` is none, otherwise an object of strings; `body` missing is `""`, otherwise a string.
   `settle_after.max_bytes` must be a positive integer, and a `settle_after` that isn't an object makes the answer
   unusable. `response_headers` must be an object of strings when present (it applies to a `settle_after` too).
   **Headers from Stilebase** (`headers`, `response_headers`) are kept only when every server accepts them: the name
   an HTTP token (all of it), the value printable ASCII only (`0x20`–`0x7e`, no tabs), without leading or trailing
   spaces. Any other header, and always the hop-by-hop ones (`connection`, `keep-alive`, `proxy-authenticate`,
   `proxy-authorization`, `proxy-connection`, `te`, `trailer`, `trailers`, `transfer-encoding`, `upgrade`) and
   `content-length` (the adapter sets the real length), **is left out**: the rest of the answer stands. `remember.seconds` that isn't a positive integer is
   ignored, as is a malformed `capture` (its `token` a string, its
   `max_bytes` a positive integer). `retry_after` that isn't an integer from 1 to 3600 is 5.

   Anything else (an unknown `action`, a field of the wrong type, an error status, a body that isn't JSON, no answer
   within the budget): the request passes, **except** a request with a payment, which gets `503` with `Retry-After: 5`.
   Fields a gate doesn't know are ignored.
   A decision shared while in flight that's been waiting longer than its budget is forgotten (the runtime may have
   cancelled it), and the next request asks again. A request that waited on another's decision does what it says but
   never remembers it and never captures: only the request that asked does.
6. **The breaker:** a decision that failed (no answer, an error status, a malformed answer) counts one failure; any
   usable answer resets the count. A failure is Stilebase's (no answer, an error status, a malformed answer), never the
   gate's own (waiting for a free connection in its pool, a cancelled request): those count nothing. Times are
   measured on a clock that never goes back (a monotonic clock), not the time of day. At `breaker.failures` in a row the breaker **opens** for `breaker.open_seconds`:
   everyone passes, requests with a payment get `503` with `Retry-After: 5`. Then it's **half open**: one request is
   asked (the others pass as while open); a usable answer closes it, a failure opens it again. A probe that hasn't
   finished within its budget (plus a second) is forgotten, and the next request probes. Only Stilebase's failures
   count: a request the server or runtime cancels (the visitor left) counts nothing, for itself or for requests
   waiting on its decision.

Every answer the gate makes itself (`respond`, the 503s, the 502) carries `Cache-Control: no-store`.

## 7. A payment: settled after the site answers

On `pass` + `settle_after`, the agent is charged only for a page the site delivered:

1. Let the request through to the site, and **hold its answer**: status, headers and body, sending nothing to the
   agent yet.
2. A body larger than `settle_after.max_bytes` (the answer's, capped by the settings') can't be held: the gate stops
   reading it, answers `502` and doesn't settle (the agent isn't charged). Nor can a protocol switch (`101`, a
   WebSocket): `502`, not settled. (A gate that is a proxy answers both `503`: section 12.)
   A server feature that sends a body around the gate (ASGI's `http.response.pathsend` or `zerocopysend`) is turned off
   for a held request, so the gate sees the whole body.
3. `POST <stilebase>/v1/gate/sites/<gateway id>/settle`, signed: the same body as `decide` (the payment header
   included) plus `"delivery": {"status": <the site's status>, "size": <the body's bytes>, "sha256": "<lowercase hex>"}`.
   The budget is `settle_timeout_ms`.
4. The answer:
   - `pass` (with `response_headers`, e.g. `PAYMENT-RESPONSE`): send the held answer (section 10). A `settle_after`
     in a settle answer is ignored.
   - `respond`: send that instead; the held answer is dropped.
   - `unknown_payment`, anything else, or no answer: `503` with `Retry-After`; the held answer is dropped.

## 8. Options every gate offers

| Option | Default | What it does |
| --- | --- | --- |
| key | `STILEBASE_KEY` | The site key |
| API URL | `STILEBASE_API_URL`, else `https://stilebase.com` | Where Stilebase is |
| disabled | `STILEBASE_DISABLED` | Every request passes, nothing is asked |
| IP header / client IP | per platform (section 4) | Where the visitor's real address is |
| trusted proxies | `STILEBASE_TRUSTED_PROXIES` | The owner's own proxies, skipped when reading a list in the IP header (section 4) |
| assume https | on | The scheme sent is `https` whatever the app sees (behind a TLS-terminating proxy) |
| on error | warn | Where the gate reports what went wrong (it never throws into the app) |

## 9. Capture (AgentView)

A `pass` may carry `capture: {"token": "…", "max_bytes": n}`: Stilebase wants a copy of the site's answer to this
request (AgentView: how the site answers people and AI agents). The gate:

1. Serves the request exactly as it would without `capture`: the answer to the visitor is never delayed, changed or
   cut short.
2. Copies the answer as it goes out: status, headers **without `Set-Cookie`** (cookies the site sets are never sent to
   Stilebase), and the first `max_bytes` bytes of the body (as sent, still
   compressed if the site compressed it), plus the body's total size and whether the copy was cut (`truncated`).
3. Sends the copy in the background: `POST <stilebase>/v1/gate/sites/<gateway id>/captures`, signed:
   `{"token", "status", "headers": [[name, value]…], "body": "<base64>", "size", "truncated", "ttfb_ms"}`, at most
   one at a time per gate and at most 20 waiting; the rest are dropped. A failure is dropped too: never retried,
   never in the way.

A gate that doesn't support `capture` ignores it (unknown fields are ignored); Stilebase then sees no copies.

## 10. The answers a gate sends (conformance `answers_sent`)

Every adapter builds what it sends the same way:

- **Headers added to the site's answer** (`response_headers` from decide, then from settle): each **replaces** a header
  of the same name (case-insensitive), never adds a second one; settle's win over decide's, and both win over any the
  site sets, whenever it sets them (a same-name header the site gives as the headers go out is dropped).
- **No body** with `204`, `205` or `304`, whoever answered (the site, held; or Stilebase's `respond`), and no
  `Content-Length` added to those.
- **The gate's own answers**, each with `Content-Type: application/json` and `Cache-Control: no-store`:
  - a payment whose outcome isn't known: `503`, `Retry-After: <n>`, body `{"error":"payment_outcome_unknown"}`;
  - a paid answer that can't be held: `502`, body `{"error":"answer_not_payable"}` (a proxy's is `503`: section 12).
- **`respond`**: Stilebase's status, headers and body, plus `Cache-Control: no-store` (replacing any); no other header
  is added (no default `Content-Type`).
- **The gate can't send its own answer** anyway (the server refuses it, which the header rule above makes all but
  impossible): as for any failure, a request without a payment goes to the site, and one with a payment gets a bare
  `503`, never the page. The gate reports it.
- **A status line** always has a reason phrase: the standard one, or `Unknown` for a status without one (`520 Unknown`).

## 11. Install keys (0.3)

An **install key** serves every site of an account from one value: the gate finds its site, proves it serves it, and
gets that site's key from Stilebase. Everything in sections 1 to 10 then applies with that site key.

### The key

`STILEBASE_KEY` = `sbi_` + the key's id (32 lowercase hex) + `_` + 64 lowercase hex (conformance `install_keys`).
Surrounding whitespace is ignored. Its secret, used for the calls below and the proof, is `sbisec_` + those 64 hex. A
value that's neither a site key nor an install key is no key (section 1). An install key, like a site key, never goes
to visitors, logs or error messages.

### The reported host

The host the gate reports and proves (conformance `install_hosts`):

- `STILEBASE_DOMAIN` when set (the option `domain`): a bare domain, checked at start. A value with a scheme, a path, a
  port or anything but letters, digits, `-` and `.` is ignored with a warning, as if unset.
- Otherwise the request's host (the `Host` header; on Workers and other Fetch-API runtimes, the request URL's host),
  **normalized**: whitespace trimmed, lowercased, a default port (`:443`, `:80`) dropped, then a trailing `.` dropped
  (before any other port too). Any other port is kept: Stilebase ignores such a host and tells the owner why.

### Enrolling

`POST <stilebase>/v1/gate/keys/<key id, with dashes>/enroll`, signed as in section 2 with the install key's secret:

```json
{"host": "example.com", "nonce": "<32 lowercase hex, random, new for every call>", "source": "domain"}
```

`source` says where the gate took the host: `"domain"` from `STILEBASE_DOMAIN`, `"request"` from a request (left out,
Stilebase reads `"request"`). A request's `Host` is the visitor's choice, and a visitor can make Stilebase's check of
their own domain reach the gate, which answers it for any host. So a host from a request never becomes the account's
first site by its check alone: it waits for the owner's yes in the dashboard (`waiting`), while one from
`STILEBASE_DOMAIN` is added once its check passes. Hosts next to the account's verified sites are added either way.

Stilebase refuses a nonce it has seen for this key for at least ten minutes (longer than a
timestamp's window), so a copied call can't be sent again.

The answer (`200`, conformance `enroll_answers`):

| Field | Meaning |
| --- | --- |
| `status` | `ready`, `verifying`, `failed`, `ignored`, `claimed` or `waiting`: about the host reported |
| `retry_seconds` | When to ask about this host again (the gate waits at least 30 seconds and at most a day) |
| `gateway_id`, `site_key` | With `ready`: the host's site, and its site key |
| `primary` | `{"host", "gateway_id", "site_key"}`: the key's primary site, when it has one |
| `reason` | With `waiting`, `failed` and `ignored`: why, in words for the owner |

**Every request is decided with the primary** (`primary.site_key`, with `primary.gateway_id`), whatever its host: a
request can't pick another of the account's sites by sending another `Host` (except a listed domain's, below). The host still goes to Stilebase with
each call (`request.host`, below), which records it.

**With `STILEBASE_DOMAIN`, the gate serves that domain's own site instead:** it ignores `primary` and decides with
`gateway_id`/`site_key` once an answer for its domain is `ready`; until then every request passes. So two servers
sharing one install key, each with its own domain, each decide with their own site. One gate serving several sites
lists them in `STILEBASE_DOMAINS` (below).

- **No primary yet:** every request passes. The gate reports the hosts it sees: one enroll call at a time, at most one
  every 10 seconds, each host asked again no sooner than its `retry_seconds`. It counts how often it sees each host and
  keeps at most 8. A ninth drops another, never the host just seen: the one seen least often, one already asked about
  (waiting for its `retry_seconds`) before one due among those, then the least recently seen. A dropped host's wait is
  kept (the last 64), so one that comes back is still waiting. Each call reports the due host seen most often (the
  most recently seen of those). So made-up `Host` values are each asked about once and then wait, and the site's own
  host is reported; even one that passes Stilebase's check waits for the owner's yes (`source`, above). On a public
  server, `STILEBASE_DOMAIN` avoids the question.
- **A primary** (or, with `STILEBASE_DOMAIN`, its own site): the gate stops reporting other hosts and decides with
  that site's key. When it moves to another site, what it held for the old one goes: settings, remembered passes, the
  breaker, decisions in flight; an answer the old site gives afterwards decides its own request only (never remembered,
  never counted by the breaker), and a held payment still settles with the site that decided it. It enrolls again (for the
  primary's host) after `retry_seconds`, and at once when a call with the site key is refused with `401` (the site's
  key was rotated: the new answer carries the new key) or answered `404` (the site was archived or removed: the new
  answer names the key's primary now, if any), once for each site key it holds until a call signed with that key is
  answered again (a later refusal of it is then followed too). A refusal that comes while an enroll
  call is out wins over that call's `retry_seconds`: the gate asks again as soon as it may. Until then it keeps the key it
  has. When the answer after a refusal names no site (no primary; with `STILEBASE_DOMAIN`, not that domain's own site),
  the gate leaves the site it held: everyone passes, and it reports the hosts it sees again, as before its first site.
- **Refused or failed enroll calls** (`401`, any other status, a timeout, a `200` whose body isn't JSON, or isn't an
  object with a known `status` string): the gate keeps what it holds and asks again after the answer's `Retry-After` seconds when it's a
  number (at least 30, at most 3600), else 60 seconds, or 3600 after a `401` without one. That wait holds every enroll
  call of the key, for any host, a refusal's included.
- **The first request** of a process waits for one enroll call and the primary's settings, within the 3 seconds of
  section 3 in all; past them it passes, and the calls go on in the background (on Workers, through `waitUntil`).
- Nothing is written to disk: a new process enrolls again.

### Several sites: `STILEBASE_DOMAINS` (0.3.1)

One gate in front of several sites (an agency's server, one app answering several domains) lists them:
`STILEBASE_DOMAINS=a.com,b.com` (the option `domains`: a string, or a list of strings). A request to a listed domain
is decided with **that domain's own site**, never another's: the sites may belong to different clients, whose prices,
blocks and payments must never apply to each other's visitors.

- **The list** (conformance `install_hosts.domains_setting`): entries separated by commas and/or whitespace, each a
  bare domain as `STILEBASE_DOMAIN` is (lowercased); an entry that isn't one is ignored with a warning, and so is
  everything past the 50th. Each domain once. A value with any entry at all, even none usable, sets this mode: the
  primary is never taken. `STILEBASE_DOMAIN`, when set, is listed too (first). With a site key the
  list is ignored, with a warning.
- **A request's listed domain** (conformance `install_hosts.listed`): its host normalized as above, without any port
  (servers route `a.com:8443` as `a.com`), when it's listed,
  else its `www.` twin when that's listed (`www.a.com` for `a.com`, `a.com` for `www.a.com`); none otherwise. For such
  a request the reported host (`request.host`, the proof) is the listed domain. Any other request is decided with
  `STILEBASE_DOMAIN`'s own site when it's set; otherwise it **passes**, never decided with the key's primary (which
  may be another client's site), at once: its host is never reported nor proved (a visitor picks the `Host`, and
  reporting it would let anyone add hosts to the account's site). The gate then never takes the primary.
- **Enrolling:** every enroll call carries the list (`"domains": ["a.com", "b.com"]`), and every answer carries
  `sites`: `[{"host", "gateway_id", "site_key"}]`, each a site of the key that a listed domain (or its twin) names and
  that is live (conformance `enroll_sites`). From each readable answer the gate takes, for each listed domain, the
  entry whose `host` is that very domain, never its twin's (the domain may have a site of its own the key hasn't
  proved yet: its own enroll call says, with `ready` and the site Stilebase picks for it); an entry that isn't an
  object with those three strings, or whose `site_key` isn't one for its `gateway_id`, is skipped. A `ready` answer for
  a listed domain gives it that site too. So one call teaches a new process every site it serves.
- **A listed domain without a site** (not proved yet, archived, paused): its requests pass. The gate enrolls it with
  `"source": "domain"` (the owner named it) when it's due: listed domains without a site first (in the list's order,
  the request's own first, a refused one before any), then those with one; no other host is ever reported; still one
  call at a time, at most one every 10 seconds. A domain is asked again no sooner than the `retry_seconds` of its own last call, and one
  holding a site also no sooner than that of the last call made while it was due (that answer named its site too),
  unless it was refused: a refused domain stays due until its own call answers.
- **Refusals** are followed per site as for the primary: a call with a listed domain's site key refused with `401`
  or answered `404` enrolls that domain again as soon as the key may (before any other host), once for each site key
  held; when the answer to that domain's own call doesn't name its site, the gate leaves it, and its requests pass
  until a later answer names one. Another domain's answer never leaves it (its `sites` may not name a site this domain
  got through its twin), and nor does a later answer that doesn't name it.
- **Kept per gateway:** settings, remembered passes, decisions in flight and the breaker. A pass remembered on one
  site never serves another, one site's failures never open another's breaker, and a held payment settles with the
  site that decided it: a hold or capture the gate can't trace to its site is never sent to another (a hold: 503). Domains (and the primary) that name the same gateway share them. A gateway no domain names any
  more is forgotten.
- **The visitor's `Host` picks among the listed sites.** A visitor can send any listed domain's `Host`, so list only
  domains that serve their own pages: domains serving the same pages make one site (its hosts), not several, or a
  request for one's page could be priced, or passed, by another's rules.
- **The first request** for a listed domain waits for the first enroll call and that site's settings, within the 3
  seconds of section 3 in all, as above.

### The proof

While it holds an install key, the gate answers Stilebase's check itself, before anything else (no call to Stilebase,
never remembered, skipped paths or not): a `GET` or `HEAD` of `/.well-known/stilebase-verify.txt` whose query has `n`
(1 to 128 characters of `A-Z a-z 0-9 - _`) and `s` (64 lowercase hex), where `s` equals

    hex(HMAC-SHA256(secret, "challenge:" + host + ":" + n))

with `host` the reported host (above), compared in constant time. The answer is `200`, `Content-Type: text/plain`,
`Cache-Control: no-store`, body

    stilebase-verify=<hex(HMAC-SHA256(secret, "verify:" + host + ":" + n))>

(conformance `challenges`). Any other request of that path (no query, a wrong `s`) goes on as usual, to the site.

### `request.host`

With an install key, `decide` and `settle` carry the reported host in `request` (`"host": "shop.example.com"`), so the
owner sees which host a request came to when it's decided under the primary. Section 6's rule stays: `path` never
carries the host. With a site key it's left out.

## 12. A gate that is a proxy (conformance `proxy_answers`)

A gate can also be a reverse proxy of its own in front of a whole site (a server or container between the owner's
CDN or load balancer and the site), rather than code inside the site's app. Everything above applies to it. What follows
applies **only** to such a gate: an in-app gate keeps the answers above, since nothing sends its requests around it.

The owner's proxy in front of it (CloudFront, nginx, Caddy) may send a request **around the gate**, straight to the
site, when the gate can't be reached, so the site stays up while the gate is down. Such a proxy can tell only by the
status code, and `502` and `504` are what it reacts to (CloudFront makes a refused connection `504` and a dropped one
`502`). So the gate keeps those codes for that one meaning, and the owner's proxy must send a request around the gate
on those alone (on CloudFront: failover on `502` and `504` only), **never on `500` or `503`**: the gate's own `503`s
(a payment's included) must reach the visitor.

- **It never answers `500` or `504` of its own** (`proxy_answers.never_own`); the site's `500` passes as it is.
- **It answers `502` only to send a request around it** (`proxy_answers.unreachable`: `Stilebase-Gate: unreachable`,
  body `{"error":"site_unreachable"}`): for a request **without a payment** whose flow reached `pass` (section 6:
  Stilebase said so or failed, the gate is off or has no key, a skipped path, a remembered pass) and that **never
  reached the site**: the gate couldn't connect to it (refused, unreachable, no connection within its connect timeout,
  a failed TLS handshake), or failed itself between `pass` and sending it on. Resending such a request repeats
  nothing.
- **A failure before the flow reached `pass`** (reading or parsing the request) is `503`
  (`proxy_answers.gate_failed`): a request made to make the gate fail is never sent around it. So every failure while
  handling a request, a crash of that request's work included, is caught and answered, never left to end the
  connection. Only a process that dies cuts its connections, which the owner's proxy reads as `502` and sends around
  the gate (with a payment too, on CloudFront): the one way around the rules above, kept as rare as the process's own
  failure. A failure reading
  Stilebase's answer is Stilebase's (section 6: the request passes), never the gate's.
- **A failure after the site got the request** (the connection reset, no answer within the gate's upstream timeout)
  is `503` (`gate_failed`): the site isn't sent it twice. Once the answer started, nothing can be taken back: the
  connection is cut, as by any proxy.
- **A request carrying a payment never gets `502` or `504`.** A failure that may pass (Stilebase, the site, a timeout,
  the gate's limit on bytes held) is the `503` with `Retry-After` of section 10 (`unknown_payment`); one that can't (a
  paid answer too large to hold, a paid protocol switch: section 7) is `503` **without** `Retry-After`
  (`proxy_answers.not_payable`), so the agent doesn't retry the same failure. A paid request's whole time, from its
  arrival to its settled answer, has a limit, below the timeouts of every proxy in front.
- **The site's own `502` and `504`** go out as `503`, with the site's status in `X-Stilebase-Upstream-Status`, so they
  never send a request around the gate. Every other status of the site's passes unchanged. So does Stilebase's
  `respond` (section 6), except a `502` or `504`, which goes out as `503` the same way.

`proxy_answers.statuses` lists each case. Also, for a gate that is a proxy:

- **No shared cache of pages in front of it.** A cache in front (a CDN's, nginx's `proxy_cache`, Varnish) serves a
  page a person's visit put there to every agent after, and the gate never hears of them: on gated paths it must not
  keep pages (on CloudFront, caching disabled on the gated behaviors). Static files may be cached only by a path
  prefix or an origin of files alone, never by extension on the app's paths (`/articles/42;x.css` is article 42 to
  many routers). The gate's install guide says so for each setup.

- **The payment headers** (`PAYMENT-SIGNATURE`, `X-PAYMENT`) are removed before the request goes to the site: the gate
  holds and settles the payment, and the site never sees one.
- **A paid answer** goes out with `Cache-Control: private, no-store`, replacing the site's for that answer: nothing
  after the gate may keep a paid page with its receipt.
- **The visitor's address** (section 4) comes from the connection, unless the connection comes from a trusted proxy
  (or carries a secret the owner's CDN adds, compared in constant time and removed before Stilebase and the site): only
  then is the IP header read. From any other connection the header is ignored, never refused.
