#!/usr/bin/env bash
# Runs the benchmark described in docs/benchmark.md. For each
# <configuration>:<run> given, it deploys the configuration to every gateway,
# drives the phases through the module twins, takes edgeHub away for the
# recovery phase, and records every event the analysis needs.
#
# Usage:
#   bench/drive.sh <results-dir> <configuration>:<run> [...]
#   e.g. bench/drive.sh bench/results/2026-12-04 rust:1 csharp:1 csharp-heaplimit:1 side-by-side:1
#
# Environment:
#   HUB         IoT hub name
#   GATEWAYS    space-separated <device-id>=<ssh-host> pairs
#   RUST_REV    tag of the local iotedge-interop/simulated-temperature-sensor image
#   HEAP_LIMIT  DOTNET_GCHeapHardLimit for csharp-heaplimit (default 0x2000000, 32 MiB)
#   DEADLINE    UTC time (HH:MM) by which a run must end; runs that would end later are not started
#   SSH_CONFIG  optional ssh config file
#   AZ_ARGS     optional extra az arguments, such as --subscription <id>
#   SCALE       optional factor for every phase length, to rehearse the driver (default 1)
#   PHASES      all (default), or recovery: warm-up, then the edgeHub outage only, with a
#               60 s tail, to measure recovery several times in a short session
#
# Run it from a machine with the az CLI (azure-iot extension) and SSH access to
# the gateways, and keep that machine awake (caffeinate on macOS): the phases
# are driven from here. Each gateway needs this repository at ~/rs and the
# images built with interop/build-images.sh. Configurations: see
# bench/manifest.py.
#
# Each gateway goes through the list on its own, in parallel with the others,
# so a gateway slowed down by memory pressure does not stretch the phases of
# another.

set -euo pipefail

: "${HUB:?}" "${GATEWAYS:?}" "${RUST_REV:?}"
HEAP_LIMIT=${HEAP_LIMIT:-0x2000000}
SCALE=${SCALE:-1}
PHASES=${PHASES:-all}
case "$PHASES" in all | recovery) ;; *) echo "PHASES is all or recovery" >&2; exit 2 ;; esac
AZ_ARGS=${AZ_ARGS:-}
here=$(cd "$(dirname "$0")" && pwd)
out=${1:?usage: bench/drive.sh <results-dir> <configuration>:<run> [...]}
shift
mkdir -p "$out"
events="$out/events.tsv"
[ -f "$events" ] || printf 'time\tdevice\tconfiguration\trun\tevent\tvalue\n' >"$events"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

# Phase lengths in seconds, as in docs/benchmark.md.
seconds() { python3 -c "print(max(1, round($1 * $SCALE)))"; }
WARMUP=$(seconds 60)
IDLE=$(seconds 600)
STEADY=$(seconds 1800)
FAST=$(seconds 600)
PEAK=$(seconds 600)
SETTLE=$(seconds 60)
OUTAGE=$(seconds 60)
AFTER=$(seconds 300)
if [ "$PHASES" = recovery ]; then
  IDLE=0 STEADY=0 FAST=0 PEAK=0 AFTER=$(seconds 60)
fi
RUN_LENGTH=$((WARMUP + IDLE + STEADY + FAST + PEAK + SETTLE + OUTAGE + AFTER + 300))

config="" run=""
utc() { date -u +%FT%TZ; }
gw_once() {
  ssh ${SSH_CONFIG:+-F "$SSH_CONFIG"} -o BatchMode=yes -o ConnectTimeout=15 \
    -o ServerAliveInterval=15 -o ServerAliveCountMax=4 "$host" "$@"
}
# Runs a command on the gateway. A lost connection (ssh exits with 255) is
# retried for up to ten minutes, so a run survives the driving machine
# changing network. A command that fails on the gateway is not retried, and
# only commands that are safe to run twice go through here: the outage uses
# gw_once.
gw() {
  local attempt status
  for attempt in $(seq 1 40); do
    status=0
    gw_once "$@" || status=$?
    [ "$status" -ne 255 ] && return "$status"
    echo "$(utc) $device ssh failed (attempt $attempt), retrying" >&2
    sleep 15
  done
  return 255
}
event() {
  printf '%s\t%s\t%s\t%s\t%s\t%s\n' "$(utc)" "$device" "$config" "$run" "$1" "${2:-}" >>"$events"
  echo "$(utc) $device $config/$run $1 ${2:-}"
}

