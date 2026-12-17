#!/bin/bash
# The instance script's cases, inside an Amazon Linux 2023 container (run.sh): its boot, health reporter and
# termination watcher against stand-ins for AWS, the metadata service, the releases and systemd, and the real gate.
set -uo pipefail
export PATH=/test/bin:$PATH
SCRIPT=/instance/gate-instance.sh
failures=0
pass() { echo "ok:   $1"; }
fail() { echo "FAIL: $1"; failures=$((failures + 1)); }
expect() { [ "$2" = "$3" ] && pass "$1" || fail "$1: got [$2], want [$3]"; }
calls() { grep -c -e "$1" /work/calls.log || true; }

dnf install -y -q shadow-utils procps-ng findutils systemd >/dev/null 2>&1 || { echo "can't install the test's tools"; exit 2; }
mkdir -p /work/releases/v9.9.9 /etc/stilebase-gate
arch=$(uname -m)
cp /gate/stilebase-gate "/work/releases/v9.9.9/stilebase-gate-9.9.9-linux-$arch"
sha=$(sha256sum /gate/stilebase-gate | cut -d' ' -f1)
echo InService >/work/target-lifecycle-state
python3 /test/fake.py /work &
sleep 1

stack() { # sha [extra line]
  cat >/etc/stilebase-gate/stack.env <<STACK
# written by the stack
GATE_VERSION=9.9.9
GATE_SHA256=$1
AWS_REGION=eu-west-1
TERMINATE_HOOK=gate-terminate
CFN_STACK=gate-stack
CFN_RESOURCE=Gates
METRICS_NAMESPACE=Stilebase/Gate
TARGET_GROUP_ARN=arn:aws:elasticloadbalancing:eu-west-1:111122223333:targetgroup/gate/0123456789abcdef
LAUNCH_HOOK=${LAUNCH_HOOK-gate-launch}
KEY_SECRET_ARN=arn:aws:secretsmanager:eu-west-1:111122223333:secret:gate-key-AbCdEf
ORIGIN_SECRET_ARN=arn:aws:secretsmanager:us-east-1:111122223333:secret:gate-origin-AbCdEf
UPSTREAM=http://127.0.0.1:9
API_URL=http://127.0.0.1:9
RELEASES_URL=http://127.0.0.1:8099/releases
IMDS_URL=http://127.0.0.1:8099
${2:-}
STACK
  : >/work/calls.log
  # each case a new instance: no group remembered from the last
  rm -f /var/lib/stilebase-gate/group
}

echo "== a setting with a character it can't have"
stack "$sha" 'DOMAIN=shop.example.com"; touch /tmp/ran'
$SCRIPT boot 2>/work/out.txt && fail "booted with a quote in a setting" || pass "refused before anything"
expect "... nothing called" "$(wc -l </work/calls.log | tr -d ' ')" "0"
expect "... said why" "$(grep -c "DOMAIN has characters" /work/out.txt)" "1"
stack "$sha" 'SOMETHING=else'
$SCRIPT boot 2>/dev/null && fail "booted with an unknown setting" || pass "an unknown setting refused"

echo "== a binary that doesn't match its SHA-256"
stack "$(printf '0%.0s' {1..64})"
$SCRIPT boot 2>/work/out.txt && fail "booted a binary that doesn't match" || pass "refused"
expect "... not installed" "$([ -e /usr/local/bin/stilebase-gate ] && echo yes || echo no)" "no"
expect "... the launch abandoned" "$(calls 'complete-lifecycle-action.*gate-launch.*ABANDON')" "1"
expect "... in the group looked up" "$(calls 'complete-lifecycle-action --auto-scaling-group-name gate-asg .*ABANDON')" "1"
expect "... its termination handled all the same: the timers enabled first" \
  "$(calls 'enable --now stilebase-gate-on-terminate.timer')" "1"
expect "... CloudFormation's FAILURE: every replacement would fail too, so the update rolls back at once" \
  "$(calls 'signal-resource.*--unique-id i-0123456789abcdef0 --status FAILURE')" "1"
expect "... said why" "$(grep -c "doesn't match the stack's checksum: every new gate would fail" /work/out.txt)" "1"
stack "$(printf '0%.0s' {1..64})"
echo UPDATE_COMPLETE >/work/stack-status
$SCRIPT boot 2>/dev/null && fail "booted a binary that doesn't match" || pass "the same on a scale-out (no update)"
expect "... no signal: nothing waits for one" "$(calls 'signal-resource')" "0"
rm -f /work/stack-status

echo "== no SHA-256 given"
stack ""
$SCRIPT boot 2>/work/out.txt && fail "booted without a SHA-256" || pass "refused"
expect "... said" "$(grep -c "GATE_SHA256 is missing" /work/out.txt)" "1"

