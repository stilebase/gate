#!/bin/bash
# The gate on an EC2 instance of the AWS install's auto scaling group (deploy/aws/README.md).
#
#   gate-instance.sh boot            from the instance's user data, once: install the release's binary (its SHA-256
#                                    checked), write the gate's settings and its systemd unit, start it, and complete
#                                    the launch hook (and signal CloudFormation) once its own checks answer
#   gate-instance.sh report-health   every 10 s (a timer): a gate that stops answering its liveness check for a
#                                    minute marks its instance unhealthy, so the group replaces it
#   gate-instance.sh on-terminate    every 5 s (a timer): when the group terminates the instance, stop the gate (it
#                                    drains), then complete the termination hook
#   gate-instance.sh publish-metrics every 60 s (a timer): the gate's load (a share of its ceiling) and its counters,
#                                    to CloudWatch, for scaling and alarms
#
# The settings come from /etc/stilebase-gate/stack.env (the stack writes it; KEY=value lines, no secrets):
#
#   GATE_VERSION         the release (0.2.0)
#   GATE_SHA256          the SHA-256 of that release's binary for this instance's architecture
#   AWS_REGION           the stack's region
#   ASG_NAME             optional: the auto scaling group (looked up from the instance otherwise)
#   LAUNCH_HOOK          the launch lifecycle hook's name (empty: none)
#   TERMINATE_HOOK       the termination lifecycle hook's name (empty: none)
#   KEY_SECRET_ARN       the secret holding the site or install key (the gate reads it itself)
#   ORIGIN_SECRET_ARN    the secret holding the origin secrets CloudFront sends ("current,next")
#   UPSTREAM             the site: https://origin.example.com
#   UPSTREAM_HOST        optional: the Host sent to the site
#   UPSTREAM_TLS_NAME    optional: the name the site's certificate is checked against
#   UPSTREAM_HEADERS_SECRET_ARN  optional: a secret with headers added to every request to the site
#   DOMAIN               optional: the site's domain (with an install key)
#   API_URL              optional: where Stilebase is
#   CFN_STACK            optional: the CloudFormation stack to signal once the gate is up (or the boot failed)
#   CFN_RESOURCE         with CFN_STACK: the group's logical id in it
#   TARGET_GROUP_ARN     optional: the load balancer's target group; CloudFormation's signal waits for it to count
#                        the instance healthy (an update then never has a gate fewer serving)
#   METRICS_NAMESPACE    optional: the CloudWatch namespace the metrics go to (empty: none published)
#   RELEASES_URL         optional: where releases are downloaded from (https://github.com/stilebase/gate/releases/download)
#   IMDS_URL             optional, for tests: the instance metadata service
set -euo pipefail

STACK_ENV=${STACK_ENV:-/etc/stilebase-gate/stack.env}
ETC=/etc/stilebase-gate
# what lasts across a reboot (launched, terminated), and what doesn't (the reporter's count)
KEEP=${KEEP:-/var/lib/stilebase-gate}
STATE=${STATE:-/run/stilebase-gate}
# the most a boot takes, its launch hook's heartbeat renewed meanwhile
BOOT_LIMIT=${BOOT_LIMIT:-600}
BIN=/usr/local/bin/stilebase-gate
SELF=/usr/local/sbin/stilebase-gate-instance
UNITS=${UNITS:-/etc/systemd/system}
HEALTH=http://127.0.0.1:8081

log() { echo "stilebase-gate-instance: $*" >&2; }

