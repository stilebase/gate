#!/bin/bash
# The gate on an EC2 instance of the AWS install's auto scaling group (deploy/aws/README.md).
#
#   gate-instance.sh boot            from the instance's user data, once: take a free address from the pool, install
#                                    the release's binary (its SHA-256 checked), write the gate's settings and its
#                                    systemd unit, start it, and complete the launch hook once its own checks answer
#   gate-instance.sh report-health   every 10 s (a timer): a gate that stops answering its liveness check for a
#                                    minute marks its instance unhealthy, so the group replaces it
#   gate-instance.sh on-terminate    every 5 s (a timer): when the group terminates the instance, stop the gate (it
#                                    drains), then complete the termination hook
#
# The settings come from /etc/stilebase-gate/stack.env (the stack writes it; KEY=value lines, no secrets):
#
#   GATE_VERSION         the release (0.2.0)
#   GATE_SHA256          the SHA-256 of that release's binary for this instance's architecture
#   AWS_REGION           the stack's region
#   ASG_NAME             the auto scaling group
#   LAUNCH_HOOK          the launch lifecycle hook's name (empty: none)
#   TERMINATE_HOOK       the termination lifecycle hook's name (empty: none)
#   POOL                 the address pool: Elastic IP allocation ids, separated by spaces
#   KEY_SECRET_ARN       the secret holding the site or install key (the gate reads it itself)
#   ORIGIN_SECRET_ARN    the secret holding the origin secrets CloudFront sends ("current,next")
#   UPSTREAM             the site: https://origin.example.com
#   UPSTREAM_HOST        optional: the Host sent to the site
#   UPSTREAM_TLS_NAME    optional: the name the site's certificate is checked against
#   UPSTREAM_HEADERS_SECRET_ARN  optional: a secret with headers added to every request to the site
#   DOMAIN               optional: the site's domain (with an install key)
#   API_URL              optional: where Stilebase is
#   RELEASES_URL         optional: where releases are downloaded from (https://github.com/stilebase/gate/releases/download)
#   IMDS_URL             optional, for tests: the instance metadata service
set -euo pipefail

STACK_ENV=${STACK_ENV:-/etc/stilebase-gate/stack.env}
ETC=/etc/stilebase-gate
STATE=/run/stilebase-gate
BIN=/usr/local/bin/stilebase-gate
SELF=/usr/local/sbin/stilebase-gate-instance
UNITS=${UNITS:-/etc/systemd/system}
HEALTH=http://127.0.0.1:8081

log() { echo "stilebase-gate-instance: $*" >&2; }

