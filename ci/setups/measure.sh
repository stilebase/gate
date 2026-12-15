#!/usr/bin/env bash
# The memory a request in flight takes in the gate (docs/plans/0.1.3.md, "Measure"): N requests held open straight at
# the gate (no proxy in front buffering for it), the gate's memory sampled while they're held, its peak less the idle
# gate's, divided by N. By hand, not in CI: the numbers size limits.rs.
#
# Usage: ci/setups/measure.sh [N]   (N: requests held, 500 by default)
set -euo pipefail
cd "$(dirname "$0")"

N=${1:-500}
compose() { docker compose -f compose.yml -f load.compose.yml "$@"; }
control() { curl -s "http://127.0.0.1:9000/control?$1" >/dev/null; }
cleanup() { compose --profile load down -v --remove-orphans >/dev/null 2>&1 || true; }
trap cleanup EXIT

# a large memory limit and open-files limit: nothing here is the ceiling's
export GATE_MEM=4g GATE_NOFILE=1048576 GATE_NOFILE_SOFT=1048576
mkdir -p out
cp ../../examples/nginx/stilebase-gate.conf out/load-nginx.conf
cp ../../examples/caddy/Caddyfile out/load-Caddyfile

mib() { # the gate's memory now, in MiB
  docker stats --no-stream --format '{{.MemUsage}}' "$(compose ps -q stilebase-gate)" | awk '{print $1}' |
    python3 -c 'import sys,re; v=sys.stdin.read().strip(); n=float(re.match(r"[\d.]+",v).group()); u=v[len(re.match(r"[\d.]+",v).group()):]; print(round(n*{"B":1/2**20,"KiB":1/1024,"MiB":1,"GiB":1024}[u],1))'
}

# case NAME PATH PAD_KB READ_RATE DECIDE_MS
case_() {
  compose up -d --force-recreate stilebase-gate >/dev/null 2>&1
  compose up -d stilebase app >/dev/null 2>&1
  for _ in $(seq 1 30); do
    [ "$(curl -s -o /dev/null -w '%{http_code}' http://127.0.0.1:9000/control)" = 200 ] && break
    sleep 1
  done
  control "delay_ms=$5&hang=0"
  sleep 3
  local idle peak=0 now
  idle=$(mib)
  compose run --rm -T loader python -u /loader.py --target stilebase-gate:8080 --hold "$N" --path "$2" \
    --pad-kb "$3" --read-rate "$4" --seconds 25 >out/measure.json &
  local loader=$!
  for _ in $(seq 1 12); do
    sleep 1.5
    now=$(mib)
    peak=$(python3 -c "print(max($peak, $now))")
  done
  wait $loader
  python3 -c "
import json
d = json.load(open('out/measure.json'))
per = ($peak - $idle) * 1024 / $N
print(f'$1: idle {$idle} MiB, peak {$peak} MiB, {per:.0f} KiB a request ({d})')"
}

compose build -q loader 2>/dev/null || true
echo "== $N requests held in the gate"
case_ "a 1 MB page, never read" /big 0 0 0
case_ "a 1 MB page, read 1 KB a second" /big 0 1024 0
case_ "64 KiB of headers, 900 ms decide, page read slowly" /big 64 1024 900
case_ "300 KiB of headers, 900 ms decide, page read slowly" /big 300 1024 900
case_ "60 KiB of headers (the most taken), 900 ms decide, page never read" /big 60 0 900
case_ "a WebSocket, switched and held open" /ws 0 64 0
if [ -z "${GATE_TCP_WMEM:-}" ]; then
  echo "== the same, the gate's TCP buffers capped at 64 KiB (net.ipv4.tcp_wmem/rmem)"
  export GATE_TCP_WMEM="4096 16384 65536" GATE_TCP_RMEM="4096 65536 65536"
  case_ "a 1 MB page, never read" /big 0 0 0
  case_ "64 KiB of headers, 900 ms decide, page read slowly" /big 64 1024 900
  case_ "300 KiB of headers, 900 ms decide, page read slowly" /big 300 1024 900
fi
