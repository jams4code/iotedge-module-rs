# direct-method-receiver

A Rust port of Microsoft's `DirectMethodReceiver` test module, built on `iotedge-module`.

It answers the direct method `HelloWorldMethod`, so anything that calls methods (Microsoft's `DirectMethodSender`, this repository's [port](../direct-method-sender) of it, `az iot hub invoke-module-method`, or your own backend) can check that calls reach a Rust module and come back. It follows `test/modules/DirectMethodReceiver` in [Azure/iotedge](https://github.com/Azure/iotedge/tree/1.6.8/test/modules/DirectMethodReceiver) at tag `1.6.8` (commit `dce73b6`), and uses only the crate's public API.

## Behaviour

| | Original (C#) | This port |
|---|---|---|
| Method | `HelloWorldMethod`: logs the payload, answers 200 with no payload | same |
| Payload | `{"Message": "Hello", "DirectMethodCount": "<n>"}` from the sender; a missing count is logged as an error, the answer is still 200 | same |
| Other methods | 501, the C# SDK's answer without a handler | same |
| Stop | SIGTERM, 5 s to finish | same |

## Settings

| Variable | Default | Meaning |
|---|---|---|
| `RuntimeLogLevel` | `info` | `verbose`, `debug`, `info`, `warning`, `error`. |
| `ReportingEndpointUrl` | | Ignored, with a warning (see below). |

## Deliberate differences

- **MQTT only.** The original defaults to AMQP.
- **No test result coordinator.** With `ReportingEndpointUrl`, the original reports each call to the coordinator of Microsoft's own test pipeline. That part is not ported: the port answers the calls and logs them.
- **Log format.** The messages read the same, but the line format is `tracing`'s, not .NET's.

## Build

From the repository root:

```sh
docker buildx build -f samples/direct-method-receiver/Dockerfile \
  --platform linux/amd64,linux/arm64 \
  -t <registry>/direct-method-receiver:0.2.0 --push .
```

Tagged releases from 0.2.0 publish it as `ghcr.io/jams4code/direct-method-receiver`.

## Deploy

```json
"DirectMethodReceiver": {
  "type": "docker",
  "status": "running",
  "restartPolicy": "always",
  "settings": { "image": "ghcr.io/jams4code/direct-method-receiver:0.2.0" }
}
```

Then, from anywhere with the Azure CLI:

```sh
az iot hub invoke-module-method -n <hub> -d <device> -m DirectMethodReceiver \
  --method-name HelloWorldMethod --method-payload '{"DirectMethodCount": "1"}'
```

## Licence

This port is new code under the repository's licence, MIT OR Apache-2.0. The behaviour it reproduces is Microsoft's, published under the MIT licence; [NOTICE](NOTICE) carries Microsoft's copyright and licence, and the image ships it in `/usr/share/doc/direct-method-receiver/`.