# Runs "$@" once per gateway, in parallel, with $device and $host set.
each() {
  local pair pids=() failed=0
  for pair in $GATEWAYS; do
    (device=${pair%%=*} host=${pair#*=} "$@") &
    pids+=($!)
  done
  for pid in "${pids[@]}"; do wait "$pid" || failed=1; done
  return "$failed"
}

modules() {
  case "$1" in
    none) ;;
    rust) echo rustSensor ;;
    csharp | csharp-heaplimit) echo csharpSensor ;;
    side-by-side) echo rustSensor csharpSensor ;;
    *) echo "unknown configuration $1" >&2; return 1 ;;
  esac
}

preflight() {
  local cmdline
  cmdline=$(gw cat /proc/cmdline)
  case " $cmdline " in
    *" mem=1G "*) ;;
    *) [ "${ALLOW_FULL_MEMORY:-}" = 1 ] || { echo "$device: kernel not booted with mem=1G" >&2; return 1; } ;;
  esac
  mkdir -p "$out/$device"
  gw 'echo "kernel command line: $(cat /proc/cmdline)"; uname -srm; . /etc/os-release && echo "$PRETTY_NAME";
      iotedge version; docker version --format "docker {{.Server.Version}}"; nproc; free -m;
      docker image ls --format "{{.Repository}}:{{.Tag}} {{.ID}} {{.Size}}" | grep -E "simulated-temperature|edgeAgent|edgeHub|azureiotedge"' \
    >"$out/$device/host-$(date -u +%F).txt"
  # One sampler per gateway for the whole session; it survives this script.
  # The pattern is anchored so that it cannot match this ssh command itself.
  # Only the nohup command goes to the background, with every stream
  # redirected, so that ssh does not wait for it.
  gw 'mkdir -p ~/bench
      if ! pgrep -f "^python3 .*/bench/sample\.py" >/dev/null; then
        nohup python3 ~/rs/bench/sample.py ~/bench/samples-$(date -u +%F).csv \
          edgeHub edgeAgent rustSensor csharpSensor >/dev/null 2>&1 </dev/null &
      fi
      sleep 2; pgrep -f "^python3 .*/bench/sample\.py" >/dev/null'
  event sampler-running
}

deploy() {
  python3 "$here/manifest.py" "$1" "iotedge-interop/simulated-temperature-sensor:$RUST_REV" "$HEAP_LIMIT" \
    >"$tmp/$device.json"
  # shellcheck disable=SC2086
  az iot edge set-modules $AZ_ARGS -n "$HUB" -d "$device" --content "$tmp/$device.json" -o none --only-show-errors
  event deployed "$1"
}

