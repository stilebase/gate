# The gate on AWS, behind CloudFront

For a site served through Amazon CloudFront: an auto scaling group of gates in your own VPC, reached by your
distribution through a CloudFront VPC origin. Visitors and AI agents keep reaching your site through CloudFront;
CloudFront sends page requests to the gates, which ask Stilebase and pass them on to your site (the origin).

```
visitor ─▶ CloudFront ─▶ VPC origin ─▶ internal load balancer ─▶ gates (2 or more) ─▶ your site
                                                                     │
                                                                     └─▶ Stilebase (decide, settle)
```

Two ways to install the same resources:

- **CloudFormation:** each release's own template, `stilebase-gate-<version>-aws.yaml` on its release page, pinned to
  that release's binary and its SHA-256. (`cloudformation/gate.yaml` here is its source: never deploy it.) From
  0.2.0 its build provenance is attested: `gh attestation verify stilebase-gate-<version>-aws.yaml --repo
  stilebase/gate --signer-workflow stilebase/gate/.github/workflows/release.yml --source-ref refs/tags/v<version>`
  shows that file was built by this repository's release workflow from that release's tag, wherever you got it from.
  It covers the file you checked: to deploy exactly that file, create the stack from it (upload it), not from a link.
- **Terraform:** the module in `terraform/`, at the release's tag:
  `source = "git::https://github.com/stilebase/gate.git//deploy/aws/terraform?ref=v<version>"`, with `gate_sha256`
  the release's arm64 SHA-256 (on its release page): every gate checks its download against it.

## Before you start

- A VPC with **private subnets in two zones or more**, whose internet traffic leaves through a **NAT gateway**. The
  gates have no public address: their requests to Stilebase, and to your site, come from the NAT gateway's address.
  If your site only lets in known addresses, add it there.
- Your Stilebase key: a site key (`sbk_…`) or an install key (`sbi_…`, with your site's domain).

## What's created

- The **gates**: an auto scaling group of Graviton instances, Amazon Linux 2023, each running the gate under systemd
  (`instance/`, its own README). Its size is yours: the instance type, the fewest gates (2 or more: with one, writes
  would have no way around it) and the most.
- An **internal network load balancer** in front of them, and a **CloudFront VPC origin** for it: nothing on the
  internet reaches the gates directly. The load balancer lets in only the security group CloudFront makes in your VPC
  with its first VPC origin (`CloudFront-VPCOrigins-Service-SG`): CloudFront reaches a VPC origin from it, never from
  the VPC's address range. The stack finds that group with a small function run when the stack changes (Lambda,
  `CloudFrontGroupFunction`); the module reads it once the VPC origin exists (a first `apply` that stops on it,
  because CloudFront hadn't made it yet, goes through when run again).
- Two **secrets**: your key's (blank: put yours in), and the origin secret CloudFront sends the gates
  (`X-Stilebase-Origin`), generated.
- **Scaling**: more gates when their CPU passes 80%, or their requests in flight pass 60% of what their memory holds.
- **Alarms**: gates failing their health check, failures inside the gates' own code, and requests Stilebase gave no
  decision for.

| Instance | Memory | Requests at once, each gate (about) |
| --- | --- | --- |
| `t4g.small` | 2 GiB | 3,900 |
| `t4g.medium` | 4 GiB | 8,000 |
| `c7g.large` | 4 GiB | 8,000, more CPU |
| `m7g.xlarge` | 16 GiB | 33,000 |

## Installing

1. **Create the stack** (CloudFormation) or apply the module (Terraform) in your distribution's account, with your
   site's origin as `Upstream` (`upstream`), your VPC and its private subnets.
2. **Put your key in its secret** (the stack's `KeySecretArn` output, the module's `key_secret_arn`):

   ```bash
   aws secretsmanager put-secret-value --secret-id <KeySecretArn> --secret-string 'sbk_…'
   ```

   The gates read it within a minute; until then, every request passes. With Terraform, prefer a secret you make
   yourself (`key_secret_arn`): one the module makes is new, and blank, whenever it's replaced (renaming the
   install), and the gates then pass every request until the key is put back.