# The stack's settings, read as data (never run as shell): only the names above, each once.
read_stack() {
  local line name value
  local -a names=(GATE_VERSION GATE_SHA256 AWS_REGION ASG_NAME LAUNCH_HOOK TERMINATE_HOOK POOL KEY_SECRET_ARN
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

lifecycle() { # hook result
  [ -n "$1" ] || return 0
  aws autoscaling complete-lifecycle-action --auto-scaling-group-name "$ASG_NAME" --lifecycle-hook-name "$1" \
    --instance-id "$INSTANCE" --lifecycle-action-result "$2" >/dev/null
}

secret() { aws secretsmanager get-secret-value --secret-id "$1" --query SecretString --output text; }

# A free address of the pool, never another instance's (no reassociation). One still held by an instance being
# terminated frees up within its drain: tried again for up to 4 minutes, inside the launch hook's 5.
take_address() {
  local allocation attempt
  for attempt in $(seq 1 48); do
    for allocation in $POOL; do
      if aws ec2 associate-address --allocation-id "$allocation" --instance-id "$INSTANCE" \
        --no-allow-reassociation >/dev/null 2>&1; then
        log "address $allocation taken"
        return 0
      fi
    done
    [ "$attempt" = 48 ] || sleep 5
  done
  log "no free address in the pool"
  return 1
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
  tmp=$(mktemp "$BIN.XXXXXX")
  if ! curl -sSfL --retry 5 --retry-all-errors -m 120 -o "$tmp" "$url"; then
    rm -f "$tmp"
    log "couldn't download $url"
    return 1
  fi
  if [ "$(sha256sum "$tmp" | cut -d' ' -f1)" != "${GATE_SHA256,,}" ]; then
    rm -f "$tmp"
    log "the binary from $url doesn't match GATE_SHA256: not installed"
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

write_settings() {
  local memory origin headers
  memory=$(memory_max)
  origin=$(secret "$ORIGIN_SECRET_ARN")
  [[ "$origin" =~ ^[!-~]{32,256},[!-~]{32,256}$ && "$origin" != *[\"\\\$\`\']* ]] ||
    { log "the origin secret isn't two secrets of 32 to 256 characters, comma-separated"; return 1; }
  install -d -m 755 "$ETC"
  if [ -n "$UPSTREAM_HEADERS_SECRET_ARN" ]; then
    headers=$(secret "$UPSTREAM_HEADERS_SECRET_ARN")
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
      echo "STILEBASE_HOLD_BUDGET_BYTES=$((memory / 4))"
    } >"$ETC/gate.env"
  )
  echo "$memory"
}

write_units() { # memory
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
  local name every
  for name in report-health on-terminate; do
    every=10
    [ "$name" = on-terminate ] && every=5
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
  local attempt
  for attempt in $(seq 1 120); do
    if curl -sf -m 2 -o /dev/null "$HEALTH/healthz/live" && curl -sf -m 2 -o /dev/null "$HEALTH/healthz"; then
      return 0
    fi
    [ "$attempt" = 120 ] || sleep 2
  done
  return 1
}

# A boot that stops anywhere before the end abandons the launch: the group replaces the instance at once rather than
# waiting out the hook.
abandon_unless_launched() {
  [ ! -e "$STATE/launched" ] || return 0
  [ -n "${INSTANCE:-}" ] || return 0
  log "boot failed: the launch is abandoned"
  lifecycle "$LAUNCH_HOOK" ABANDON || true
}

boot() {
  read_stack
  require GATE_VERSION GATE_SHA256 AWS_REGION ASG_NAME POOL KEY_SECRET_ARN ORIGIN_SECRET_ARN UPSTREAM
  install -d -m 755 "$STATE"
  INSTANCE=$(imds instance-id)
  trap abandon_unless_launched EXIT
  take_address
  install_binary
  ensure_user
  local memory
  memory=$(write_settings)
  install -m 755 "$0" "$SELF"
  write_units "$memory"
  systemctl daemon-reload
  systemctl enable --now stilebase-gate.service stilebase-gate-on-terminate.timer
  wait_ready || { log "the gate's own checks didn't answer within 4 minutes"; return 1; }
  touch "$STATE/launched"
  systemctl enable --now stilebase-gate-report-health.timer
  lifecycle "$LAUNCH_HOOK" CONTINUE
  log "the gate is up"
}

report_health() {
  read_stack
  [ -e "$STATE/launched" ] && [ ! -e "$STATE/terminating" ] || return 0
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
    aws autoscaling set-instance-health --instance-id "$INSTANCE" --health-status Unhealthy
    touch "$STATE/reported"
    log "reported unhealthy: the group replaces this instance"
  fi
}

on_terminate() {
  read_stack
  [ ! -e "$STATE/terminating" ] || return 0
  [ "$(imds autoscaling/target-lifecycle-state 2>/dev/null || true)" = Terminated ] || return 0
  touch "$STATE/terminating"
  INSTANCE=$(imds instance-id)
  log "the group terminates this instance: the gate drains"
  # the hook's heartbeat (4 minutes) renewed while the gate drains
  (
    while sleep 60; do
      [ -z "$TERMINATE_HOOK" ] || aws autoscaling record-lifecycle-action-heartbeat --auto-scaling-group-name \
        "$ASG_NAME" --lifecycle-hook-name "$TERMINATE_HOOK" --instance-id "$INSTANCE" >/dev/null || true
    done
  ) &
  local beating=$!
  systemctl stop stilebase-gate.service || true
  kill "$beating" 2>/dev/null || true
  lifecycle "$TERMINATE_HOOK" CONTINUE
  log "drained: termination continues"
}

case "${1:-}" in
  boot) boot ;;
  report-health) report_health ;;
  on-terminate) on_terminate ;;
  *)
    echo "usage: $0 boot|report-health|on-terminate" >&2
    exit 2
    ;;
esac
