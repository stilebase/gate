#!/usr/bin/env bash
# Connects the gates of an AWS install (deploy/aws/README.md) to a CloudFront distribution, behavior by behavior, then
# runs the install check on a gate. Needs the AWS CLI v2 and jq, with credentials for the distribution's account.
#
#   attach.sh --distribution <id> --origin <origin id> (--stack <name> | --terraform-outputs <file>)
#             [--region <stack's region>] [--check-url <https://your-site/a-priced-page>] [--yes]
#   attach.sh --detach --distribution <id> --origin <origin id> [--yes]
#
# --origin names the distribution's origin the gates stand in front of (the stack's Upstream). Only behaviors sent to
# it change:
#   - those that take only GET, HEAD (and OPTIONS) go to an origin group: the gates first, your origin when the
#     gates can't be reached (CloudFront's 502 or 504);
#   - those that take writes go to the gates alone (a write has no way around the gate);
#   - each gets the managed CachingDisabled policy and an origin request policy carrying the visitor's address.
# The gates' origin: the stack's VPC origin, X-Stilebase-Origin set to the origin secret, one connection attempt, a
# 2-second connection timeout, a 120-second response timeout (above the gate's 90-second paid budget) and a 60-second
# keep-alive (below the gate's 65 idle). A behavior's methods are never changed, and nothing already there is replaced:
# where the distribution has something the gates can't work with, it stops and says what.
#
# --detach sends those behaviors back to --origin and removes the gates' origin and origin group; their cache and
# origin request policies stay as attaching left them (the copy it saved holds the earlier ones).
set -euo pipefail

GATE_ORIGIN=stilebase-gate
CACHING_DISABLED=4135ea2d-6df8-44a3-9df3-4b5a84be39ad
ALL_VIEWER_AND_CLOUDFRONT=33f36d7e-f396-46d9-90e0-52428a34d9dc # AllViewerAndCloudFrontHeaders-2022-06
ALL_VIEWER_EXCEPT_HOST=b689b0a8-53d0-40ab-baf2-68738e2966ac    # AllViewerExceptHostHeader
READ_TIMEOUT=120
KEEPALIVE=60

say() { printf '%s\n' "$*" >&2; }
die() {
  say "attach: $*"
  exit 1
}

DISTRIBUTION="" ORIGIN="" STACK="" TF_OUTPUTS="" REGION="" CHECK_URL="" YES=0 DETACH=0
while [ $# -gt 0 ]; do
  case "$1" in
    --distribution) DISTRIBUTION=${2:-}; shift ;;
    --origin) ORIGIN=${2:-}; shift ;;
    --stack) STACK=${2:-}; shift ;;
    --terraform-outputs) TF_OUTPUTS=${2:-}; shift ;;
    --region) REGION=${2:-}; shift ;;
    --check-url) CHECK_URL=${2:-}; shift ;;
    --yes) YES=1 ;;
    --detach) DETACH=1 ;;
    -h | --help) sed -n '2,/^set -euo/p' "$0" | sed '$d; s/^# \{0,1\}//'; exit 0 ;;
    *) die "unknown argument: $1 (--help)" ;;
  esac
  shift
done

