#!/usr/bin/env bash
# attach.sh's test: a distribution and a stack answered by a stand-in AWS CLI (bin/aws), every case checked on what
# the script would send CloudFront. Needs bash and jq; no AWS. ATTACH_BASH=/bin/bash runs it on macOS's bash 3.2.
set -euo pipefail

HERE=$(cd "$(dirname "$0")" && pwd)
ATTACH="$HERE/../../attach.sh"
BASH_UNDER_TEST=${ATTACH_BASH:-bash}
T=$(mktemp -d)
export T PATH="$HERE/bin:$PATH" CHECK_POLL_SECONDS=0
trap 'rm -rf "$T"' EXIT
cd "$T" # where the script saves the distribution as it was

failed=0
pass() { echo "ok:   $1"; }
fail() {
  echo "FAIL: $1"
  failed=1
}
expect() { # what, got, want
  if [ "$2" = "$3" ]; then pass "$1"; else fail "$1: got [$2], want [$3]"; fi
}
calls() { grep -c -e "$1" "$T/calls.log" || true; }
new() { jq -r "$1" "$T/updated.json"; }
saved() { sed -n 's/^the distribution as it was (custom header values left out): //p' "$T/out.txt"; }
redeploy() { # the distribution as the last update left it
  jq -n --slurpfile c "$T/updated.json" --arg e "$1" '{ETag: $e, DistributionConfig: $c[0]}' >"$T/distribution.json"
  : >"$T/calls.log"
}
change() { # a jq change to the distribution's config
  jq ".DistributionConfig |= ($1)" "$T/distribution.json" >"$T/d" && mv "$T/d" "$T/distribution.json"
}

SECRET=s3cr3t-origin-value-0123456789abcdefABCDEF
CACHING_DISABLED=4135ea2d-6df8-44a3-9df3-4b5a84be39ad
ALL_VIEWER=216adef6-5c7f-47e4-b989-5492eafa07d3
ALL_VIEWER_AND_CLOUDFRONT=33f36d7e-f396-46d9-90e0-52428a34d9dc
EXCEPT_HOST=b689b0a8-53d0-40ab-baf2-68738e2966ac
G=stilebase-gate-site
GROUP=stilebase-failover-site

