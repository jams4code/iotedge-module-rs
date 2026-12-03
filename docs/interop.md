# Interoperability

The unit and end-to-end tests run against fakes written from the runtime's source. This document covers the tests against the real thing: a stock IoT Edge runtime, a real IoT hub, and modules built on the Microsoft C# SDK.

> **Status: pending.** No run on a real runtime has been recorded yet. Each result below stays "pending" until it has been run, and is then filled in with the date, versions and a link to the raw logs.

## Setup

| Part | Version |
|---|---|
| IoT Edge | 1.6 LTS (`aziot-edge`, `azureiotedge-agent:1.6`, `azureiotedge-hub:1.6`), default settings |
| Host | Ubuntu 24.04, one amd64 and one arm64 machine |
| Rust side | `machine-telemetry` and the `interop-probe` example, this repository |
| C# side | `interop-peer`, .NET 8, Microsoft.Azure.Devices.Client 1.42.4, MQTT transport |
| Cloud | An IoT hub; `az iot` extension for the hub-side checks |

The C# peer and the Rust probe are added in PR 5 under `interop/`. Both log every message, call and property they see, one JSON object per line, so a run can be compared field by field.

The deployment adds two modules and these routes to the reference manifest:

```
FROM /messages/modules/machine-telemetry/outputs/telemetry INTO $upstream
FROM /messages/modules/machine-telemetry/outputs/telemetry INTO BrokeredEndpoint("/modules/interop-peer/inputs/fromRust")
FROM /messages/modules/interop-peer/outputs/toRust INTO BrokeredEndpoint("/modules/interop-probe/inputs/fromCSharp")
```

## Scenarios

| # | Scenario | Pass when | amd64 | arm64 |
|---|---|---|---|---|
| I1 | Rust module starts, connects with the runtime identity | `iotedge list` shows it running; edgeHub logs a connection for `{device}/machine-telemetry` | pending | pending |
| I2 | Rust to C# through a route | The peer receives every reading in order, with `contentType` `application/json`, `contentEncoding` `utf-8`, and the application properties intact | pending | pending |
| I3 | C# to Rust through a route | The probe receives every message with message id, correlation id, content type and application properties as sent, including reserved characters (`&`, `=`, `/`, `+`, space, non-ASCII) | pending | pending |
| I4 | Rust to the cloud | `az iot hub monitor-events --properties all` shows the telemetry with its system properties | pending | pending |
| I5 | C# calls a direct method on the Rust module | `getSnapshot` answers 200 with the latest reading; an unknown method answers 404 | pending | pending |
| I6 | Rust calls a direct method on the C# module | `invoke_module_method` returns the peer's status and payload; a missing module returns edgeHub's error status | pending | pending |
| I7 | Desired property from the cloud | `az iot hub module-twin update` with a valid `samplingIntervalMs` changes the rate and is acknowledged with `ac` 200 and the desired version; an invalid value is acknowledged with `ac` 400 and the rate does not change | pending | pending |
| I8 | Cloud calls a direct method | `az iot hub invoke-module-method --method-name getSnapshot` answers 200 | pending | pending |
| I9 | Token renewal | Running for 2 hours with the default token lifetime: two renewals logged, no message lost or failed | pending | pending |

## Outage tests

Both tests run the reference module at 10 messages per second (`samplingIntervalMs` 100) with the C# peer counting what reaches it.

### O1: cloud lost, edgeHub up

Block the gateway's outbound traffic to the IoT hub (ports 443, 5671 and 8883) for 10 minutes, then restore it.

Expected:

- The module keeps sending and every send completes: edgeHub acknowledges into its store while the cloud is gone.
- The C# peer, which is local, keeps receiving with no gap.
- After restore, edgeHub forwards the stored messages; the cloud receives every sequence number. Duplicates, if any, are counted and reported.

| Measure | amd64 | arm64 |
|---|---|---|
| Messages sent during the outage | pending | pending |
| Missing sequence numbers at the cloud | pending | pending |
| Duplicates at the cloud | pending | pending |
| Time to drain the store after restore | pending | pending |

### O2: edgeHub unavailable to the module

Stop the edgeHub container for 60 seconds (`docker stop edgeHub`), then let edgeAgent restart it.

Expected:

- The module reports `Disconnected` with the reason and the next retry delay; it does not exit.
- Sends queue up to the configured limits; beyond them `try_queue_output` rejects and the module counts the drops.
- When edgeHub is back, the module reconnects within the backoff ceiling (30 seconds), re-sends unacknowledged messages, resubscribes and reconciles the twin.
- A desired property changed during the outage is applied after reconnecting.

| Measure | amd64 | arm64 |
|---|---|---|
| Time from edgeHub listening to the first acknowledged send | pending | pending |
| Messages queued at the peak, and bytes | pending | pending |
| Messages dropped by the module (queue full) | pending | pending |
| Missing or duplicated sequence numbers at the peer | pending | pending |
| Desired change during the outage applied after reconnect | pending | pending |

## Commands

```sh
iotedge list
iotedge logs machine-telemetry --tail 100
iotedge logs edgeHub --tail 100
az iot hub monitor-events -n <hub> -d <device> -m machine-telemetry --properties all
az iot hub module-twin show -n <hub> -d <device> -m machine-telemetry
az iot hub module-twin update -n <hub> -d <device> -m machine-telemetry --desired '{"samplingIntervalMs": 500}'
az iot hub invoke-module-method -n <hub> -d <device> -m machine-telemetry --method-name getSnapshot
```

## Recording a result

For each run, commit the logs under `interop/results/<date>-<arch>/` and replace "pending" with the outcome and a link. A failing scenario stays in the table with what happened and the issue that tracks it.