command -v aws >/dev/null || die "needs the AWS CLI"
command -v jq >/dev/null || die "needs jq"
[[ "$DISTRIBUTION" =~ ^[A-Z0-9]{8,20}$ ]] || die "--distribution: the distribution's id (E2ABC…)"
[[ "$ORIGIN" =~ ^[[:graph:]]{1,128}$ ]] || die "--origin: the id of the distribution's origin the gates go in front of"
[ "$ORIGIN" != "$GATE_ORIGIN" ] || die "--origin: your site's origin, not the gates'"
GROUP_ID="$GATE_ORIGIN-$ORIGIN"
[ ${#GROUP_ID} -le 128 ] || die "--origin: too long an id for the origin group's (128 characters)"
if [ -n "$CHECK_URL" ]; then
  [[ "$CHECK_URL" =~ ^https://[A-Za-z0-9.-]+(:[0-9]+)?(/[A-Za-z0-9._~/%:@!$\&\(\)*+,\;=?-]*)?$ ]] ||
    die "--check-url: an https URL of a priced page, without quotes or spaces"
fi
region=()
[ -z "$REGION" ] || region=(--region "$REGION")

WORK=$(mktemp -d)
chmod 700 "$WORK"
trap 'rm -rf "$WORK"' EXIT

# --- the distribution as it is

aws cloudfront get-distribution-config --id "$DISTRIBUTION" --output json >"$WORK/current.json" ||
  die "couldn't read distribution $DISTRIBUTION"
ETAG=$(jq -r '.ETag' "$WORK/current.json")
jq '.DistributionConfig' "$WORK/current.json" >"$WORK/config.json"
saved="distribution-$DISTRIBUTION-$(date -u +%Y%m%dT%H%M%SZ).json"

jq -e --arg o "$ORIGIN" '[.Origins.Items[]? | select(.Id == $o)] | length == 1' "$WORK/config.json" >/dev/null ||
  die "distribution $DISTRIBUTION has no origin \"$ORIGIN\" (its origins: $(jq -r '[.Origins.Items[]?.Id] | join(", ")' "$WORK/config.json"))"

# every behavior as {path, methods, target}: the default one's path is "*" (the default)
behaviors() {
  jq -r '([.DefaultCacheBehavior | . + {PathPattern: "(default)"}] + (.CacheBehaviors.Items // []))[]
    | [.PathPattern, (.AllowedMethods.Items | sort | join(",")), .TargetOriginId] | @tsv' "$1"
}
read_only() { [ "$1" = "GET,HEAD" ] || [ "$1" = "GET,HEAD,OPTIONS" ]; }

apply() { # the new config, after a yes
  local what=$1
  if [ "$YES" != 1 ]; then
    [ -t 0 ] || die "nothing changed: run it in a terminal to answer, or with --yes"
    printf '%s distribution %s? [y/N] ' "$what" "$DISTRIBUTION" >&2
    local answer
    read -r answer
    [[ "$answer" =~ ^[yY] ]] || die "nothing changed"
  fi
  jq '.DistributionConfig' "$WORK/current.json" >"$saved"
  say "the distribution as it was: $saved"
  if ! aws cloudfront update-distribution --id "$DISTRIBUTION" --if-match "$ETAG" \
    --distribution-config "file://$WORK/new.json" --output json >"$WORK/updated.json" 2>"$WORK/error.txt"; then
    say "$(cat "$WORK/error.txt")"
    if grep -q -i "timeout" "$WORK/error.txt"; then
      say "attach: CloudFront refused a ${READ_TIMEOUT}-second response timeout: ask for more in Service Quotas"
      say "  (CloudFront, \"Response timeout per origin\", ${READ_TIMEOUT} seconds), then run this again."
    fi
    die "nothing changed"
  fi
  say "done: CloudFront is deploying it (a few minutes)"
}

# --- detach

if [ "$DETACH" = 1 ]; then
  jq --arg g "$GATE_ORIGIN" --arg group "$GROUP_ID" --arg o "$ORIGIN" '
    def back: if .TargetOriginId == $g or .TargetOriginId == $group then .TargetOriginId = $o else . end;
    .DefaultCacheBehavior |= back
    | if .CacheBehaviors.Items then .CacheBehaviors.Items |= map(back) else . end
    | if .OriginGroups.Items then
        .OriginGroups.Items |= map(select(.Id != $group)) | .OriginGroups.Quantity = (.OriginGroups.Items | length)
      else . end
    | ([.DefaultCacheBehavior.TargetOriginId] + [.CacheBehaviors.Items[]?.TargetOriginId]
        + [.OriginGroups.Items[]?.Members.Items[].OriginId]) as $used
    | if ($used | index($g)) then . else
        .Origins.Items |= map(select(.Id != $g)) | .Origins.Quantity = (.Origins.Items | length)
      end' "$WORK/config.json" >"$WORK/new.json"
  if jq -e -n --slurpfile a "$WORK/config.json" --slurpfile b "$WORK/new.json" '$a == $b' >/dev/null; then
    say "the gates aren't attached to $ORIGIN's behaviors: nothing to do"
    exit 0
  fi
  say "Distribution $DISTRIBUTION, back to $ORIGIN:"
  while IFS=$'\t' read -r path _ target; do
    if [ "$target" = "$GATE_ORIGIN" ] || [ "$target" = "$GROUP_ID" ]; then
      say "  $path: to $ORIGIN (caching stays off: set your cache policy back if you had one)"
    fi
  done < <(behaviors "$WORK/config.json")
  if jq -e --arg g "$GATE_ORIGIN" 'any(.Origins.Items[]; .Id == $g)' "$WORK/new.json" >/dev/null; then
    say "  the gates' origin stays: other behaviors still use it"
  else
    say "  the gates' origin and origin group are removed"
  fi
  apply "Detach the gates from"
  exit 0
fi

# --- the stack

if [ -n "$STACK" ]; then
  [ -z "$TF_OUTPUTS" ] || die "--stack or --terraform-outputs, not both"
  aws cloudformation describe-stacks --stack-name "$STACK" "${region[@]}" --output json >"$WORK/stack.json" ||
    die "couldn't read stack $STACK"
  out() { jq -r --arg k "$1" '.Stacks[0].Outputs[]? | select(.OutputKey == $k) | .OutputValue' "$WORK/stack.json"; }
  param() { jq -r --arg k "$1" '.Stacks[0].Parameters[]? | select(.ParameterKey == $k) | .ParameterValue' "$WORK/stack.json"; }
  VPC_ORIGIN=$(out VpcOriginId) ORIGIN_SECRET_ARN=$(out OriginSecretArn) GROUP=$(out GroupName)
  LB_DNS=$(out LoadBalancerDnsName) UPSTREAM_HOST=$(param UpstreamHost) DOMAIN=$(param Domain)
elif [ -n "$TF_OUTPUTS" ]; then
  [ -r "$TF_OUTPUTS" ] || die "--terraform-outputs: a file of \`terraform output -json\`"
  out() { jq -r --arg k "$1" '.[$k].value // ""' "$TF_OUTPUTS"; }
  VPC_ORIGIN=$(out vpc_origin_id) ORIGIN_SECRET_ARN=$(out origin_secret_arn) GROUP=$(out group_name)
  LB_DNS=$(out load_balancer_dns_name) UPSTREAM_HOST=$(out upstream_host) DOMAIN=$(out domain)
else
  die "--stack <name> (CloudFormation) or --terraform-outputs <file> (Terraform: terraform output -json > file)"
fi
for value in VPC_ORIGIN ORIGIN_SECRET_ARN GROUP LB_DNS; do
  [ -n "${!value}" ] || die "the stack has no ${value,,} (a stack from an older release? update it first)"
done

# the origin request policy: the visitor's Host when your origin serves your site's own name; otherwise (the stack
# sends your origin its own name, UpstreamHost) none, and the gates name the site by the stack's Domain
if [ -n "$UPSTREAM_HOST" ]; then
  [ -n "$DOMAIN" ] || die "the stack sends your origin its own Host (UpstreamHost) but has no Domain: the gates" \
    "couldn't tell which site a request is for. Set the stack's Domain (your site's), then run this again."
  POLICY=$ALL_VIEWER_EXCEPT_HOST POLICY_NAME=AllViewerExceptHostHeader
else
  POLICY=$ALL_VIEWER_AND_CLOUDFRONT POLICY_NAME=AllViewerAndCloudFrontHeaders-2022-06
fi

# the origin secret: the current one (the first of "current,next"), only ever in files of this run
aws secretsmanager get-secret-value --secret-id "$ORIGIN_SECRET_ARN" "${region[@]}" --query SecretString \
  --output text >"$WORK/origin-secret" || die "couldn't read the origin secret"
secret=$(cut -d, -f1 <"$WORK/origin-secret" | tr -d '\n')
[[ "$secret" =~ ^[[:graph:]]+$ ]] && [ ${#secret} -ge 32 ] && [ ${#secret} -le 256 ] || die "the origin secret isn't one the gates take (32 to 256 characters)"
printf '%s' "$secret" >"$WORK/origin-secret"
unset secret

# --- what the distribution has that the gates can't work with

problems=()
while IFS=$'\t' read -r code page response; do
  problems+=("its custom error response for $code (${page:-no page}, answering ${response:-$code}) would replace the gates' answers: remove it, or make it only cache the error (no page, no response code)")
done < <(jq -r '.CustomErrorResponses.Items[]? | select(((.ErrorCode == 403 or .ErrorCode == 503 or .ErrorCode == 402)
  and ((.ResponsePagePath // "") != "" or (.ResponseCode // "") != "")) or (.ResponseCode // "") == "200")
  | [.ErrorCode, (.ResponsePagePath // ""), (.ResponseCode // "")] | @tsv' "$WORK/config.json")

desired_origin=$(jq -n --rawfile secret "$WORK/origin-secret" --arg id "$GATE_ORIGIN" --arg dns "$LB_DNS" \
  --arg vpc "$VPC_ORIGIN" --argjson read "$READ_TIMEOUT" --argjson keep "$KEEPALIVE" '{
    Id: $id, DomainName: $dns, OriginPath: "",
    CustomHeaders: {Quantity: 1, Items: [{HeaderName: "X-Stilebase-Origin", HeaderValue: $secret}]},
    VpcOriginConfig: {VpcOriginId: $vpc, OriginReadTimeout: $read, OriginKeepaliveTimeout: $keep},
    ConnectionAttempts: 1, ConnectionTimeout: 2, OriginShield: {Enabled: false}, OriginAccessControlId: ""}')
desired_group=$(jq -n --arg id "$GROUP_ID" --arg g "$GATE_ORIGIN" --arg o "$ORIGIN" '{
    Id: $id, FailoverCriteria: {StatusCodes: {Quantity: 2, Items: [502, 504]}},
    Members: {Quantity: 2, Items: [{OriginId: $g}, {OriginId: $o}]}, SelectionCriteria: "default"}')

existing=$(jq -c --arg id "$GATE_ORIGIN" '.Origins.Items[] | select(.Id == $id)' "$WORK/config.json")
# the gates' origin already there is this stack's when it's the same VPC origin (its settings are set again)
if [ -n "$existing" ] && ! jq -e -n --argjson a "$existing" --arg vpc "$VPC_ORIGIN" \
  '$a.VpcOriginConfig.VpcOriginId == $vpc' >/dev/null; then
  problems+=("it has an origin \"$GATE_ORIGIN\" that isn't this stack's (another stack's, or changed by hand): detach it first")
fi
existing=$(jq -c --arg id "$GROUP_ID" '.OriginGroups.Items[]? | select(.Id == $id)' "$WORK/config.json")
if [ -n "$existing" ] && ! jq -e -n --argjson a "$existing" --argjson b "$desired_group" \
  '$a.Members == $b.Members and $a.FailoverCriteria == $b.FailoverCriteria' >/dev/null; then
  problems+=("its origin group \"$GROUP_ID\" isn't the gates' (changed by hand?): remove it first")
fi
in_groups=$(jq -r --arg o "$ORIGIN" --arg group "$GROUP_ID" \
  '[.OriginGroups.Items[]? | select(.Id != $group and any(.Members.Items[]; .OriginId == $o)) | .Id] | join(", ")' "$WORK/config.json")
[ -z "$in_groups" ] || say "note: $ORIGIN is also in origin group(s) $in_groups, whose behaviors don't go through the gates"

changes=() count=0
while IFS=$'\t' read -r path methods target; do
  [ "$target" = "$ORIGIN" ] || [ "$target" = "$GATE_ORIGIN" ] || [ "$target" = "$GROUP_ID" ] || continue
  count=$((count + 1))
  behavior=$(jq -c --arg p "$path" 'if $p == "(default)" then .DefaultCacheBehavior
    else .CacheBehaviors.Items[] | select(.PathPattern == $p) end' "$WORK/config.json")
  if ! jq -e '.CachePolicyId' <<<"$behavior" >/dev/null; then
    problems+=("behavior $path uses the legacy cache settings (ForwardedValues): switch it to a cache policy first, then run this again")
    continue
  fi
  orp=$(jq -r '.OriginRequestPolicyId // ""' <<<"$behavior")
  if [ -n "$orp" ] && [ "$orp" != "$POLICY" ]; then
    problems+=("behavior $path has origin request policy $orp: the gates need $POLICY_NAME (the visitor's address); set it, or remove the behavior's, then run this again")
    continue
  fi
  if read_only "$methods"; then
    want=$GROUP_ID how="the gates, then $ORIGIN on 502/504"
  else
    want=$GATE_ORIGIN how="the gates alone (it takes writes: no way around them)"
  fi
  extra=""
  [ "$(jq -r '.CachePolicyId' <<<"$behavior")" = "$CACHING_DISABLED" ] || extra="; caching off"
  [ -n "$orp" ] || extra="$extra; $POLICY_NAME"
  if [ "$target" = "$want" ] && [ -z "$extra" ]; then
    changes+=("  $path ($methods): already $how")
  else
    changes+=("  $path ($methods): $how$extra")
  fi
  if jq -e '.LambdaFunctionAssociations.Items[]? | select(.EventType == "origin-request" or .EventType == "origin-response")' \
    <<<"$behavior" >/dev/null; then
    say "note: behavior $path has an origin-request or origin-response Lambda@Edge function: it runs for the gates too"
  fi
done < <(behaviors "$WORK/config.json")

if [ ${#problems[@]} -gt 0 ]; then
  say "Distribution $DISTRIBUTION can't take the gates as it is:"
  for problem in "${problems[@]}"; do say "  - $problem"; done
  die "nothing changed"
fi
[ "$count" -gt 0 ] || die "no behavior of distribution $DISTRIBUTION sends requests to $ORIGIN: nothing to attach"

# --- the new config

jq --argjson origin "$desired_origin" --argjson group "$desired_group" --arg o "$ORIGIN" --arg g "$GATE_ORIGIN" \
  --arg gid "$GROUP_ID" --arg cache "$CACHING_DISABLED" --arg policy "$POLICY" '
  def readonly: (.AllowedMethods.Items | sort) as $m | ($m == ["GET","HEAD"] or $m == ["GET","HEAD","OPTIONS"]);
  def gate: if .TargetOriginId == $o or .TargetOriginId == $g or .TargetOriginId == $gid then
      .TargetOriginId = (if readonly then $gid else $g end) | .CachePolicyId = $cache | .OriginRequestPolicyId = $policy
    else . end;
  .Origins.Items = ([.Origins.Items[] | select(.Id != $g)] + [$origin]) | .Origins.Quantity = (.Origins.Items | length)
  | .DefaultCacheBehavior |= gate
  | if .CacheBehaviors.Items then .CacheBehaviors.Items |= map(gate) else . end
  | ([.DefaultCacheBehavior.TargetOriginId] + [.CacheBehaviors.Items[]?.TargetOriginId]) as $targets
  | .OriginGroups.Items = ([.OriginGroups.Items[]? | select(.Id != $gid)]
      + (if ($targets | index($gid)) then [$group] else [] end))
  | .OriginGroups.Quantity = (.OriginGroups.Items | length)
  | if .OriginGroups.Quantity == 0 then del(.OriginGroups.Items) else . end' "$WORK/config.json" >"$WORK/new.json"
chmod 600 "$WORK/new.json"

say "Distribution $DISTRIBUTION, behaviors sent to $ORIGIN:"
for change in "${changes[@]}"; do say "$change"; done
say "  the gates' origin: VPC origin $VPC_ORIGIN, X-Stilebase-Origin (the stack's origin secret), one connection"
say "  attempt, 2 s to connect, ${READ_TIMEOUT} s for an answer, ${KEEPALIVE} s keep-alive"

if jq -e -n --slurpfile a "$WORK/config.json" --slurpfile b "$WORK/new.json" '$a == $b' >/dev/null; then
  say "already attached: nothing to change"
else
  apply "Attach the gates to"
fi

# --- the install check, on a gate

[ -n "$CHECK_URL" ] || {
  say "Check it: run this again with --check-url https://your-site/a-priced-page, or see deploy/aws/README.md."
  exit 0
}
say "waiting for CloudFront to deploy the distribution…"
aws cloudfront wait distribution-deployed --id "$DISTRIBUTION" || die "CloudFront didn't finish deploying: check again later"
instance=$(aws autoscaling describe-auto-scaling-groups --auto-scaling-group-names "$GROUP" "${region[@]}" \
  --query 'AutoScalingGroups[0].Instances[?LifecycleState==`InService`] | [0].InstanceId' --output text) || instance=""
[[ "$instance" =~ ^i-[0-9a-f]+$ ]] || die "no gate in service in $GROUP to run the check on"
jq -n --arg url "$CHECK_URL" '{commands: ["systemd-run --quiet --pipe --wait -p EnvironmentFile=/etc/stilebase-gate/gate.env /usr/local/bin/stilebase-gate check " + ($url | @sh)]}' \
  >"$WORK/command.json"
command=$(aws ssm send-command --instance-ids "$instance" --document-name AWS-RunShellScript "${region[@]}" \
  --comment "stilebase-gate check" --parameters "file://$WORK/command.json" --query Command.CommandId --output text) ||
  die "couldn't run the check on $instance (Systems Manager)"
say "the install check, on $instance:"
aws ssm wait command-executed --command-id "$command" --instance-id "$instance" "${region[@]}" 2>/dev/null || true
aws ssm get-command-invocation --command-id "$command" --instance-id "$instance" "${region[@]}" --output json \
  >"$WORK/check.json" || die "couldn't read the check's result"
jq -r '.StandardOutputContent, .StandardErrorContent | select(. != "")' "$WORK/check.json" >&2
[ "$(jq -r .Status "$WORK/check.json")" = Success ] || die "the install check found problems (above)"
say "the install check passed"
