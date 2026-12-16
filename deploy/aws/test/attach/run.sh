#!/usr/bin/env bash
# attach.sh's test: a distribution and a stack answered by a stand-in AWS CLI (bin/aws), every case checked on what
# the script would send CloudFront. Needs bash and jq; no AWS.
set -euo pipefail

HERE=$(cd "$(dirname "$0")" && pwd)
ATTACH="$HERE/../../attach.sh"
T=$(mktemp -d)
export T PATH="$HERE/bin:$PATH"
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

SECRET=s3cr3t-origin-value-0123456789abcdefABCDEF
CACHING_DISABLED=4135ea2d-6df8-44a3-9df3-4b5a84be39ad
ALL_VIEWER=33f36d7e-f396-46d9-90e0-52428a34d9dc
EXCEPT_HOST=b689b0a8-53d0-40ab-baf2-68738e2966ac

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
  rm -f "$T"/*.json "$T/refuse-update" "$T/calls.log" "$T/instance"
  : >"$T/calls.log"
  printf '%s,next-secret-value-0123456789abcdefABCDEF\n' "$SECRET" >"$T/origin-secret"
  local default blog assets
  default=$(behavior "" site GET HEAD OPTIONS PUT POST PATCH DELETE | jq 'del(.PathPattern)')
  blog=$(behavior "/blog/*" site GET HEAD)
  assets=$(behavior "/assets/*" assets GET HEAD)
  jq -n --argjson d "$default" --argjson b "$blog" --argjson a "$assets" '{ETag: "E1", DistributionConfig: {
    CallerReference: "ref", Comment: "", Enabled: true,
    Origins: {Quantity: 2, Items: [
      {Id: "site", DomainName: "origin.shop.example", OriginPath: "", CustomHeaders: {Quantity: 0},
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
stack() { # upstream host, domain
  jq -n --arg host "${1:-}" --arg domain "${2:-}" '{Stacks: [{
    Outputs: [
      {OutputKey: "VpcOriginId", OutputValue: "vo_0123"},
      {OutputKey: "OriginSecretArn", OutputValue: "arn:aws:secretsmanager:eu-west-1:111122223333:secret:origin-AbCdEf"},
      {OutputKey: "GroupName", OutputValue: "shop-gates"},
      {OutputKey: "LoadBalancerDnsName", OutputValue: "shop-nlb-123.elb.eu-west-1.amazonaws.com"}],
    Parameters: [{ParameterKey: "UpstreamHost", ParameterValue: $host}, {ParameterKey: "Domain", ParameterValue: $domain}]}]}' \
    >"$T/stack.json"
}
attach() { "$ATTACH" --distribution E2ABCDEF123 --origin site "$@" </dev/null 2>"$T/out.txt"; }

echo "== attached"
fresh
attach --stack shop --region eu-west-1 --yes && pass "attached" || fail "attach: $(cat "$T/out.txt")"
expect "the gates' origin" "$(new '.Origins.Items[] | select(.Id == "stilebase-gate") | [.DomainName, .VpcOriginConfig.VpcOriginId,
  .VpcOriginConfig.OriginReadTimeout, .VpcOriginConfig.OriginKeepaliveTimeout, .ConnectionAttempts, .ConnectionTimeout] | join(" ")')" \
  "shop-nlb-123.elb.eu-west-1.amazonaws.com vo_0123 120 60 1 2"
expect "... its header: the current origin secret" \
  "$(new '.Origins.Items[] | select(.Id == "stilebase-gate") | .CustomHeaders.Items[] | "\(.HeaderName)=\(.HeaderValue)"')" \
  "X-Stilebase-Origin=$SECRET"
expect "the site's origin unchanged" "$(new '.Origins.Items[] | select(.Id == "site") | .ConnectionAttempts')" "3"
expect "an origin group: the gates, then the site on 502/504" \
  "$(new '.OriginGroups | [.Quantity, (.Items[0] | .Id, (.Members.Items | map(.OriginId) | join(",")), (.FailoverCriteria.StatusCodes.Items | map(tostring) | join(",")))] | join(" ")')" \
  "1 stilebase-gate-site stilebase-gate,site 502,504"
expect "the default behavior (writes): the gates alone" "$(new '.DefaultCacheBehavior.TargetOriginId')" "stilebase-gate"
expect "/blog/* (read-only): the origin group" "$(new '.CacheBehaviors.Items[0].TargetOriginId')" "stilebase-gate-site"
expect "... caching off, the visitor's headers" \
  "$(new '[.DefaultCacheBehavior, .CacheBehaviors.Items[0]] | map(.CachePolicyId + " " + .OriginRequestPolicyId) | unique | join("|")')" \
  "$CACHING_DISABLED $ALL_VIEWER"
expect "... their methods unchanged" "$(new '.DefaultCacheBehavior.AllowedMethods.Quantity, .CacheBehaviors.Items[0].AllowedMethods.Quantity' | tr '\n' ' ')" "7 2 "
expect "/assets/* (another origin) untouched" "$(new '.CacheBehaviors.Items[1] | .TargetOriginId + " " + .CachePolicyId + " " + (.OriginRequestPolicyId // "-")')" \
  "assets 658327ea-f89d-4fab-a63d-7e88639e58f6 -"
expect "the rest of the distribution untouched" \
  "$(jq -n --slurpfile a "$T/distribution.json" --slurpfile b "$T/updated.json" '($a[0].DistributionConfig | del(.Origins, .OriginGroups, .DefaultCacheBehavior, .CacheBehaviors)) == ($b[0] | del(.Origins, .OriginGroups, .DefaultCacheBehavior, .CacheBehaviors))')" "true"
expect "... sent with the ETag read" "$(calls 'update-distribution --id E2ABCDEF123 --if-match E1')" "1"
expect "the secret never shown" "$(grep -c "$SECRET" "$T/out.txt" || true)" "0"
saved=$(sed -n 's/^the distribution as it was: //p' "$T/out.txt")
expect "the earlier config saved" "$(jq -r '.DefaultCacheBehavior.TargetOriginId' "$saved" 2>/dev/null)" "site"
rm -f "$saved"
expect "no check without --check-url" "$(calls 'ssm send-command')" "0"

echo "== attached again"
jq -n --slurpfile c "$T/updated.json" '{ETag: "E2", DistributionConfig: $c[0]}' >"$T/distribution.json"
: >"$T/calls.log"
attach --stack shop --yes && pass "a second run" || fail "again: $(cat "$T/out.txt")"
expect "... nothing to change" "$(calls update-distribution) $(grep -c "already attached" "$T/out.txt")" "0 1"

echo "== a new origin secret"
printf 'next-secret-value-0123456789abcdefABCDEF\n' >"$T/origin-secret"
rm -f "$T/updated.json"
attach --stack shop --yes && pass "attached again" || fail "$(cat "$T/out.txt")"
expect "... the new secret set" "$(new '.Origins.Items[] | select(.Id == "stilebase-gate") | .CustomHeaders.Items[0].HeaderValue')" \
  "next-secret-value-0123456789abcdefABCDEF"
rm -f distribution-E2ABCDEF123-*.json

echo "== detached"
jq -n --slurpfile c "$T/updated.json" '{ETag: "E3", DistributionConfig: $c[0]}' >"$T/distribution.json"
: >"$T/calls.log"
"$ATTACH" --detach --distribution E2ABCDEF123 --origin site --yes </dev/null 2>"$T/out.txt" && pass "detached" || fail "detach: $(cat "$T/out.txt")"
expect "behaviors back to the site" "$(new '.DefaultCacheBehavior.TargetOriginId, .CacheBehaviors.Items[0].TargetOriginId' | tr '\n' ' ')" "site site "
expect "the gates' origin and group removed" "$(new '([.Origins.Items[].Id] | join(",")), .OriginGroups.Quantity' | tr '\n' ' ')" "site,assets 0 "
rm -f distribution-E2ABCDEF123-*.json

echo "== what the gates can't work with"
fresh
jq '.DistributionConfig.CustomErrorResponses.Items += [{ErrorCode: 403, ResponsePagePath: "/denied.html", ResponseCode: "403"}]' \
  "$T/distribution.json" >"$T/d" && mv "$T/d" "$T/distribution.json"
attach --stack shop --yes && fail "attached over a 403 page" || pass "a custom 403 page: refused"
expect "... said" "$(grep -c "custom error response for 403" "$T/out.txt")" "1"
expect "... nothing sent" "$(calls update-distribution)" "0"

fresh
jq '.DistributionConfig.CacheBehaviors.Items[0] |= (del(.CachePolicyId) + {ForwardedValues: {QueryString: false}, MinTTL: 0})' \
  "$T/distribution.json" >"$T/d" && mv "$T/d" "$T/distribution.json"
attach --stack shop --yes && fail "attached over legacy settings" || pass "legacy cache settings: refused"
expect "... said" "$(grep -c "behavior /blog/\* uses the legacy cache settings" "$T/out.txt")" "1"

fresh
jq '.DistributionConfig.DefaultCacheBehavior.OriginRequestPolicyId = "216adef6-5c7f-47e4-b989-5492eafa07d3"' \
  "$T/distribution.json" >"$T/d" && mv "$T/d" "$T/distribution.json"
attach --stack shop --yes && fail "replaced an origin request policy" || pass "another origin request policy: refused"
expect "... said" "$(grep -c "has origin request policy 216adef6" "$T/out.txt")" "1"

fresh
jq '.DistributionConfig.Origins.Items += [{Id: "stilebase-gate", DomainName: "other.elb", VpcOriginConfig: {VpcOriginId: "vo_other"}}]' \
  "$T/distribution.json" >"$T/d" && mv "$T/d" "$T/distribution.json"
attach --stack shop --yes && fail "replaced another stack's origin" || pass "another stack's gates: refused"

fresh
"$ATTACH" --distribution E2ABCDEF123 --origin nope --stack shop --yes </dev/null 2>"$T/out.txt" &&
  fail "an unknown origin" || pass "an unknown origin: refused"
expect "... said, with the origins there" "$(grep -c 'no origin "nope" (its origins: site, assets)' "$T/out.txt")" "1"

echo "== the origin's own Host"
fresh
stack origin-alb.example ""
attach --stack shop --yes && fail "attached without a Domain" || pass "UpstreamHost without Domain: refused"
stack origin-alb.example shop.example
attach --stack shop --yes && pass "with a Domain" || fail "$(cat "$T/out.txt")"
expect "... AllViewerExceptHostHeader" "$(new '.DefaultCacheBehavior.OriginRequestPolicyId')" "$EXCEPT_HOST"
rm -f distribution-E2ABCDEF123-*.json

echo "== Terraform's outputs"
fresh
rm -f "$T/stack.json"
jq -n '{vpc_origin_id: {value: "vo_tf"}, origin_secret_arn: {value: "arn:aws:secretsmanager:eu-west-1:1:secret:o"},
  group_name: {value: "tf-gates"}, load_balancer_dns_name: {value: "tf-nlb.elb.amazonaws.com"}, upstream_host: {value: ""},
  domain: {value: ""}}' >"$T/outputs.json"
attach --terraform-outputs "$T/outputs.json" --yes && pass "from Terraform's outputs" || fail "$(cat "$T/out.txt")"
expect "... its VPC origin" "$(new '.Origins.Items[] | select(.Id == "stilebase-gate") | .VpcOriginConfig.VpcOriginId')" "vo_tf"
rm -f distribution-E2ABCDEF123-*.json

echo "== no answer, no change"
fresh
attach --stack shop && fail "changed without a yes" || pass "no terminal, no --yes: refused"
expect "... nothing sent" "$(calls update-distribution)" "0"

echo "== CloudFront refuses the response timeout"
fresh
echo "InvalidArgument: The parameter OriginReadTimeout must be between 1 and 60" >"$T/refuse-update"
attach --stack shop --yes && fail "said done" || pass "refused: said"
expect "... how to raise it" "$(grep -c "Response timeout per origin" "$T/out.txt")" "1"

echo "== the install check"
fresh
echo '{"Status": "Success", "StandardOutputContent": "ok: the key\nok: a 402 for StilebaseCheck\n", "StandardErrorContent": ""}' >"$T/check-result"
attach --stack shop --yes --check-url "https://shop.example/blog/a-priced-page?x=1" && pass "attached and checked" || fail "$(cat "$T/out.txt")"
expect "... on a gate in service" "$(calls 'send-command --instance-ids i-0123456789abcdef0')" "1"
expect "... the URL, quoted" "$(jq -r '.commands[0]' "$T/command.json" | grep -o "check '.*'")" "check 'https://shop.example/blog/a-priced-page?x=1'"
expect "... its result shown" "$(grep -c "a 402 for StilebaseCheck" "$T/out.txt")" "1"
rm -f distribution-E2ABCDEF123-*.json

fresh
echo '{"Status": "Failed", "StandardOutputContent": "FAIL: a cached page\n", "StandardErrorContent": ""}' >"$T/check-result"
attach --stack shop --yes --check-url "https://shop.example/p" && fail "a failed check, passed" || pass "a failed check: said"
expect "... its findings shown" "$(grep -c "FAIL: a cached page" "$T/out.txt")" "1"
rm -f distribution-E2ABCDEF123-*.json

fresh
attach --stack shop --yes --check-url "https://shop.example/p';reboot;'" && fail "took a quote" || pass "a URL with a quote: refused"
expect "... before anything" "$(calls update-distribution)" "0"

[ "$failed" = 0 ] && echo "every check passed" || { echo "some checks failed"; exit 1; }
