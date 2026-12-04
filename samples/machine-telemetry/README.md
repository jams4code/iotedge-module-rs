# machine-telemetry

A reference IoT Edge module built on `iotedge-module`. It simulates one machine and shows the patterns a real module needs: telemetry on a routed output, configuration through the twin, and a direct method for live state. It uses only the crate's public API.

## Behaviour

**Telemetry.** One reading per sampling interval on output `telemetry`, with content type `application/json` and encoding `utf-8`:

```json
{
  "machineId": "press-07",
  "timestamp": "2026-12-03T09:14:05.123Z",
  "sequence": 1842,
  "temperatureC": 61.4,
  "rpm": 1480
}
```

`sequence` starts at 1 and increases by one per reading, so a consumer can spot gaps and duplicates. `machineId` comes from the `MACHINE_ID` variable, or the device id when it is not set.

Readings are queued with `try_queue_output`. When edgeHub is unreachable long enough for the send queue to fill, new readings are dropped and counted, rather than blocking the sampling loop: for telemetry, the latest reading matters more than an old one.

**Desired property `samplingIntervalMs`.** An integer from 100 to 3,600,000; the default is 1,000. Every update is acknowledged in the reported properties in the IoT Plug and Play shape:

```json
{ "samplingIntervalMs": { "value": 500, "ac": 200, "av": 7, "ad": "applied" } }
```

`av` is the desired version the module processed. An invalid value (wrong type, out of range) keeps the current interval and reports why, with `ac` 400:

```json
{ "samplingIntervalMs": { "value": 500, "ac": 400, "av": 8, "ad": "samplingIntervalMs must be between 100 and 3600000, got 50; keeping 500 ms" } }
```

If the property is removed from the desired document, the module returns to the default and says so in `ad`.

**Direct method `getSnapshot`.** Returns 200 with the current state:

```json
{
  "machineId": "press-07",
  "samplingIntervalMs": 500,
  "lastReading": { "machineId": "press-07", "timestamp": "2026-12-03T09:14:05.123Z", "sequence": 1842, "temperatureC": 61.4, "rpm": 1480 },
  "delivery": { "acknowledged": 1838, "queued": 4, "dropped": 0 }
}
```

Before the first reading, `lastReading` is `null`. Any other method name returns 404.

**Shutdown.** On SIGTERM (what edgeAgent sends on stop or update), the module stops sampling, gives queued readings five seconds to be acknowledged, and logs how many were not delivered.

## Build

From the repository root:

```sh
docker buildx build -f samples/machine-telemetry/Dockerfile \
  --platform linux/amd64,linux/arm64 \
  -t <registry>/machine-telemetry:0.1.0 --push .
```

The image runs as a non-root user on a distroless base with no shell. Each platform compiles natively when built on a matching machine; under emulation it works, only slower.

## Deploy

[deployment.json](deployment.json) is a complete deployment for IoT Edge 1.6: the system modules, this module with a 32 MiB memory limit, and the route

```
FROM /messages/modules/machine-telemetry/outputs/telemetry INTO $upstream
```

Set your image in `modules.machine-telemetry.settings.image`, then:

```sh
az iot edge set-modules --hub-name <hub> --device-id <device> --content samples/machine-telemetry/deployment.json
```

## Inspect it on a device

```sh
# Is it running, and what does it log?
sudo iotedge list
sudo iotedge logs machine-telemetry --tail 50

# Memory and CPU of each module
sudo docker stats --no-stream

# The runtime's per-module metrics, served on port 9600 of the edgeAgent container
agent=$(sudo docker inspect -f '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}' edgeAgent)
curl -s "http://$agent:9600/metrics" | grep -E 'edgeAgent_used_(memory_bytes|cpu_percent)'
```

From any machine with the Azure CLI and its `azure-iot` extension:

```sh
# Telemetry as it reaches the hub, with properties
az iot hub monitor-events -n <hub> -d <device> -m machine-telemetry --properties all

# Change the sampling interval, then read the acknowledgement
az iot hub module-twin update -n <hub> -d <device> -m machine-telemetry --desired '{"samplingIntervalMs": 500}'
az iot hub module-twin show -n <hub> -d <device> -m machine-telemetry --query properties.reported.samplingIntervalMs

# Live state
az iot hub invoke-module-method -n <hub> -d <device> -m machine-telemetry --method-name getSnapshot
```

## Configuration

| Variable | Default | Purpose |
|---|---|---|
| `MACHINE_ID` | device id | Value of `machineId` in every reading |
| `RUST_LOG` | `info` | Log level: `error`, `warn`, `info`, `debug` or `trace` |
