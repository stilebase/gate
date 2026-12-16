# The gate's instance (AWS install)

`gate-instance.sh` runs the gate on each EC2 instance of the AWS install's auto scaling group. The stack (the
CloudFormation template or the Terraform module) writes `/etc/stilebase-gate/stack.env` and runs
`gate-instance.sh boot` from the instance's user data; nothing here is run by hand.

**Boot**, once:

0. Looks up its group (a group CloudFormation replaces on an update has a new name), then enables its timers, so an
   instance whose boot fails is terminated like any other.
1. Downloads the release's binary for its architecture and installs it only if its SHA-256 is the stack's (or, when
   the stack gives none, the release's own `.sha256`). The instance is in a private subnet: its requests, to your
   site too, leave through your NAT gateway, whose address is the one your site's allow-list holds.
2. Writes the gate's settings (`/etc/stilebase-gate/gate.env`, readable by root only): the site, the key's secret
   (the gate reads the key itself, `STILEBASE_KEY_SECRET_ARN`), the origin secrets CloudFront sends (read from their
   secret here, from the secret's own region), and CloudFront's settings (`CloudFront-Viewer-Address`, a 65 s drain, the watchdog).
3. Writes the systemd unit: `MemoryMax` three quarters of the instance's memory and `LimitNOFILE=1024:524288`, so the
   gate raises its open-files limit to what that memory holds and a flood past it goes to the other gates, never an
   out-of-memory kill; a quarter of it for held paid answers; `TimeoutStopSec=165` for the drain; `Restart=always`.
4. Starts the gate and completes the launch hook (and sends CloudFormation its signal) once its own checks answer (`/healthz/live`, `/healthz`), never
   waiting for Stilebase or the site: an outage of either never stops a rollout. Any failure after its settings are
   read abandons the launch (without a launch hook, or when that fails, reports the instance unhealthy) and signals
   CloudFormation the failure, so the group replaces the instance at once, and an update rolls back. The whole boot has one limit, 10 minutes, every wait inside it.

**The health reporter** (every 10 s): a gate whose liveness check fails for a minute marks its instance unhealthy,
once, grace period or not, and the group replaces it (systemd restarts a gate that exits; this catches one that can't come back).

**Termination** (every 5 s): when the group terminates the instance (the instance's target lifecycle state), the
gate is stopped, which drains it, while the hook's heartbeat is renewed; then the termination hook completes. A
failed call is tried again at the next run; what must outlast a reboot (launched, terminated) is kept in
`/var/lib/stilebase-gate`.

**Ports:** the gate listens on 8080 and its health checks on 8081, on every address of the instance. The stack's
security group lets in only its internal load balancer, which CloudFront reaches through a VPC origin: nothing
from the internet reaches either port, and the origin secret never crosses it. The instance has no public address.

**Metrics** (every 60 s): the gate's `Load` (its requests in flight, a share of its ceiling), and the increase of
its `Undecided` and `InternalFailures` counters, to CloudWatch under the stack's namespace, by group: the group
scales on `Load`, and the alarms an update rolls back on watch the counters.

**The stack's settings** are listed at the top of `gate-instance.sh`. They're read as data, never run as shell; a
value with quotes, backslashes or anything else it can't have stops the boot before anything is done.

**Test:** `docker build -t stilebase-gate . && deploy/aws/instance/test/run.sh` runs every case in Amazon Linux 2023
with the gate's real binary, against stand-ins for AWS, the metadata service, the releases and systemd (whose
`systemd-analyze verify` checks the units). CI's `aws-instance` job runs it, and shellcheck.