3. **Connect your distribution** with `attach.sh` (bash, an up-to-date AWS CLI v2 and `jq`, with credentials for
   the distribution's account and Systems Manager), naming your distribution, the origin the gates stand in front of
   (your stack's `Upstream`), and the stack. A CLI that doesn't know one of the distribution's settings would drop it
   when it reads the distribution: the script compares what the CLI knows with the settings CloudFront has today and
   stops if any is missing (update the CLI).

   ```bash
   deploy/aws/attach.sh --distribution E2ABC… --origin <your origin's id> --stack <stack name> \
     --region <the stack's region> --check-url https://your-site.example/a-priced-page
   ```

   With Terraform, give it the module's outputs instead of `--stack`: add `output "stilebase_gate" { value =
   module.<your module's name> }` to your configuration, then `terraform output -json stilebase_gate > outputs.json`
   (that output only: the others may hold secrets) and
   `--terraform-outputs outputs.json`.

   It shows what it will change and asks first. Only the behaviors sent to that origin change, except those you
   leave out with `--skip '<path pattern>'` (as many as you like; not the default behavior):

   - those that take only `GET`, `HEAD` (and `OPTIONS`) go to an **origin group**: the gates first, your origin when
     the gates can't be reached (CloudFront's `502` or `504`), so your site stays up;
   - those that take writes (`POST`, `PUT`…) go to **the gates alone**: CloudFront can't send a write around them;
   - each gets the managed `CachingDisabled` policy (a cached page would reach agents without the gates hearing of
     it) and an origin request policy carrying the visitor's address.

   **Static files.** Through the gates, a behavior loses CloudFront's cache: every request for it reaches the gates
   and your origin. The script points out behaviors that look like static files (`/static/*`, `*.css`…); leave them
   out with `--skip`, which keeps them as they are (agents read them free, which for static files costs nothing worth
   charging for). A behavior already attached and then left out goes back to your origin (caching stays off: set its
   cache policy back).

   **The `Host` your origin gets.** Without the stack's `UpstreamHost`, the visitor's (`AllViewerAndCloudFrontHeaders-2022-06`):
   right when your origin serves your site's own name. If CloudFront sent your origin its own name until now (a
   behavior with no origin request policy, or `AllViewerExceptHostHeader`), the script stops: set the stack's `UpstreamHost` to your origin's name
   (then `AllViewerExceptHostHeader`: your origin keeps getting its own name; with an install key (`sbi_…`), also set
   `Domain` to your site's: the script reads the key's first characters and stops without it), or run it
   with `--site-host` if your origin serves your site's own name too. An S3 origin always needs `UpstreamHost`.
   `UpstreamHost` must be your origin's own name (CloudFront sends that when the gates can't be reached), and a
   behavior that sent your origin the visitor's `Host` (`AllViewer`, or `Host` in its cache policy's key) keeps it:
   no `UpstreamHost`, and `--site-host`.

   The gates' origin (`stilebase-gate-<your origin's id>`) is the stack's VPC origin with `X-Stilebase-Origin` set to
   the origin secret, one connection attempt (CloudFront would otherwise send a paid request twice), 2 seconds to
   connect, 60 seconds for an answer (above the gate's 25 seconds for a paid request or your site's answer) and a
   60-second keep-alive. Your distribution's error answers (`400`, `403`, `404`, `500`, `502`, `503`, `504`) are
   never cached at the edge, for all its behaviors (an error page you set stays): the gates answer each request on
   its own, and one visitor's error (a block, a payment's retry, a failed connection) must not reach the next. A
   behavior's methods are never changed.

   It saves the distribution as it was to a file first (its origins' custom header values left out), and it stops,
   changing nothing, when the distribution has something the gates can't work with: a custom error response
   replacing a `403` or `503` (the gates' block and a payment's retry), or answering `200`; a behavior on the legacy
   cache settings; another origin request policy; an origin the gates can't reach as CloudFront did (a private
   bucket behind an origin access control, an origin path, custom headers the stack's `UpstreamHeadersSecretArn`
   doesn't add, or headers the gates set themselves or never send on: `Host`, `X-Forwarded-…`, `Stilebase-…`,
   `X-Stilebase-Origin`, the payment headers and the connection's own); what CloudFront doesn't do for a VPC origin
   (the gates'): origin-request or origin-response Lambda@Edge functions, gRPC (leave such behaviors out with
   `--skip`). It notes what may still go around the gates or change: CloudFront Functions that pick the origin, a
   staging distribution, an origin CloudFront waited longer for than the gates' 25 seconds.

   **A distribution managed as code** (CloudFormation, CDK, Terraform): its next deploy puts back what its code says,
   and the gates are gone. Attach once, then copy what the script set (the saved file and `aws cloudfront
   get-distribution-config` show both) into your code; the script notes a CloudFormation-managed one. It lists the behaviors that don't go through the gates, and warns
   about those that still reach your site (another origin with its name, or an origin group with it): agents read
   those free, so attach that origin too, or change them.

   Before changing anything, it runs the gates' own check on one of them (Systems Manager: the key, Stilebase and
   your origin reached, and fingerprints of the origin secret and headers the gate started with), and stops while it
   fails or while the gates didn't start with the origin secret CloudFront will send; an install key still waiting for its site doesn't stop it (Stilebase
   proves the site through your distribution, so only once the gates are attached). After the change, with `--check-url`, it waits for CloudFront to
   deploy and runs the install check on a gate; if that fails, it prints the `--detach` command that undoes it. To
   run the check yourself on an instance (Session Manager):

   ```bash
   sudo systemd-run --pipe --wait -p EnvironmentFile=/etc/stilebase-gate/gate.env \
     /usr/local/bin/stilebase-gate check https://your-site.example/a-priced-page
   ```

4. **Close the other ways in.** Your origin must answer only your distribution and the gates; otherwise an agent can
   ask it directly and read free. An allow-list of CloudFront's addresses isn't enough (every AWS customer's
   distributions share them, so anyone can put your origin behind their own): have your origin require a secret
   header, set on your distribution's origin for it (a custom header, for the way around the gates) and in the
   stack's `UpstreamHeadersSecretArn` (the gates add it), or keep your origin private, reached only through your
   VPC. That secret holds one header per line, `Name: value` (here from a file only you can read, holding the line
   `X-Origin-Secret: …`, so the value stays out of your shell's history):

   ```bash
   aws secretsmanager create-secret --name shop-origin-headers --secret-string file://origin-headers.txt
   ```

   The gates read it when they start: setting it on the stack replaces them; after changing its value, replace them
   yourself (`aws autoscaling start-instance-refresh --auto-scaling-group-name <GroupName>`). The script checks that
   the gates started with every custom header your distribution adds for your origin, with the same value (a gate
   shows it only the values' SHA-256).

   No WAF rule in front that blocks AI agents before the gates: nothing would be left to charge.

## Upgrading, resizing

- **CloudFormation:** update the stack with the new release's template (or new sizes), at a quiet time. The gates are
  replaced one at a time; each new gate signals once the load balancer serves through it, and one that doesn't within
  15 minutes rolls the update back. A release whose binary can't match the template's checksum rolls back at once;
  other boots that keep failing are retried with new gates, so an update still running after 20 minutes is stuck:
  cancel it (`aws cloudformation cancel-update-stack --stack-name <stack>`): the old gates serve throughout (from
  0.2.0-rc.1, once CloudFront's rule is back: below), and the
  rollback replaces the new ones with the old release's. Rolling back to 0.2.0-rc.1, whose gates don't signal during a
  rollback, that takes 15 minutes a gate and may end in `UPDATE_ROLLBACK_FAILED`: then
  `aws cloudformation continue-update-rollback --stack-name <stack> --resources-to-skip Gates`. Scaling waits meanwhile, and with more gates running than the fewest, each old one
  stops before its replacement starts: one gate fewer at a time. To roll back on the alarms too, give the update the stack's
  `RollbackAlarms` output as rollback triggers (`--rollback-configuration`); never the `Undecided` alarm, which a
  Stilebase outage would set off.
- **From 0.2.0-rc.1:** a rule letting CloudFront's group into the load balancer's that you added by hand clashes with
  the one the new release makes (the update or `apply` fails: the rule already exists). Remove it just before the update
  (`aws ec2 revoke-security-group-ingress --group-id <the load balancer's group> --protocol tcp --port 80
  --source-group <CloudFront-VPCOrigins-Service-SG's id>`): until the new rule is made, a few minutes later, requests
  through the gates fail over to your origin where the behavior has one, and fail where it hasn't. If the update is
  cancelled or rolls back to 0.2.0-rc.1, that rule is gone with it: add it back at once (`aws ec2
  authorize-security-group-ingress --group-id <the load balancer's group> --protocol tcp --port 80 --source-group
  <CloudFront-VPCOrigins-Service-SG's id>`).
