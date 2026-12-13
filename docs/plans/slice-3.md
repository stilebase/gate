# Slice 3: install keys

Slices 1 and 2 made a gate that serves one site with its site key (`sbk_…`). Slice 3 is SPEC section 11 in full: an
install key (`sbi_…`) that finds its site, proves it serves it, and gets that site's key from Stilebase, so an owner
installs the gate with the one value the install page gives them. It also adds the key in AWS Secrets Manager, which
the CloudFormation stack (a later slice) uses.

## What it adds

1. **The key, either kind.** `STILEBASE_KEY`, `STILEBASE_KEY_FILE` or `STILEBASE_KEY_SECRET_ARN` holds a site key or
   an install key (conformance `install_keys`). Everything that holds one today holds either. A site key works exactly
   as now. Neither kind ever reaches a visitor, a log line or an error message.
2. **The reported host** (conformance `install_hosts`): `STILEBASE_DOMAIN` (a bare domain; anything else ignored with
   a warning), otherwise the request's `Host`, normalized as SPEC says. `STILEBASE_DOMAINS` (0.3.1): the list (commas
   and/or whitespace, at most 50, `STILEBASE_DOMAIN` first), each request's listed domain or its `www.` twin, and any
   other request passing at once, never reported. Ignored with a warning when the key is a site key.
3. **Enrolling** (`POST /v1/gate/keys/<id>/enroll`, signed with `sbisec_…`, a fresh nonce each call), as one task:
   - **No primary:** the hosts seen (at most 8 counted, a ninth dropping by SPEC's order, the last 64 waits kept), one
     call at a time, at most one every 10 s, each host no sooner than its `retry_seconds`.
   - **A primary**, or with `STILEBASE_DOMAIN` its own site, or with `STILEBASE_DOMAINS` each listed domain's site
     (from `ready` answers and from every answer's `sites`, conformance `enroll_answers`, `enroll_sites`).
   - **Refusals:** a site key refused with `401` or answered `404` on `settings`, `decide` or `settle` enrolls its host
     again as soon as the key may, once for each site key held. An answer that no longer names a site leaves it.
   - **Failed calls:** `Retry-After` within 30–3600 s, else 60 s, or 3600 s after a `401` without one; that wait
     holds every enroll call of the key.
   - Nothing written to disk.
4. **Sites by gateway.** Slice 2's one `Site` per key becomes one per gateway: settings, remembered passes, decisions
   in flight and the breaker. Domains naming the same gateway share it; a gateway no domain names any more is dropped.
   A held payment settles with the site that decided it (as now). A rotated site key for the same gateway keeps the
   settings until the new key's arrive (as slice 2 does for a key file).
5. **The first request** of a process (or for a listed domain) waits for one enroll call and that site's settings,
   within section 3's 3 seconds in all; past them it passes and the calls go on in the background.
6. **The proof** (conformance `challenges`): while the gate holds an install key, a `GET`/`HEAD` of
   `/.well-known/stilebase-verify.txt` with a valid `n` and `s` is answered by the gate itself, before anything else
   (no `decide`, skipped paths or not, never remembered): `200`, `text/plain`, `no-store`, the HMAC body. Any other
   request of that path goes to the site.
7. **`request.host`** in `decide` and `settle` with an install key; left out with a site key.
8. **Secrets Manager:** `STILEBASE_KEY_SECRET_ARN`, read on the same schedule as the key file (every 30 s without a
   working key, every 60 s with one, at once after a refusal, a key in use kept through failed reads). The region comes
   from the ARN. Credentials through AWS's own Rust SDK (`aws-config`, `aws-sdk-secretsmanager`, rustls): its default
   chain covers what the gate runs on (an instance role through IMDSv2, ECS task roles, EKS service accounts,
   environment variables). Hand-written SigV4 and credential fetching would be smaller but is the kind of code that
   fails quietly; the cost of the SDK is a larger binary (a few MB) and a longer build. Only one of `STILEBASE_KEY`,
   `STILEBASE_KEY_FILE`, `STILEBASE_KEY_SECRET_ARN` may be set.
9. **Health:** the body says what the key is doing: `key` gains `enrolling` (an install key, no site yet) and a
   `sites` count, so the install check can tell "waiting for the owner's yes" from "working". Still never a failing
   status for it.

## Tests

- The SPEC vectors through the real code: `install_keys`, `install_hosts` (all four groups), `enroll_answers`,
  `enroll_sites`, `challenges`.
- End to end, against the fake Stilebase (now with `enroll`) and the fake site:
  - an install key with `STILEBASE_DOMAIN` (ready at once; `verifying` then `ready`; never the primary);
  - without it (the primary; made-up `Host` values each asked once and then waiting; the ninth host);
  - `STILEBASE_DOMAINS` (each domain its own site and settings; a `www.` twin; an unlisted host passing unreported;
    one site's breaker and remembered passes never another's);
  - the proof answered for the right `s`, passed to the site for a wrong one;
  - a site key refused (`401`) and archived (`404`) mid-run, re-enrolled once; an answer that leaves the site;
  - a failed enroll call's `Retry-After`; the first request's 3 s;
  - a held payment settling with its own site after the gate moved to another;
  - `request.host` on `decide` and `settle`;
  - the install key in a file, then rotated.
- Secrets Manager against a local fake of its API (the SDK pointed at it by endpoint URL): read, rotated, failing
  reads, no credentials.

## Not in this slice

- WebSockets, the rest of section 12, TLS to the origin by the site's name, `STILEBASE_UPSTREAM_HEADERS`, the nginx
  and Caddy CI job, the release workflow: slice 4.
- Capture (SPEC section 9).

## Decided (December 13, 2026)

- **Secrets Manager through AWS's Rust SDK** (item 8), so the gate reads its key on EC2, ECS and Kubernetes alike.
- **The watchdog:** the gate proxy plan counts on a stalled gate ending itself within 10 s (behind nginx without
  active checks, and on CloudFront's behaviors with no way around the gate). Slice 2 made that exit opt-in
  (`STILEBASE_WATCHDOG_EXIT=1`) because a gate only overloaded looks stalled to it. Every setup the install page and
  the stack ship (systemd unit, Docker and Compose files, CloudFormation, Terraform) sets `STILEBASE_WATCHDOG_EXIT=1`;
  the gate proxy plan says so; in slice 4 the watchdog judges by progress (connections accepted, answers finished),
  after which it can be on by default.

About a week and a half. Same process: this branch, 2-3 review cycles, a pull request.