echo "== a secret read throttled once"
stack "$sha"
echo 1 >/work/fail-secret
$SCRIPT boot 2>/work/out.txt && pass "read again: booted" || fail "a throttled read: $(cat /work/out.txt)"
systemctl stop stilebase-gate.service
rm -f /var/lib/stilebase-gate/launched /etc/stilebase-gate/gate.env /work/fail-secret

echo "== a secret that can't be read"
stack "$sha" "UPSTREAM_HEADERS_SECRET_ARN=arn:aws:secretsmanager:eu-west-1:111122223333:secret:headers-unreadable"
$SCRIPT boot 2>/dev/null && fail "booted without the upstream headers" || pass "the upstream headers unread: no boot"
expect "... the launch abandoned" "$(calls 'gate-launch.*ABANDON')" "1"
expect "... no settings written" "$([ -e /etc/stilebase-gate/gate.env ] && echo written || echo none)" "none"

echo "== not in an auto scaling group"
stack "$sha"
touch /work/no-group
$SCRIPT boot 2>/work/out.txt && fail "booted outside a group" || pass "no group: no boot"
expect "... said" "$(grep -c "not in an auto scaling group" /work/out.txt)" "1"
expect "... reported unhealthy (no group to abandon the launch in)" "$(calls 'set-instance-health.*Unhealthy')" "1"
expect "... never CloudFormation's FAILURE" "$(calls 'signal-resource')" "0"
rm -f /work/no-group

echo "== a setting missing"
stack "$sha"
sed -i '/^KEY_SECRET_ARN=/d' /etc/stilebase-gate/stack.env
$SCRIPT boot 2>/dev/null && fail "booted without the key's secret" || pass "no key secret: no boot"
expect "... the launch abandoned" "$(calls 'gate-launch.*ABANDON')" "1"

echo "== a failed boot without a launch hook"
LAUNCH_HOOK="" stack "$(printf '0%.0s' {1..64})"
$SCRIPT boot 2>/dev/null && fail "booted a binary that doesn't match" || pass "refused"
expect "... the instance reported unhealthy, grace period or not" \
  "$(calls 'set-instance-health.*Unhealthy.*--no-should-respect-grace-period')" "1"

echo "== one origin secret, or three"
one="$(printf 'a%.0s' {1..40})"
echo "$one" >/work/origin-secret
stack "$sha"
BOOT_LIMIT=60 $SCRIPT boot 2>/work/out.txt && pass "one secret: booted" || fail "one secret: $(cat /work/out.txt)"
expect "... in the settings" "$(grep -c "^STILEBASE_ORIGIN_SECRETS=$one$" /etc/stilebase-gate/gate.env)" "1"
systemctl stop stilebase-gate.service
rm -f /var/lib/stilebase-gate/launched
echo "$one,$one,$one" >/work/origin-secret
stack "$sha"
$SCRIPT boot 2>/work/out.txt && fail "three secrets: booted" || pass "three secrets: refused"
expect "... said why" "$(grep -c "one or two secrets" /work/out.txt)" "1"
rm -f /work/origin-secret

echo "== the load balancer never counts the gate healthy"
stack "$sha"
echo unhealthy >/work/target-health
BOOT_LIMIT=40 $SCRIPT boot 2>/work/out.txt && pass "the gate is up all the same" || fail "boot: $(cat /work/out.txt)"
expect "... no signal: an update rolls back" "$(calls signal-resource)" "0"
expect "... said" "$(grep -c "didn't count the gate healthy" /work/out.txt)" "1"
rm -f /work/target-health /var/lib/stilebase-gate/launched /etc/stilebase-gate/gate.env
systemctl stop stilebase-gate.service

echo "== a gate the stack isn't waiting for"
stack "$sha"
echo 6 >/work/instance-version
$SCRIPT boot 2>/work/out.txt && pass "launched before the update: up" || fail "boot: $(cat /work/out.txt)"
expect "... no signal" "$(calls signal-resource)" "0"
rm -f /work/instance-version /var/lib/stilebase-gate/launched /etc/stilebase-gate/gate.env
systemctl stop stilebase-gate.service
stack "$sha"
echo UPDATE_COMPLETE >/work/stack-status
$SCRIPT boot 2>/dev/null && pass "a scale-out, no update: up" || fail "a scale-out"
expect "... no signal" "$(calls signal-resource)" "0"
rm -f /work/stack-status /var/lib/stilebase-gate/launched /etc/stilebase-gate/gate.env
systemctl stop stilebase-gate.service
stack "$sha"
echo UPDATE_ROLLBACK_IN_PROGRESS >/work/stack-status
$SCRIPT boot 2>/dev/null && pass "a rollback's gate: up" || fail "a rollback's gate"
expect "... SUCCESS: the rollback waits for it too" "$(calls 'signal-resource.*--status SUCCESS')" "1"
rm -f /var/lib/stilebase-gate/launched /etc/stilebase-gate/gate.env
systemctl stop stilebase-gate.service
stack "$(printf '0%.0s' {1..64})"
$SCRIPT boot 2>/dev/null && fail "a rollback's gate that can't match booted" || pass "a rollback's gate that can't match: refused"
expect "... never FAILURE (a rollback that fails is stuck)" "$(calls 'signal-resource')" "0"
rm -f /work/stack-status

