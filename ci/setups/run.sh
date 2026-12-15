#!/usr/bin/env bash
# The setups test: nginx and Caddy, configured as examples/ shows them, in front of the gate's image, a test site and
# a fake Stilebase. Checks what SPEC.md section 12 asks of the proxy in front: the way around the gate only when the
# gate can't be reached, never for a payment, never on an answer.
#
# Usage: ci/setups/run.sh   (GATE_IMAGE: the image to test, stilebase-gate by default)
set -euo pipefail
cd "$(dirname "$0")"

compose() { docker compose -f compose.yml "$@"; }
failures=0
fail() { echo "FAIL: $*"; failures=$((failures + 1)); }
pass() { echo "ok:   $*"; }

# the examples, their long timeouts shortened (a hung gate shows within seconds, not two minutes)
mkdir -p out
sed 's/proxy_read_timeout 120s/proxy_read_timeout 6s/; s/proxy_send_timeout 120s/proxy_send_timeout 6s/' \
  ../../examples/nginx/stilebase-gate.conf >out/stilebase-gate.conf
sed 's/response_header_timeout 120s/response_header_timeout 6s/' ../../examples/caddy/Caddyfile >out/Caddyfile

cleanup() {
  if [ "$failures" -gt 0 ]; then compose logs --tail 50 || true; fi
  compose down -v --remove-orphans >/dev/null 2>&1 || true
}
trap cleanup EXIT
docker rm -f stilebase-setups-taker >/dev/null 2>&1 || true

echo "== Caddy's example, as Caddy reads it"
# the idle time set with the pool (the pool's size alone drops Caddy's 2 min: the gate would then close connections
# first, as Caddy sends a form on one) and below the gate's STILEBASE_IDLE_TIMEOUT_S (150 s)
caddy_image=$(compose config --images | grep '^caddy' | head -1)
adapted=$(docker run --rm -v "$PWD/../../examples/caddy/Caddyfile:/etc/caddy/Caddyfile:ro" "$caddy_image" \
  caddy adapt --config /etc/caddy/Caddyfile 2>/dev/null)
if python3 -c '
import json, sys
d = json.loads(sys.argv[1])
pools = []
def walk(x):
    if isinstance(x, dict):
        if x.get("handler") == "reverse_proxy" and "transport" in x:
            pools.append(x["transport"].get("keep_alive", {}))
        for v in x.values(): walk(v)
    elif isinstance(x, list):
        for v in x: walk(v)
walk(d)
ok = pools and all(0 < p.get("idle_timeout", 0) < 150e9 for p in pools)
sys.exit(0 if ok else 1)' "$adapted"; then
  pass "Caddy closes idle connections to the gate before the gate does"
else
  fail "Caddy's example: $adapted"
fi

compose up -d --quiet-pull
PROXIES=(8001 8002)
NAMES=([8001]=nginx [8002]=caddy)

# GET (or another method) through the proxy on $1; prints "status|x-gated|retry-after|body"
ask() {
  local port=$1 method=$2 path=$3
  shift 3
  local out
  rm -f /tmp/setups-headers /tmp/setups-body
  out=$(curl -s -m 30 -X "$method" -D /tmp/setups-headers -o /tmp/setups-body -w '%{http_code}' "$@" \
    "http://127.0.0.1:$port$path" || true)
  local gated retry
  touch /tmp/setups-headers
  gated=$(grep -i '^x-gated:' /tmp/setups-headers | tr -d '\r' | awk '{print $2}' || true)
  retry=$(grep -i '^retry-after:' /tmp/setups-headers | tr -d '\r' | awk '{print $2}' || true)
  echo "$out|${gated:-}|${retry:-}|$(tr -d '\r\n' </tmp/setups-body 2>/dev/null)"
}
count() { curl -s "http://127.0.0.1:3000/count?path=$1"; }
expect() { # name got wanted
  if [ "$2" = "$3" ]; then pass "$1"; else fail "$1: got '$2', wanted '$3'"; fi
}
wait_through_gate() { # until both proxies send people through the gate again
  for _ in $(seq 1 60); do
    if [ "$(ask 8001 GET /ready | cut -d'|' -f2)" = 1 ] && [ "$(ask 8002 GET /ready | cut -d'|' -f2)" = 1 ]; then
      return 0
    fi
    sleep 1
  done
  fail "the gate never came back behind both proxies"
}

