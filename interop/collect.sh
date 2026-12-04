#!/usr/bin/env bash
# Collects the evidence of a run from the gateway into one directory: host
# and runtime versions, the image behind every container, and every module's
# log. The probe's records (standard output) and diagnostics (standard error)
# are kept apart.
#
# Usage, on the gateway: interop/collect.sh <output-dir>
#
# The IoT hub's host name is replaced with <hub> so results can be published.
# The script refuses to finish if anything that looks like a key or a SAS
# token is left in the output.

set -euo pipefail

out=${1:?usage: interop/collect.sh <output-dir>}
mkdir -p "$out/logs"

{
  echo "collected (UTC): $(date -u +%FT%TZ)"
  echo "kernel: $(uname -srm)"
  echo "os: $(. /etc/os-release && echo "$PRETTY_NAME")"
  echo "kernel command line: $(cat /proc/cmdline)"
  echo "iotedge: $(iotedge version)"
  echo "docker: $(docker version --format '{{.Server.Version}}')"
  echo
  free -m
} >"$out/host.txt"

sudo iotedge list >"$out/iotedge-list.txt"

: >"$out/containers.txt"
for name in $(docker ps -a --format '{{.Names}}' | sort); do
  image=$(docker inspect --format '{{.Config.Image}}' "$name")
  id=$(docker inspect --format '{{.Image}}' "$name")
  digest=$(docker image inspect --format '{{if .RepoDigests}}{{index .RepoDigests 0}}{{else}}local build{{end}}' "$id")
  state=$(docker inspect --format 'started {{.State.StartedAt}}, restarts {{.RestartCount}}' "$name")
  printf '%s\t%s\t%s\t%s\t%s\n' "$name" "$image" "$id" "$digest" "$state" >>"$out/containers.txt"
  if [ "$name" = interopProbe ]; then
    docker logs "$name" >"$out/logs/$name.jsonl" 2>"$out/logs/$name.stderr.log"
  else
    docker logs "$name" >"$out/logs/$name.log" 2>&1
  fi
done

# Run without Microsoft's test result coordinator, DirectMethodSender opens a
# second ModuleClient with the same identity for its event reports. edgeHub
# accepts one connection per identity, so the two replace each other several
# times a second and edgeHub logs every step. Those lines are counted by
# pattern, not kept.
if [ -f "$out/logs/edgeHub.log" ]; then
  churn='/DirectMethodSender([ ,"]|$)'
  grep -E "$churn" "$out/logs/edgeHub.log" \
    | sed -E 's/^<[0-9]> [0-9-]+ [0-9:.]+ [+0-9:]+ \[[A-Z]+\] - //; s/[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}/<id>/g; s/\b[0-9a-f]*[0-9][0-9a-f]*\b/N/g' \
    | cut -c1-160 | sort | uniq -c | sort -rn >"$out/logs/edgeHub-DirectMethodSender-counts.txt" || true
  grep -vE "$churn" "$out/logs/edgeHub.log" >"$out/logs/edgeHub.log.kept" || true
  mv "$out/logs/edgeHub.log.kept" "$out/logs/edgeHub.log"
fi

hub=$(sudo grep -oE '[A-Za-z0-9-]+\.azure-devices\.net' /etc/aziot/config.toml | head -n 1 || true)
if [ -n "$hub" ]; then
  grep -rlF "$hub" "$out" | xargs -r sed -i "s/${hub//./\\.}/<hub>.azure-devices.net/g"
fi

if grep -rEl 'SharedAccessKey=|SharedAccessSignature |[?&]sig=' "$out"; then
  echo "credentials found in the files above; nothing may be published" >&2
  exit 1
fi
echo "collected into $out"
