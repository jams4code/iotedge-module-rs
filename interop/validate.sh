#!/usr/bin/env bash
# Checks this crate against Microsoft's code on your own IoT Edge device, in
# about ten minutes, with public images only:
#
#   C# to Rust   Microsoft's SimulatedTemperatureSensor (MCR) feeds the Rust
#                TemperatureFilter, whose alerts must reach IoT Hub with the
#                sensor's properties.
#   Rust to C#   the Rust DirectMethodSender calls the sensor's `reset`
#                method; each call answered 200 is reported upstream.
#   Cloud        `az` calls the Rust DirectMethodReceiver, and changes the
#                filter's threshold through its module twin.
#
# Then interop/check_validation.py prints a pass or fail per check.
#
# Usage, from the repository root on any machine with the Azure CLI and its
# azure-iot extension, signed in to the hub's subscription:
#
#   HUB=<hub> DEVICE=<edge-device> interop/validate.sh [results-dir]
#
# The deployment REPLACES the device's modules: use a test device. At the
# end the device keeps only edgeAgent and edgeHub; KEEP=1 leaves the kit
# running instead. About 300 messages reach IoT Hub, within the free tier.
#
# Optional environment: AZ_ARGS (for example "--subscription <id>"), and
# IMAGE_PREFIX, TAG, PULL_POLICY, EDGE_RUNTIME as described in
# interop/validate-manifest.py.

set -euo pipefail

: "${HUB:?set HUB to the IoT Hub name}" "${DEVICE:?set DEVICE to the IoT Edge device id}"
AZ_ARGS=${AZ_ARGS:-}
# Seconds of traffic captured after the modules run, and when the twin
# changes within it.
WINDOW=${WINDOW:-240}
TWIN_AT=${TWIN_AT:-120}
THRESHOLD_AFTER=30
MODULES=(SimulatedTemperatureSensor TemperatureFilter DirectMethodSender DirectMethodReceiver)

here=$(cd "$(dirname "$0")" && pwd)
out=${1:-validation-$(date -u +%Y%m%dT%H%M%SZ)}
mkdir -p "$out"
now_ms() { python3 -c 'import time; print(int(time.time() * 1000))'; }
# shellcheck disable=SC2086
az_() { az "$@" $AZ_ARGS --only-show-errors; }

cleanup() {
  if [ -n "${monitor:-}" ]; then kill "$monitor" 2>/dev/null || true; fi
  if [ "${KEEP:-0}" != 1 ]; then
    echo "removing the kit's modules"
    python3 "$here/validate-manifest.py" --none >"$out/deployment-none.json"
    az_ iot edge set-modules -n "$HUB" -d "$DEVICE" --content "$out/deployment-none.json" -o none || true
  fi
}
trap cleanup EXIT

echo "deploying to $DEVICE"
python3 "$here/validate-manifest.py" >"$out/deployment.json"
deployed_ms=$(now_ms)
az_ iot edge set-modules -n "$HUB" -d "$DEVICE" --content "$out/deployment.json" -o none

# edgeAgent reports each module's state in its twin; image pulls can take
# a few minutes on a slow link.
echo "waiting for the four modules to run"
running=""
for _ in $(seq 1 60); do
  az_ iot hub module-twin show -n "$HUB" -d "$DEVICE" -m '$edgeAgent' \
    --query properties.reported.modules -o json >"$out/agent-start.json" 2>/dev/null || true
  running=$(python3 - "$out/agent-start.json" "${MODULES[@]}" <<'EOF'
import json, sys
try:
    modules = json.load(open(sys.argv[1])) or {}
except ValueError:
    modules = {}
print("yes" if all(modules.get(m, {}).get("runtimeStatus") == "running" for m in sys.argv[2:]) else "")
EOF
)
  [ -n "$running" ] && break
  sleep 10
done
if [ -z "$running" ]; then
  echo "the modules are not running after 10 minutes; see $out/agent-start.json" >&2
  exit 1
fi

start_ms=$(now_ms)
echo "capturing $WINDOW s of events at the hub"
az_ iot hub monitor-events -n "$HUB" -d "$DEVICE" --properties anno sys app \
  --enqueued-time "$start_ms" --timeout "$WINDOW" -y >"$out/cloud.txt" 2>&1 &
monitor=$!

sleep 60
echo "calling the Rust receiver from the cloud"
az_ iot hub invoke-module-method -n "$HUB" -d "$DEVICE" -m DirectMethodReceiver \
  --method-name HelloWorldMethod --method-payload '{"Message": "Hello", "DirectMethodCount": "1"}' \
  >"$out/invoke.json" 2>&1 || true
az_ iot hub invoke-module-method -n "$HUB" -d "$DEVICE" -m DirectMethodReceiver \
  --method-name noSuchMethod --method-payload '{}' >"$out/invoke-unknown.json" 2>&1 || true

sleep $((TWIN_AT - 60))
echo "setting TemperatureThreshold to $THRESHOLD_AFTER on the Rust filter"
twin_requested_ms=$(now_ms)
az_ iot hub module-twin update -n "$HUB" -d "$DEVICE" -m TemperatureFilter \
  --desired "{\"TemperatureThreshold\": $THRESHOLD_AFTER}" -o json >"$out/twin-update.json"
# The checker judges alerts by the time IoT Hub enqueued them, so the change
# is dated by the hub too: when it accepted the new value. This machine's
# clock and the CLI's start-up time would add several seconds of noise.
twin_ms=$(python3 - "$out/twin-update.json" <<'EOF'
import json, re, sys
from datetime import datetime, timezone
twin = json.load(open(sys.argv[1]))
stamp = twin["properties"]["desired"]["$metadata"]["TemperatureThreshold"]["$lastUpdated"]
# IoT Hub writes up to seven fractional digits; keep milliseconds.
date, seconds, fraction = re.match(r"(.+T\d\d:\d\d):(\d\d)(?:\.(\d+))?Z$", stamp).groups()
at = datetime.strptime(f"{date}:{seconds}", "%Y-%m-%dT%H:%M:%S").replace(tzinfo=timezone.utc)
print(int(at.timestamp() * 1000) + int((fraction or "0")[:3].ljust(3, "0")))
EOF
) || twin_ms=$(now_ms)

wait "$monitor" || true
monitor=""
end_ms=$(now_ms)
az_ iot hub module-twin show -n "$HUB" -d "$DEVICE" -m '$edgeAgent' \
  --query properties.reported.modules -o json >"$out/agent-end.json" 2>/dev/null || true

cat >"$out/meta.json" <<EOF
{"deployed_ms": $deployed_ms, "start_ms": $start_ms, "twin_ms": $twin_ms, "twin_requested_ms": $twin_requested_ms, "end_ms": $end_ms,
 "threshold_before": 25, "threshold_after": $THRESHOLD_AFTER, "reset_every_s": 30,
 "device": "$DEVICE"}
EOF

python3 "$here/check_validation.py" "$out" | tee "$out/check.txt"
