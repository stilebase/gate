#!/usr/bin/env bash
# Connects the gates of an AWS install (deploy/aws/README.md) to a CloudFront distribution, behavior by behavior, then
# runs the install check on a gate. Needs bash, the AWS CLI v2 and jq, with credentials for the distribution's account.
#
#   attach.sh --distribution <id> --origin <origin id> (--stack <name> | --terraform-outputs <file>)
#             [--region <the stack's region>] [--site-host] [--skip <path pattern>]... [--check-url <https://your-site/a-priced-page>]
#             [--yes]
#   attach.sh --detach --distribution <id> --origin <origin id> [--yes]
#
# --origin names the distribution's origin the gates stand in front of (the stack's Upstream). Only behaviors sent to
# it change, except those named with --skip (static files, say: they keep their cache, and agents read them free):
#   - those that take only GET, HEAD (and OPTIONS) go to an origin group: the gates first, your origin when the
#     gates can't be reached (CloudFront's 502 or 504);
#   - those that take writes go to the gates alone (a write has no way around the gate);
#   - each gets the managed CachingDisabled policy and an origin request policy carrying the visitor's address.
# The gates' origin (stilebase-gate-<origin>): the stack's VPC origin, X-Stilebase-Origin set to the origin secret, one
# connection attempt, a 2-second connection timeout, a 60-second response timeout (above the gate's 25-second budgets)
# and a 60-second keep-alive (below the gate's 65 idle). The distribution's error answers (400, 403, 404, 500, 502, 503,
# 504) are never cached: the gates answer each request on its own. A behavior's methods are never changed, and nothing
# already there is replaced: where the distribution has something the gates can't work with, it stops and says what.
# Before changing anything, it runs the gates' own check on one of them (Systems Manager): no change while they can't
# reach Stilebase or your origin.
#
# The Host your origin gets: with the stack's UpstreamHost, its own name, as CloudFront sent it; without, the
# visitor's. A behavior that sent your origin its own name before needs UpstreamHost on the stack, or --site-host
# when your origin serves your site's own name too.
#
# --detach sends those behaviors back to --origin and removes the gates' origin and origin group; their cache and
# origin request policies stay as attaching left them (the copy it saved holds the earlier ones).
set -euo pipefail

CACHING_DISABLED=4135ea2d-6df8-44a3-9df3-4b5a84be39ad
ALL_VIEWER=216adef6-5c7f-47e4-b989-5492eafa07d3                # AllViewer (the visitor's Host, no address)
ALL_VIEWER_AND_CLOUDFRONT=33f36d7e-f396-46d9-90e0-52428a34d9dc # AllViewerAndCloudFrontHeaders-2022-06
ALL_VIEWER_EXCEPT_HOST=b689b0a8-53d0-40ab-baf2-68738e2966ac    # AllViewerExceptHostHeader
READ_TIMEOUT=60
KEEPALIVE=60
CHECK_MINUTES=10
GATE_UPSTREAM_SECONDS=25 # the gate's own wait for the site (STILEBASE_UPSTREAM_TIMEOUT_MS)
UNCACHED_ERRORS="400 403 404 500 502 503 504"
# Every field of a distribution's config (the AWS CLI 2.34's). A CLI that doesn't know one drops it when it reads the
# distribution, and the update would reset it: such a CLI is refused. A field newer than this list can't be told
# apart: keep the CLI up to date.
CLOUDFRONT_FIELDS="ACMCertificateArn AdvertiseTrustStoreCaNames Aliases AllowedMethods AnycastIpListId Bucket
CacheBehaviors CachePolicyId CachedMethods CallerReference Certificate CertificateSource ClientCertificateArn
CloudFrontDefaultCertificate Comment Compress ConnectionAttempts ConnectionFunctionAssociation ConnectionMode
ConnectionTimeout ContinuousDeploymentPolicyId Cookies CustomErrorResponses CustomHeaders CustomOriginConfig
DefaultCacheBehavior DefaultRootObject DefaultTTL DefaultValue Definition DomainName Enabled ErrorCachingMinTTL
ErrorCode EventType FailoverCriteria FieldLevelEncryptionId Forward ForwardedValues FunctionARN FunctionAssociations
GeoRestriction GrpcConfig HTTPPort HTTPSPort HeaderName HeaderValue Headers HttpVersion IAMCertificateId Id
IgnoreCertificateExpiry IncludeBody IncludeCookies IpAddressType IsIPV6Enabled Items LambdaFunctionARN
LambdaFunctionAssociations Logging MaxTTL Members MinTTL MinimumProtocolVersion Mode Name OriginAccessControlId
OriginAccessIdentity OriginGroups OriginId OriginKeepaliveTimeout OriginMtlsConfig OriginPath OriginProtocolPolicy
OriginReadTimeout OriginRequestPolicyId OriginShield OriginShieldRegion OriginSslProtocols Origins OwnerAccountId
ParameterDefinitions PathPattern Prefix PriceClass Quantity QueryString QueryStringCacheKeys RealtimeLogConfigArn
Required ResponseCode ResponseCompletionTimeout ResponseHeadersPolicyId ResponsePagePath RestrictionType Restrictions
S3OriginConfig SSLSupportMethod SelectionCriteria SmoothStreaming Staging StatusCodes StringSchema TargetOriginId
TenantConfig TrustStoreConfig TrustStoreId TrustedKeyGroups TrustedSigners ViewerCertificate ViewerMtlsConfig
ViewerProtocolPolicy VpcOriginConfig VpcOriginId WebACLId WhitelistedNames"
# headers the gates set themselves or never send on (the gate's STILEBASE_UPSTREAM_HEADERS refuses them)
RESERVED_HEADERS="host connection keep-alive proxy-connection proxy-authenticate proxy-authorization te trailer
transfer-encoding upgrade content-length payment-signature x-payment x-stilebase-origin"

say() { printf '%s\n' "$*" >&2; }
die() {
  say "attach: $*"
  exit 1
}

