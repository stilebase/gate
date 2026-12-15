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
docker run --rm nginx:1.29.4-alpine cat /etc/nginx/nginx.conf |
  sed 's/^worker_processes .*/worker_processes 16;\nworker_rlimit_nofile 65536;/; s/worker_connections .*/worker_connections 16384;/' \
    >out/load-nginx-main.conf
grep -q 'worker_processes 16' out/load-nginx-main.conf

cleanup() {
  if [ "$failures" -gt 0 ]; then compose logs --tail 40 stilebase-gate stilebase-gate-2 nginx caddy || true; fi
  compose --profile two --profile load down -v --remove-orphans >/dev/null 2>&1 || true
}
trap cleanup EXIT

# a gate (re)started with: memory, open-files limit
gate_runs=0
# gate MEMORY HARD-LIMIT [SOFT-LIMIT [OPEN_FILES]]   (MEMORY 0: no memory limit)
gate() {
  # the last gate's log kept, to look into a failure
  local last
  last=$(compose ps -aq stilebase-gate 2>/dev/null)
  [ -n "$last" ] && docker logs "$last" >"out/gate-$gate_runs.log" 2>&1
  gate_runs=$((gate_runs + 1))
  export GATE_MEM=$1 GATE_NOFILE=$2 GATE_NOFILE_SOFT=${3:-1024} GATE_OPEN_FILES=${4:-}
  compose up -d --quiet-pull --force-recreate stilebase-gate >/dev/null 2>&1
  compose up -d --quiet-pull stilebase app nginx caddy >/dev/null 2>&1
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

echo "== steady, ${STEADY_SECONDS} s"
gate 512m 1048576 # 563 requests at once
control "delay_ms=50&reset=1"
load --target nginx:80 --concurrency 16 --seconds "$STEADY_SECONDS" --health stilebase-gate:8081 --tag sn >out/steady-nginx.json &
caddy_steady=$(load --target caddy:80 --concurrency 16 --seconds "$STEADY_SECONDS" --tag sc)
wait
nginx_steady=$(cat out/steady-nginx.json)
check "nginx: every request asked about, health always ok" "$nginx_steady" "$ONLY_ASKED"
check "caddy: every request asked about" "$caddy_steady" 'set(d["totals"]) == {"asked"}'

echo "== a burst (384 at once, Stilebase answering in 200 ms), 30 s, then back"
control "delay_ms=200"
(sleep 15 && docker stats --no-stream --format '{{.MemUsage}}' "$(compose ps -q stilebase-gate)" >out/mem.txt) &
load --target nginx:80 --concurrency 192 --seconds 30 --health stilebase-gate:8081 --tag bn >out/burst-nginx.json &
burst_caddy=$(load --target caddy:80 --concurrency 192 --seconds 30 --tag bc)
wait
burst_nginx=$(cat out/burst-nginx.json)
echo "      (the gate's memory mid-burst: $(cat out/mem.txt))"
check "nginx: every request asked about, none around the gate, health always ok" "$burst_nginx" "$ONLY_ASKED"
check "caddy: every request asked about, none around the gate" "$burst_caddy" 'set(d["totals"]) == {"asked"}'
check "... none kept waiting (the gate never makes a request wait)" "$burst_caddy" 'd["p99_s"] < 2'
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

echo "== 1,000 requests at once from one client"
gate 2g 1048576 # a fresh gate (the hang above left its breaker open), its ceiling (2,406) past 1,500 at once
control "delay_ms=200&hang=0"
many=$(load --target nginx:80 --concurrency 1000 --seconds 10 --tag mnginx)
# a burst of new connections can overflow the gate's listen queue (1,024, as on 0.1.1): those retried past nginx's
# proxy_connect_timeout (Caddy's dial_timeout) go around it (measured: about 1%); more gates are the answer to spikes
echo "      (nginx, 1,000 at once: $(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["totals"])' "$many"))"
check "nginx: asked about, under 2% around (its listen queue on a burst)" "$many" \
  'set(d["totals"]) <= {"asked", "around"} and d["totals"].get("around", 0) < d["requests"] / 50'
many=$(load --target caddy:80 --concurrency 1500 --seconds 10 --tag mcaddy)
echo "      (caddy, 1,500 at once: $(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["totals"])' "$many"))"
check "caddy, 1,500 at once: asked about, under 2% around (its listen queue on a burst)" "$many" \
  'set(d["totals"]) <= {"asked", "around"} and d["totals"].get("around", 0) < d["requests"] / 50'
gate_survived stilebase-gate

echo "== 1,000 WebSockets held open beside the traffic"
control "delay_ms=50"
load --target caddy:80 --hold 1000 --path /ws --read-rate 64 --seconds 20 >out/ws.json &
sleep 6
beside=$(load --target caddy:80 --concurrency 32 --seconds 10 --health stilebase-gate:8081 --tag ws)
wait
check "1,000 WebSockets switched and held" "$(cat out/ws.json)" 'd.get("answered") == 1000 and not d.get("ended") and not d.get("failed")'
check "every other request asked about at once, health always ok" "$beside" "$ONLY_ASKED and d['p99_s'] < 1"
gate_survived stilebase-gate

echo "== live-update streams and slow uploads beside the traffic"
control "delay_ms=50"
held=$(load --target caddy:80 --concurrency 32 --seconds 15 --streams 200 --slow 200 --health stilebase-gate:8081 --tag held)
check "200 streams and 200 slow uploads held open" "$held" 'd["held"].get("streaming") == 200 and d["held"].get("uploading") == 200'
check "every other request asked about at once, health always ok" "$held" "$ONLY_ASKED and d['p99_s'] < 1"
gate_survived stilebase-gate

echo "== a second gate added under load"
gate 256m 1048576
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

echo "== a flood past the ceiling (a 96 MiB gate: 64 requests at once), 2,000 at once"
compose --profile two rm -sf stilebase-gate-2 >/dev/null 2>&1
gate 96m 1048576
control "delay_ms=200"
log=$(docker logs "$(compose ps -q stilebase-gate)" 2>&1)
echo "$log" | grep -Eq 'memory holds .* requests=64( |$)' && pass "the ceiling: 64 requests at once" || fail "its start: $(echo "$log" | grep -i requests)"
echo "$log" | grep -q 'memory holds few requests' && pass "... and the warning that its memory is small" || fail "no warning of small memory"
flood=$(load --target caddy:80 --concurrency 2000 --seconds 15 --tag flood)
echo "      (past the ceiling, as on 0.1.1: $(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["totals"])' "$flood"))"
check "every answer asked about, passed, or around the gate: nothing broken" "$flood" \
  'set(d["totals"]) <= {"asked", "unasked", "around"} and d["totals"].get("asked", 0) > 0'
id=$(compose ps -aq stilebase-gate)
[ "$(docker inspect -f '{{.State.OOMKilled}}|{{.RestartCount}}' "$id")" = "false|0" ] &&
  pass "the gate never killed for its memory, never restarted" || fail "$(docker inspect -f 'OOMKilled={{.State.OOMKilled}} restarts={{.RestartCount}}' "$id")"
control "delay_ms=50"
after=$(load --target caddy:80 --concurrency 8 --seconds 5 --tag after-flood)
check "after the flood: asked about again at once" "$after" 'set(d["totals"]) == {"asked"} and d["p99_s"] < 1'

echo "== a runtime's soft limit of 1,048,576 under a 256 MiB limit: lowered to the memory's, 1,000 slow readers"
gate 256m 1048576 1048576
control "delay_ms=0"
log=$(docker logs "$(compose ps -q stilebase-gate)" 2>&1)
echo "$log" | grep -Eq 'open_files=2432 requests=256( |$)' && pass "lowered: 2,432 files, 256 requests at once" ||
  fail "its start: $(echo "$log" | grep -i 'open' | head -3)"
# straight at the gate, a 1 MB page each never read: the most a request holds (ci/setups/measure.sh)
slow=$(load --target stilebase-gate:8080 --hold 1000 --path /big --read-rate 0 --seconds 20)
echo "      (1,000 slow readers at a 256-request gate: $slow)"
id=$(compose ps -aq stilebase-gate)
[ "$(docker inspect -f '{{.State.OOMKilled}}|{{.RestartCount}}' "$id")" = "false|0" ] &&
  pass "the gate never killed for its memory, never restarted" || fail "$(docker inspect -f 'OOMKilled={{.State.OOMKilled}} restarts={{.RestartCount}}' "$id")"
after=$(load --target caddy:80 --concurrency 8 --seconds 5 --tag after-slow)
check "after them: asked about again at once" "$after" 'set(d["totals"]) == {"asked"} and d["p99_s"] < 1'

echo "== without a memory limit, a soft limit set higher: kept"
gate 0 1048576 1048576
docker logs "$(compose ps -q stilebase-gate)" 2>&1 | grep -q 'open_files=1048576' && pass "kept at 1,048,576" ||
  fail "its start: $(docker logs "$(compose ps -q stilebase-gate)" 2>&1 | grep -i 'open' | head -3)"

echo "== STILEBASE_OPEN_FILES: the owner's number"
gate 256m 1048576 1024 5000
docker logs "$(compose ps -q stilebase-gate)" 2>&1 | grep -Eq 'STILEBASE_OPEN_FILES.* open_files=5000( |$)' && pass "5,000 open files, as set" ||
  fail "its start: $(docker logs "$(compose ps -q stilebase-gate)" 2>&1 | grep -i 'open' | head -3)"

echo "== a hard open-files limit of 1,024: the warning at start"
gate 256m 1024
if docker logs "$(compose ps -q stilebase-gate)" 2>&1 | grep -q 'holds fewer requests at once than the memory would'; then
  pass "the gate warns that its open-files limit is low"
else
  fail "no warning: $(docker logs "$(compose ps -q stilebase-gate)" 2>&1 | grep -i 'open' | head -3)"
fi

if [ "$failures" -gt 0 ]; then
  echo "$failures check(s) failed"
  exit 1
fi
echo "every load case passed"