wait_through_gate
PAID=(-H 'Payment-Signature: eyJ4NDAyVmVyc2lvbiI6Mn0=')

echo "== the gate up"
for p in "${PROXIES[@]}"; do
  n=${NAMES[$p]}
  expect "$n: a page through the gate" "$(ask "$p" GET /a)" "200|1||the page"
  expect "$n: the gate's 402 reaches the visitor" "$(ask "$p" GET /pay)" "402|||pay"
  expect "$n: the gate's 403 reaches the visitor" "$(ask "$p" GET /blocked)" "403|||blocked"
  expect "$n: a paid page, held and settled" "$(ask "$p" GET /paid-$n "${PAID[@]}")" "200|1||the page"
  spoofed=(-H 'X-Real-IP: 127.0.0.1' -H 'X-Forwarded-Host: evil.example' -H 'Forwarded: for=127.0.0.1'
    -H 'True-Client-IP: 127.0.0.1' -H 'X-Forwarded-For: 127.0.0.9')
  seen=$(ask "$p" GET /headers "${spoofed[@]}" | cut -d'|' -f4-)
  # X-Real-IP the visitor's own address (the proxy sets it), never what they wrote; the rest cleared, or (Caddy's
  # X-Forwarded-Host) set by the proxy to the host asked for
  expect "$n: address headers a visitor writes never reach the site" \
    "$(echo "$seen" | grep -c -e 'x-real-ip=127' -e evil -e 'forwarded=for' -e 'true-client-ip=127' -e '127\.0\.0\.9' || true)" "0"
  expect "$n: ... X-Real-IP is the visitor's" "$(echo "$seen" | grep -o 'x-real-ip=[0-9.]*')" "x-real-ip=10.77.0.1"
  before=$(count /500)
  expect "$n: the site's 500 reaches the visitor" "$(ask "$p" GET /500 | cut -d'|' -f1)" "500"
  expect "$n: ... once" "$(($(count /500) - before))" "1"
  expect "$n: ... and the next request still goes through the gate" "$(ask "$p" GET /a | cut -d'|' -f1,2)" "200|1"
  before=$(count /502)
  expect "$n: the site's 502 goes out as 503" "$(ask "$p" GET /502 | cut -d'|' -f1)" "503"
  expect "$n: ... never sent around" "$(($(count /502) - before))" "1"
done

echo "== the install check (stilebase-gate check)"
gate_check() { compose exec -T stilebase-gate /stilebase-gate check "$@" 2>&1; }
for front in nginx caddy; do
  out=$(gate_check "http://$front/priced") && pass "$front: every install check passes" ||
    fail "$front: the install check: $out"
done
out=$(gate_check) && pass "on its own: the key, Stilebase, connected, the site reached" || fail "the install check alone: $out"
# straight to the site, never through the gate: the agent gets the page, and the check says so
out=$(gate_check "http://app:3000/priced") && fail "the site without the gate passed the install check: $out" ||
  { echo "$out" | grep -q "an AI agent gets the page" && pass "the site without the gate: the check says an agent gets the page" ||
    fail "the site without the gate: $out"; }

echo "== the gate can't reach the site (its own 502)"
compose stop relay >/dev/null
for p in "${PROXIES[@]}"; do
  n=${NAMES[$p]}
  expect "$n: the gate's 502 sends a GET around" "$(ask "$p" GET /b)" "200|||the page"
  expect "$n: a paid request gets the gate's 503" "$(ask "$p" GET /b "${PAID[@]}" | cut -d'|' -f1,3)" "503|5"
  # nginx keeps the body and sends it around; Caddy can't send a body twice: 503, never the gate's 502
  want=$([ "$n" = nginx ] && echo "200|" || echo "503|5")
  expect "$n: a POST the gate couldn't send on" "$(ask "$p" POST /b-post -d x=1 | cut -d'|' -f1,3)" "$want"