DISTRIBUTION="" ORIGIN="" STACK="" TF_OUTPUTS="" REGION="" CHECK_URL="" YES=0 DETACH=0 SITE_HOST=0
SKIP=()
while [ $# -gt 0 ]; do
  case "$1" in
    --distribution) DISTRIBUTION=${2:-}; shift ;;
    --origin) ORIGIN=${2:-}; shift ;;
    --stack) STACK=${2:-}; shift ;;
    --terraform-outputs) TF_OUTPUTS=${2:-}; shift ;;
    --region) REGION=${2:-}; shift ;;
    --check-url) CHECK_URL=${2:-}; shift ;;
    --site-host) SITE_HOST=1 ;;
    --skip) SKIP+=("${2:-}"); shift ;;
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
[[ "$ORIGIN" =~ ^[A-Za-z0-9._:-]{1,100}$ ]] || die "--origin: the id of the distribution's origin the gates go in front of"
[[ "$ORIGIN" != stilebase-gate-* && "$ORIGIN" != stilebase-failover-* ]] || die "--origin: your site's origin, not the gates'"
GATE_ORIGIN="stilebase-gate-$ORIGIN"
GROUP_ID="stilebase-failover-$ORIGIN" # never another origin's gate id
if [ -n "$CHECK_URL" ]; then
  [[ "$CHECK_URL" =~ ^https://[A-Za-z0-9.-]+(:[0-9]+)?(/[A-Za-z0-9._~/%:@!$\&\(\)*+,\;=?-]*)?$ ]] ||
    die "--check-url: an https URL of a priced page, without quotes or spaces"
fi
region=()
[ -z "$REGION" ] || region=(--region "$REGION")
# "${region[@]}" with an empty array under set -u fails on bash 3.2 (macOS's): this form doesn't
regional() { aws "$@" ${region[@]+"${region[@]}"}; }

umask 077
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT

# the fields this CLI knows, from its own skeleton of the update
aws cloudfront update-distribution --generate-cli-skeleton input >"$WORK/skeleton.json" 2>/dev/null &&
  [ -s "$WORK/skeleton.json" ] &&
  unknown=$(jq -r --arg fields "$CLOUDFRONT_FIELDS" '[.DistributionConfig | .. | objects | keys[]] as $known
    | if ($known | length) == 0 then "(all: it lists none)"
      else [$fields | splits("\\s+") | select(. != "") | select(. as $f | $known | index($f) | not)] | join(", ") end' \
    "$WORK/skeleton.json" 2>/dev/null) || unknown="(it couldn't say which it knows)"
[ -z "$unknown" ] ||
  die "update the AWS CLI: this one ($(aws --version 2>&1 | cut -d' ' -f1)) doesn't know the distribution settings $unknown, and would drop them"

# --- the distribution as it is

aws cloudfront get-distribution-config --id "$DISTRIBUTION" --output json >"$WORK/current.json" ||
  die "couldn't read distribution $DISTRIBUTION"
ETAG=$(jq -r '.ETag' "$WORK/current.json")
jq '.DistributionConfig' "$WORK/current.json" >"$WORK/config.json"
ARN=$(aws cloudfront get-distribution --id "$DISTRIBUTION" --query Distribution.ARN --output text) ||
  die "couldn't read distribution $DISTRIBUTION"

jq -e --arg o "$ORIGIN" '[.Origins.Items[]? | select(.Id == $o)] | length == 1' "$WORK/config.json" >/dev/null ||
  die "distribution $DISTRIBUTION has no origin \"$ORIGIN\" (its origins: $(jq -r '[.Origins.Items[]?.Id] | join(", ")' "$WORK/config.json"))"

for skipped in ${SKIP[@]+"${SKIP[@]}"}; do
  [ "$skipped" != "(default)" ] || die "--skip: the default behavior can't be left out"
  jq -e --arg p "$skipped" --arg o "$ORIGIN" --arg g "$GATE_ORIGIN" --arg gid "$GROUP_ID" \
    'any(.CacheBehaviors.Items[]?; .PathPattern == $p and (.TargetOriginId as $t | [$o, $g, $gid] | index($t)))' \
    "$WORK/config.json" >/dev/null || die "--skip $skipped: no behavior with that path sends requests to $ORIGIN"
done
skipped() {
  local s
  for s in ${SKIP[@]+"${SKIP[@]}"}; do [ "$s" != "$1" ] || return 0; done
  return 1
}
jq -n '$ARGS.positional' --args ${SKIP[@]+"${SKIP[@]}"} >"$WORK/skip.json"

# --- the gates' own check, on one of them (Systems Manager): gate_check <name> [url]
# It also prints the SHA-256 of the origin secrets and of each upstream header's value the gate started with (the
# values never leave it), so the script can compare them with what CloudFront will send.
# shellcheck disable=SC2016 # run on the gate
LOADED='e=/etc/stilebase-gate; sed -n "s/^STILEBASE_ORIGIN_SECRETS=//p" $e/gate.env | tr "," "\n" | while IFS= read -r v; do [ -z "$v" ] || echo "loaded origin secret: $(printf %s "$v" | sha256sum | cut -c1-64)"; done; [ ! -r $e/upstream-headers ] || while IFS= read -r l; do case "$l" in *:*) n=$(printf %s "${l%%:*}" | tr -d " \t" | tr A-Z a-z); case "$n" in ""|"#"*) ;; *) echo "loaded header: $n $(printf %s "${l#*:}" | sed "s/^[[:space:]]*//; s/[[:space:]]*\$//" | sha256sum | cut -c1-64)" ;; esac ;; esac; done <$e/upstream-headers'
# A gate with an install key reaches Stilebase with its first request (SPEC section 11): after the distribution sends
# its requests to the gates, one HEAD for its domain before the check, so it finds the gate enrolled or enrolling, never
# "Stilebase not reached yet" on an install no visitor has reached. Never before: Stilebase would start proving the
# domain while the distribution still sends it to the site, and its first tries would fail (and then wait). It reaches
# the site like any visitor's HEAD. Without STILEBASE_DOMAIN (an install key takes the first request's host), it goes
# to --check-url's host or the distribution's first alternate domain name ($h, set before it).
WARM='d=$(sed -n "s/^STILEBASE_DOMAIN=//p" /etc/stilebase-gate/gate.env | cut -d, -f1); [ -n "$d" ] || d=$h; [ -z "$d" ] || curl -s -o /dev/null -m 10 -I -A "stilebase-attach (the install check)" -H "Host: $d" http://127.0.0.1:8080/ || true'
# Before the change, the gate's check may find an install key's gate not reached Stilebase yet (it asks with its first
# request, which only the change brings): whether the gate can reach Stilebase's API at all is asked here instead, a
# plain HTTPS request that enrolls nothing. Any answer will do.
REACH='u=$(sed -n "s/^STILEBASE_API_URL=//p" /etc/stilebase-gate/gate.env); u=${u:-https://stilebase.com}; if [ "$(curl -s -o /dev/null -m 10 -w "%{http_code}" "$u/" 2>/dev/null)" != 000 ]; then echo "ok:   Stilebase'"'"'s API answers the gate ($u)"; else echo "fail: Stilebase'"'"'s API can'"'"'t be reached from the gate ($u): it needs outbound HTTPS"; fi'
sha256() { # stdin's SHA-256, in hex
  if command -v sha256sum >/dev/null; then sha256sum; elif command -v shasum >/dev/null; then shasum -a 256; else openssl dgst -sha256 -r; fi |
    cut -c1-64
}
# 0: passed; 2: only an install key waiting for its site (Stilebase proves it through your distribution: only once
# the gates are attached), Stilebase maybe not reached yet (the gate asks it with its first request); 1: anything else

warm_host() { # the host for the HEAD when the gate has no STILEBASE_DOMAIN
  if [ -n "$CHECK_URL" ]; then
    local h=${CHECK_URL#https://}
    h=${h%%/*}
    echo "${h%%:*}"
  else
    jq -r '.Aliases.Items[0] // ""' "$WORK/config.json"
  fi
}

gate_check() {
  local what=$1 url=${2:-} warm=${3:-} instance command status
  instance=$(regional autoscaling describe-auto-scaling-groups --auto-scaling-group-names "$GROUP" \
    --query 'AutoScalingGroups[0].Instances[?LifecycleState==`InService`] | [0].InstanceId' --output text) || instance=""
  [[ "$instance" =~ ^i-[0-9a-f]+$ ]] || { say "no gate in service in $GROUP to run the check on"; return 1; }
  jq -n --arg url "$url" --arg loaded "$LOADED" --arg warm "${warm:+$WARM}" --arg reach "$REACH" \
    --arg host "$(warm_host)" '{commands: ([$loaded]
    + (if $warm == "" then [$reach] else ["h=" + ($host | @sh) + "; " + $warm] end) + [
    "systemd-run --quiet --pipe --wait -p EnvironmentFile=/etc/stilebase-gate/gate.env /usr/local/bin/stilebase-gate check"
    + (if $url == "" then "" else " " + ($url | @sh) end)])}' >"$WORK/command.json"
  command=$(regional ssm send-command --instance-ids "$instance" --document-name AWS-RunShellScript \
    --comment "stilebase-gate check" --parameters "file://$WORK/command.json" --query Command.CommandId --output text) ||
    { say "couldn't run the check on $instance (Systems Manager)"; return 1; }
  say "$what, on $instance:"
  status=Pending
  for _ in $(seq 1 $((CHECK_MINUTES * 12))); do
    if ! regional ssm get-command-invocation --command-id "$command" --instance-id "$instance" --output json \
      >"$WORK/check.json" 2>/dev/null; then
      sleep "${CHECK_POLL_SECONDS:-5}" # not registered yet
      continue
    fi
    status=$(jq -r .Status "$WORK/check.json")
    case "$status" in Pending | InProgress | Delayed) sleep "${CHECK_POLL_SECONDS:-5}" ;; *) break ;; esac
  done
  case "$status" in
    Pending | InProgress | Delayed)
      say "the check still runs after $CHECK_MINUTES minutes: see Systems Manager, command $command"
      return 1 ;;
  esac
  jq -r '(.StandardOutputContent | split("\n") | map(select(startswith("loaded ") | not)) | join("\n")),
    .StandardErrorContent | select(. != "")' "$WORK/check.json" >&2
  [ "$status" != Success ] || return 0
  if jq -e '[.StandardOutputContent | split("\n")[] | select(startswith("fail:"))]
      | any(test("^fail: +the install key is waiting for its site"))
        and all(test("^fail: +(the install key is waiting for its site|not connected yet|Stilebase not reached yet)"))' \
    "$WORK/check.json" >/dev/null; then
    return 2
  fi
  say "it found problems (above; its status: $status)"
  return 1
}

# every behavior: path ("(default)" for the default one), methods, target
behaviors() {
  jq -r '([.DefaultCacheBehavior | . + {PathPattern: "(default)"}] + (.CacheBehaviors.Items // []))[]
    | [.PathPattern, (.AllowedMethods.Items | sort | join(",")), .TargetOriginId] | @tsv' "$1"
}
read_only() { [ "$1" = "GET,HEAD" ] || [ "$1" = "GET,HEAD,OPTIONS" ]; }
same() { jq -e -n --slurpfile a "$1" --slurpfile b "$2" '$a == $b' >/dev/null; }

apply() { # the new config, after a yes
  local what=$1 saved answer
  if [ "$YES" != 1 ]; then
    [ -t 0 ] || die "nothing changed: run it in a terminal to answer, or with --yes"
    printf '%s distribution %s? [y/N] ' "$what" "$DISTRIBUTION" >&2
    read -r answer
    [[ "$answer" =~ ^[yY] ]] || die "nothing changed"
  fi
  # the distribution as it was, its origins' custom header values left out (secrets), readable only by you
  saved="distribution-$DISTRIBUTION-$(date -u +%Y%m%dT%H%M%SZ).json"
  jq '.DistributionConfig | .Origins.Items |= map(if .CustomHeaders.Items then
      .CustomHeaders.Items |= map(.HeaderValue = "(left out)") else . end)' "$WORK/current.json" >"$saved"
  say "the distribution as it was (custom header values left out): $saved"
  if ! aws cloudfront update-distribution --id "$DISTRIBUTION" --if-match "$ETAG" \
    --distribution-config "file://$WORK/new.json" --output json >"$WORK/updated.json" 2>"$WORK/error.txt"; then
    say "$(cat "$WORK/error.txt")"
    die "CloudFront refused it: nothing changed"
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
        | if .OriginGroups.Quantity == 0 then del(.OriginGroups.Items) else . end
      else . end
    | .Origins.Items |= map(select(.Id != $g)) | .Origins.Quantity = (.Origins.Items | length)' \
    "$WORK/config.json" >"$WORK/new.json"
  if same "$WORK/config.json" "$WORK/new.json"; then
    say "the gates aren't attached in front of $ORIGIN: nothing to do"
    exit 0
  fi
  say "Distribution $DISTRIBUTION, back to $ORIGIN:"
  while IFS=$'\t' read -r path _ target; do
    if [ "$target" = "$GATE_ORIGIN" ] || [ "$target" = "$GROUP_ID" ]; then
      say "  $path: to $ORIGIN (caching stays off: set your cache policy back if you had one)"
    fi
  done < <(behaviors "$WORK/config.json")
  say "  the gates' origin ($GATE_ORIGIN) and origin group removed"
  apply "Detach the gates from"
  exit 0
fi

# --- the stack

KEYS="vpc_origin_id origin_secret_arn key_secret_arn group_name load_balancer_dns_name upstream upstream_host domain
  upstream_headers_secret_arn"
if [ -n "$STACK" ]; then
  [ -z "$TF_OUTPUTS" ] || die "--stack or --terraform-outputs, not both"
  regional cloudformation describe-stacks --stack-name "$STACK" --output json >"$WORK/stack.json" ||
    die "couldn't read stack $STACK"
  jq '.Stacks[0] | ([.Outputs[]? | {(.OutputKey): .OutputValue}] + [.Parameters[]? | {(.ParameterKey): .ParameterValue}])
    | add // {} | {vpc_origin_id: .VpcOriginId, origin_secret_arn: .OriginSecretArn, key_secret_arn: .KeySecretArn,
      group_name: .GroupName,
      load_balancer_dns_name: .LoadBalancerDnsName, upstream: .Upstream, upstream_host: .UpstreamHost, domain: .Domain,
      upstream_headers_secret_arn: .UpstreamHeadersSecretArn}' \
    "$WORK/stack.json" >"$WORK/settings.json"
elif [ -n "$TF_OUTPUTS" ]; then
  [ -r "$TF_OUTPUTS" ] || die "--terraform-outputs: a file of \`terraform output -json\`"
  # the module's outputs at the top (a root module), or under one output holding the module (value = module.gate)
  jq '(if has("vpc_origin_id") then (if (.vpc_origin_id | type) == "object" then map_values(.value) else . end)
       else [.[] | .value | objects | select(has("vpc_origin_id"))] | if length == 1 then .[0] else {} end end)' \
    "$TF_OUTPUTS" >"$WORK/settings.json" 2>/dev/null || die "--terraform-outputs: not the JSON of \`terraform output -json\`"
else
  die "--stack <name> (CloudFormation) or --terraform-outputs <file> (Terraform: deploy/aws/README.md)"
fi
missing=$(jq -r --arg keys "$KEYS" '. as $s | [$keys | splits("\\s+") | select(. != "" and $s[.] == null)] | join(", ")' \
  "$WORK/settings.json")
[ -z "$missing" ] || die "the stack's outputs lack $missing (a stack from an older release? update it; Terraform: deploy/aws/README.md)"
setting() { jq -r --arg k "$1" '.[$k]' "$WORK/settings.json"; }
VPC_ORIGIN=$(setting vpc_origin_id) ORIGIN_SECRET_ARN=$(setting origin_secret_arn) GROUP=$(setting group_name)
LB_DNS=$(setting load_balancer_dns_name) UPSTREAM=$(setting upstream) UPSTREAM_HOST=$(setting upstream_host)
DOMAIN=$(setting domain) UPSTREAM_HEADERS=$(setting upstream_headers_secret_arn) KEY_SECRET_ARN=$(setting key_secret_arn)
for value in VPC_ORIGIN ORIGIN_SECRET_ARN GROUP LB_DNS; do
  [ -n "${!value}" ] || die "the stack's $value is empty"
done

ORIGIN_DOMAIN=$(jq -r --arg o "$ORIGIN" '.Origins.Items[] | select(.Id == $o) | .DomainName' "$WORK/config.json")
S3_ORIGIN=$(jq -r --arg o "$ORIGIN" '.Origins.Items[] | select(.Id == $o) | if .S3OriginConfig then 1 else 0 end' "$WORK/config.json")
jq --arg o "$ORIGIN" '.Origins.Items[] | select(.Id == $o)' "$WORK/config.json" >"$WORK/site-origin.json"
UPSTREAM_DOMAIN=$(sed -E 's#^https?://##; s#:[0-9]+$##' <<<"$UPSTREAM")

# the origin request policy: the visitor's Host and address, or (the stack sends your origin its own name) everything
# but the Host, the gates naming the site by the stack's Domain
if [ -n "$UPSTREAM_HOST" ]; then
  POLICY=$ALL_VIEWER_EXCEPT_HOST POLICY_NAME=AllViewerExceptHostHeader
else
  POLICY=$ALL_VIEWER_AND_CLOUDFRONT POLICY_NAME=AllViewerAndCloudFrontHeaders-2022-06
fi

# the origin secret: the current one (the first of "current,next"), only ever in files of this run
# a secret is read in its ARN's region, as the gates read it
secret_value() { aws secretsmanager get-secret-value --secret-id "$1" --region "$(cut -d: -f4 <<<"$1")" \
  --query SecretString --output text; }
secret_value "$ORIGIN_SECRET_ARN" >"$WORK/secret-raw" || die "couldn't read the origin secret"
cut -d, -f1 <"$WORK/secret-raw" | tr -d '\n' >"$WORK/secret"
length=$(wc -c <"$WORK/secret" | tr -d ' ')
grep -q -E '^[[:graph:]]+$' "$WORK/secret" && [ "$length" -ge 32 ] && [ "$length" -le 256 ] ||
  die "the origin secret isn't one the gates take (32 to 256 visible characters)"

jq -n --rawfile secret "$WORK/secret" --arg id "$GATE_ORIGIN" --arg dns "$LB_DNS" --arg vpc "$VPC_ORIGIN" \
  --argjson read "$READ_TIMEOUT" --argjson keep "$KEEPALIVE" '{
    Id: $id, DomainName: $dns, OriginPath: "",
    CustomHeaders: {Quantity: 1, Items: [{HeaderName: "X-Stilebase-Origin", HeaderValue: $secret}]},
    VpcOriginConfig: {VpcOriginId: $vpc, OriginReadTimeout: $read, OriginKeepaliveTimeout: $keep},
    ConnectionAttempts: 1, ConnectionTimeout: 2, OriginShield: {Enabled: false}, OriginAccessControlId: ""}' \
  >"$WORK/origin.json"
jq -n --arg id "$GROUP_ID" --arg g "$GATE_ORIGIN" --arg o "$ORIGIN" '{
    Id: $id, FailoverCriteria: {StatusCodes: {Quantity: 2, Items: [502, 504]}},
    Members: {Quantity: 2, Items: [{OriginId: $g}, {OriginId: $o}]}, SelectionCriteria: "default"}' >"$WORK/group.json"

# --- the gates as they run: their check, and what they loaded

PRECHECK=0
gate_check "the gates' check" || PRECHECK=$?
[ "$PRECHECK" != 1 ] || die "the gates aren't ready (above): nothing changed"
[ "$PRECHECK" != 2 ] ||
  say "the install key waits for its site: Stilebase proves it through your distribution, so once the gates are attached"
cp "$WORK/check.json" "$WORK/loaded.json"
loaded() { jq -r --arg p "$1" '.StandardOutputContent | split("\n")[] | select(startswith($p)) | ltrimstr($p)' "$WORK/loaded.json"; }
loaded "loaded origin secret: " >"$WORK/loaded-secrets"
loaded "loaded header: " >"$WORK/loaded-headers"

# --- what the distribution has that the gates can't work with

problems=() notes=()
# CloudFront reaches a VPC origin only from the security group it makes in the VPC (CloudFront-VPCOrigins-Service-SG),
# never from the VPC's address range (found on a real distribution, December 16, 2026): the gates' load balancer must
# let that group in, or every request through the gates fails
cloudfront_reaches_gates() {
  local groups vpc cloudfront
  regional elbv2 describe-load-balancers --query "LoadBalancers[?DNSName=='$LB_DNS'] | [0].[VpcId, join(',', SecurityGroups || \`[]\`)]" \
    --output text >"$WORK/lb.txt" 2>/dev/null || return 2
  read -r vpc groups <"$WORK/lb.txt"
  [[ "$vpc" =~ ^vpc- ]] || return 2
  cloudfront=$(regional ec2 describe-security-groups --filters "Name=vpc-id,Values=$vpc" \
    "Name=group-name,Values=CloudFront-VPCOrigins-Service-SG" --query 'SecurityGroups[0].GroupId' --output text 2>/dev/null) ||
    return 2
  [[ "$cloudfront" =~ ^sg- ]] || return 1
  [ -n "$groups" ] && [ "$groups" != None ] || return 1
  regional ec2 describe-security-groups --group-ids ${groups//,/ } --output json >"$WORK/lb-groups.json" 2>/dev/null || return 2
  jq -e --arg cf "$cloudfront" 'any(.SecurityGroups[].IpPermissions[]; (.IpProtocol == "-1" or
      ((.FromPort // 0) <= 80 and (.ToPort // 65535) >= 80)) and any(.UserIdGroupPairs[]?; .GroupId == $cf))' \
    "$WORK/lb-groups.json" >/dev/null
}
reach=0
cloudfront_reaches_gates || reach=$?
case $reach in
  0) ;;
  1) problems+=("the gates' load balancer doesn't let CloudFront in (from the security group CloudFront-VPCOrigins-Service-SG, on port 80): every request through the gates would fail; update the stack (or the module) to this release's") ;;
  *) notes+=("couldn't read the gates' load balancer and its security groups (elbv2 and ec2 describe calls): whether CloudFront can reach the gates is unchecked") ;;
esac
grep -q -x -F "$(sha256 <"$WORK/secret")" "$WORK/loaded-secrets" ||
  problems+=("the gates didn't start with the origin secret's current value (they read it when they start): replace them (aws autoscaling start-instance-refresh --auto-scaling-group-name $GROUP), wait for it to finish, then run this again")
while IFS=$'\t' read -r code page response; do
  problems+=("its custom error response for $code (${page:-no page}, answering ${response:-$code}) would replace the gates' answers: remove it")
done < <(jq -r '.CustomErrorResponses.Items[]? | select(((.ErrorCode == 403 or .ErrorCode == 503)
  and ((.ResponsePagePath // "") != "" or (.ResponseCode // "") != "")) or (.ResponseCode // "") == "200")
  | [.ErrorCode, (.ResponsePagePath // ""), (.ResponseCode // "")] | @tsv' "$WORK/config.json")

jq --arg id "$GATE_ORIGIN" '.Origins.Items[] | select(.Id == $id)' "$WORK/config.json" >"$WORK/existing-origin.json"
if [ -s "$WORK/existing-origin.json" ] && ! jq -e --arg vpc "$VPC_ORIGIN" '.VpcOriginConfig.VpcOriginId == $vpc' \
  "$WORK/existing-origin.json" >/dev/null; then
  problems+=("its origin \"$GATE_ORIGIN\" isn't this stack's (another stack's?): detach it first")
fi
jq --arg id "$GROUP_ID" '.OriginGroups.Items[]? | select(.Id == $id) | {Members, FailoverCriteria}' \
  "$WORK/config.json" >"$WORK/existing-group.json"
if [ -s "$WORK/existing-group.json" ] &&
  ! jq -e -n --slurpfile a "$WORK/existing-group.json" --slurpfile b "$WORK/group.json" \
    '$a[0].Members == $b[0].Members and $a[0].FailoverCriteria == $b[0].FailoverCriteria' >/dev/null; then
  problems+=("its origin group \"$GROUP_ID\" isn't the gates' (changed by hand?): remove it first")
fi
# what the gates can't do as CloudFront did: sign for a private bucket, add a path, add the origin's own headers
if jq -e '(.OriginAccessControlId // "") != "" or (.S3OriginConfig.OriginAccessIdentity // "") != ""' "$WORK/site-origin.json" >/dev/null; then
  problems+=("$ORIGIN is reached with an origin access control or identity (a private bucket): the gates can't sign their requests to it")
fi
path_prefix=$(jq -r '.OriginPath // ""' "$WORK/site-origin.json")
[ -z "$path_prefix" ] ||
  problems+=("$ORIGIN has an origin path ($path_prefix), which the gates wouldn't add: serve the site at the origin's root, or remove the path")
reserved=$(jq -r --arg names "$RESERVED_HEADERS" '($names | [splits("\\s+") | select(. != "")]) as $r
  | [.CustomHeaders.Items[]?.HeaderName | select(ascii_downcase | gsub("_"; "-") as $n
      | ($r | index($n)) or ($n | startswith("x-forwarded-")) or ($n | startswith("stilebase-")))] | join(", ")' \
  "$WORK/site-origin.json")
if [ -n "$reserved" ]; then
  problems+=("CloudFront adds $reserved to requests to $ORIGIN, which the gates set themselves or never send on: remove them from the origin (your origin must do without them)")
else
  # each header CloudFront adds for your origin, as the gates send it: its name and value's SHA-256 (values never shown)
  absent=() different=()
  count=$(jq '.CustomHeaders.Quantity // 0' "$WORK/site-origin.json")
  i=-1
  while [ $((i += 1)) -lt "$count" ]; do
    name=$(jq -r --argjson i "$i" '.CustomHeaders.Items[$i].HeaderName' "$WORK/site-origin.json")
    lower=$(tr 'A-Z' 'a-z' <<<"$name")
    hash=$(jq -j --argjson i "$i" '.CustomHeaders.Items[$i].HeaderValue | sub("^\\s+"; "") | sub("\\s+$"; "")' \
      "$WORK/site-origin.json" | sha256)
    if grep -q -x -F "$lower $hash" "$WORK/loaded-headers"; then
      continue
    elif awk -v n="$lower" '$1 == n {found = 1} END {exit !found}' "$WORK/loaded-headers"; then
      different+=("$name")
    else
      absent+=("$name")
    fi
  done
  if [ ${#absent[@]} -gt 0 ]; then
    where="a secret, one \"Name: value\" line each, set as the stack's UpstreamHeadersSecretArn (deploy/aws/README.md)"
    [ -z "$UPSTREAM_HEADERS" ] ||
      where="the secret the stack's UpstreamHeadersSecretArn names, one \"Name: value\" line each, then replace the gates (aws autoscaling start-instance-refresh --auto-scaling-group-name $GROUP: they read it when they start)"
    problems+=("CloudFront adds ${absent[*]} to requests to $ORIGIN, and the gates don't: put them in $where, then run this again")
  fi
  if [ ${#different[@]} -gt 0 ]; then
    problems+=("the gates send ${different[*]} with another value than CloudFront does for $ORIGIN: put the same in the stack's upstream headers secret, replace the gates (aws autoscaling start-instance-refresh --auto-scaling-group-name $GROUP), then run this again")
  fi
fi
read_timeout=$(jq -r '.CustomOriginConfig.OriginReadTimeout // .VpcOriginConfig.OriginReadTimeout // 30' "$WORK/site-origin.json")
if [ "$read_timeout" -gt "$GATE_UPSTREAM_SECONDS" ]; then
  notes+=("CloudFront waits ${read_timeout} s for $ORIGIN, the gates ${GATE_UPSTREAM_SECONDS} s: a page your site takes longer to start answering will get a 503")
fi
# with UpstreamHost, the gates get your origin's name as Host: an install key then needs the stack's Domain to know the
# site (only the key's first four characters are read)
# with UpstreamHost, your origin gets its own name: from the gates, and from CloudFront when they can't be reached
if [ -n "$UPSTREAM_HOST" ] && [ "$(tr 'A-Z' 'a-z' <<<"$UPSTREAM_HOST")" != "$(tr 'A-Z' 'a-z' <<<"$ORIGIN_DOMAIN")" ]; then
  problems+=("the stack's UpstreamHost ($UPSTREAM_HOST) isn't $ORIGIN's name ($ORIGIN_DOMAIN), which CloudFront sends when the gates can't be reached: set UpstreamHost to $ORIGIN_DOMAIN")
fi
if [ -n "$UPSTREAM_HOST" ] && [ -z "$DOMAIN" ]; then
  secret_value "$KEY_SECRET_ARN" >"$WORK/key" 2>/dev/null || : >"$WORK/key"
  kind=$(head -c 4 "$WORK/key")
  rm -f "$WORK/key"
  case "$kind" in
    sbi_) problems+=("the stack's key is an install key (sbi_…) and the gates get $UPSTREAM_HOST as Host: set the stack's Domain to your site's (the gates would enroll the wrong site)") ;;
    sbk_) ;;
    *) notes+=("couldn't tell the stack's key (not put in yet, or not readable): if it's an install key (sbi_…), set the stack's Domain to your site's") ;;
  esac
fi
if [ -n "$(jq -r '.ContinuousDeploymentPolicyId // ""' "$WORK/config.json")" ]; then
  notes+=("it has a staging distribution (continuous deployment): the share of traffic sent there skips the gates until you attach it too")
fi
stack_tag=$(aws cloudfront list-tags-for-resource --resource "$ARN" \
  --query "Tags.Items[?Key=='aws:cloudformation:stack-name'].Value | [0]" --output text 2>/dev/null) || stack_tag=""
if [ -n "$stack_tag" ] && [ "$stack_tag" != None ]; then
  notes+=("CloudFormation stack $stack_tag manages it: its next update undoes this. Put the same settings in its template (deploy/aws/README.md)")
fi
if [ -n "$UPSTREAM_DOMAIN" ] && [ "$UPSTREAM_DOMAIN" != "$ORIGIN_DOMAIN" ]; then
  notes+=("the gates send requests to $UPSTREAM (the stack's Upstream), and $ORIGIN is $ORIGIN_DOMAIN: make sure they're the same site")
fi

changes=() ungated=() count=0
while IFS=$'\t' read -r path methods target; do
  if skipped "$path"; then
    if [ "$target" = "$ORIGIN" ]; then
      ungated+=("  $path: left out (--skip): agents read it free")
    else
      ungated+=("  $path: left out (--skip), back to $ORIGIN (caching stays off: set your cache policy back if you had one): agents read it free")
    fi
    continue
  fi
  if [ "$target" != "$ORIGIN" ] && [ "$target" != "$GATE_ORIGIN" ] && [ "$target" != "$GROUP_ID" ]; then
    # a way to the same site that isn't through the gates: an origin of its name, or an origin group with one
    if jq -e --arg t "$target" --arg o "$ORIGIN" --arg d "$ORIGIN_DOMAIN" '
        ([.Origins.Items[] | select(.DomainName == $d) | .Id] + [$o]) as $site
        | any(.Origins.Items[]; .Id == $t and .DomainName == $d)
          or any(.OriginGroups.Items[]?; .Id == $t and any(.Members.Items[]; .OriginId as $m | $site | index($m)))' \
      "$WORK/config.json" >/dev/null; then
      ungated+=("  $path ($target): reaches your site WITHOUT the gates, agents read it free (attach that origin too, or change it)")
    else
      ungated+=("  $path ($target): another origin")
    fi
    continue
  fi
  count=$((count + 1))
  if [ "$path" != "(default)" ] && jq -e -n --arg p "$path" '$p | test("\\.(css|m?js|map|png|jpe?g|gif|svg|webp|avif|ico|woff2?|ttf|otf|eot|mp4|webm|mp3|wasm)$|(^|/)(static|assets|_next|images|img|fonts|media|dist|build)(/|$)"; "i")' >/dev/null; then
    notes+=("behavior $path looks like static files: through the gates it loses CloudFront's cache, and every request reaches them; run with --skip '$path' to leave it out (agents read it free)")
  fi
  jq --arg p "$path" 'if $p == "(default)" then .DefaultCacheBehavior
    else .CacheBehaviors.Items[] | select(.PathPattern == $p) end' "$WORK/config.json" >"$WORK/behavior.json"
  if ! jq -e '.CachePolicyId' "$WORK/behavior.json" >/dev/null; then
    problems+=("behavior $path uses the legacy cache settings (ForwardedValues): switch it to a cache policy first, then run this again")
    continue
  fi
  orp=$(jq -r '.OriginRequestPolicyId // ""' "$WORK/behavior.json")
  # the Host your origin got until now: its own name (no policy, or AllViewerExceptHostHeader) or the visitor's
  # (AllViewer, AllViewerAndCloudFrontHeaders); any other policy is refused. These managed ones are replaced, the
  # visitor's address added (the earlier attach's own included, whatever the stack says now).
  case "$orp" in
    "" | "$ALL_VIEWER_EXCEPT_HOST") own_name=1 ;;
    "$ALL_VIEWER" | "$ALL_VIEWER_AND_CLOUDFRONT") own_name=0 ;;
    *)
      if [ -n "$UPSTREAM_HOST" ]; then
        problems+=("behavior $path has origin request policy $orp: the gates need $POLICY_NAME (the visitor's address, your origin keeping its own name as Host); set it, then run this again")
      else
        problems+=("behavior $path has origin request policy $orp: the gates need the visitor's address. If $ORIGIN serves your site's own name, set $POLICY_NAME on the behavior; if it needs its own name ($ORIGIN_DOMAIN) as Host, set the stack's UpstreamHost to it (and Domain) instead. Then run this again")
      fi
      continue ;;
  esac
  # a cache policy with Host in its key sends your origin the visitor's Host too
  cache_policy=$(jq -r '.CachePolicyId' "$WORK/behavior.json")
  if [ "$own_name" = 1 ] && [ "$cache_policy" != "$CACHING_DISABLED" ]; then
    if aws cloudfront get-cache-policy --id "$cache_policy" --output json >"$WORK/cache-policy.json" 2>/dev/null; then
      if jq -e '.CachePolicy.CachePolicyConfig.ParametersInCacheKeyAndForwardedToOrigin.HeadersConfig
          | .HeaderBehavior == "whitelist" and any(.Headers.Items[]?; ascii_downcase == "host")' \
        "$WORK/cache-policy.json" >/dev/null; then
        own_name=0
      fi
    else
      notes+=("couldn't read behavior $path's cache policy $cache_policy: if it has Host in its key, your origin got the visitor's Host")
    fi
  fi
  if [ "$target" = "$ORIGIN" ] && [ -n "$UPSTREAM_HOST" ] && [ "$own_name" = 0 ]; then
    problems+=("behavior $path sends $ORIGIN the visitor's Host, and with the stack's UpstreamHost it would get $UPSTREAM_HOST: remove UpstreamHost from the stack and run with --site-host")
    continue
  fi
  if [ -z "$UPSTREAM_HOST" ] && [ "$own_name" = 1 ] && [ "$SITE_HOST" != 1 ]; then
    problems+=("behavior $path sends $ORIGIN its own name ($ORIGIN_DOMAIN) as Host, and the gates would send your site's: set the stack's UpstreamHost to $ORIGIN_DOMAIN (and Domain), or run with --site-host if $ORIGIN serves your site's own name too")
    continue
  fi
  # what a VPC origin (the gates') can't serve
  if jq -e '.LambdaFunctionAssociations.Items[]? | select(.EventType == "origin-request" or .EventType == "origin-response")' \
    "$WORK/behavior.json" >/dev/null; then
    problems+=("behavior $path has an origin-request or origin-response Lambda@Edge function, which CloudFront doesn't run for a VPC origin (the gates'): move it to a viewer trigger, or --skip '$path'")
    continue
  fi
  if jq -e '.GrpcConfig.Enabled == true' "$WORK/behavior.json" >/dev/null; then
    problems+=("behavior $path takes gRPC, which a VPC origin (the gates') doesn't: --skip '$path'")
    continue
  fi
  if [ "$S3_ORIGIN" = 1 ] && [ -z "$UPSTREAM_HOST" ]; then
    problems+=("$ORIGIN is an S3 origin, which answers only to its own name: set the stack's UpstreamHost to $ORIGIN_DOMAIN (and Domain)")
    continue
  fi
  if read_only "$methods"; then
    want=$GROUP_ID how="the gates, then $ORIGIN on 502/504"
  else
    want=$GATE_ORIGIN how="the gates alone (it takes writes: no way around them)"
  fi
  extra=""
  [ "$(jq -r '.CachePolicyId' "$WORK/behavior.json")" = "$CACHING_DISABLED" ] || extra="; caching off"
  [ "$orp" = "$POLICY" ] || extra="$extra; $POLICY_NAME"
  if [ "$target" = "$want" ] && [ -z "$extra" ]; then
    changes+=("  $path ($methods): already $how")
  else
    changes+=("  $path ($methods): $how$extra")
  fi
  if jq -e '.FunctionAssociations.Items[]? | select(.EventType == "viewer-request")' "$WORK/behavior.json" >/dev/null; then
    notes+=("behavior $path has a viewer-request CloudFront Function: if it picks the origin, requests skip the gates")
  fi
done < <(behaviors "$WORK/config.json")

if [ ${#problems[@]} -gt 0 ]; then
  say "Distribution $DISTRIBUTION can't take the gates as it is:"
  for problem in "${problems[@]}"; do say "  - $problem"; done
  die "nothing changed"
fi
[ "$count" -gt 0 ] || die "no behavior of distribution $DISTRIBUTION sends requests to $ORIGIN: nothing to attach"

# --- the new config

jq --slurpfile origin "$WORK/origin.json" --slurpfile group "$WORK/group.json" --arg o "$ORIGIN" \
  --arg g "$GATE_ORIGIN" --arg gid "$GROUP_ID" --arg cache "$CACHING_DISABLED" --arg policy "$POLICY" \
  --slurpfile skip "$WORK/skip.json" --arg errors "$UNCACHED_ERRORS" '
  def readonly: (.AllowedMethods.Items | sort) as $m | ($m == ["GET","HEAD"] or $m == ["GET","HEAD","OPTIONS"]);
  def ours: .TargetOriginId == $o or .TargetOriginId == $g or .TargetOriginId == $gid;
  def gate: if ours and (.PathPattern as $p | $skip[0] | index($p)) then .TargetOriginId = $o
    elif ours then
      .TargetOriginId = (if readonly then $gid else $g end) | .CachePolicyId = $cache | .OriginRequestPolicyId = $policy
    else . end;
  # the gates answer each request on its own (a block, a retry, a failure reaching your origin): no error cached
  def uncached($code): if any(.CustomErrorResponses.Items[]?; .ErrorCode == $code)
      then .CustomErrorResponses.Items |= map(if .ErrorCode == $code then .ErrorCachingMinTTL = 0 else . end)
      else .CustomErrorResponses.Items = ((.CustomErrorResponses.Items // []) + [{ErrorCode: $code, ResponsePagePath: "", ResponseCode: "", ErrorCachingMinTTL: 0}]) end;
  # an entry already there replaced where it is: CloudFront keeps the order, so an attached distribution compares the
  # same and its check runs without a question (found on a real distribution, December 17, 2026)
  def put($id; $new): if any(.[]; .Id == $id) then map(if .Id == $id then $new[] else . end) else . + $new end;
  .Origins.Items |= put($g; $origin) | .Origins.Quantity = (.Origins.Items | length)
  | .DefaultCacheBehavior |= gate
  | if .CacheBehaviors.Items then .CacheBehaviors.Items |= map(gate) else . end
  | ([.DefaultCacheBehavior.TargetOriginId] + [.CacheBehaviors.Items[]?.TargetOriginId]) as $targets
  | .OriginGroups.Items = ((.OriginGroups.Items // [])
      | if ($targets | index($gid)) then put($gid; $group) else map(select(.Id != $gid)) end)
  | .OriginGroups.Quantity = (.OriginGroups.Items | length)
  | if .OriginGroups.Quantity == 0 then del(.OriginGroups.Items) else . end
  | reduce ($errors | splits(" ") | tonumber) as $code (.; uncached($code))
  | .CustomErrorResponses.Quantity = (.CustomErrorResponses.Items | length)' "$WORK/config.json" >"$WORK/new.json"

say "Distribution $DISTRIBUTION, behaviors sent to $ORIGIN:"
for change in "${changes[@]}"; do say "$change"; done
say "  the gates' origin ($GATE_ORIGIN): VPC origin $VPC_ORIGIN, X-Stilebase-Origin (the stack's origin secret),"
say "  one connection attempt, 2 s to connect, ${READ_TIMEOUT} s for an answer, ${KEEPALIVE} s keep-alive"
say "  no error answer cached ($UNCACHED_ERRORS), for every behavior of the distribution"
if [ ${#ungated[@]} -gt 0 ]; then
  say "Not through the gates:"
  for line in "${ungated[@]}"; do say "$line"; done
fi
if [ ${#notes[@]} -gt 0 ]; then
  for note in "${notes[@]}"; do say "note: $note"; done
fi

if same "$WORK/config.json" "$WORK/new.json"; then
  say "already attached: nothing to change"
else
  apply "Attach the gates to"
fi
UNDO="to undo it: $0 --detach --distribution $DISTRIBUTION --origin $ORIGIN"

# --- the install check, on a gate

[ -n "$CHECK_URL" ] || {
  say "Check it: run this again with --check-url https://your-site/a-priced-page, or see deploy/aws/README.md."
  exit 0
}
say "waiting for CloudFront to deploy the distribution…"
aws cloudfront wait distribution-deployed --id "$DISTRIBUTION" ||
  die "CloudFront didn't finish deploying: run this again later to check ($UNDO)"
if [ "$PRECHECK" = 2 ]; then # the key first: until Stilebase proves the site, every request passes
  gate_check "the gates' check" "" warm || case $? in
    2) die "the install key still waits for its site: Stilebase proves it within a few minutes (approve the site in Stilebase if it asks), then run this again to check; or $UNDO" ;;
    *) die "the gates' check failed (above): fix it, or $UNDO" ;;
  esac
fi
gate_check "the install check" "$CHECK_URL" warm || case $? in
  2) die "the install key still waits for its site: Stilebase proves it within a few minutes (approve the site in Stilebase if it asks), then run this again to check; or $UNDO" ;;
  *) die "the install check failed (above): fix it, or $UNDO" ;;
esac
say "the install check passed"