# The stack's settings, read as data (never run as shell): only the names above, each once.
read_stack() {
  local line name value
  local -a names=(GATE_VERSION GATE_SHA256 AWS_REGION ASG_NAME LAUNCH_HOOK TERMINATE_HOOK CFN_STACK CFN_RESOURCE
    METRICS_NAMESPACE TARGET_GROUP_ARN KEY_SECRET_ARN
    ORIGIN_SECRET_ARN UPSTREAM UPSTREAM_HOST UPSTREAM_TLS_NAME UPSTREAM_HEADERS_SECRET_ARN DOMAIN API_URL
    RELEASES_URL IMDS_URL)
  for name in "${names[@]}"; do printf -v "$name" '%s' ""; done
  while IFS= read -r line || [ -n "$line" ]; do
    case "$line" in '' | '#'*) continue ;; esac
    name=${line%%=*}
    value=${line#*=}
    [ "$name" != "$line" ] || { log "not a setting in $STACK_ENV: $line"; return 1; }
    [[ " ${names[*]} " == *" $name "* ]] || { log "unknown setting in $STACK_ENV: $name"; return 1; }
    # a value is one line of printable characters, no quotes or backslashes: it goes into a systemd file as is
    [[ "$value" =~ ^[][A-Za-z0-9\ .,:/_@+=%~-]*$ ]] || { log "$name has characters it can't have"; return 1; }
    printf -v "$name" '%s' "$value"
  done <"$STACK_ENV"
  RELEASES_URL=${RELEASES_URL:-https://github.com/stilebase/gate/releases/download}
  IMDS_URL=${IMDS_URL:-http://169.254.169.254}
  export AWS_REGION AWS_DEFAULT_REGION="$AWS_REGION"
}

require() {
  local name
  for name in "$@"; do
    [ -n "${!name}" ] || { log "$name is missing from $STACK_ENV"; return 1; }
  done
}

imds() {
  local token
  token=$(curl -sSf -m 5 -X PUT "$IMDS_URL/latest/api/token" -H "X-aws-ec2-metadata-token-ttl-seconds: 300")
  curl -sSf -m 5 -H "X-aws-ec2-metadata-token: $token" "$IMDS_URL/latest/meta-data/$1"
}

dirs() { install -d -m 755 "$KEEP" "$STATE"; }

# An AWS call tried 3 times: a throttled or dropped call never leaves a hook waiting out its timeout.
retried() {
  local attempt
  for attempt in 1 2 3; do
    "$@" && return 0
    [ "$attempt" = 3 ] || sleep 2
  done
  return 1
}

lifecycle() { # hook result
  [ -n "$1" ] || return 0
  retried aws autoscaling complete-lifecycle-action --auto-scaling-group-name "$ASG_NAME" --lifecycle-hook-name "$1" \
    --instance-id "$INSTANCE" --lifecycle-action-result "$2" >/dev/null
}

heartbeat() { # hook
  [ -z "$1" ] || aws autoscaling record-lifecycle-action-heartbeat --auto-scaling-group-name "$ASG_NAME" \
    --lifecycle-hook-name "$1" --instance-id "$INSTANCE" >/dev/null || true
}

unhealthy() {
  # outside the group's grace period too: a gate down in its first minutes is replaced as well
  retried aws autoscaling set-instance-health --instance-id "$INSTANCE" --health-status Unhealthy \
    --no-should-respect-grace-period
}

# A secret, from its own region (the ARN's), as the gate reads its key.
secret() {
  retried aws secretsmanager get-secret-value --region "$(cut -d: -f4 <<<"$1")" --secret-id "$1" \
    --query SecretString --output text
}

left() { echo $((DEADLINE - SECONDS)); }

# The group this instance is in: the stack's, or (a group the stack replaces on an update has a new name) its own.
group_name() {
  [ -z "$ASG_NAME" ] || { echo "$ASG_NAME"; return 0; }
  local name
  name=$(cat "$KEEP/group" 2>/dev/null) || name=""
  if [ -z "$name" ]; then
    name=$(retried aws autoscaling describe-auto-scaling-instances --instance-ids "$INSTANCE" \
      --query 'AutoScalingInstances[0].AutoScalingGroupName' --output text) || return 1
    [[ "$name" =~ ^[A-Za-z0-9._:/-]+$ && "$name" != None ]] || { log "not in an auto scaling group"; return 1; }
    echo "$name" >"$KEEP/group"
  fi
  echo "$name"
}

# Whether the load balancer counts this instance healthy, waiting up to the boot's limit (nothing to wait for
# without a target group).
serving() {
  [ -n "$TARGET_GROUP_ARN" ] || return 0
  local state
  while :; do
    state=$(aws elbv2 describe-target-health --target-group-arn "$TARGET_GROUP_ARN" --targets "Id=$INSTANCE" \
      --query 'TargetHealthDescriptions[0].TargetHealth.State' --output text 2>/dev/null) || state=""
    [ "$state" != healthy ] || return 0
    [ "$(left)" -gt 5 ] || return 1
    sleep 5
  done
}

# CloudFormation's signal for this instance: an update rolls back when new instances don't send SUCCESS, or one sends
# FAILURE.
# Only an instance the stack is waiting for signals: while it's being created, updated or rolled back, and launched from the
# group's launch template as it is now (a gate a scale-out launched just before an update never counts for it).
signal() { # SUCCESS or FAILURE
  [ -n "$CFN_STACK" ] || return 0
  local status mine current
  status=$(retried aws cloudformation describe-stacks --stack-name "$CFN_STACK" \
    --query 'Stacks[0].StackStatus' --output text) || return 1
  # a rollback replaces the gates with the old template's the same way, waiting for their SUCCESS (never a FAILURE:
  # a rollback that fails leaves the stack stuck)
  case "$status:$1" in CREATE_IN_PROGRESS:* | UPDATE_IN_PROGRESS:* | UPDATE_ROLLBACK_IN_PROGRESS:SUCCESS) ;; *) return 0 ;; esac
  mine=$(retried aws autoscaling describe-auto-scaling-instances --instance-ids "$INSTANCE" \
    --query 'AutoScalingInstances[0].LaunchTemplate.Version' --output text) || return 1
  current=$(retried aws autoscaling describe-auto-scaling-groups --auto-scaling-group-names "$ASG_NAME" \
    --query 'AutoScalingGroups[0].LaunchTemplate.Version' --output text) || return 1
  [ "$mine" = "$current" ] || { log "launched before the stack's change: no signal"; return 0; }
  retried aws cloudformation signal-resource --stack-name "$CFN_STACK" --logical-resource-id "$CFN_RESOURCE" \
    --unique-id "$INSTANCE" --status "$1" >/dev/null
}

