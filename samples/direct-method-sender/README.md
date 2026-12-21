# direct-method-sender

A Rust port of Microsoft's `DirectMethodSender` test module, built on `iotedge-module`.

It calls a direct method on another module of the same device, through edgeHub, at a steady pace, and reports each successful call as an event. Paired with Microsoft's `DirectMethodReceiver` it shows that a Rust module's calls reach a C# module; paired with this repository's [receiver](../direct-method-receiver) it tests method calls between Rust modules. It follows `test/modules/DirectMethodSender` in [Azure/iotedge](https://github.com/Azure/iotedge/tree/1.6.8/test/modules/DirectMethodSender) at tag `1.6.8` (commit `dce73b6`), and uses only the crate's public API.

## Behaviour

| | Original (C#) | This port |
|---|---|---|
| Call | `HelloWorldMethod` on `DirectMethodReceiver` of this device, payload `{"Message": "Hello", "DirectMethodCount": "<n>"}` | same |
| Pace | wait `testStartDelay`, then a pause of `DirectMethodFrequency` before each call; each call waits for its answer | same |
| Timeouts | edgeHub waits up to 300 s for the target to connect and 300 s for its answer | same |
| Failed request | tried 3 times; status from the exception (table below) | same, from the crate's error |
| Event | after each call answered 200, `Source:<module>.send CreatedAt:<time>.` on output `AnyOutput` | same |
| End | after `testDuration` (none by default), idle until stopped | same |
| Stop | SIGTERM, 5 s to finish | same |

The status logged for a request that failed:

| What failed | C# exception | Status |
|---|---|---|
| timeout, connection, TLS or token | transient `IotHubCommunicationException` | tried again, then 408 |
| edgeHub answers 404 (target unknown) | `DeviceNotFoundException` | 404 |
| edgeHub answers 401 | `UnauthorizedException` | 401 |
| edgeHub answers another error | `IotHubException` | 424 |
| anything else | `Exception` | 500 |

## Settings

Names are compared without case, as .NET configuration does.

| Variable | Default | Meaning |
|---|---|---|
| `TargetModuleId` | `DirectMethodReceiver` | Module to call, on this device. |
| `DirectMethodName` | `HelloWorldMethod` | Method to call. |
| `DirectMethodFrequency` | `00:00:05` | Pause before each call, as a .NET `TimeSpan`. |
| `testDuration` | `00:00:00` | How long to keep calling; zero for no end. |
| `testStartDelay` | `00:00:00` | Pause before connecting. |
| `DirectMethodResultType` | `LegacyDirectMethodTestResult` | `DirectMethodTestResult` turns the events off (see below). |
| `InvocationSource` | `Local` | Only `Local`: the port refuses to start with `Cloud`. |
| `RuntimeLogLevel` | `info` | `verbose`, `debug`, `info`, `warning`, `error`. |
| `TransportType` | | Ignored: the port speaks MQTT over TCP, and HTTPS for the calls. |

The original's image ships a `config/appsettings.json` with a 10-second frequency, but the code reads `config/settings.json`, so the 10 seconds never apply. The port's default is the 5 seconds the original actually uses.

## Deliberate differences

- **MQTT only.** The original defaults to AMQP. Method calls go to edgeHub over HTTPS in both.
- **No calls from the cloud.** With `InvocationSource` set to `Cloud`, the original calls through IoT Hub with a service connection string. A module SDK holds no such credentials, so the port refuses that setting at start.
- **No test result coordinator.** With `ReportingEndpointUrl`, or with `DirectMethodResultType` set to `DirectMethodTestResult`, the original reports to the coordinator of Microsoft's own test pipeline. The port makes and logs the calls, and reports nothing.
- **One connection.** The original opens a second module client to send its events; the port sends them on its only connection.
- **Log format.** The messages read the same, but the line format is `tracing`'s, not .NET's.

## Build

From the repository root:

```sh
docker buildx build -f samples/direct-method-sender/Dockerfile \
  --platform linux/amd64,linux/arm64 \
  -t <registry>/direct-method-sender:0.1.2 --push .
```

Tagged releases from 0.1.2 publish it as `ghcr.io/jams4code/direct-method-sender`.

## Deploy

Next to a receiver, with its events routed upstream:

```json
"DirectMethodSender": {
  "type": "docker",
  "status": "running",
  "restartPolicy": "always",
  "settings": { "image": "ghcr.io/jams4code/direct-method-sender:0.1.2" },
  "env": {
    "TargetModuleId": { "value": "DirectMethodReceiver" },
    "testDuration": { "value": "00:10:00" }
  }
}
```

```json
"routes": {
  "senderToCloud": "FROM /messages/modules/DirectMethodSender/outputs/AnyOutput INTO $upstream"
}
```

## Licence

This port is new code under the repository's licence, MIT OR Apache-2.0. The behaviour it reproduces is Microsoft's, published under the MIT licence; [NOTICE](NOTICE) carries Microsoft's copyright and licence, and the image ships it in `/usr/share/doc/direct-method-sender/`.
