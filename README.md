# iotedge-module

A native async Rust client for [Azure IoT Edge](https://learn.microsoft.com/azure/iot-edge/) modules.

It gives a module what the Microsoft module SDKs give it (routed inputs and outputs, module twin, direct methods), in Rust, with no C SDK underneath, and with explicit limits on what it keeps in memory.

> **Status: pre-release.** The client is complete and tested against a fake edgeHub and workload API. Interoperability with a stock IoT Edge runtime and the benchmark are still pending: see [docs/interop.md](docs/interop.md) and [docs/benchmark.md](docs/benchmark.md). This is a community project, not an official Microsoft SDK.

## What it does

- **Identity from the runtime.** Tokens are signed by the IoT Edge workload API, and edgeHub's certificate is checked against the runtime's trust bundle. No connection string, no key in the container.
- **Routed messages.** Send to named outputs, receive from named inputs, with content type, encoding, message id, correlation id and application properties.
- **Module twin.** Read it, patch reported properties, and follow desired properties as a stream that starts with the full document and is reconciled after every reconnect.
- **Direct methods.** Answer them, and call methods on other modules through edgeHub.
- **Recovery.** Reconnect with backoff and jitter, renew tokens before they expire, resubscribe, and re-send what edgeHub did not acknowledge.
- **Bounded memory.** Send and input queues limited in messages and bytes, an in-flight window, send timeouts, and a shutdown that hands back what was not delivered.

Supported: IoT Edge 1.6 LTS (1.5 speaks the same protocol), Linux amd64 and arm64, MQTT over TLS to edgeHub. Rust 1.85 or later.

## Example

```rust
use iotedge_module::{Message, ModuleClient};
use serde_json::json;

#[tokio::main(flavor = "current_thread")]
async fn main() -> iotedge_module::Result<()> {
    let client = ModuleClient::from_env()?;
    let mut methods = client.direct_methods()?;

    client.send_output("telemetry", Message::json(&json!({ "rpm": 1200 }))?).await?;

    while let Some(call) = methods.recv().await {
        match call.name() {
            "ping" => call.respond(200, &"pong")?,
            _ => call.respond_status(404),
        }
    }
    Ok(())
}
```

`from_env` reads the `IOTEDGE_*` variables edgeAgent gives every module. Outside the runtime, build an `EdgeEnvironment` yourself and call `ModuleClient::new`.

A complete module, with telemetry, a validated desired property, a direct method, a Dockerfile for amd64 and arm64 and a deployment manifest, is in [samples/machine-telemetry](samples/machine-telemetry).

## Ports of Microsoft's modules

Four of Microsoft's IoT Edge modules have a Rust port here. Each takes the original's module definition, settings and twin properties, so only the image changes in a deployment, and its README lists every deliberate difference.

| Original | Port | Image |
|---|---|---|
| `SimulatedTemperatureSensor`, the quickstart module | [simulated-temperature-sensor](samples/simulated-temperature-sensor) | `ghcr.io/jams4code/simulated-temperature-sensor` |
| `TemperatureFilter`, the tutorial filter | [temperature-filter](samples/temperature-filter) | `ghcr.io/jams4code/temperature-filter` (from 0.2.0) |
| `DirectMethodSender` | [direct-method-sender](samples/direct-method-sender) | `ghcr.io/jams4code/direct-method-sender` (from 0.2.0) |
| `DirectMethodReceiver` | [direct-method-receiver](samples/direct-method-receiver) | `ghcr.io/jams4code/direct-method-receiver` (from 0.2.0) |

Mixed with Microsoft's own images, they show on your gateway that a Rust module and a C# module understand each other: [interop/validate.sh](docs/interop.md#check-it-on-your-own-device) does it in about ten minutes, with public images only.

## Delivery, in short

- `send_output` completes when edgeHub acknowledges the message. edgeHub acknowledges after storing it for every matching route, also while the cloud is unreachable.
- A message sent just before a connection drop is sent again after reconnecting, so edgeHub can see it twice. Use a message id or a sequence number when that matters.
- An input is acknowledged when your code drops it, not when it arrives. edgeHub sends inputs one at a time and sends a message again if it is not acknowledged within 30 seconds.
- The client keeps nothing on disk. `shutdown` returns what it could not deliver.

The full contract, the protocol mapping and the test for each behaviour are in [docs/design.md](docs/design.md).

## Native dependencies

The only native code is [ring](https://github.com/briansmith/ring), the rustls crypto provider, built with the target's C compiler. No OpenSSL, no CMake. Cross-compiling for arm64 needs a C cross-compiler and nothing else.

## Repository

| Path | Content |
|---|---|
| [crates/iotedge-module](crates/iotedge-module) | The library |
| [samples/machine-telemetry](samples/machine-telemetry) | Reference module |
| [samples/simulated-temperature-sensor](samples/simulated-temperature-sensor) | Port of Microsoft's `SimulatedTemperatureSensor`, for the benchmark |
| [samples/temperature-filter](samples/temperature-filter), [direct-method-sender](samples/direct-method-sender), [direct-method-receiver](samples/direct-method-receiver) | Ports of Microsoft's tutorial filter and direct method test modules |
| [samples/interop-probe](samples/interop-probe) | Records what crosses between this crate and Microsoft's C# modules |
| [docs/design.md](docs/design.md) | Protocol, delivery semantics, limits, tests |
| [docs/interop.md](docs/interop.md) | Tests against a real runtime and Microsoft's own C# modules |
| [docs/benchmark.md](docs/benchmark.md) | Memory and CPU against Microsoft's `SimulatedTemperatureSensor` |

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md). Security issues: [SECURITY.md](SECURITY.md).

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT) at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in this project by you, as defined in the Apache-2.0 license, shall be dual licensed as above, without any additional terms or conditions.

Azure and Azure IoT Edge are trademarks of Microsoft. This project is not affiliated with or endorsed by Microsoft.
