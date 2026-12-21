# Changelog

All notable changes are listed here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project uses [Semantic Versioning](https://semver.org/).

## [Unreleased]

## [0.1.2] - 2026-12-21

### Fixed

- `shutdown` and token renewal no longer hang when edgeHub is connected but has stopped reading. The closing write had no time limit, so once the socket was full `shutdown` ran past its deadline, and a renewal left the client reporting `Connected` with every later send, its timeout included, waiting for ever. A clean close now waits one second at most.

### Changed

- `docs/benchmark.md` has the measured results, and `docs/interop.md` the results of outage tests O1 and O2.
- Dependencies: base64 0.23, rustls 0.23.49, tokio 1.54.2.

## [0.1.1] - 2026-12-21

### Added

- `temperature-filter`, `direct-method-sender` and `direct-method-receiver`: ports of Microsoft's `TemperatureFilter`, `DirectMethodSender` and `DirectMethodReceiver` 1.6.8, with images for amd64 and arm64.
- The README lists the four ports of Microsoft's modules and their images.
- `interop/validate.sh`: a ten-minute check on any IoT Edge device, with public images only. Microsoft's `SimulatedTemperatureSensor` against the Rust ports, messages and methods in both directions, the module twin, and a pass or fail per check.
- `bench/drive.sh`: `PHASES=recovery` runs only the edgeHub outage, to measure recovery on its own.

### Fixed

- Twin responses, desired property patches and direct method requests are acknowledged. edgeHub sends them at QoS 1 and pairs each PUBACK with the oldest message still waiting for one, so a missing acknowledgement made every later input's PUBACK settle the previous input. edgeHub then timed each input out after 30 seconds and sent it again. Modules that read inputs and also used the twin, desired properties or direct methods were affected, including the `simulated-temperature-sensor` sample's `control` input.
- `interop/check_outage.py`: O2 passes when every reading lost while edgeHub was stopped was counted as dropped, as the queue limits document, and it finds the module's disconnect when the module notices it just before the script's stop mark.

## [0.1.0] - 2026-12-16

### Added

- `ModuleClient` for IoT Edge modules: identity from the workload API, MQTT over TLS to edgeHub, verified against the runtime's trust bundle.
- Routed messages: `send_output`, `queue_output`, `try_queue_output` and `inputs`, with system and application properties.
- Module twin: `twin`, `update_reported`, and a `desired_properties` stream reconciled after every reconnect and on version gaps.
- Direct methods: `direct_methods`, and `invoke_module_method` / `invoke_device_method` through edgeHub.
- Recovery: reconnect with backoff and jitter (500 ms to 10 s), token renewal, resubscription, re-send of unacknowledged messages.
- Limits: send and input queues bounded by count and bytes, in-flight window, send timeout, `shutdown` with a report of undelivered messages.
- `machine-telemetry` reference module with a Dockerfile for amd64 and arm64 and a deployment manifest.
- `simulated-temperature-sensor`, a port of Microsoft's `SimulatedTemperatureSensor` 1.6.8, so the benchmark can run Microsoft's unmodified image against it.
- `interop-probe`, which records every message it receives with its metadata, sends properties that need escaping and calls methods on other modules, for the tests against Microsoft's C# modules.
- `interop/`: builds every image the interoperability tests deploy (Microsoft's test modules from their tag), the deployment, log collection and a checker for scenarios I1 to I6.
- `bench/`: the benchmark's deployments, phase driver, edgeHub outage and once-per-second cgroup sampler.
- `interop/outage-tests.sh` and `interop/check_outage.py`: outage tests O1 (cloud lost) and O2 (edgeHub stopped), with their deployment and a checker.
- The crate package carries both licence texts.

[Unreleased]: https://github.com/jams4code/iotedge-module-rs/compare/v0.1.2...HEAD
[0.1.2]: https://github.com/jams4code/iotedge-module-rs/compare/v0.1.1...v0.1.2
[0.1.1]: https://github.com/jams4code/iotedge-module-rs/releases/tag/v0.1.1
[0.1.0]: https://github.com/jams4code/iotedge-module-rs/releases/tag/v0.1.0
