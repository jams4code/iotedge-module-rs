#!/usr/bin/env bash
# Builds every image the interoperability tests deploy, for the host's
# architecture, on the gateway itself:
#
#   - the Rust samples, from the checkout this script is in, tagged with
#     its short commit id;
#   - Microsoft's TemperatureFilter, DirectMethodSender and DirectMethodReceiver
#     test modules, unmodified, from the Azure/iotedge tag below. Microsoft does
#     not publish them as images, so they are built the way Microsoft's own
#     pipeline does it: `dotnet publish` in the .NET SDK container, then each
#     module's docker/linux/Dockerfile with the publish output as the context.
#
# Microsoft's SimulatedTemperatureSensor is not built: it comes from MCR.
#
# Usage, from the repository root on the gateway:
#   interop/build-images.sh [work-dir-for-the-azure-iotedge-clone]
#
# Needs git and Docker with BuildKit (moby-engine and moby-buildx). Building
# needs more than 1 GiB of memory: run it before booting with mem=1G.

set -euo pipefail

MS_TAG=1.6.8
MS_COMMIT=dce73b65ab52da2126a1feab6231fa1c707ac8a4
SDK_IMAGE=mcr.microsoft.com/dotnet/sdk:10.0
MS_MODULES=(TemperatureFilter DirectMethodSender DirectMethodReceiver)
RUST_SAMPLES=(simulated-temperature-sensor interop-probe machine-telemetry temperature-filter direct-method-sender direct-method-receiver)

repo=$(git rev-parse --show-toplevel)
work=${1:-$HOME/azure-iotedge-$MS_TAG}
rev=$(git -C "$repo" rev-parse --short=7 HEAD)

for sample in "${RUST_SAMPLES[@]}"; do
  echo "== $sample ($rev)"
  docker buildx build --quiet --load \
    -f "$repo/samples/$sample/Dockerfile" \
    -t "iotedge-interop/$sample:$rev" "$repo"
done

if [ ! -d "$work/.git" ]; then
  git clone --quiet --filter=blob:none --no-checkout --depth 1 \
    --branch "$MS_TAG" https://github.com/Azure/iotedge.git "$work"
  # The test modules reference edge-util and the repository's root props.
  git -C "$work" sparse-checkout set --cone test/modules edge-util
  git -C "$work" checkout --quiet
fi
actual=$(git -C "$work" rev-parse HEAD)
if [ "$actual" != "$MS_COMMIT" ]; then
  echo "Azure/iotedge $MS_TAG resolves to $actual, expected $MS_COMMIT" >&2
  exit 1
fi

for module in "${MS_MODULES[@]}"; do
  echo "== $module (Azure/iotedge $MS_TAG)"
  # Restores from the feed in the tag's nuget.config, as Microsoft's build does.
  docker run --rm -v "$work:/src" -w /src "$SDK_IMAGE" \
    dotnet publish "test/modules/$module/$module.csproj" \
      -c Release -o "/src/out/$module" --nologo -v minimal
  # The project copies its docker/ folder into the publish output.
  docker build --quiet \
    -f "$work/out/$module/docker/linux/Dockerfile" --build-arg EXE_DIR=. \
    -t "iotedge-interop/$(tr '[:upper:]' '[:lower:]' <<<"$module"):$MS_TAG" \
    "$work/out/$module"
done

docker image ls --filter reference='iotedge-interop/*' \
  --format '{{.Repository}}:{{.Tag}} {{.ID}} {{.Size}}'