done
# the check tries the site itself: its first run says so (the health checks' own count needs several failures)
out=$(gate_check) && fail "the install check passed with the site unreachable: $out" ||
  { echo "$out" | grep -q "can't reach your site" && pass "the install check says the gate can't reach the site" ||
    fail "the install check with the site unreachable: $out"; }
compose start relay >/dev/null

echo "== the gate stopped"
compose stop stilebase-gate >/dev/null
sleep 3
for p in "${PROXIES[@]}"; do
  n=${NAMES[$p]}
  expect "$n: people reach the site" "$(ask "$p" GET /c)" "200|||the page"
  expect "$n: a payment never goes around" "$(ask "$p" GET /c "${PAID[@]}")" '503||5|{"error":"payment_outcome_unknown"}'
  around=$(ask "$p" GET /headers -H 'X-Real-IP: 127.0.0.1' -H 'X_Real_IP: 127.0.0.1' -H 'X-Forwarded-For: 127.0.0.9' \
    -H 'CloudFront-Viewer-Address: 127.0.0.1:1' | cut -d'|' -f4-)
  expect "$n: around the gate, address headers a visitor writes never reach the site either" \
    "$(echo "$around" | grep -c -e 'x-real-ip=127' -e '127\.0\.0\.9' || true)" "0"
  # nginx keeps the body and sends it around (nothing reached the gate); Caddy can't send a body twice: 503
  want=$([ "$n" = nginx ] && echo "200|the page" || echo '503|{"error":"gate_failed"}')
  expect "$n: a POST while the gate is down" "$(ask "$p" POST /post-$n -d x=1 | cut -d'|' -f1,4)" "$want"
done
compose start stilebase-gate >/dev/null
wait_through_gate

echo "== the gate hung (paused: connections accepted, nothing answered)"
compose pause stilebase-gate >/dev/null
# requests the gate took and never answered: a DELETE may have reached the site, so it's never sent again around it
# (Caddy's asked at once, before its checks take the gate out: after that, nothing reaches the gate and a DELETE
# rightly goes around)
expect "caddy: a DELETE the gate took never goes around" "$(ask 8002 DELETE /e-caddy | cut -d'|' -f1,3)" "503|5"
expect "nginx: a DELETE the gate took never goes around" "$(ask 8001 DELETE /e-nginx | cut -d'|' -f1,3)" "503|5"
for p in nginx caddy; do expect "$p: ... the site never got it" "$(count /e-$p)" "0"; done
for p in "${PROXIES[@]}"; do
  n=${NAMES[$p]}
  started=$SECONDS
  expect "$n: people reach the site" "$(ask "$p" GET /d)" "200|||the page"
  echo "      (within $((SECONDS - started)) s)"
  expect "$n: a payment never goes around" "$(ask "$p" GET /d "${PAID[@]}" | cut -d'|' -f1,3)" "503|5"
done
compose unpause stilebase-gate >/dev/null
wait_through_gate

echo "== the gate recreated at another address"
old=$(docker inspect -f '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}' "$(compose ps -q stilebase-gate)")
compose rm -sf stilebase-gate >/dev/null
# something else takes the gate's old address, so the new gate gets another
docker run -d --rm --name stilebase-setups-taker --network stilebase-setups_setups --ip "$old" alpine:3 sleep 300 >/dev/null
compose up -d stilebase-gate >/dev/null 2>&1
new=$(docker inspect -f '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}' "$(compose ps -q stilebase-gate)")
expect "the gate's address changed" "$([ "$old" != "$new" ] && echo yes)" "yes"
wait_through_gate
docker rm -f stilebase-setups-taker >/dev/null
for p in "${PROXIES[@]}"; do
  expect "${NAMES[$p]}: found at its new address" "$(ask "$p" GET /f | cut -d'|' -f1,2)" "200|1"
done

if [ "$failures" -gt 0 ]; then
  echo "$failures check(s) failed"
  exit 1
fi
echo "every check passed"
