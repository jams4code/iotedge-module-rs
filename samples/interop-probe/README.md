# interop-probe

The Rust end of the [interoperability tests](../../docs/interop.md). It runs next to Microsoft's own C# modules on a real IoT Edge runtime and records what crosses between them. It is a test tool, not an example to copy, and it uses only the crate's public API.

## What it does

- **Records every message it receives**, on any input, as one JSON line on standard output: input name, message id, correlation id, content type and encoding, creation time, user id, the system properties edgeHub added, the application properties, and the body.
- **Sends a reading** every `PROBE_SEND_INTERVAL` seconds on output `probe`. The body has the simulated temperature sensor's shape and a temperature of 30.5 °C, so Microsoft's `TemperatureFilter` passes it on. The application properties carry every character the MQTT property bag has to escape (`& = / + # % ?` and a space) and two- to four-byte UTF-8, numbered by `probeSequence`. Routed through the filter and back, the probe sees whether they survived both SDKs.
- **Calls a direct method** every `PROBE_INVOKE_INTERVAL` seconds on another module and records the status and payload. The payload is the one Microsoft's `DirectMethodSender` sends. At start it also calls a module that does not exist, to record edgeHub's answer.

Diagnostics go to standard error, so `docker logs interopProbe 2>/dev/null` gives the records alone. They look like this (an illustration, not a recorded run):

```json
{"body":"{\"ambient\":{\"humidity\":25,\"temperature\":21.0},\"machine\":{\"pressure\":2.0,\"temperature\":30.5},\"probeSequence\":12}","contentEncoding":null,"contentType":null,"correlationId":null,"creationTimeUtc":null,"event":"received","input":"fromFilter","messageId":null,"properties":{"MessageType":"Alert","nonAscii":"é ü ß 東京 🚀","probeSequence":"12","reserved":"a&b=c/d+e#f%g?h i"},"systemProperties":{"$.cdid":"gateway-01","$.cmid":"TemperatureFilter"},"userId":null}
{"count":12,"event":"invoked","method":"HelloWorldMethod","module":"DirectMethodReceiver","payload":null,"status":200}
{"acknowledged":true,"event":"sent","output":"probe","sequence":13}
```

The first line shows what `TemperatureFilter` does: it copies the body and the application properties into a new message, so the system properties the probe sent do not come back.

## Settings

| Variable | Default | Meaning |
|---|---|---|
| `PROBE_SEND_INTERVAL` | `10` | Seconds between readings; `0` sends none |
| `PROBE_TARGET_MODULE` | `DirectMethodReceiver` | Module to call; empty calls none |
| `PROBE_METHOD` | `HelloWorldMethod` | Method to call |
| `PROBE_INVOKE_INTERVAL` | `10` | Seconds between calls |

## Build

From the repository root:

```sh
docker buildx build -f samples/interop-probe/Dockerfile \
  --platform linux/amd64,linux/arm64 \
  -t <registry>/interop-probe:0.1.0 --push .
```

Tagged releases publish it as `ghcr.io/jams4code/interop-probe`.