install_binary() {
  local arch url tmp
  arch=$(uname -m)
  case "$arch" in aarch64 | arm64) arch=aarch64 ;; x86_64 | amd64) arch=x86_64 ;; *)
    log "no release binary for $arch"
    return 1
    ;;
  esac
  url="$RELEASES_URL/v$GATE_VERSION/stilebase-gate-$GATE_VERSION-linux-$arch"
  local time
  time=$(left)
  [ "$time" -gt 5 ] || { log "no time left in the boot to download the binary"; return 1; }
  tmp=$(mktemp "$BIN.XXXXXX")
  # -m is per attempt: --retry-max-time keeps the retries inside the boot's limit too
  if ! curl -sSfL --retry 5 --retry-all-errors --retry-max-time "$time" -m "$time" -o "$tmp" "$url"; then
    rm -f "$tmp"
    log "couldn't download $url"
    return 1
  fi
  local want=${GATE_SHA256,,}
  if ! [[ "$want" =~ ^[0-9a-f]{64}$ ]] || [ "$(sha256sum "$tmp" | cut -d' ' -f1)" != "$want" ]; then
    rm -f "$tmp"
    log "the binary from $url doesn't match GATE_SHA256: not installed"
    FATAL="the release's binary doesn't match the stack's checksum"
    return 1
  fi
  chmod 755 "$tmp"
  mv -f "$tmp" "$BIN"
}

ensure_user() {
  id stilebase-gate >/dev/null 2>&1 || useradd --system --no-create-home --shell /sbin/nologin stilebase-gate
}

# The gate's memory: three quarters of the instance's, so its open-files limit (raised by the gate to what that memory
# holds) is its ceiling and a flood past it goes to the other gates, never an out-of-memory kill; a quarter of that for
# held paid answers.
memory_max() { awk '/^MemTotal:/ { printf "%d", $2 * 1024 * 3 / 4 }' /proc/meminfo; }

