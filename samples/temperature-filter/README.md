# temperature-filter

A Rust port of Microsoft's `TemperatureFilter`, the filter of the IoT Edge module tutorials, built on `iotedge-module`.

It reads the readings of `SimulatedTemperatureSensor` (Microsoft's image or this repository's [port](../simulated-temperature-sensor)) and forwards those above a temperature threshold as alerts. Paired with Microsoft's sensor image, it shows that a Rust module receives what a C# module sends, properties included, and sends it on. It follows `test/modules/TemperatureFilter` in [Azure/iotedge](https://github.com/Azure/iotedge/tree/1.6.8/test/modules/TemperatureFilter) at tag `1.6.8` (commit `dce73b6`), and uses only the crate's public API.

## Behaviour

| | Original (C#) | This port |
|---|---|---|
| Input | `input1` | same |
| Output | `alertOutput` | same |
| Threshold | desired property `TemperatureThreshold`, else the environment variable of the same name, else 25 | same, and later twin changes apply too (see below) |
| Alert | `machine.temperature` above the threshold: same payload, same application properties, plus `MessageType: Alert` | same |
| Every message | logged with a counter, then acknowledged, alert or not, readable or not | same |
| Order | one message at a time; a message is acknowledged after its alert is stored by edgeHub | same |
| Stop | SIGTERM, 5 s to finish | same |

Only `machine.temperature` is read. A body of `null` is skipped, a missing temperature counts as 0, and a body without a `machine` object is logged as an error, as in the original.

## Settings

| Variable | Default | Meaning |
|---|---|---|
| `TemperatureThreshold` | `25` | Threshold in °C when the twin sets none. A whole number. |
| `RuntimeLogLevel` | `info` | `verbose`, `debug`, `info`, `warning`, `error`. |
| `ClientTransportType` | | Ignored: this port speaks MQTT over TCP. |

## Deliberate differences

- **MQTT only.** The original defaults to AMQP. Set `ClientTransportType` to `Mqtt_Tcp_Only` on the C# side to compare like for like.
- **Twin changes apply while running.** The original reads `TemperatureThreshold` once, at start. The port also applies later changes; removing the property falls back to the environment variable or 25.
- **Threshold values.** The port takes whole numbers that fit in 32 bits and ignores anything else with a warning. The original casts the value: it rounds a fraction, parses a number written as a string, and stops at start on a number out of range.
- **Body leniency.** Json.NET matches field names without case and reads numbers written as strings. The port reads the body as the sensor writes it: lower-case names, JSON numbers.
- **A message that already has `MessageType`.** The port replaces the value with `Alert`. In the original, adding the property a second time throws: the error is logged and no alert is sent.
- **Log format.** The messages read the same, but the line format is `tracing`'s, not .NET's.

## Build

From the repository root:

```sh
docker buildx build -f samples/temperature-filter/Dockerfile \
  --platform linux/amd64,linux/arm64 \
  -t <registry>/temperature-filter:0.1.1 --push .
```

Tagged releases from 0.1.1 publish it as `ghcr.io/jams4code/temperature-filter`.

## Deploy

Next to the sensor, with the tutorial's routes:

```json
"TemperatureFilter": {
  "type": "docker",
  "status": "running",
  "restartPolicy": "always",
  "settings": { "image": "ghcr.io/jams4code/temperature-filter:0.1.1" }
}
```

```json
"routes": {
  "sensorToFilter": "FROM /messages/modules/SimulatedTemperatureSensor/outputs/temperatureOutput INTO BrokeredEndpoint(\"/modules/TemperatureFilter/inputs/input1\")",
  "filterToCloud": "FROM /messages/modules/TemperatureFilter/outputs/alertOutput INTO $upstream"
}
```

The threshold can then be changed from the module twin:

```json
"TemperatureFilter": {
  "properties.desired": { "TemperatureThreshold": 60 }
}
```

## Licence

This port is new code under the repository's licence, MIT OR Apache-2.0. The behaviour it reproduces is Microsoft's, published under the MIT licence; [NOTICE](NOTICE) carries Microsoft's copyright and licence, and the image ships it in `/usr/share/doc/temperature-filter/`.