sha() { printf '%s' "$1" | { sha256sum 2>/dev/null || shasum -a 256; } | cut -c1-64; }
gate_loaded() { # what the gates started with: "secret,secret" then "name value"...
  local secrets=$1 v
  shift
  : >"$T/loaded"
  for v in ${secrets//,/ }; do echo "loaded origin secret: $(sha "$v")" >>"$T/loaded"; done
  for v in "$@"; do echo "loaded header: ${v%% *} $(sha "${v#* }")" >>"$T/loaded"; done
}

behavior() { # path target methods...
  local path=$1 target=$2
  shift 2
  jq -n --arg p "$path" --arg t "$target" --args '{PathPattern: $p, TargetOriginId: $t,
    AllowedMethods: {Quantity: ($ARGS.positional | length), Items: $ARGS.positional,
      CachedMethods: {Quantity: 2, Items: ["GET", "HEAD"]}},
    CachePolicyId: "658327ea-f89d-4fab-a63d-7e88639e58f6", ViewerProtocolPolicy: "redirect-to-https", Compress: true}' "$@"
}

# a distribution: the default behavior (every method) and /blog/* (GET, HEAD) on the site's origin, /assets/* on S3
fresh() {
  rm -f "$T"/*.json "$T/refuse-update" "$T/calls.log" "$T/instance" "$T/check-pending" "$T/tag" "$T"/check-* "$T"/lb-*
  : >"$T/calls.log"
  printf '%s,next-secret-value-0123456789abcdefABCDEF\n' "$SECRET" >"$T/origin-secret"
  printf 'sbk_0123456789abcdef_secret\n' >"$T/key-secret"
  gate_loaded "$SECRET,next-secret-value-0123456789abcdefABCDEF" "x-own-secret owners-own-origin-secret"
  echo '{"Status": "Success", "StandardOutputContent": "ok: the key\nok: Stilebase reached\n", "StandardErrorContent": ""}' >"$T/check-result"
  local default blog assets
  default=$(behavior "" site GET HEAD OPTIONS PUT POST PATCH DELETE | jq 'del(.PathPattern)')
  blog=$(behavior "/blog/*" site GET HEAD)
  assets=$(behavior "/assets/*" assets GET HEAD)
  jq -n --argjson d "$default" --argjson b "$blog" --argjson a "$assets" '{ETag: "E1", DistributionConfig: {
    CallerReference: "ref", Comment: "", Enabled: true,
    Origins: {Quantity: 2, Items: [
      {Id: "site", DomainName: "origin.shop.example", OriginPath: "", CustomHeaders: {Quantity: 1,
         Items: [{HeaderName: "X-Own-Secret", HeaderValue: "owners-own-origin-secret"}]},
       CustomOriginConfig: {HTTPPort: 80, HTTPSPort: 443, OriginProtocolPolicy: "https-only"},
       ConnectionAttempts: 3, ConnectionTimeout: 10},
      {Id: "assets", DomainName: "assets.s3.amazonaws.com", OriginPath: "", CustomHeaders: {Quantity: 0},
       S3OriginConfig: {OriginAccessIdentity: ""}, ConnectionAttempts: 3, ConnectionTimeout: 10}]},
    OriginGroups: {Quantity: 0},
    DefaultCacheBehavior: $d,
    CacheBehaviors: {Quantity: 2, Items: [$b, $a]},
    CustomErrorResponses: {Quantity: 1, Items: [{ErrorCode: 404, ResponsePagePath: "/404.html", ResponseCode: "404", ErrorCachingMinTTL: 10}]}}}' \
    >"$T/distribution.json"
  stack ""
}
stack() { # upstream host, domain, the upstream headers' secret
  jq -n --arg host "${1:-}" --arg domain "${2:-}" --arg headers "${3-arn:aws:secretsmanager:eu-west-1:111122223333:secret:headers-AbCdEf}" '{Stacks: [{
    Outputs: [
      {OutputKey: "VpcOriginId", OutputValue: "vo_0123"},
      {OutputKey: "OriginSecretArn", OutputValue: "arn:aws:secretsmanager:eu-west-1:111122223333:secret:origin-AbCdEf"},
      {OutputKey: "KeySecretArn", OutputValue: "arn:aws:secretsmanager:eu-west-1:111122223333:secret:key-AbCdEf"},
      {OutputKey: "GroupName", OutputValue: "shop-gates"},
      {OutputKey: "LoadBalancerDnsName", OutputValue: "shop-nlb-123.elb.eu-west-1.amazonaws.com"}],
    Parameters: [{ParameterKey: "Upstream", ParameterValue: "https://origin.shop.example"},
      {ParameterKey: "UpstreamHost", ParameterValue: $host}, {ParameterKey: "Domain", ParameterValue: $domain},
      {ParameterKey: "UpstreamHeadersSecretArn", ParameterValue: $headers}]}]}' \
    >"$T/stack.json"
}
run_attach() { "$BASH_UNDER_TEST" "$ATTACH" "$@" </dev/null 2>"$T/out.txt"; }
attach() { run_attach --distribution E2ABCDEF123 --origin site "$@"; }

echo "== attached"
fresh
attach --stack shop --site-host --yes && pass "attached" || fail "attach: $(cat "$T/out.txt")"
expect "the gates' origin" "$(new '.Origins.Items[] | select(.Id == "stilebase-gate-site") | [.DomainName, .VpcOriginConfig.VpcOriginId,
  .VpcOriginConfig.OriginReadTimeout, .VpcOriginConfig.OriginKeepaliveTimeout, .ConnectionAttempts, .ConnectionTimeout] | join(" ")')" \
  "shop-nlb-123.elb.eu-west-1.amazonaws.com vo_0123 60 60 1 2"
expect "... its header: the current origin secret" \
  "$(new '.Origins.Items[] | select(.Id == "stilebase-gate-site") | .CustomHeaders.Items[] | "\(.HeaderName)=\(.HeaderValue)"')" \
  "X-Stilebase-Origin=$SECRET"
expect "the site's origin unchanged" "$(new '.Origins.Items[] | select(.Id == "site") | .ConnectionAttempts')" "3"
expect "an origin group: the gates, then the site on 502/504" \
  "$(new '.OriginGroups | [.Quantity, (.Items[0] | .Id, (.Members.Items | map(.OriginId) | join(",")), (.FailoverCriteria.StatusCodes.Items | map(tostring) | join(",")))] | join(" ")')" \
  "1 $GROUP $G,site 502,504"
expect "the default behavior (writes): the gates alone" "$(new '.DefaultCacheBehavior.TargetOriginId')" "$G"
expect "/blog/* (read-only): the origin group" "$(new '.CacheBehaviors.Items[0].TargetOriginId')" "$GROUP"
expect "... caching off, the visitor's headers" \
  "$(new '[.DefaultCacheBehavior, .CacheBehaviors.Items[0]] | map(.CachePolicyId + " " + .OriginRequestPolicyId) | unique | join("|")')" \
  "$CACHING_DISABLED $ALL_VIEWER_AND_CLOUDFRONT"
expect "... their methods unchanged" "$(new '.DefaultCacheBehavior.AllowedMethods.Quantity, .CacheBehaviors.Items[0].AllowedMethods.Quantity' | tr '\n' ' ')" "7 2 "
expect "/assets/* (another origin) untouched" "$(new '.CacheBehaviors.Items[1] | .TargetOriginId + " " + .CachePolicyId + " " + (.OriginRequestPolicyId // "-")')" \
  "assets 658327ea-f89d-4fab-a63d-7e88639e58f6 -"
expect "no error cached, the 404 page kept" \
  "$(new '.CustomErrorResponses | [.Quantity, (.Items[] | "\(.ErrorCode):\(.ErrorCachingMinTTL):\(.ResponsePagePath // "-")")] | join(" ")')" \
  "7 404:0:/404.html 400:0: 403:0: 500:0: 502:0: 503:0: 504:0:"
expect "the rest of the distribution untouched" \
  "$(jq -n --slurpfile a "$T/distribution.json" --slurpfile b "$T/updated.json" 'def rest: del(.Origins, .OriginGroups, .DefaultCacheBehavior, .CacheBehaviors, .CustomErrorResponses);
    ($a[0].DistributionConfig | rest) == ($b[0] | rest)')" "true"
expect "... sent with the ETag read" "$(calls 'update-distribution --id E2ABCDEF123 --if-match E1')" "1"
expect "the secret never shown" "$(grep -c "$SECRET" "$T/out.txt" || true)" "0"
expect "the earlier config saved" "$(jq -r '.DefaultCacheBehavior.TargetOriginId' "$(saved)" 2>/dev/null)" "site"
expect "... readable only by its owner" "$(ls -l "$(saved)" | cut -c1-10)" "-rw-------"
expect "... without the origins' secrets" "$(grep -c "owners-own-origin-secret" "$(saved)" || true)" "0"
expect "the gates checked first, without a URL" "$(calls 'ssm send-command') $(jq -r '.commands[-1]' "$T/command-1.json" | sed 's/.* //')" \
  "1 check"
expect "... before the change" "$(grep -n -e 'ssm send-command' -e 'update-distribution --id' "$T/calls.log" | cut -d' ' -f2 | tr '\n' ' ')" \
  "send-command update-distribution "
expect "... sending nothing to the site first (the distribution still sends it the requests)" \
  "$(jq -r '.commands | length' "$T/command-1.json") $(jq -r '.commands[1]' "$T/command-1.json" | grep -c -- ' -I ')" "3 0"
# whether the gate can reach Stilebase's API at all, asked instead (a new install key's gate hasn't asked it yet)
reach_dir=$(mktemp -d) && mkdir -p "$reach_dir/etc" "$reach_dir/bin"
reach=$(jq -r '.commands[1]' "$T/command-1.json" | sed "s#/etc/stilebase-gate#$reach_dir/etc#g")
printf '#!/bin/sh\nprintf "%%s\\n" "$@" >"%s/curl-args"\nprintf 404\n' "$reach_dir" >"$reach_dir/bin/curl" && chmod +x "$reach_dir/bin/curl"
printf 'STILEBASE_API_URL=https://api.example\n' >"$reach_dir/etc/gate.env"
expect "... Stilebase's API answering (any answer)" "$(PATH="$reach_dir/bin:$PATH" bash -c "$reach")" \
  "ok:   Stilebase's API answers the gate (https://api.example)"
expect "... asked at its root" "$(tail -1 "$reach_dir/curl-args")" "https://api.example/"
: >"$reach_dir/etc/gate.env"
PATH="$reach_dir/bin:$PATH" bash -c "$reach" >/dev/null
expect "... Stilebase's own address when none is set" "$(tail -1 "$reach_dir/curl-args")" "https://stilebase.com/"
printf '#!/bin/sh\nprintf 000\nexit 28\n' >"$reach_dir/bin/curl"
expect "... unreachable: a failure the check doesn't take" "$(PATH="$reach_dir/bin:$PATH" bash -c "$reach" | cut -c1-5)" "fail:"
rm -rf "$reach_dir"

echo "== attached again"
redeploy E2
attach --stack shop --site-host --yes && pass "a second run" || fail "again: $(cat "$T/out.txt")"
expect "... nothing to change" "$(calls 'update-distribution --id') $(grep -c "already attached" "$T/out.txt")" "0 1"
# CloudFront keeps the origins in its own order: the gates' origin first, then attached again without --yes and with
# --check-url, nothing to change, the check runs (found on a real distribution, December 17, 2026)
change '.Origins.Items |= ([.[] | select(.Id == "stilebase-gate-site")] + [.[] | select(.Id != "stilebase-gate-site")])'
: >"$T/calls.log"
attach --stack shop --site-host --check-url https://shop.example/blog/a-priced-page && pass "the gates' origin elsewhere in the list: taken without a question" ||
  fail "$(cat "$T/out.txt")"
expect "... nothing to change, the check run with its URL" \
  "$(calls 'update-distribution --id') $(grep -c "already attached" "$T/out.txt") $(grep -c "the install check, on" "$T/out.txt")" "0 1 1"

echo "== a new origin secret"
printf 'next-secret-value-0123456789abcdefABCDEF\n' >"$T/origin-secret"
attach --stack shop --site-host --yes && pass "attached again" || fail "$(cat "$T/out.txt")"
expect "... the new secret set" "$(new '.Origins.Items[] | select(.Id == "stilebase-gate-site") | .CustomHeaders.Items[0].HeaderValue')" \
  "next-secret-value-0123456789abcdefABCDEF"
expect "... the copy saved holds no secret" "$(grep -c "$SECRET" "$(saved)" || true)" "0"

echo "== detached"
redeploy E3
run_attach --detach --distribution E2ABCDEF123 --origin site --yes && pass "detached" || fail "detach: $(cat "$T/out.txt")"
expect "behaviors back to the site" "$(new '.DefaultCacheBehavior.TargetOriginId, .CacheBehaviors.Items[0].TargetOriginId' | tr '\n' ' ')" "site site "
expect "the gates' origin and group removed" "$(new '([.Origins.Items[].Id] | join(",")), .OriginGroups.Quantity' | tr '\n' ' ')" "site,assets 0 "
redeploy E4
run_attach --detach --distribution E2ABCDEF123 --origin site --yes && pass "detached again" || fail "$(cat "$T/out.txt")"
expect "... nothing to do" "$(calls 'update-distribution --id')" "0"
fresh
attach --stack shop --site-host --yes
redeploy E5
run_attach --detach --distribution E2ABCDEF123 --origin assets --yes && pass "another origin's detach" || fail "$(cat "$T/out.txt")"
expect "... never moves the site's behaviors" "$(calls 'update-distribution --id')" "0"

fresh
change '.Origins.Items += [{Id: "site-failover", DomainName: "dr.shop.example", CustomHeaders: {Quantity: 0}}]'
attach --stack shop --site-host --yes || fail "$(cat "$T/out.txt")"
redeploy E6
run_attach --detach --distribution E2ABCDEF123 --origin site-failover --yes && pass "an origin named like a group, detached" || fail "$(cat "$T/out.txt")"
expect "... never touches another origin's gates" "$(calls 'update-distribution --id')" "0"

echo "== CloudFront can't reach the gates"
# CloudFront reaches a VPC origin only from its own security group in the VPC, never the VPC's address range: found on
# a real distribution, December 16, 2026
fresh
attach --stack shop --site-host --yes && pass "the load balancer lets CloudFront's group in: attached" || fail "$(cat "$T/out.txt")"
expect "... the stack's load balancer looked up" "$(calls "elbv2 describe-load-balancers .*shop-nlb-123.elb.eu-west-1.amazonaws.com")" "1"
expect "... CloudFront's group looked for in its VPC" \
  "$(calls 'ec2 describe-security-groups --filters Name=vpc-id,Values=vpc-1 Name=group-name,Values=CloudFront-VPCOrigins-Service-SG')" "1"
fresh
echo '{"SecurityGroups": [{"GroupId": "sg-lb", "IpPermissions": [{"IpProtocol": "tcp", "FromPort": 80, "ToPort": 80, "UserIdGroupPairs": [], "IpRanges": [{"CidrIp": "10.0.0.0/16"}]}]}]}' >"$T/lb-rules.json"
attach --stack shop --site-host --yes && fail "attached gates CloudFront can't reach" || pass "only the VPC's address range let in: refused"
expect "... said" "$(grep -c "doesn't let CloudFront in" "$T/out.txt")" "1"
expect "... nothing sent" "$(calls 'update-distribution --id')" "0"
fresh
echo '{"SecurityGroups": [{"GroupId": "sg-lb", "IpPermissions": [{"IpProtocol": "tcp", "FromPort": 443, "ToPort": 443, "UserIdGroupPairs": [{"GroupId": "sg-cloudfront"}]}]}]}' >"$T/lb-rules.json"
attach --stack shop --site-host --yes && fail "attached with CloudFront let in on another port" || pass "CloudFront's group on another port: refused"
fresh
touch "$T/lb-no-cloudfront-group"
attach --stack shop --site-host --yes && fail "attached with no CloudFront group in the VPC" || pass "no CloudFront group in the VPC: refused"
fresh
echo "sg-other,sg-lb" >"$T/lb-groups"
echo '{"SecurityGroups": [{"GroupId": "sg-other", "IpPermissions": []}, {"GroupId": "sg-lb", "IpPermissions": [{"IpProtocol": "-1", "UserIdGroupPairs": [{"GroupId": "sg-cloudfront"}]}]}]}' >"$T/lb-rules.json"
attach --stack shop --site-host --yes && pass "every port, from one of two groups: attached" || fail "$(cat "$T/out.txt")"
fresh
touch "$T/lb-unreadable"
attach --stack shop --site-host --yes && pass "the load balancer unreadable: attached all the same" || fail "$(cat "$T/out.txt")"
expect "... said it's unchecked" "$(grep -c "whether CloudFront can reach the gates is unchecked" "$T/out.txt")" "1"

echo "== what the gates can't work with"
fresh
change '.CustomErrorResponses.Items += [{ErrorCode: 403, ResponsePagePath: "/denied.html", ResponseCode: "403", ErrorCachingMinTTL: 10}]'
attach --stack shop --site-host --yes && fail "attached over a 403 page" || pass "a custom 403 page: refused"
expect "... said" "$(grep -c "custom error response for 403" "$T/out.txt")" "1"
expect "... nothing sent" "$(calls 'update-distribution --id')" "0"

fresh
change '.CustomErrorResponses.Items += [{ErrorCode: 503, ResponsePagePath: "", ResponseCode: "", ErrorCachingMinTTL: 300}]'
attach --stack shop --site-host --yes && pass "a cached 503 (no page): taken" || fail "$(cat "$T/out.txt")"
expect "... cached no more" "$(new '.CustomErrorResponses.Items[] | select(.ErrorCode == 503) | .ErrorCachingMinTTL')" "0"

# CloudFront refuses an error answer without its empty page and code (a distribution without error answers gets them
# from attach): found on a real distribution, December 16, 2026
fresh
change 'del(.CustomErrorResponses.Items) | .CustomErrorResponses.Quantity = 0'
attach --stack shop --site-host --yes && pass "a distribution without error answers: taken" || fail "$(cat "$T/out.txt")"
expect "... each with every field CloudFront asks for" \
  "$(new '[.CustomErrorResponses.Items[] | select(has("ResponsePagePath") and has("ResponseCode") and .ResponsePagePath == "" and .ResponseCode == "")] | length')" "7"

fresh
change '.CacheBehaviors.Items[0] |= (del(.CachePolicyId) + {ForwardedValues: {QueryString: false}, MinTTL: 0})'
attach --stack shop --site-host --yes && fail "attached over legacy settings" || pass "legacy cache settings: refused"
expect "... said" "$(grep -c "behavior /blog/\* uses the legacy cache settings" "$T/out.txt")" "1"

fresh
change '.DefaultCacheBehavior.OriginRequestPolicyId = "acba4595-bd28-49b8-b9fe-13317c0390fa"'
attach --stack shop --site-host --yes && fail "replaced an origin request policy" || pass "another origin request policy: refused"
expect "... said" "$(grep -c "has origin request policy acba4595" "$T/out.txt")" "1"

fresh
change ".DefaultCacheBehavior.OriginRequestPolicyId = \"$ALL_VIEWER\" | .CacheBehaviors.Items[0].OriginRequestPolicyId = \"$ALL_VIEWER\""
attach --stack shop --yes && pass "AllViewer: taken (the visitor's Host already)" || fail "$(cat "$T/out.txt")"
expect "... becomes AllViewerAndCloudFrontHeaders" "$(new '.DefaultCacheBehavior.OriginRequestPolicyId')" "$ALL_VIEWER_AND_CLOUDFRONT"

fresh
change '.Origins.Items += [{Id: "stilebase-gate-site", DomainName: "other.elb", VpcOriginConfig: {VpcOriginId: "vo_other"}}]'
attach --stack shop --site-host --yes && fail "replaced another stack's origin" || pass "another stack's gates: refused"

fresh
run_attach --distribution E2ABCDEF123 --origin nope --stack shop --yes && fail "an unknown origin" || pass "an unknown origin: refused"
expect "... said, with the origins there" "$(grep -c 'no origin "nope" (its origins: site, assets)' "$T/out.txt")" "1"

fresh
stack "" "" ""
gate_loaded "$SECRET"
attach --stack shop --site-host --yes && fail "the origin's own header left out" || pass "an origin header the gates wouldn't add: refused"
expect "... said which, and the secret's format" "$(grep -c 'CloudFront adds X-Own-Secret to requests to site, and the gates don.t: put them in a secret, one "Name: value" line each, set as the stack.s UpstreamHeadersSecretArn' "$T/out.txt")" "1"

fresh
gate_loaded "$SECRET" "x-other v"
attach --stack shop --site-host --yes && fail "a header the gates lack" || pass "the gates without the origin's header: refused"
expect "... named, never its value; replace the gates" "$(grep -c "CloudFront adds X-Own-Secret to requests to site, and the gates don't: put them in the secret the stack's UpstreamHeadersSecretArn names.*start-instance-refresh" "$T/out.txt") $(grep -c "owners-own" "$T/out.txt")" "1 0"
gate_loaded "$SECRET" "x-own-secret an-older-value"
attach --stack shop --site-host --yes && fail "another value" || pass "the gates with another value for it: refused"
expect "... said" "$(grep -c "the gates send X-Own-Secret with another value" "$T/out.txt")" "1"
expect "... the secret values in the command sent to the gate? none" "$(grep -c -e owners-own -e "$SECRET" "$T/command-1.json")" "0"

fresh
gate_loaded "next-secret-value-0123456789abcdefABCDEF" "x-own-secret owners-own-origin-secret"
attach --stack shop --site-host --yes && fail "an origin secret the gates don't have" || pass "an origin secret the gates didn't start with: refused"
expect "... replace them" "$(grep -c "the gates didn't start with the origin secret's current value.*start-instance-refresh --auto-scaling-group-name shop-gates" "$T/out.txt")" "1"
expect "... the secrets read in their ARN's region" "$(sort -u "$T/secret-regions" | sed 's/.* //' | sort -u)" "eu-west-1"

fresh
change '.Origins.Items[0].CustomHeaders = {Quantity: 2, Items: [{HeaderName: "X-Own-Secret", HeaderValue: "v"}, {HeaderName: "X-Forwarded-Host", HeaderValue: "shop.example"}]}'
attach --stack shop --site-host --yes && fail "a header the gates never send" || pass "a header the gates set themselves: refused"
expect "... named" "$(grep -c "CloudFront adds X-Forwarded-Host to requests to site, which the gates set themselves" "$T/out.txt")" "1"

fresh
change '.Origins.Items[0].OriginPath = "/prod"'
attach --stack shop --site-host --yes && fail "an origin path dropped" || pass "an origin path: refused"

fresh
change '.Origins.Items[0].OriginAccessControlId = "E2OAC"'
attach --stack shop --site-host --yes && fail "a private bucket" || pass "an origin access control: refused"

fresh
change '.CacheBehaviors.Items[0].LambdaFunctionAssociations = {Quantity: 1, Items: [{EventType: "origin-response", LambdaFunctionARN: "arn:l:1"}]}'
attach --stack shop --site-host --yes && fail "an origin-response Lambda@Edge" || pass "an origin-response Lambda@Edge: refused"
expect "... said" "$(grep -c "behavior /blog/\* has an origin-request or origin-response Lambda@Edge" "$T/out.txt")" "1"
attach --stack shop --site-host --skip '/blog/*' --yes && pass "... left out with --skip: taken" || fail "$(cat "$T/out.txt")"

fresh
change '.DefaultCacheBehavior.GrpcConfig = {Enabled: true}'
attach --stack shop --site-host --yes && fail "gRPC" || pass "a gRPC behavior: refused"

echo "== notes"
fresh
echo shop-distribution >"$T/tag"
change '.Origins.Items[0].CustomOriginConfig.OriginReadTimeout = 60 | .ContinuousDeploymentPolicyId = "cdp-1"
  | .CacheBehaviors.Items[0].FunctionAssociations = {Quantity: 1, Items: [{EventType: "viewer-request", FunctionARN: "arn:f"}]}'
attach --stack shop --site-host --yes && pass "attached" || fail "$(cat "$T/out.txt")"
expect "... CloudFormation's next update would undo it" "$(grep -c "CloudFormation stack shop-distribution manages it" "$T/out.txt")" "1"
expect "... a slower origin" "$(grep -c "CloudFront waits 60 s for site, the gates 25 s" "$T/out.txt")" "1"
expect "... the staging distribution" "$(grep -c "staging distribution" "$T/out.txt")" "1"
expect "... the CloudFront Function" "$(grep -c "behavior /blog/\* has a viewer-request CloudFront Function" "$T/out.txt")" "1"

fresh
CLI_LACKS=ResponseCompletionTimeout attach --stack shop --site-host --yes && fail "an old CLI" || pass "a CLI that doesn't know a setting: refused"
expect "... named" "$(grep -c "doesn't know the distribution settings ResponseCompletionTimeout" "$T/out.txt")" "1"
expect "... before anything" "$(calls get-distribution-config)" "0"

echo "== the Host the origin gets"
fresh
attach --stack shop --yes && fail "changed the Host the origin gets" || pass "an origin that got its own name: refused"
expect "... said how, for each behavior" "$(grep -c "set the stack's UpstreamHost to origin.shop.example" "$T/out.txt")" "2"
stack origin.shop.example ""
attach --stack shop --yes && pass "UpstreamHost without Domain (a site key): taken" || fail "$(cat "$T/out.txt")"
expect "... no note" "$(grep -c "install key" "$T/out.txt")" "0"
printf 'sbi_0123456789abcdef_secret' >"$T/key-secret"
attach --stack shop --yes && fail "an install key without Domain" || pass "UpstreamHost, an install key, no Domain: refused"
expect "... said" "$(grep -c "the stack's key is an install key" "$T/out.txt")" "1"
expect "... the key never shown" "$(grep -c "sbi_0123" "$T/out.txt")" "0"
rm "$T/key-secret"
attach --stack shop --yes && pass "a key that can't be read: taken" || fail "$(cat "$T/out.txt")"
expect "... with a note" "$(grep -c "couldn't tell the stack's key" "$T/out.txt")" "1"
stack origin.shop.example shop.example
attach --stack shop --yes && pass "with UpstreamHost and Domain" || fail "$(cat "$T/out.txt")"
expect "... AllViewerExceptHostHeader" "$(new '.DefaultCacheBehavior.OriginRequestPolicyId')" "$EXCEPT_HOST"

fresh
change ".DefaultCacheBehavior.OriginRequestPolicyId = \"$EXCEPT_HOST\""
attach --stack shop --yes && fail "AllViewerExceptHostHeader without UpstreamHost" || pass "AllViewerExceptHostHeader (the origin's own name): refused without UpstreamHost"
expect "... said how" "$(grep -c "behavior (default) sends site its own name" "$T/out.txt")" "1"
fresh
change '.DefaultCacheBehavior.OriginRequestPolicyId = "acba4595-bd28-49b8-b9fe-13317c0390fa"'
attach --stack shop --site-host --yes || true
expect "another policy: both ways said" "$(grep -c "set the stack's UpstreamHost to it (and Domain) instead" "$T/out.txt")" "1"

fresh
stack www.shop.example shop.example
attach --stack shop --yes && fail "UpstreamHost not the origin's name" || pass "an UpstreamHost that isn't the origin's name: refused"
expect "... said" "$(grep -c "UpstreamHost (www.shop.example) isn't site's name (origin.shop.example)" "$T/out.txt")" "1"
fresh
change ".DefaultCacheBehavior.OriginRequestPolicyId = \"$ALL_VIEWER\""
stack origin.shop.example shop.example
attach --stack shop --yes && fail "UpstreamHost over the visitor's Host" || pass "a behavior that sent the visitor's Host, with UpstreamHost: refused"
expect "... said" "$(grep -c "behavior (default) sends site the visitor's Host" "$T/out.txt")" "1"
fresh
echo '{"CachePolicy": {"CachePolicyConfig": {"ParametersInCacheKeyAndForwardedToOrigin": {"HeadersConfig": {"HeaderBehavior": "whitelist", "Headers": {"Quantity": 1, "Items": ["Host"]}}}}}}' \
  >"$T/cache-policy-658327ea-f89d-4fab-a63d-7e88639e58f6"
attach --stack shop --yes && pass "Host in the cache key: the visitor's Host, taken" || fail "$(cat "$T/out.txt")"

echo "== the stack's Host changed after attaching"
fresh
attach --stack shop --site-host --yes || fail "$(cat "$T/out.txt")"
redeploy E2
stack origin.shop.example shop.example
attach --stack shop --yes && pass "to UpstreamHost: taken" || fail "$(cat "$T/out.txt")"
expect "... AllViewerExceptHostHeader" "$(new '.DefaultCacheBehavior.OriginRequestPolicyId')" "$EXCEPT_HOST"
redeploy E3
stack "" ""
attach --stack shop --yes && fail "back to the visitor's Host unasked" || pass "UpstreamHost removed: refused without --site-host"
attach --stack shop --site-host --yes && pass "... with --site-host: taken" || fail "$(cat "$T/out.txt")"
expect "... AllViewerAndCloudFrontHeaders" "$(new '.DefaultCacheBehavior.OriginRequestPolicyId')" "$ALL_VIEWER_AND_CLOUDFRONT"
redeploy E4
run_attach --detach --distribution E2ABCDEF123 --origin site --yes || fail "$(cat "$T/out.txt")"
redeploy E5
attach --stack shop --site-host --yes && pass "detached, then attached again: taken" || fail "$(cat "$T/out.txt")"

fresh
change '.Origins.Items[0] |= (del(.CustomOriginConfig) + {S3OriginConfig: {OriginAccessIdentity: ""}})'
attach --stack shop --site-host --yes && fail "an S3 origin with the visitor's Host" || pass "an S3 origin: refused"

echo "== other ways to the site"
fresh
change '.Origins.Items += [{Id: "site-dr", DomainName: "dr.shop.example"}, {Id: "site-again", DomainName: "origin.shop.example"}]
  | .OriginGroups = {Quantity: 1, Items: [{Id: "own-failover", Members: {Quantity: 2, Items: [{OriginId: "site"}, {OriginId: "site-dr"}]},
      FailoverCriteria: {StatusCodes: {Quantity: 1, Items: [500]}}}]}
  | .CacheBehaviors.Items += [{PathPattern: "/docs/*", TargetOriginId: "own-failover", AllowedMethods: {Quantity: 2, Items: ["GET", "HEAD"]}, CachePolicyId: "x"},
      {PathPattern: "/api/*", TargetOriginId: "site-again", AllowedMethods: {Quantity: 2, Items: ["GET", "HEAD"]}, CachePolicyId: "x"}]
  | .CacheBehaviors.Quantity = 4'
attach --stack shop --site-host --yes && pass "attached" || fail "$(cat "$T/out.txt")"
expect "... /docs/* (an origin group with the site) said to skip the gates" "$(grep -c "/docs/\* (own-failover): reaches your site WITHOUT the gates" "$T/out.txt")" "1"
expect "... /api/* (the site under another id) too" "$(grep -c "/api/\* (site-again): reaches your site WITHOUT the gates" "$T/out.txt")" "1"
expect "... /assets/* only another origin" "$(grep -c "/assets/\* (assets): another origin$" "$T/out.txt")" "1"
expect "... their group kept" "$(new '[.OriginGroups.Items[].Id] | sort | join(",")')" "own-failover,$GROUP"

echo "== left out (--skip)"
fresh
change '.CacheBehaviors.Items += [{PathPattern: "/static/*", TargetOriginId: "site", AllowedMethods: {Quantity: 2, Items: ["GET", "HEAD"]}, CachePolicyId: "x"}]
  | .CacheBehaviors.Quantity = 3'
attach --stack shop --site-host --yes && pass "attached" || fail "$(cat "$T/out.txt")"
expect "... /static/* pointed out" "$(grep -c "behavior /static/\* looks like static files.*--skip '/static/\*'" "$T/out.txt")" "1"
expect "... /blog/* not" "$(grep -c "behavior /blog/\* looks like static" "$T/out.txt")" "0"
fresh
change '.CacheBehaviors.Items += [{PathPattern: "/static/*", TargetOriginId: "site", AllowedMethods: {Quantity: 2, Items: ["GET", "HEAD"]}, CachePolicyId: "x"}]
  | .CacheBehaviors.Quantity = 3'
attach --stack shop --site-host --skip '/static/*' --yes && pass "with --skip" || fail "$(cat "$T/out.txt")"
expect "... /static/* untouched" "$(new '.CacheBehaviors.Items[2] | .TargetOriginId + " " + .CachePolicyId')" "site x"
expect "... said" "$(grep -c "/static/\*: left out (--skip)" "$T/out.txt")" "1"
expect "... the rest gated" "$(new '.CacheBehaviors.Items[0].TargetOriginId')" "$GROUP"
redeploy E2
attach --stack shop --site-host --skip '/static/*' --skip '/blog/*' --yes && pass "an attached behavior left out" || fail "$(cat "$T/out.txt")"
expect "... back to the site" "$(new '.CacheBehaviors.Items[0].TargetOriginId')" "site"
expect "... the group gone, nothing read-only left on it" "$(new '.OriginGroups.Quantity')" "0"
attach --stack shop --site-host --skip '/nope/*' --yes && fail "an unknown --skip" || pass "--skip of no behavior: refused"
attach --stack shop --site-host --skip '/assets/*' --yes && fail "--skip of another origin" || pass "--skip of another origin's behavior: refused"
attach --stack shop --site-host --skip '(default)' --yes && fail "--skip of the default" || pass "--skip of the default behavior: refused"

echo "== Terraform's outputs"
fresh
rm -f "$T/stack.json"
jq -n '{vpc_origin_id: {value: "vo_tf"}, origin_secret_arn: {value: "arn:aws:secretsmanager:eu-west-1:1:secret:o"},
  key_secret_arn: {value: "arn:aws:secretsmanager:eu-west-1:1:secret:key"},
  group_name: {value: "tf-gates"}, load_balancer_dns_name: {value: "tf-nlb.elb.amazonaws.com"},
  upstream: {value: "https://origin.shop.example"}, upstream_host: {value: ""}, domain: {value: ""},
  upstream_headers_secret_arn: {value: "arn:aws:secretsmanager:eu-west-1:1:secret:headers"}}' >"$T/outputs.json"
attach --terraform-outputs "$T/outputs.json" --site-host --yes && pass "a root module's outputs" || fail "$(cat "$T/out.txt")"
expect "... its VPC origin" "$(new '.Origins.Items[] | select(.Id == "stilebase-gate-site") | .VpcOriginConfig.VpcOriginId')" "vo_tf"
jq '{stilebase_gate: {value: map_values(.value), type: "object"}}' "$T/outputs.json" >"$T/module.json"
rm -f "$T/updated.json"
attach --terraform-outputs "$T/module.json" --site-host --yes && pass "an output holding the module" || fail "$(cat "$T/out.txt")"
expect "... its VPC origin" "$(new '.Origins.Items[] | select(.Id == "stilebase-gate-site") | .VpcOriginConfig.VpcOriginId')" "vo_tf"
jq 'map_values(.value)' "$T/outputs.json" >"$T/bare.json"
rm -f "$T/updated.json"
attach --terraform-outputs "$T/bare.json" --site-host --yes && pass "the module's output alone (terraform output -json stilebase_gate)" || fail "$(cat "$T/out.txt")"
expect "... its VPC origin" "$(new '.Origins.Items[] | select(.Id == "stilebase-gate-site") | .VpcOriginConfig.VpcOriginId')" "vo_tf"
jq 'del(.domain)' "$T/outputs.json" >"$T/partial.json"
attach --terraform-outputs "$T/partial.json" --site-host --yes && fail "outputs missing one" || pass "an output missing: refused"
expect "... named" "$(grep -c "lack domain" "$T/out.txt")" "1"

echo "== no answer, no change"
fresh
attach --stack shop --site-host && fail "changed without a yes" || pass "no terminal, no --yes: refused"
expect "... nothing sent" "$(calls 'update-distribution --id')" "0"

echo "== CloudFront refuses it"
fresh
echo "InvalidArgument: something" >"$T/refuse-update"
attach --stack shop --site-host --yes && fail "said done" || pass "refused: said"
expect "... CloudFront's reason shown" "$(grep -c "InvalidArgument: something" "$T/out.txt")" "1"

echo "== the install check"
fresh
echo '{"Status": "Success", "StandardOutputContent": "ok: the key\nok: a 402 for StilebaseCheck\n", "StandardErrorContent": ""}' >"$T/check-result-2"
echo 3 >"$T/check-pending"
attach --stack shop --site-host --yes --check-url "https://shop.example/blog/a-priced-page?x=1" && pass "attached and checked" || fail "$(cat "$T/out.txt")"
expect "... on a gate in service, before and after" "$(calls 'send-command --instance-ids i-0123456789abcdef0')" "2"
expect "... the URL, quoted" "$(jq -r '.commands[-1]' "$T/command-2.json" | grep -o "check '.*'")" "check 'https://shop.example/blog/a-priced-page?x=1'"
expect "... waited while it ran" "$(calls get-command-invocation)" "5"
expect "... its result shown" "$(grep -c "a 402 for StilebaseCheck" "$T/out.txt")" "1"

fresh
echo '{"Status": "Failed", "StandardOutputContent": "FAIL: a cached page\n", "StandardErrorContent": ""}' >"$T/check-result-2"
attach --stack shop --site-host --yes --check-url "https://shop.example/p" && fail "a failed check, passed" || pass "a failed check: said"
expect "... its findings shown" "$(grep -c "FAIL: a cached page" "$T/out.txt")" "1"
expect "... how to undo it" "$(grep -c -e "--detach --distribution E2ABCDEF123 --origin site" "$T/out.txt")" "1"

fresh
echo '{"Status": "Failed", "StandardOutputContent": "FAIL: the site behind it: refused\n", "StandardErrorContent": ""}' >"$T/check-result"
attach --stack shop --site-host --yes && fail "attached to gates that can't reach the site" || pass "the gates' check failing first: refused"
expect "... said" "$(grep -c "FAIL: the site behind it" "$T/out.txt") $(grep -c "the gates aren't ready" "$T/out.txt")" "1 1"
expect "... nothing sent" "$(calls 'update-distribution --id')" "0"

fresh
echo 1000 >"$T/check-pending"
attach --stack shop --site-host --yes --check-url "https://shop.example/p" && fail "a check never done, passed" || pass "a check still running: said"
expect "... as still running" "$(grep -c "still runs after 10 minutes" "$T/out.txt")" "1"

WAITING='{"Status": "Failed", "StandardOutputContent": "fail: the install key is waiting for its site: check STILEBASE_DOMAIN\nok:   Stilebase reached\nfail: not connected yet: the gate has not loaded\nok:   your site is reachable\n", "StandardErrorContent": ""}'
fresh
echo "$WAITING" >"$T/check-result"
attach --stack shop --site-host --yes && pass "an install key waiting for its site: attached" || fail "$(cat "$T/out.txt")"
expect "... said" "$(grep -c "the install key waits for its site" "$T/out.txt")" "1"
fresh
echo "$WAITING" >"$T/check-result"
attach --stack shop --site-host --yes --check-url "https://shop.example/p" && fail "still waiting, passed" || pass "still waiting after: said"
expect "... how" "$(grep -c "still waits for its site.*run this again" "$T/out.txt")" "1"
fresh
echo "$WAITING" >"$T/check-result-1"
echo "$WAITING" | jq '.Status = "Success" | .StandardOutputContent = "ok:   the key\n"' >"$T/check-result"
attach --stack shop --site-host --yes --check-url "https://shop.example/p" && pass "waiting, then proven: checked" || fail "$(cat "$T/out.txt")"
expect "... the gates' check, then the install check" "$(calls 'ssm send-command')" "3"
# the gate reaches Stilebase with its first request: once the distribution sends requests to the gates, one HEAD for
# its domain before each check (an install no visitor reached yet otherwise reads "Stilebase not reached yet": found on
# a real install, December 16, 2026)
expect "... a HEAD first in each check after the change" "$(grep -c curl "$T/command-2.json") $(grep -c curl "$T/command-3.json")" "1 1"
warm_dir=$(mktemp -d) && mkdir -p "$warm_dir/etc" "$warm_dir/bin"
printf '#!/bin/sh\nprintf "%%s\\n" "$@" >"%s/curl-args"\n' "$warm_dir" >"$warm_dir/bin/curl" && chmod +x "$warm_dir/bin/curl"
warm=$(jq -r '.commands[1]' "$T/command-2.json" | sed "s#/etc/stilebase-gate#$warm_dir/etc#g")
printf 'STILEBASE_KEY_SECRET_ARN=x\nSTILEBASE_DOMAIN=shop.example,www.shop.example\n' >"$warm_dir/etc/gate.env"
PATH="$warm_dir/bin:$PATH" bash -c "$warm"
expect "... for the first domain" \
  "$(tr '\n' ' ' <"$warm_dir/curl-args" 2>/dev/null)" \
  "-s -o /dev/null -m 10 -I -A stilebase-attach (the install check) -H Host: shop.example http://127.0.0.1:8080/ "
rm -f "$warm_dir/curl-args"
printf 'STILEBASE_KEY_SECRET_ARN=x\n' >"$warm_dir/etc/gate.env"
PATH="$warm_dir/bin:$PATH" bash -c "$warm"
expect "... without a domain, to --check-url's host (an install key takes the first request's)" \
  "$(grep '^Host:' "$warm_dir/curl-args" 2>/dev/null)" "Host: shop.example"
rm -f "$warm_dir/curl-args"
PATH="$warm_dir/bin:$PATH" bash -c "$(jq -r '.commands[1]' "$T/command-2.json" | sed "s#/etc/stilebase-gate#$warm_dir/etc#g; s#^h=[^;]*;#h='';#")"
expect "... none without a domain or a host" "$([ -e "$warm_dir/curl-args" ] && echo sent || echo none)" "none"
printf '#!/bin/sh\nexit 7\n' >"$warm_dir/bin/curl"
printf 'STILEBASE_DOMAIN=shop.example\n' >"$warm_dir/etc/gate.env"
PATH="$warm_dir/bin:$PATH" bash -c "$warm"
expect "... a failed HEAD never stops the check" "$?" "0"
rm -rf "$warm_dir"
fresh
jq '.StandardOutputContent |= sub("ok:   Stilebase reached"; "fail: Stilebase not reached yet: wait a minute")' <<<"$WAITING" >"$T/check-result"
attach --stack shop --site-host --yes && pass "a new install, Stilebase not asked yet: attached" || fail "$(cat "$T/out.txt")"
fresh
jq '.StandardOutputContent |= sub("ok:   Stilebase reached"; "fail: Stilebase not reached yet: wait a minute") + "fail: Stilebase'"'"'s API can'"'"'t be reached from the gate (https://stilebase.com): it needs outbound HTTPS\n"' <<<"$WAITING" >"$T/check-result"
attach --stack shop --site-host --yes && fail "attached a new install that can't reach Stilebase" || pass "a new install whose gate can't reach Stilebase's API: refused"
expect "... nothing sent" "$(calls 'update-distribution --id')" "0"
fresh
jq '.StandardOutputContent |= sub("ok:   Stilebase reached"; "fail: Stilebase can not be reached: the gate needs outbound HTTPS")' <<<"$WAITING" >"$T/check-result"
attach --stack shop --site-host --yes && fail "attached gates that can't reach Stilebase" || pass "Stilebase unreachable: refused"
fresh
echo '{"Status": "Failed", "StandardOutputContent": "ok:   the key\nfail: not connected yet: the gate has not loaded\n", "StandardErrorContent": ""}' >"$T/check-result"
attach --stack shop --site-host --yes && fail "a site key not connected, attached" || pass "not connected, with no install key waiting: refused"
fresh
jq '.StandardOutputContent += "fail: the gate can not reach your site\n"' <<<"$WAITING" >"$T/check-result"
attach --stack shop --site-host --yes && fail "waiting and broken, attached" || pass "an install key waiting, and another failure: refused"
expect "... nothing sent" "$(calls 'update-distribution --id')" "0"

fresh
attach --stack shop --site-host --yes --check-url "https://shop.example/p';reboot;'" && fail "took a quote" || pass "a URL with a quote: refused"
expect "... before anything" "$(calls 'update-distribution --id')" "0"

[ "$failed" = 0 ] && echo "every check passed" || { echo "some checks failed"; exit 1; }