origin_ok() {
  local -a parts
  local part
  [[ "$1" != *,  && "$1" != *[\"\\\$\`\']* ]] || return 1
  IFS=, read -r -a parts <<<"$1"
  [ "${#parts[@]}" -ge 1 ] && [ "${#parts[@]}" -le 2 ] || return 1
  for part in "${parts[@]}"; do
    [[ "$part" =~ ^[[:graph:]]{32,256}$ ]] || return 1
  done
}

# Called on its own (never inside $(...), where set -e doesn't hold): any step that fails stops the boot.
write_settings() {
  local origin headers
  origin=$(secret "$ORIGIN_SECRET_ARN")
  # what the gate takes: one or two secrets (current, next) of 32 to 256 visible characters, comma-separated; none
  # with a character systemd's environment file reads differently
  origin_ok "$origin" || { log "the origin secret isn't one or two secrets of 32 to 256 characters, comma-separated"; return 1; }
  install -d -m 755 "$ETC"
  if [ -n "$UPSTREAM_HEADERS_SECRET_ARN" ]; then
    headers=$(secret "$UPSTREAM_HEADERS_SECRET_ARN")
    [ -n "$headers" ] || { log "the upstream headers' secret is empty"; return 1; }
    (umask 027 && printf '%s\n' "$headers" >"$ETC/upstream-headers")
    chgrp stilebase-gate "$ETC/upstream-headers"
  fi
  (
    umask 077
    {
      echo "STILEBASE_UPSTREAM=$UPSTREAM"
      [ -z "$UPSTREAM_HOST" ] || echo "STILEBASE_UPSTREAM_HOST=$UPSTREAM_HOST"
      [ -z "$UPSTREAM_TLS_NAME" ] || echo "STILEBASE_UPSTREAM_TLS_NAME=$UPSTREAM_TLS_NAME"
      [ -z "$UPSTREAM_HEADERS_SECRET_ARN" ] || echo "STILEBASE_UPSTREAM_HEADERS_FILE=$ETC/upstream-headers"
      echo "STILEBASE_KEY_SECRET_ARN=$KEY_SECRET_ARN"
      echo "AWS_REGION=$AWS_REGION"
      [ -z "$DOMAIN" ] || echo "STILEBASE_DOMAIN=$DOMAIN"
      [ -z "$API_URL" ] || echo "STILEBASE_API_URL=$API_URL"
      echo "STILEBASE_IP_HEADER=CloudFront-Viewer-Address"
      echo "STILEBASE_ORIGIN_SECRETS=$origin"
      echo "STILEBASE_DRAIN_IDLE_S=65"
      echo "STILEBASE_WATCHDOG_EXIT=1"
      echo "STILEBASE_HOLD_BUDGET_BYTES=$((MEMORY / 4))"
    } >"$ETC/gate.env"
  )
}

write_service() { # memory
  install -d -m 755 "$UNITS"
  cat >"$UNITS/stilebase-gate.service" <<EOF
[Unit]
Description=Stilebase gate
After=network-online.target
Wants=network-online.target
StartLimitIntervalSec=0

[Service]
Type=notify
NotifyAccess=main
User=stilebase-gate
Group=stilebase-gate
EnvironmentFile=$ETC/gate.env
ExecStart=$BIN
Restart=always
RestartSec=2
# the gate exits itself after 10 s stalled (STILEBASE_WATCHDOG_EXIT); this only catches what that can't
WatchdogSec=90
# drain: 65 s for idle connections, then requests under way within the paid budget (25 s) and 5 s, and room
TimeoutStopSec=165
MemoryMax=$1
LimitNOFILE=1024:524288
NoNewPrivileges=yes
ProtectSystem=strict
ProtectHome=yes
PrivateTmp=yes
PrivateDevices=yes
ProtectKernelTunables=yes
ProtectKernelModules=yes
ProtectControlGroups=yes
CapabilityBoundingSet=
RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX

[Install]
WantedBy=multi-user.target
EOF
}

write_timers() {
  install -d -m 755 "$UNITS"
  local name every
  for name in report-health on-terminate publish-metrics; do
    case "$name" in report-health) every=10 ;; on-terminate) every=5 ;; *) every=60 ;; esac
    cat >"$UNITS/stilebase-gate-$name.service" <<EOF
[Unit]
Description=Stilebase gate: $name

[Service]
Type=oneshot
ExecStart=$SELF $name
TimeoutStartSec=300
EOF
    cat >"$UNITS/stilebase-gate-$name.timer" <<EOF
[Unit]
Description=Stilebase gate: $name every ${every} s

[Timer]
OnActiveSec=${every}s
OnUnitActiveSec=${every}s
AccuracySec=1s

[Install]
WantedBy=timers.target
EOF
  done
}

# The gate's own checks only (it runs and serves), never Stilebase or the site: an outage of either must not stop a
# rollout or a replacement.
wait_ready() {
  while :; do
    if curl -sf -m 2 -o /dev/null "$HEALTH/healthz/live" && curl -sf -m 2 -o /dev/null "$HEALTH/healthz"; then
      return 0
    fi
    [ "$(left)" -gt 2 ] || return 1
    sleep 2
  done
}

