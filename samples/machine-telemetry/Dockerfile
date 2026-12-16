# syntax=docker/dockerfile:1
#
# machine-telemetry image. Build from the repository root:
#
#   docker buildx build -f samples/machine-telemetry/Dockerfile \
#     --platform linux/amd64,linux/arm64 -t <registry>/machine-telemetry:<tag> .
#
# Each platform compiles natively: CI builds amd64 and arm64 on matching
# runners. Under QEMU emulation the same file works, only slower.
# Base images are pinned by digest; update them together with the tags.

ARG RUST_IMAGE=rust:1.100-slim-trixie@sha256:391b75c3f92c9be38199a8c5b93a4e05394f1b33e288aac99f327706f918a578
ARG RUNTIME_IMAGE=gcr.io/distroless/cc-debian13:nonroot@sha256:29ee70762214fe8190cea04ef1c0a84a8365879e047ce8f911ae5a5ab2355fa2

FROM ${RUST_IMAGE} AS build
WORKDIR /src
# Only what the build needs, so documentation changes keep the cache.
COPY Cargo.toml Cargo.lock ./
COPY crates crates
COPY samples samples
# `ring` compiles C and assembly with the image's gcc; nothing else is needed.
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/src/target,sharing=locked \
    cargo build --release --locked -p machine-telemetry \
 && cp target/release/machine-telemetry /machine-telemetry

# glibc and CA roots, no shell, no package manager; runs as uid 65532.
FROM ${RUNTIME_IMAGE}
LABEL org.opencontainers.image.title="machine-telemetry" \
      org.opencontainers.image.description="Reference Azure IoT Edge module built on the iotedge-module Rust crate" \
      org.opencontainers.image.source="https://github.com/jams4code/iotedge-module-rs" \
      org.opencontainers.image.licenses="MIT OR Apache-2.0"
COPY --from=build /machine-telemetry /usr/local/bin/machine-telemetry
ENTRYPOINT ["/usr/local/bin/machine-telemetry"]
