#!/usr/bin/env bash
# Takes edgeHub away from the modules for a fixed time, as the benchmark's
# recovery phase and interop test O2 describe: the container is stopped, and
# stopped again whenever edgeAgent restarts it, until the time is up. Then
# edgeAgent is left to restart it, and the script waits until edgeHub accepts
# connections on 8883 again.
#
# Usage, on the gateway: bench/outage.sh [seconds]   (default 60)
#
# Prints three lines, each an event and its UTC time:
#   stopped    edgeHub's container has stopped
#   released   the hold is over; edgeAgent may restart edgeHub
#   listening  edgeHub accepts TCP connections on 8883 again

set -euo pipefail

hold=${1:-60}
now() { date -u +%FT%T.%3NZ; }
running() { [ "$(docker inspect -f '{{.State.Running}}' edgeHub 2>/dev/null)" = true ]; }

docker stop -t 5 edgeHub >/dev/null
echo "stopped $(now)"
end=$((SECONDS + hold))
while [ "$SECONDS" -lt "$end" ]; do
  if running; then docker stop -t 5 edgeHub >/dev/null; fi
  sleep 1
done
echo "released $(now)"

# The address can change when edgeAgent recreates the container.
until running && ip=$(docker inspect -f '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}' edgeHub) \
  && [ -n "$ip" ] && timeout 1 bash -c "</dev/tcp/$ip/8883" 2>/dev/null; do
  sleep 0.2
done
echo "listening $(now)"
