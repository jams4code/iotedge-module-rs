# syntax=docker/dockerfile:1
#
# simulated-temperature-sensor image. Build from the repository root:
#
#   docker buildx build -f samples/simulated-temperature-sensor/Dockerfile \
#     --platform linux/amd64,linux/arm64 -t <registry>/simulated-temperature-sensor:<tag> .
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
    cargo build --release --locked -p simulated-temperature-sensor \
 && cp target/release/simulated-temperature-sensor /simulated-temperature-sensor

# glibc and CA roots, no shell, no package manager; runs as uid 65532.
FROM ${RUNTIME_IMAGE}
LABEL org.opencontainers.image.title="simulated-temperature-sensor" \
      org.opencontainers.image.description="Rust port of the SimulatedTemperatureSensor IoT Edge module, built on the iotedge-module crate" \
      org.opencontainers.image.source="https://github.com/jams4code/iotedge-module-rs" \
      org.opencontainers.image.licenses="(MIT OR Apache-2.0) AND MIT"
COPY --from=build /simulated-temperature-sensor /usr/local/bin/simulated-temperature-sensor
# The module ports Microsoft's MIT-licensed SimulatedTemperatureSensor; its
# notice travels with every copy.
COPY --from=build /src/samples/simulated-temperature-sensor/NOTICE /usr/share/doc/simulated-temperature-sensor/NOTICE
ENTRYPOINT ["/usr/local/bin/simulated-temperature-sensor"]