# A boot that stops anywhere after its settings are read, before the end, abandons the launch (or, with no launch
# hook, reports the instance unhealthy): the group replaces it at once. Its termination is then handled by the timer
# enabled first, so the address it took is given back within the drain, never held until the hook times out.
boot_ended() {
  [ -z "${BEATING:-}" ] || kill "$BEATING" 2>/dev/null || true
  [ "${BOOTED:-}" != yes ] || return 0
  [ -n "${INSTANCE:-}" ] || { log "boot failed before the instance was known: nothing can be told"; return 0; }
  # CloudFormation's FAILURE only for a failure every replacement repeats (a binary that can't match the release's
  # checksum): the update rolls back at once, not after the group has tried new instances for up to an hour (found
  # on a real update, December 16, 2026). Never for one that may pass on another instance (a throttled call): its
  # replacement may boot, and one FAILURE fails the whole update.
  if [ -n "${FATAL:-}" ]; then
    log "$FATAL: every new gate would fail the same way, so the update is told to roll back"
    signal FAILURE || log "CloudFormation's FAILURE couldn't be sent: the update rolls back when its signals don't come"
  fi
  log "boot failed: the instance is given back"
  if [ -n "$LAUNCH_HOOK" ] && [ -n "$ASG_NAME" ] && lifecycle "$LAUNCH_HOOK" ABANDON; then
    return 0
  fi
  unhealthy || true
}

boot() {
  read_stack
  DEADLINE=$((SECONDS + BOOT_LIMIT))
  INSTANCE=$(retried imds instance-id) || INSTANCE=""
  trap boot_ended EXIT
  [ -n "$INSTANCE" ] || { log "the instance metadata service didn't answer"; return 1; }
  dirs
  # the group first: a boot failing on what follows can then abandon its launch
  ASG_NAME=$(group_name)
  require GATE_VERSION GATE_SHA256 AWS_REGION KEY_SECRET_ARN ORIGIN_SECRET_ARN UPSTREAM
  [ -z "$CFN_STACK" ] || require CFN_RESOURCE
  # the launch hook's heartbeat renewed while the boot lasts (an address held by a draining instance, a slow
  # download), never past its limit or the boot itself
  (while sleep 60 && kill -0 $$ 2>/dev/null && [ "$(left)" -gt 0 ]; do heartbeat "$LAUNCH_HOOK"; done) &
  BEATING=$!
  # the timers first: a boot that fails from here on is terminated like any instance
  install -m 755 "$0" "$SELF"
  write_timers
  systemctl daemon-reload
  systemctl enable --now stilebase-gate-on-terminate.timer stilebase-gate-report-health.timer \
    stilebase-gate-publish-metrics.timer
  install_binary
  ensure_user
  MEMORY=$(memory_max)
  write_settings
  write_service "$MEMORY"
  systemctl daemon-reload
  systemctl enable --now stilebase-gate.service
  wait_ready || { log "the gate's own checks didn't answer within the boot's $BOOT_LIMIT s"; return 1; }
  # the reporter watches from here, whatever the hook's answer says: a CONTINUE that went through with its answer
  # lost reads as a failure, and the instance is in service all the same
  touch "$KEEP/launched"
  BOOTED=yes
  lifecycle "$LAUNCH_HOOK" CONTINUE ||
    log "the launch hook's completion failed (or its answer was lost): the hook's own default decides"
  # the signal once the load balancer serves through the gate: an update then replaces the next gate only once this
  # one takes its share
  if serving; then
    signal SUCCESS || log "CloudFormation's signal failed: if it's waiting for this gate, it rolls back"
  else
    log "the load balancer didn't count the gate healthy within the boot's limit: no signal (an update rolls back)"
  fi
  log "the gate is up"
}

