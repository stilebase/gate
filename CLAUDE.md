# stilebase-gate

Stilebase's gate as a reverse proxy, in Rust: a site's owner runs it in front of their site (behind their CDN, load
balancer, nginx or Caddy) and changes no code. [spec/SPEC.md](spec/SPEC.md) is how every Stilebase gate behaves;
section 12 is what applies to this one as a proxy. Read it before changing the gate.

How changes are built (branches, build/test/review cycles, merging, releases): `.claude/rules/development-workflow.md`.
Never commit or push to `main` directly: every change goes on its own branch and reaches `main` by a squash-merged pull
request once all CI checks are green.

This repository is public. Nothing in it may mention Stilebase's private code, infrastructure, hosts, keys or
customers. The gate talks only to Stilebase's public API.

## Layout

- `src/`: the gate. One binary, `stilebase-gate`.
- `spec/`: a pinned copy of stilebase/sdk's `SPEC.md` and `conformance/` (`spec/README.md`). Never edited here.
- `Dockerfile`: the image, `FROM scratch`, a static (musl) binary.
- `examples/`: nginx and Caddy in front of the gate, as the install page shows them. `ci/setups/run.sh` tests them
  against the real image (CI's `setups` job); a change to one is a change to what owners run.
- `deploy/aws/`: the AWS install (CloudFront in front, an auto scaling group of gates; `deploy/aws/README.md`).
  `instance/gate-instance.sh` runs the gate on each instance (its test: `deploy/aws/instance/test/run.sh`);
  `cloudformation/gate.yaml` is written by `cloudformation/build.py` (never edited by hand; each release publishes
  its own, pinned to its binary); `terraform/` is the same as a module; `attach.sh` connects a CloudFront distribution to the gates (its test:
  `deploy/aws/test/attach/run.sh`, a stand-in AWS CLI). CI's `aws-instance` job checks them all.
- `.github/workflows/release.yml`: a release, on a tag `v<version>` (`.claude/rules/development-workflow.md`).

## Build & test

```bash
cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test
docker build -t stilebase-gate . && docker run --rm stilebase-gate --version
```

CI (`.github/workflows/ci.yml`) runs the checks, builds the image natively on amd64 and arm64, and runs
`ci/setups/run.sh` (Docker needed; about a minute) and `ci/setups/load.sh` (the same proxies under load: bursts, a
flood past the ceiling (open files sized to the memory), a hung Stilebase, gates added and removed; a few minutes; `STEADY_SECONDS=300` by hand before a release).

## Rules the gate keeps

These are what the reviews check first. Breaking one is a blocking finding.

- **Forward, obey, fail open** (SPEC.md): who's an agent, prices and payments are Stilebase's. The gate decides only
  what's mechanical: skipped paths, remembered answers, the breaker, holding a paid answer, and the proxy's own
  rules (section 12).
- **Never break the site.** Stilebase unreachable, slow or wrong: the request passes. A request carrying a payment
  that gets no usable answer: `503`.
- **The way around the gate is kept for its one meaning** (section 12): never `500` or `504` of its own; `502` only
  for a request without a payment that reached `pass` and never reached the site; a paid request's failures `503`;
  the site's `502`/`504` out as `503`. Every failure while handling a request is caught and answered, never left to
  end the connection.
- **Never tell an agent it wasn't charged when the outcome is unknown.**
- **Never trust a header the visitor can set** for their address: the IP header only from a trusted peer.
- **Payment headers never reach the site**, and the request body, cookies other than `forward_cookies` and
  `strip_headers` never reach Stilebase.
- **Secrets stay on the server.** The key and the origin secret never reach a visitor, a log line or an error message.
- **Streaming by default.** Only a paid answer is held, within `settle_after.max_bytes` and the gate's hold budget.
