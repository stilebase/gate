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
  that release's binary and its SHA-256. (`cloudformation/gate.yaml` here is its source: never deploy it.)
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
  internet reaches the gates directly.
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
3. **Connect your distribution** with `attach.sh` (bash, the AWS CLI 2.27 or later and `jq`, with credentials for
   the distribution's account; an older CLI would drop distribution settings it doesn't know), naming your distribution, the origin the gates stand in front of (your stack's
   `Upstream`), and the stack:

   ```bash
   deploy/aws/attach.sh --distribution E2ABC… --origin <your origin's id> --stack <stack name> \
     --region <the stack's region> --check-url https://your-site.example/a-priced-page
   ```

   With Terraform, give it the module's outputs instead of `--stack`: add `output "stilebase_gate" { value =
   module.<your module's name> }` to your configuration, then `terraform output -json > outputs.json` and
   `--terraform-outputs outputs.json`.

   It shows what it will change and asks first. Only the behaviors sent to that origin change:

   - those that take only `GET`, `HEAD` (and `OPTIONS`) go to an **origin group**: the gates first, your origin when
     the gates can't be reached (CloudFront's `502` or `504`), so your site stays up;
   - those that take writes (`POST`, `PUT`…) go to **the gates alone**: CloudFront can't send a write around them;
   - each gets the managed `CachingDisabled` policy (a cached page would reach agents without the gates hearing of
     it) and an origin request policy carrying the visitor's address.

   **The `Host` your origin gets.** Without the stack's `UpstreamHost`, the visitor's (`AllViewerAndCloudFrontHeaders-2022-06`):
   right when your origin serves your site's own name. If CloudFront sent your origin its own name until now (a
   behavior with no origin request policy), the script stops: set the stack's `UpstreamHost` to your origin's name
   (then `AllViewerExceptHostHeader`: your origin keeps getting its own name; with an install key, also set `Domain`
   to your site's), or run it
   with `--site-host` if your origin serves your site's own name too. An S3 origin always needs `UpstreamHost`.

   The gates' origin (`stilebase-gate-<your origin's id>`) is the stack's VPC origin with `X-Stilebase-Origin` set to
   the origin secret, one connection attempt (CloudFront would otherwise send a paid request twice), 2 seconds to
   connect, 60 seconds for an answer (above the gate's 25 seconds for a paid request or your site's answer) and a
   60-second keep-alive. Your distribution's `403` and `503` answers are never cached at the edge (a block and a
   payment's retry are for one request). A behavior's methods are never changed.

   It saves the distribution as it was to a file first (its origins' custom header values left out), and it stops,
   changing nothing, when the distribution has something the gates can't work with: a custom error response
   replacing a `403` or `503` (the gates' block and a payment's retry), or answering `200`; a behavior on the legacy
   cache settings; another origin request policy; an origin the gates can't reach as CloudFront did (a private
   bucket behind an origin access control, an origin path, custom headers the stack's `UpstreamHeadersSecretArn`
   doesn't add). It notes what may still go around the gates or change: CloudFront Functions or Lambda@Edge
   functions that pick the origin, a staging distribution, an origin CloudFront waited longer for than the gates'
   25 seconds.

   **A distribution managed as code** (CloudFormation, CDK, Terraform): its next deploy puts back what its code says,
   and the gates are gone. Attach once, then copy what the script set (the saved file and `aws cloudfront
   get-distribution-config` show both) into your code; the script notes a CloudFormation-managed one. It lists the behaviors that don't go through the gates, and warns
   about those that still reach your site (another origin with its name, or an origin group with it): agents read
   those free, so attach that origin too, or change them.

   Then it waits for CloudFront to deploy, and runs the install check on a gate (Systems Manager). To run the check
   yourself on an instance (Session Manager):

   ```bash
   sudo systemd-run --pipe --wait -p EnvironmentFile=/etc/stilebase-gate/gate.env \
     /usr/local/bin/stilebase-gate check https://your-site.example/a-priced-page
   ```

4. **Close the other ways in.** Your origin must answer only your distribution and the gates; otherwise an agent can
   ask it directly and read free. An allow-list of CloudFront's addresses isn't enough (every AWS customer's
   distributions share them, so anyone can put your origin behind their own): have your origin require a secret
   header, set on your distribution's origin for it (a custom header, for the way around the gates) and in the
   stack's `UpstreamHeadersSecretArn` (the gates add it), or keep your origin private, reached only through your
   VPC. No WAF rule in front that blocks AI agents before the gates: nothing would be left to charge.

## Upgrading, resizing

- **CloudFormation:** update the stack with the new release's template (or new sizes), at a quiet time. The gates are
  replaced one at a time; each new gate signals once the load balancer serves through it, and one that doesn't within
  15 minutes rolls the update back. Scaling waits meanwhile, and with more gates running than the fewest, each old one
  stops before its replacement starts: one gate fewer at a time. To roll back on the alarms too, give the update the stack's
  `RollbackAlarms` output as rollback triggers (`--rollback-configuration`); never the `Undecided` alarm, which a
  Stilebase outage would set off.
- **Terraform:** take the module at the new release's tag (and its `gate_sha256`). A new launch template replaces a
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