echo "== the launch hook's answer lost"
stack "$sha"
echo 3 >/work/fail-complete
$SCRIPT boot 2>/work/out.txt && pass "a gate that's up isn't failed for it" || fail "the boot failed: $(cat /work/out.txt)"
expect "... said" "$(grep -c "completion failed" /work/out.txt)" "1"
expect "... the reporter watches all the same" "$([ -e /var/lib/stilebase-gate/launched ] && echo yes)" "yes"
expect "... and the instance is never given back" "$(grep -c -e 'gate-launch.*ABANDON' -e set-instance-health /work/calls.log)" "0"
rm -f /var/lib/stilebase-gate/launched /work/fail-complete
systemctl stop stilebase-gate.service

echo "== boot"
stack "$sha" "DOMAIN=shop.example.com
UPSTREAM_HEADERS_SECRET_ARN=arn:aws:secretsmanager:eu-west-1:111122223333:secret:gate-headers-AbCdEf"
if $SCRIPT boot 2>/work/out.txt; then pass "booted"; else fail "boot: $(cat /work/out.txt)"; fi
expect "the binary installed" "$(sha256sum /usr/local/bin/stilebase-gate | cut -d' ' -f1)" "$sha"
expect "the gate answers its checks" "$(curl -s -o /dev/null -w '%{http_code}' http://127.0.0.1:8081/healthz)" "200"
expect "the launch completed" "$(calls 'complete-lifecycle-action --auto-scaling-group-name gate-asg .*gate-launch.*CONTINUE')" "1"
expect "CloudFormation signalled" "$(calls 'signal-resource.*--status SUCCESS') $(calls 'signal-resource.*FAILURE')" "1 0"
expect "... once the load balancer counted the gate healthy" \
  "$(grep -e describe-target-health -e signal-resource /work/calls.log | cut -d' ' -f1,2 | tr '\n' '|')" \
  "elbv2 describe-target-health|cloudformation signal-resource|"
env=/etc/stilebase-gate/gate.env
expect "each secret read in its own region" "$(grep -c 'get-secret-value --region us-east-1 .*gate-origin' /work/calls.log) $(grep -c 'get-secret-value --region eu-west-1 .*gate-headers' /work/calls.log)" "1 1"
expect "the upstream headers in their file, for the gate only" \
  "$(cat /etc/stilebase-gate/upstream-headers) $(stat -c '%a %G' /etc/stilebase-gate/upstream-headers)" \
  "X-Origin-Auth: s3cret 640 stilebase-gate"
expect "the settings readable by root only" "$(stat -c %a $env)" "600"
expect "... the origin secrets from their secret" "$(grep -c "^STILEBASE_ORIGIN_SECRETS=a\{40\},b\{40\}$" $env)" "1"
expect "... behind CloudFront" "$(grep -c -e '^STILEBASE_IP_HEADER=CloudFront-Viewer-Address$' -e '^STILEBASE_DRAIN_IDLE_S=65$' -e '^STILEBASE_WATCHDOG_EXIT=1$' -e '^STILEBASE_DOMAIN=shop.example.com$' $env)" "4"
expect "... the key read by the gate from its secret, never written here" "$(grep -c '^STILEBASE_KEY_SECRET_ARN=arn:' $env) $(grep -c '^STILEBASE_KEY=' $env)" "1 0"
memory=$(awk '/^MemTotal:/ { printf "%d", $2 * 1024 * 3 / 4 }' /proc/meminfo)
unit=/etc/systemd/system/stilebase-gate.service
expect "the unit: three quarters of the memory" "$(grep -c "^MemoryMax=$memory$" $unit)" "1"
expect "... the open files raised by the gate to what that holds" "$(grep -c '^LimitNOFILE=1024:524288$' $unit)" "1"
expect "... the stop long enough for the drain" "$(grep -c '^TimeoutStopSec=165$' $unit)" "1"
expect "... a quarter of it for held paid answers" "$(grep -c "^STILEBASE_HOLD_BUDGET_BYTES=$((memory / 4))$" $env)" "1"
expect "the timers written" "$(find /etc/systemd/system -name 'stilebase-gate-*.timer' | wc -l)" "3"
expect "the script kept for them" "$(sha256sum <$SCRIPT)" "$(sha256sum </usr/local/sbin/stilebase-gate-instance)"

