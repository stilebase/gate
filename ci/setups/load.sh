#!/usr/bin/env bash
# The load cases (docs/plans/connections.md, "Proof"): nginx and Caddy as examples/ shows them (with a second gate and
# least-connections balancing, README "Running more than one gate") in front of the real image, the fake Stilebase
# slowed or hung on purpose, and agents' requests by the hundred. Every answer is sorted by where it came from
# (loader.py): asked about, passed unasked through the gate, or sent around it.
#
# Usage: ci/setups/load.sh   (GATE_IMAGE: the image, stilebase-gate by default; STEADY_SECONDS: the steady case's
# length, 20 by default: 300 by hand before a release)
set -euo pipefail
cd "$(dirname "$0")"

STEADY_SECONDS=${STEADY_SECONDS:-20}
compose() { docker compose -f compose.yml -f load.compose.yml "$@"; }
failures=0
fail() { echo "FAIL: $*"; failures=$((failures + 1)); }
pass() { echo "ok:   $*"; }
# check NAME JSON PYTHON-EXPRESSION (of d, the loader's answer): passes when it's true
check() {
  if python3 -c 'import json,sys; d=json.loads(sys.argv[1]); sys.exit(0 if eval(sys.argv[2]) else 1)' "$2" "$3"; then
    pass "$1"
  else
    fail "$1: $(python3 -c 'import json,sys; d=json.loads(sys.argv[1]); d.pop("seconds",None); print(json.dumps(d))' "$2")"
  fi
}
ONLY_ASKED='set(d["totals"]) == {"asked"} and d["health"].get("failing", 0) == 0'
control() { curl -s "http://127.0.0.1:9000/control?$1" >/dev/null; }
load() { compose run --rm -T loader python -u /loader.py "$@"; }

# the examples, each with the second gate and least-connections balancing
mkdir -p out
perl -0pe 's/(upstream stilebase_gate \{\n)/$1    least_conn;\n/; s/(    server stilebase-gate:8080 resolve max_fails=0;\n)/$1    server stilebase-gate-2:8080 resolve max_fails=0;\n/' \
  ../../examples/nginx/stilebase-gate.conf >out/load-nginx.conf
perl -pe 's/reverse_proxy stilebase-gate:8080 \{/reverse_proxy stilebase-gate:8080 stilebase-gate-2:8080 {\n\t\t\tlb_policy least_conn/' \
  ../../examples/caddy/Caddyfile >out/load-Caddyfile
grep -q stilebase-gate-2 out/load-nginx.conf && grep -q least_conn out/load-Caddyfile

cleanup() {
  if [ "$failures" -gt 0 ]; then compose logs --tail 40 stilebase-gate stilebase-gate-2 nginx caddy || true; fi
  compose --profile two --profile load down -v --remove-orphans >/dev/null 2>&1 || true
}
trap cleanup EXIT

# a gate (re)started with: cap (empty: sized to the memory), memory, open-files limit
gate() {
  export GATE_CAP=$1 GATE_MEM=$2 GATE_NOFILE=$3
  compose up -d --quiet-pull --force-recreate stilebase-gate >/dev/null 2>&1
  compose up -d --quiet-pull stilebase app relay nginx caddy >/dev/null 2>&1
  for _ in $(seq 1 60); do
    if [ "$(curl -s -o /dev/null -w '%{http_code}' http://127.0.0.1:8001/pay-ready)" = 402 ] &&
      [ "$(curl -s -o /dev/null -w '%{http_code}' http://127.0.0.1:8002/pay-ready)" = 402 ]; then
      return 0
    fi
    sleep 1
  done
  fail "the gate never answered behind both proxies"
  exit 1
}
# the gate never killed or restarted, and nothing in its log says it ran out of anything
gate_survived() {
  local id
  id=$(compose ps -aq "$1")
  [ "$(docker inspect -f '{{.State.OOMKilled}}|{{.RestartCount}}' "$id")" = "false|0" ] && pass "$1: never killed or restarted" ||
    fail "$1: $(docker inspect -f 'OOMKilled={{.State.OOMKilled}} restarts={{.RestartCount}}' "$id")"
  if docker logs "$id" 2>&1 | grep -Eqi 'too many open files|EMFILE|panicked'; then
    fail "$1: its log: $(docker logs "$id" 2>&1 | grep -Ei 'too many open files|EMFILE|panicked' | head -3)"
  else
    pass "$1: no file or panic errors in its log"
  fi
}

echo "== steady, below the cap (64), ${STEADY_SECONDS} s"
gate 64 256m 1048576
control "delay_ms=50&reset=1"
load --target nginx:80 --concurrency 16 --seconds "$STEADY_SECONDS" --health stilebase-gate:8081 --tag sn >out/steady-nginx.json &
caddy_steady=$(load --target caddy:80 --concurrency 16 --seconds "$STEADY_SECONDS" --tag sc)
wait
nginx_steady=$(cat out/steady-nginx.json)
check "nginx: every request asked about, health always ok" "$nginx_steady" "$ONLY_ASKED"
check "caddy: every request asked about" "$caddy_steady" 'set(d["totals"]) == {"asked"}'

