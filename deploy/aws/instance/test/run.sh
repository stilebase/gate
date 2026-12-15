#!/bin/bash
# The instance script's test: its cases (scenarios.sh) in Amazon Linux 2023, the AMI the stack runs, with the gate's
# binary from the image (GATE_IMAGE, default stilebase-gate: build it first).
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
image=${GATE_IMAGE:-stilebase-gate}
gate=$(mktemp -d)
trap 'rm -rf "$gate"; docker rm -f "$container" >/dev/null 2>&1 || true' EXIT
container=$(docker create "$image")
docker cp "$container:/stilebase-gate" "$gate/stilebase-gate" >/dev/null
docker run --rm -v "$here:/test:ro" -v "$here/..:/instance:ro" -v "$gate:/gate:ro" \
  amazonlinux:2023 bash /test/scenarios.sh
