#!/usr/bin/env bash
# Runs outage test O1 or O2 of docs/interop.md on one gateway and collects
# what interop/check_outage.py reads.
#
# Usage: interop/outage-tests.sh <results-dir> o1|o2
#   e.g. interop/outage-tests.sh interop/results/2026-12-17-outage o2
#
# Environment:
#   HUB         IoT hub name
#   DEVICE      IoT Edge device id
#   HOST        ssh host of the gateway
#   RUST_REV    tag of the local iotedge-interop images (interop/build-images.sh)
#   SSH_CONFIG  optional ssh config file
#   AZ_ARGS     optional extra az arguments, such as --subscription <id>
#
# Run it from a machine with the az CLI (azure-iot extension) and SSH access
# to the gateway; the gateway needs this repository at ~/rs.
#
# O2 stops edgeHub for 60 seconds with bench/outage.sh and changes the
# sampling interval from 100 to 200 ms while edgeHub is down. O1 drops the
# gateway's traffic to the IoT hub (TCP 443, 5671 and 8883) for 10 minutes
# with a rule in Docker's DOCKER-USER chain, waits until edgeHub has
# forwarded what it stored, then reads every reading the hub received with
# `az iot hub monitor-events`. O1 sends about 1,000 messages upstream.

set -euo pipefail

: "${HUB:?}" "${DEVICE:?}" "${HOST:?}" "${RUST_REV:?}"
AZ_ARGS=${AZ_ARGS:-}
here=$(cd "$(dirname "$0")" && pwd)
test=${2:?usage: interop/outage-tests.sh <results-dir> o1|o2}
case "$test" in o1 | o2) ;; *) echo "unknown test $test" >&2; exit 2 ;; esac
out="${1:?usage: interop/outage-tests.sh <results-dir> o1|o2}/$test-$DEVICE"
mkdir -p "$out/logs"
: >"$out/events.txt"
tmp=$(mktemp -d)
blocked=""

gw() { ssh ${SSH_CONFIG:+-F "$SSH_CONFIG"} -o BatchMode=yes -o ConnectTimeout=15 "$HOST" "$@"; }
# Times come from the gateway's clock, the one its logs use.
now() { gw 'date -u +%FT%T.%3NZ'; }
mark() {
  printf '%s %s\n' "$1" "$2" >>"$out/events.txt"
  echo "$(date -u +%T) $test $DEVICE $1 $2"
}

# Removes the O1 rule. Also runs on exit, so an interrupted test never leaves
# the gateway cut off from its hub.
unblock() {
  [ -n "$blocked" ] || return 0
  gw 'for ip in $(cat /tmp/outage-o1-ips); do
        sudo iptables -D DOCKER-USER -d "$ip" -p tcp -m multiport --dports 443,5671,8883 -j DROP
      done; rm -f /tmp/outage-o1-ips; date -u +%FT%T.%3NZ'
}
trap 'unblock >/dev/null || true; rm -rf "$tmp"' EXIT

deploy() {
  "$@" >"$tmp/deployment.json"
  # shellcheck disable=SC2086
  az iot edge set-modules $AZ_ARGS -n "$HUB" -d "$DEVICE" --content "$tmp/deployment.json" -o none --only-show-errors
}

twin() {
  # shellcheck disable=SC2086
  az iot hub module-twin update $AZ_ARGS -n "$HUB" -d "$DEVICE" -m machineTelemetry --desired "$1" -o none --only-show-errors
}

# Waits until edgeHub's queues are empty, as its metrics report them
# (edgehub_queue_length, port 9600). Without that metric it waits 5 minutes.
wait_drained() {
  gw 'ip=$(docker inspect -f "{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}" edgeHub)
      empty=0
      for i in $(seq 1 120); do
        total=$(curl -s --max-time 5 "http://$ip:9600/metrics" |
          awk "/^edgehub_queue_length[{ ]/ { n++; s += \$NF } END { print (n ? s : \"none\") }")
        if [ "$total" = none ] && [ "$i" -ge 60 ]; then echo "$(date -u +%FT%T.%3NZ) no-metric"; exit 0; fi
        if [ "$total" = 0 ]; then empty=$((empty + 1)); else empty=0; fi
        if [ "$empty" -ge 2 ]; then echo "$(date -u +%FT%T.%3NZ) queue-empty"; exit 0; fi
        sleep 5
      done
      echo "$(date -u +%FT%T.%3NZ) timeout"'
}

