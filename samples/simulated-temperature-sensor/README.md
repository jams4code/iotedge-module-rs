# simulated-temperature-sensor

A Rust port of Microsoft's `SimulatedTemperatureSensor`, the module every IoT Edge quickstart deploys (`mcr.microsoft.com/azureiotedge-simulated-temperature-sensor`), built on `iotedge-module`.

It exists for the [benchmark](../../docs/benchmark.md): the C# side there is Microsoft's own image, unmodified, so nobody has to trust a C# module written for the occasion. That only works if the two modules do the same work, so this one follows the original's source, `edge-modules/SimulatedTemperatureSensor` in [Azure/iotedge](https://github.com/Azure/iotedge/tree/1.6.8/edge-modules/SimulatedTemperatureSensor) at tag `1.6.8` (commit `dce73b6`), the source of the `1.6.8` image, name for name and default for default. It uses only the crate's public API.

## Behaviour

| | Original (C#) | This port |
|---|---|---|
| Output | `temperatureOutput` | same |
| Body | `machine.temperature`, `machine.pressure`, `ambient.temperature`, `ambient.humidity`, `timeCreated` | same names, order and number formats |
| Properties | `sequenceNumber` (from 1), `batchId` (one GUID per run); content type `application/json`, encoding `utf-8` | same |
| Pace | send, wait for edgeHub's acknowledgement, pause `MessageDelay` | same |
| Message count | stops after `MessageCount`, then stays connected and keeps answering | same |
| Twin | `SendInterval` (seconds) and `SendData`, read before the first message; after each patch, both reported back | same |
| Direct method | `reset` restarts the temperature ramp, answers 200; other methods answer 501 | same |
| Input | `control`: `{"command": "reset"}` or an array of commands | same, with Json.NET's leniency (see `src/control.rs`) |
| Stop | SIGTERM, 5 s to finish | same |

A message body:

```json
{"machine":{"temperature":58.42876163738157,"pressure":5.264036135904229},"ambient":{"temperature":20.73291829731283,"humidity":25},"timeCreated":"2026-12-04T09:15:30.1234567Z"}
```

The machine temperature climbs from `machineTempMin` by 0.5 on average per message, then wanders around `machineTempMax`; pressure follows it across its own range. As in the original, humidity is a whole number from 24 to 26 and does not use `ambientHumidity`.

## Settings

Environment variables, with the original's defaults. Names are compared without case, as .NET configuration does.

| Variable | Default | Meaning |
|---|---|---|
| `MessageDelay` | `00:00:05` | Pause after each message, as a .NET `TimeSpan`. A bare number is days, as in .NET. |
| `MessageCount` | `500` | Messages before stopping; `-1` for no limit. |
| `machineTempMin`, `machineTempMax` | `21`, `100` | Temperature ramp, °C. |
| `machinePressureMin`, `machinePressureMax` | `1`, `10` | Pressure range, psi. |
| `ambientTemp` | `21` | Ambient temperature, °C. |
| `RuntimeLogLevel` | `info` | `verbose`, `debug`, `info`, `warning`, `error`. |
| `ClientTransportType` | | Ignored: this port speaks MQTT over TCP. |

## Deliberate differences

- **MQTT only.** The original defaults to AMQP. The benchmark sets `ClientTransportType` to `Mqtt_Tcp_Only` on the C# side, so both modules speak the same protocol to edgeHub.
- **Desired properties changed while disconnected.** The crate reads the desired properties again after a reconnect, so the port applies such changes and reports them. The original sees only patches that arrive while it is connected.
- **Values it cannot use.** A negative or non-numeric `SendInterval`, or a `SendData` that is not a boolean, is ignored with a warning. In the original, a negative interval makes `Task.Delay` throw and the module exits; edgeAgent restarts it, and it exits again after the next message for as long as the twin holds the value. `machineTempMax` must be above `machineTempMin`; the original accepts any pair and divides by zero when they are equal.
- **A send that fails for good.** In the original, the exception ends the module and edgeAgent restarts it. The port logs it and tries again at the next interval with the same sequence number.
- **`SendInterval: 0` with `SendData: false`.** The original's `Task.Delay(TimeSpan.Zero)` completes at once, so its loop spins on one core until the twin changes. The port waits for the twin change instead. With `SendData: true`, both send back to back.
- **No `config/appsettings.json`.** The original reads its defaults from that file in its image; here they are built in. The values are the same.
- **Log format.** The messages read the same, but the line format is `tracing`'s, not .NET's.

## Build

From the repository root:

```sh
docker buildx build -f samples/simulated-temperature-sensor/Dockerfile \
  --platform linux/amd64,linux/arm64 \
  -t <registry>/simulated-temperature-sensor:0.1.0 --push .
```

Tagged releases publish it as `ghcr.io/jams4code/simulated-temperature-sensor`.

## Deploy

It takes the same module definition as the original; only the image changes:

```json
"SimulatedTemperatureSensor": {
  "type": "docker",
  "status": "running",
  "restartPolicy": "always",
  "settings": { "image": "ghcr.io/jams4code/simulated-temperature-sensor:0.1.0" },
  "env": {
    "MessageCount": { "value": "-1" },
    "ClientTransportType": { "value": "Mqtt_Tcp_Only" }
  }
}
```

## Licence

This port is new code under the repository's licence, MIT OR Apache-2.0. The behaviour it reproduces is Microsoft's, published under the MIT licence; [NOTICE](NOTICE) carries Microsoft's copyright and licence, and the image ships it in `/usr/share/doc/simulated-temperature-sensor/`.
