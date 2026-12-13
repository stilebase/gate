# Slice 4: section 12 in full, upstream TLS, the setups in front, the release

Slices 1 to 3 made a gate that serves one site or many, with either kind of key. Slice 4 is what's left before the
first release (`TODO.md`, "Before the first release"): the rest of SPEC section 12, the upstream's TLS name and
headers, a watchdog that tells a stalled gate from a busy one, nginx and Caddy in front of the real binary in CI, and
the release workflow. After it, a tag publishes the gate.

It goes in **two pull requests**, each with its own review cycles: smaller changes converge sooner.

- **4a, the gate:** items 1 to 5.
- **4b, around the gate:** items 6 to 8.

## 4a: the gate

1. **Failures before `pass` pass** (SPEC section 12, `proxy_answers.statuses`). Today any failure inside a request's
   handling is answered `503` (`gate_failed`). SPEC's split:
   - a failure **reading or parsing the request** (before the flow reaches a decision): `503` `gate_failed`, as now;
   - a failure **deciding** (the gate's own code between reading the request and `pass`, Stilebase's answer included):
     Stilebase failed (section 6), so the request **passes**;
   - a failure **between `pass` and sending** the request on: `502` `unreachable` without a payment (nothing reached
     the site, so going around repeats nothing), `503` `unknown_payment` with one;
   - a failure **after the site got the request**: `503`, as now.

   How: the decision runs in its own task, so its failure is caught where the request still exists and the request
   goes on. The request's flow marks how far it got (decided, sent), and the handler that catches a failure answers by
   that mark.
2. **WebSockets and other protocol switches** (SPEC section 7, `proxy_answers`):
   - a request asking to switch protocols (`Upgrade` with `Connection: upgrade`) is decided like any other;
   - on `pass` it goes to the site with its `Upgrade` and `Connection` kept (today they're dropped as hop-by-hop), and
     on the site's `101` both connections are joined until either side closes;
   - Stilebase's `respond` is answered as it is (a `402` stops the switch);
   - a paid switch is `503` `not_payable`, without `Retry-After`, never sent to the site.

   Switched connections are counted for the drain at shutdown and closed when it ends.
3. **The upstream's TLS name and headers** (the proxy plan's "Upstream"):
   - `STILEBASE_UPSTREAM_TLS_NAME`: the name sent in TLS and checked against the site's certificate, for an origin
     reached by an address or a name its certificate doesn't carry (a load balancer's own name). Without it,
     `STILEBASE_UPSTREAM_HOST` (as CloudFront does, the proxy plan's "Upstream"), else the upstream's own host. Only
     with an `https` upstream; set otherwise, a start-up error.
   - `STILEBASE_UPSTREAM_HEADERS` (and `STILEBASE_UPSTREAM_HEADERS_FILE`, for a value that is a secret): headers added
     to every request to the site, one `Name: value` per line, for an origin that checks a secret header. These can't
     be set this way, as a start-up error: `Host`, hop-by-hop headers, `X-Forwarded-*`, the payment headers and the
     gate's own. Their values never reach a log line or an error message.
4. **A watchdog that tells a stalled gate from a busy one** (decided in slice 3). The process ends only when the
   heartbeat is late **and** nothing moved in that time while work was waiting: no connection accepted, no answer
   finished, connections or requests in flight. A gate busy with a flood keeps finishing answers, so it's left
   running. Still opt-in (`STILEBASE_WATCHDOG_EXIT=1`, set by every shipped setup). Whether it's on by default is
   decided after the load test of the proxy plan's step 5.
5. **Tests, and the TODO's test:**
   - `proxy_answers.statuses`, every case, against the real gate, each failure made to happen;
   - a held payment settling with its own site after an install key's site changed mid-hold (`TODO.md`).

## 4b: around the gate

6. **The setups in front, in CI.** The nginx and Caddy configurations the install page will show, as files in
   `examples/` (the proxy plan's section 5: the gate first and the site as the way around, paid requests to the gate
   alone, the timeouts that fit inside each other). A CI job runs each one in front of the real image, a test site and
   a fake Stilebase, and checks:
   - a stopped gate: people reach the site;
   - a hung gate (`SIGSTOP`): people reach the site within the configured time (CI shortens the timeouts; the files
     keep the real ones);
   - a paid request never goes around: with the gate stopped or hung it gets `503` with `Retry-After`;
   - the gate's `402`, `403` and `503` reach the visitor;
   - the site's `500` reaches the visitor once (the site counts the requests);
   - the gate's `502` sends an unpaid request around, the site's own `502` (out as `503`) doesn't.
7. **The release workflow**, on tags `v*`:
   - the image, amd64 and arm64, to `ghcr.io/stilebase/gate` (`:<version>`, `:<major>.<minor>`, `:latest`), with build
     provenance;
   - the static binaries (x86_64 and aarch64, musl) on the GitHub release, each with its SHA-256;
   - the tag must match `Cargo.toml`'s version, and every CI check must pass first.

   Merging it publishes nothing: a release is a tag, pushed only when the user decides.
8. **The README for setups**: each variable added here, and a short "In front of the gate" section pointing at
   `examples/`. The full install guide per setup is the proxy plan's step 3.

## Not in this slice

- **Capture** (SPEC section 9, AgentView): ignored, as SPEC allows, until AgentView needs it.
- **The CloudFormation stack, the Terraform module and the install check**: the proxy plan's step 3.
- **Health, later** (`TODO.md`): the restarter for Docker and Compose, the test out of file descriptors, the health
  body only to local or listed callers.

## Size

About a week: 4a three to four days with its reviews, 4b two to three.