collect() {
  gw "docker logs -t machineTelemetry 2>&1" >"$out/logs/machineTelemetry.log"
  # Records only (standard output), each with the time the probe logged it.
  gw "docker logs -t interopProbe 2>/dev/null" >"$out/logs/interopProbe.jsonl"
  gw "docker logs -t --since '$start' edgeHub 2>&1 | grep -vE 'Request (starting|finished)' | head -n 5000" >"$out/logs/edgeHub.log"
  # shellcheck disable=SC2086
  az iot hub invoke-module-method $AZ_ARGS -n "$HUB" -d "$DEVICE" -m machineTelemetry \
    --method-name getSnapshot -o json --only-show-errors >"$out/snapshot.json"
  # shellcheck disable=SC2086
  az iot hub module-twin show $AZ_ARGS -n "$HUB" -d "$DEVICE" -m machineTelemetry \
    --query properties.reported -o json --only-show-errors >"$out/reported.json"
  gw 'echo "kernel command line: $(cat /proc/cmdline)"; uname -srm; . /etc/os-release && echo "$PRETTY_NAME"
      iotedge version; docker version --format "docker {{.Server.Version}}"; free -m
      for m in machineTelemetry interopProbe edgeHub; do
        docker inspect -f "{{.Name}} {{.Config.Image}} {{.Image}} started {{.State.StartedAt}} restarts {{.RestartCount}}" $m
      done' >"$out/host.txt"
}

deploy python3 "$here/outage-manifest.py" "$test" "$RUST_REV"
gw 'for i in $(seq 1 120); do
      docker logs interopProbe 2>/dev/null | grep -q "\"input\":\"fromTelemetry\"" && exit 0
      sleep 2
    done; echo "no reading reached the probe" >&2; exit 1'
start=$(now)
mark start "$start"

if [ "$test" = o2 ]; then
  sleep 60
  while read -r line; do
    mark "outage-${line%% *}" "${line#* }"
    if [ "${line%% *}" = stopped ]; then
      twin '{"samplingIntervalMs": 200}'
      mark desired-changed "$(now)"
    fi
  done < <(gw "~/rs/bench/outage.sh 60")
  sleep 120
else
  sleep 120
  ips=$(gw "getent ahostsv4 '$HUB.azure-devices.net' | awk '{print \$1}' | sort -u | tr '\n' ' '")
  [ -n "$ips" ] || { echo "cannot resolve the hub" >&2; exit 1; }
  blocked=yes
  mark blocked "$(gw "echo '$ips' >/tmp/outage-o1-ips
    for ip in $ips; do
      sudo iptables -I DOCKER-USER -d \"\$ip\" -p tcp -m multiport --dports 443,5671,8883 -j DROP
    done; date -u +%FT%T.%3NZ")"
  sleep 600
  restored=$(unblock)
  blocked=""
  mark restored "$restored"
  read -r drained how < <(wait_drained)
  mark drained "$drained $how"
fi

collect
deploy python3 "$here/../bench/manifest.py" none none
mark removed "$(now)"

if [ "$test" = o1 ]; then
  # Every reading the hub received since the start; stops after 60 seconds
  # without a new one, which is why the modules are removed first.
  start_ms=$(python3 -c "import datetime, sys; print(int(datetime.datetime.fromisoformat(sys.argv[1].replace('Z', '+00:00')).timestamp() * 1000))" "$start")
  # shellcheck disable=SC2086
  az iot hub monitor-events $AZ_ARGS -n "$HUB" -d "$DEVICE" -m machineTelemetry --properties anno sys \
    --enqueued-time "$start_ms" --timeout 60 -y >"$out/cloud.txt" 2>&1 || true
fi

# Results are published: the hub's host name is replaced, and nothing that
# looks like a key or token may remain.
grep -rlF "$HUB.azure-devices.net" "$out" | while read -r file; do
  sed -i.bak "s/${HUB//./\\.}\.azure-devices\.net/<hub>.azure-devices.net/g" "$file" && rm -f "$file.bak"
done
if grep -rEl 'SharedAccessKey=|SharedAccessSignature |[?&]sig=' "$out"; then
  echo "credentials found in the files above; nothing may be published" >&2
  exit 1
fi
echo "collected into $out"