- **Terraform:** take the module at the new release's tag (and its `gate_sha256`). From 0.2.0-rc.1 only: the load
  balancer's group keeps that release's rule for the VPC's address range (Terraform leaves a rule it no longer
  declares), so remove it once: `aws ec2 revoke-security-group-ingress --group-id <the load balancer's group>
  --protocol tcp --port 80 --cidr <the VPC's range>`. A new launch template replaces a
  third of the gates at a time, new ones first, each counted healthy after 5 minutes, and rolls back on the alarms.
- **A new origin secret:** the gates read it when they start. Put it in the stack's origin secret before the old
  one (`new,old`: the gates take both), replace the gates (`aws autoscaling start-instance-refresh
  --auto-scaling-group-name <GroupName>`, and wait for it to finish), then run `attach.sh` again, which sets the first
  on CloudFront. Once CloudFront has deployed that, leave only the new one in the secret and replace the gates again.

## Removing

Detach the gates, which sends the behaviors back to your origin and removes the gates' origin and origin group
(caching stays off: set your cache policy back, from the file attach saved, if you had one):

```bash
deploy/aws/attach.sh --detach --distribution E2ABC… --origin <your origin's id>
```

Once CloudFront has deployed that, delete the stack (or destroy the module). The secrets are deleted with it (Secrets Manager keeps them 30 days).