report_health() {
  read_stack
  dirs
  [ -e "$KEEP/launched" ] && [ ! -e "$STATE/terminating" ] && [ ! -e "$KEEP/terminated" ] || return 0
  if curl -sf -m 3 -o /dev/null "$HEALTH/healthz/live"; then
    rm -f "$STATE/failures"
    return 0
  fi
  local failures
  failures=$(($(cat "$STATE/failures" 2>/dev/null || echo 0) + 1))
  echo "$failures" >"$STATE/failures"
  log "the gate's liveness check failed ($failures in a row)"
  if [ "$failures" -ge 6 ] && [ ! -e "$STATE/reported" ]; then
    INSTANCE=$(imds instance-id)
    unhealthy
    touch "$STATE/reported"
    log "reported unhealthy: the group replaces this instance"
  fi
}

# Each run until the hook is completed: a failed call is tried again at the next (the gate, once stopped, stays so).
on_terminate() {
  read_stack
  dirs
  [ ! -e "$KEEP/terminated" ] || return 0
  [ "$(imds autoscaling/target-lifecycle-state 2>/dev/null || true)" = Terminated ] || return 0
  INSTANCE=$(imds instance-id)
  ASG_NAME=$(group_name)
  # the reporter stands aside: a gate draining or stopped is meant to be
  touch "$STATE/terminating"
  log "the group terminates this instance: the gate drains"
  # the hook's heartbeat (4 minutes) renewed while the gate drains
  (while sleep 60 && kill -0 $$ 2>/dev/null; do heartbeat "$TERMINATE_HOOK"; done) &
  local beating=$!
  systemctl stop stilebase-gate.service || true
  kill "$beating" 2>/dev/null || true
  lifecycle "$TERMINATE_HOOK" CONTINUE
  touch "$KEEP/terminated"
  log "drained: termination continues"
}

# One value of the gate's /metrics (empty when it isn't there).
metric() { awk -v name="$1" '$1 == name { print $2 }' <<<"$2"; }

# The gate's load and counters to CloudWatch, by group: Load (its requests in flight, a share of its ceiling) for
# scaling, and the counters' increase since the last run for alarms. Nothing while it's down (the reporter's turn).
publish_metrics() {
  read_stack
  dirs
  [ -n "$METRICS_NAMESPACE" ] && [ -e "$KEEP/launched" ] || return 0
  local text requests ceiling undecided failures data last last_undecided="" last_failures=""
  text=$(curl -sf -m 3 "$HEALTH/metrics") || return 0
  requests=$(metric stilebase_gate_requests "$text")
  ceiling=$(metric stilebase_gate_ceiling "$text")
  undecided=$(metric stilebase_gate_undecided_total "$text")
  failures=$(metric stilebase_gate_internal_failures_total "$text")
  INSTANCE=$(imds instance-id)
  ASG_NAME=$(group_name)
  local dims="[{\"Name\":\"AutoScalingGroupName\",\"Value\":\"$ASG_NAME\"}]"
  data=""
  if [[ "$requests" =~ ^[0-9]+$ && "$ceiling" =~ ^[1-9][0-9]*$ ]]; then
    data+="{\"MetricName\":\"Load\",\"Unit\":\"Percent\",\"Value\":$((requests * 100 / ceiling)),\"Dimensions\":$dims},"
  fi
  # the counters' increase: the first run (or after a restart, counting from 0 again) sends what's there
  read -r last_undecided last_failures 2>/dev/null <"$STATE/counters" || true
  for last in undecided:"${last_undecided:-0}" failures:"${last_failures:-0}"; do
    local name=${last%%:*} before=${last#*:} now
    now=${!name}
    [[ "$now" =~ ^[0-9]+$ ]] || continue
    [ "$now" -ge "$before" ] || before=0
    case "$name" in undecided) name=Undecided ;; failures) name=InternalFailures ;; esac
    data+="{\"MetricName\":\"$name\",\"Unit\":\"Count\",\"Value\":$((now - before)),\"Dimensions\":$dims},"
  done
  [ -n "$data" ] || return 0
  retried aws cloudwatch put-metric-data --namespace "$METRICS_NAMESPACE" --metric-data "[${data%,}]"
  # only once sent: an increase that couldn't be sent is sent with the next
  echo "${undecided:-0} ${failures:-0}" >"$STATE/counters"
}

case "${1:-}" in
  boot) boot ;;
  report-health) report_health ;;
  on-terminate) on_terminate ;;
  publish-metrics) publish_metrics ;;
  *)
    echo "usage: $0 boot|report-health|on-terminate|publish-metrics" >&2
    exit 2
    ;;
esac