echo "== a burst to 3x the cap (384 at once on 128 turns), 30 s, then back"
# the proxies' idle pools (nginx: 16 a worker; Caddy's) beside the burst, within the gate's 512 connections
gate 128 256m 1048576
control "delay_ms=200"
(sleep 15 && docker stats --no-stream --format '{{.MemUsage}}' "$(compose ps -q stilebase-gate)" >out/mem.txt) &
load --target nginx:80 --concurrency 192 --seconds 30 --health stilebase-gate:8081 --tag bn >out/burst-nginx.json &
burst_caddy=$(load --target caddy:80 --concurrency 192 --seconds 30 --tag bc)
wait
burst_nginx=$(cat out/burst-nginx.json)
echo "      (the gate's memory mid-burst: $(cat out/mem.txt))"
check "nginx: every request asked about, none around the gate, health always ok" "$burst_nginx" "$ONLY_ASKED"
check "caddy: every request asked about, none around the gate" "$burst_caddy" 'set(d["totals"]) == {"asked"}'
check "... the requests past the cap waited their turn, within seconds" "$burst_caddy" '0.3 < d["p99_s"] < 5'
after=$(load --target caddy:80 --concurrency 8 --seconds 5 --health stilebase-gate:8081 --tag ba)
check "after the burst: asked at once again, health ok" "$after" "$ONLY_ASKED and d['p99_s'] < 1"
gate_survived stilebase-gate

echo "== Stilebase hangs under load: the breaker opens"
control "delay_ms=50&hang=0"
(sleep 5 && control "hang=1") &
hung=$(load --target caddy:80 --concurrency 32 --seconds 15 --health stilebase-gate:8081 --tag h)
wait
control "hang=0"
check "asked before the hang" "$hung" 'set(d["seconds"]["0"]["kinds"]) == {"asked"}'
check "within 3 s of the hang, every request passes at once (unasked, through the gate)" "$hung" \
  'all(set(v["kinds"]) == {"unasked"} and v["slowest_s"] < 1.2 for s, v in d["seconds"].items() if 9 <= int(s) <= 13)'
check "... none around the gate, no errors, health always ok" "$hung" \
  'set(d["totals"]) <= {"asked", "unasked"} and d["health"].get("failing", 0) == 0'

echo "== 1,000 requests at once from one client (the gate sized to 512 MiB)"
gate "" 512m 1048576
control "delay_ms=200&hang=0"
for proxy in caddy nginx; do
  many=$(load --target $proxy:80 --concurrency 1000 --seconds 10 --tag m$proxy)
  check "$proxy: every one of them asked about" "$many" 'set(d["totals"]) == {"asked"}'
done
gate_survived stilebase-gate

echo "== a second gate added under load"
gate 64 256m 1048576
control "delay_ms=100&reset=1"
load --target nginx:80 --concurrency 32 --seconds 30 --tag an >out/added-nginx.json &
load --target caddy:80 --concurrency 32 --seconds 30 --tag ac >out/added-caddy.json &
sleep 5
compose --profile two up -d --quiet-pull stilebase-gate-2 >/dev/null 2>&1
sleep 12 # nginx re-resolves the name every 10 s; Caddy's checks pass within 2
control "reset=1"
sleep 8
counts=$(curl -s http://127.0.0.1:9000/counts)
wait
second=$(docker inspect -f '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}' "$(compose ps -q stilebase-gate-2)")
check "the second gate takes its share at once (least connections)" "$counts" \
  "d.get('$second', 0) >= 0.3 * sum(d.values())"
check "nginx: every request asked about" "$(cat out/added-nginx.json)" 'set(d["totals"]) == {"asked"}'
check "caddy: every request asked about" "$(cat out/added-caddy.json)" 'set(d["totals"]) == {"asked"}'

echo "== a gate removed under load (SIGTERM, drained)"
load --target nginx:80 --concurrency 32 --seconds 30 --tag rn >out/removed-nginx.json &
load --target caddy:80 --concurrency 32 --seconds 30 --tag rc >out/removed-caddy.json &
sleep 6
compose stop -t 60 stilebase-gate-2 >/dev/null 2>&1
wait
# nginx has no health checks, and Docker keeps a stopping gate's name until it exits: nginx keeps sending it requests
# after its drain, which go around. A real platform takes the gate out first (a Kubernetes Service, an ALB, an upstream
# edited and reloaded: README "Running more than one gate"), which Docker can't. Shown, never a failure.
echo "      (nginx, the gate never taken out first: $(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["totals"])' "$(cat out/removed-nginx.json)"))"
check "caddy (sees the drain in its checks): every request asked about, none lost" "$(cat out/removed-caddy.json)" \
  'set(d["totals"]) == {"asked"}'
gate_survived stilebase-gate

echo "== a hard open-files limit of 1,024 (512 MiB: 1,877 requests wanted)"
compose --profile two rm -sf stilebase-gate-2 >/dev/null 2>&1
gate "" 512m 1024
log=$(docker logs "$(compose ps -q stilebase-gate)" 2>&1)
if echo "$log" | grep -q 'requests=91' && echo "$log" | grep -q 'raise the hard limit'; then
  pass "91 requests at once, and the warning"
else
  fail "its start: $(echo "$log" | grep -i requests)"
fi
control "delay_ms=200"
# 3x its cap, health checked all along (Caddy's every 2 s, and the loader's)
limited=$(load --target caddy:80 --concurrency 273 --seconds 15 --health stilebase-gate:8081 --tag f)
check "every request asked about, health always ok" "$limited" "$ONLY_ASKED"
gate_survived stilebase-gate

if [ "$failures" -gt 0 ]; then
  echo "$failures check(s) failed"
  exit 1
fi
echo "every load case passed"