# Waits until exactly the given modules run (none: until both sensors are gone).
settle() {
  gw "for i in \$(seq 1 120); do
        running=\$(docker ps --format '{{.Names}}' | grep -E '^(rustSensor|csharpSensor)\$' | sort | tr '\n' ' ')
        [ \"\$running\" = \"$(printf '%s\n' "$@" | sort | tr '\n' ' ' | sed 's/^ $//')\" ] && exit 0
        sleep 5
      done; exit 1"
}

# Records when each module's container started and when it logged message 1.
first_message() {
  local m line
  for m in $(modules "$config"); do
    line=$(gw "docker inspect -f '{{.State.StartedAt}}' $m;
               for i in \$(seq 1 120); do l=\$(docker logs -t $m 2>&1 | grep -m1 'Sending message: 1,') && break; sleep 1; done
               echo \"\${l%% *}\"" | tr '\n' ' ' | sed 's/ $//')
    event "started-$m" "${line%% *}"
    event "first-message-$m" "${line#* }"
  done
}

# Records each module's last logged sequence number with its log time, as
# count-<module> (or <prefix>-<module>).
counts() {
  local m line
  for m in $(modules "$config"); do
    line=$(gw "docker logs -t --tail 200 $m 2>&1 | grep 'Sending message' | tail -n 1" |
      sed -E 's/^([^ ]+) .*Sending message: ([0-9]+),.*/\1 \2/')
    event "${1:-count}-$m" "$line"
  done
}

# Holds a phase for $1 seconds. Under load edgeHub can take seconds to pass a
# twin change on, so the sequence numbers are recorded again once the phase
# has settled, and throughput is measured from there.
hold() {
  local margin
  margin=$(seconds 30)
  sleep "$margin"
  counts settled
  sleep $(($1 > margin ? $1 - margin : 0))
}

twin() {
  local m
  for m in $(modules "$config"); do
    # shellcheck disable=SC2086
    az iot hub module-twin update $AZ_ARGS -n "$HUB" -d "$device" -m "$m" --desired "$1" -o none --only-show-errors
  done
}

phase() {
  counts
  twin "$2"
  event "phase-$1" "$2"
}

outage() {
  local line m first stopped="" listening=""
  while read -r line; do
    event "outage-${line%% *}" "${line#* }"
    case "${line%% *}" in
      stopped) stopped=${line#* } ;;
      listening) listening=${line#* } ;;
    esac
  done < <(gw_once "~/rs/bench/outage.sh $OUTAGE")
  for m in $(modules "$config"); do
    first=$(gw "for i in \$(seq 1 180); do l=\$(docker logs -t --since '$listening' $m 2>&1 | grep -m1 'Sending message') && break; sleep 1; done
                echo \"\${l%% *}\"")
    event "recovered-$m" "$first"
  done
  # Keeps what each module and edgeHub logged from the stop to now, without
  # the per-message lines, so a slow recovery can be explained afterwards.
  for m in $(modules "$config") edgeHub; do
    gw "docker logs -t --since '$stopped' $m 2>&1 | grep -vE 'Sending message|Request (starting|finished)' | head -n 400" \
      >"$out/$device/$config-$run-$m-outage.log" 2>&1 || true
  done
}

teardown() {
  local m
  counts
  twin '{"SendData": true, "SendInterval": 5}'
  for m in $(modules "$config") edgeHub; do
    gw "docker logs -t --tail 300 $m" >"$out/$device/$config-$run-$m.log" 2>&1 || true
  done
  deploy none
  settle
  event removed
}

fits_before_deadline() {
  [ -z "${DEADLINE:-}" ] && return 0
  python3 - "$DEADLINE" "$RUN_LENGTH" <<'EOF'
import datetime, sys
now = datetime.datetime.now(datetime.timezone.utc)
hour, minute = map(int, sys.argv[1].split(":"))
deadline = now.replace(hour=hour, minute=minute, second=0, microsecond=0)
sys.exit(0 if now + datetime.timedelta(seconds=int(sys.argv[2])) <= deadline else 1)
EOF
}

# The whole list on one gateway ($device, $host).
session() {
  local item
  preflight
  for item in "$@"; do
    config=${item%%:*} run=${item#*:}
    if ! fits_before_deadline; then
      echo "$(utc) $device stopping: $item would end after $DEADLINE UTC"
      break
    fi
    deploy "$config"
    # shellcheck disable=SC2046
    settle $(modules "$config")
    first_message
    sleep "$WARMUP"
    if [ "$PHASES" = all ]; then
      phase idle '{"SendData": false}'
      hold "$IDLE"
      phase steady '{"SendData": true, "SendInterval": 5}'
      hold "$STEADY"
      phase fast '{"SendInterval": 1}'
      hold "$FAST"
      phase peak '{"SendInterval": 0}'
      hold "$PEAK"
    fi
    # SendData is already true after a full run's phases; a recovery-only run
    # turns it on here.
    phase recovery '{"SendData": true, "SendInterval": 1}'
    sleep "$SETTLE"
    outage
    sleep "$AFTER"
    teardown
  done
  echo "$(utc) $device done"
}

for item in "$@"; do
  modules "${item%%:*}" >/dev/null
done
each session "$@"