out=$(SYSTEMD_LOG_LEVEL=warning /usr/bin/systemd-analyze verify /etc/systemd/system/stilebase-gate*.service \
  /etc/systemd/system/stilebase-gate*.timer 2>&1)
expect "systemd accepts the units" "$out" ""

echo "== the metrics"
: >/work/calls.log
touch /work/fail-metrics
/usr/local/sbin/stilebase-gate-instance publish-metrics 2>/dev/null && fail "a failed send, unsaid" || pass "a failed send: said"
expect "... tried 3 times" "$(calls put-metric-data)" "3"
expect "... its increase kept for the next" "$([ -e /run/stilebase-gate/counters ] && echo advanced || echo kept)" "kept"
rm -f /work/fail-metrics
: >/work/calls.log
/usr/local/sbin/stilebase-gate-instance publish-metrics 2>/work/out.txt || fail "publish-metrics: $(cat /work/out.txt)"
sent=$(grep 'put-metric-data' /work/calls.log)
expect "to the stack's namespace, by group" "$(grep -c -- '--namespace Stilebase/Gate .*"Value":"gate-asg"' <<<"$sent")" "1"
expect "... the load, a share of the ceiling, and both counters" \
  "$(grep -o '"MetricName":"[A-Za-z]*"' <<<"$sent" | tr '\n' ' ')" \
  '"MetricName":"Load" "MetricName":"Undecided" "MetricName":"InternalFailures" '
/usr/local/sbin/stilebase-gate-instance publish-metrics 2>/dev/null
expect "... the counters' increase each time" "$(grep put-metric-data /work/calls.log | tail -1 | grep -o '"MetricName":"Undecided","Unit":"Count","Value":0')" '"MetricName":"Undecided","Unit":"Count","Value":0'

echo "== the health reporter, after a reboot (what /run held is gone)"
rm -rf /run/stilebase-gate
: >/work/calls.log
/usr/local/sbin/stilebase-gate-instance report-health 2>/dev/null
expect "a gate that answers: nothing reported" "$(calls set-instance-health)" "0"
kill -STOP "$(cat /work/gate.pid)"
for _ in 1 2 3 4 5; do /usr/local/sbin/stilebase-gate-instance report-health 2>/dev/null; done
expect "a hung gate: not after 5 checks" "$(calls set-instance-health)" "0"
/usr/local/sbin/stilebase-gate-instance report-health 2>/dev/null
expect "... unhealthy after 6 (a minute), grace period or not" \
  "$(calls 'set-instance-health.*Unhealthy.*--no-should-respect-grace-period')" "1"
/usr/local/sbin/stilebase-gate-instance report-health 2>/dev/null
expect "... reported once" "$(calls set-instance-health)" "1"
kill -CONT "$(cat /work/gate.pid)"
rm -f /run/stilebase-gate/reported /run/stilebase-gate/failures

echo "== termination"
: >/work/calls.log
/usr/local/sbin/stilebase-gate-instance on-terminate
expect "in service: nothing" "$(wc -l </work/calls.log | tr -d ' ')" "0"
echo Terminated >/work/target-lifecycle-state
echo 3 >/work/fail-complete
/usr/local/sbin/stilebase-gate-instance on-terminate 2>/dev/null && fail "the hook's completion failed, unsaid" ||
  pass "the hook's completion failed 3 times: said"
expect "... tried again at the next run" "$(/usr/local/sbin/stilebase-gate-instance on-terminate 2>/dev/null; calls 'gate-terminate.*CONTINUE')" "4"
expect "terminated: the gate stopped" "$(kill -0 "$(cat /work/gate.pid)" 2>/dev/null && echo running || echo stopped)" "stopped"
expect "... then the hook completed" "$(grep -e 'stop stilebase-gate' -e 'gate-terminate.*CONTINUE' /work/calls.log | head -2 | cut -c1-20 | tr '\n' '|')" "systemctl stop stile|autoscaling complete|"
/usr/local/sbin/stilebase-gate-instance on-terminate 2>/dev/null
expect "... then no more" "$(calls 'gate-terminate.*CONTINUE')" "4"
/usr/local/sbin/stilebase-gate-instance report-health 2>/dev/null
expect "a stopped gate while terminating isn't reported" "$(calls set-instance-health)" "0"

echo
if [ "$failures" -gt 0 ]; then
  echo "$failures check(s) failed"
  exit 1
fi
echo "every check passed"
