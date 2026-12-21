# Interoperability

The unit and end-to-end tests run against fakes written from the runtime's source. This document covers the tests against the real thing: a stock IoT Edge runtime, a real IoT hub, and Microsoft's own C# modules.

> **Status:** I1 to I10 passed on amd64 and arm64 on 4 December 2026 ([amd64](../interop/results/2026-12-04-amd64/README.md), [arm64](../interop/results/2026-12-04-arm64/README.md)). The outage tests passed on both on 17 December 2026 ([amd64](../interop/results/2026-12-17-outage/amd64.md), [arm64](../interop/results/2026-12-17-outage/arm64.md)). A result stays "pending" until it has been run, and is then filled in with the date and a link to the run.

## Check it on your own device

`interop/validate.sh` runs a short version of these tests on any IoT Edge device, in about ten minutes, with public images only. No .NET build, so it fits a small gateway.

```sh
HUB=<hub> DEVICE=<test-edge-device> interop/validate.sh
```

It deploys Microsoft's `SimulatedTemperatureSensor` from MCR next to the Rust ports of `TemperatureFilter`, `DirectMethodSender` and `DirectMethodReceiver`, captures what reaches IoT Hub for four minutes, and prints a pass or fail per check:

| Check | Direction | Passes when |
|---|---|---|
| Messages | C# to Rust to IoT Hub | the filter's alerts arrive with the sensor's `sequenceNumber` and `batchId`, plus `MessageType: Alert` |
| Filter verdicts | Rust | every alert is above the threshold in force when IoT Hub received it |
| Desired property | IoT Hub to Rust | after `TemperatureThreshold` changes from 25 to 30, alerts keep coming and are all above 30 |
| No duplicates | Rust | no sequence number reaches IoT Hub twice |
| Direct methods | Rust to C# | the sender's calls to the sensor's `reset` method answer 200, one every 30 seconds |
| Direct methods | IoT Hub to Rust | the receiver answers `HelloWorldMethod` with 200 and an unknown method with 501 |
| Stability | | all four modules still running, none restarted |

The deployment replaces the device's modules, so use a test device; at the end only edgeAgent and edgeHub remain (`KEEP=1` leaves the kit running). About 300 messages reach IoT Hub, well within the free tier. `interop/check_validation.py` checks a saved run again.

The full tests below go further: they build Microsoft's unmodified C# test modules from source and run each direction against them.

## Setup

| Part | Version |
|---|---|
| IoT Edge | 1.6 LTS (`aziot-edge`, `azureiotedge-agent:1.6`, `azureiotedge-hub:1.6`), default settings |
| Host | Ubuntu 24.04, one amd64 and one arm64 machine |
| Rust side | `simulated-temperature-sensor`, `machine-telemetry` and `interop-probe` from this repository, built on the gateway from the commit each result names |
| C# side | Microsoft's modules, unmodified: `SimulatedTemperatureSensor` 1.6.8 from MCR, and `TemperatureFilter`, `DirectMethodSender` and `DirectMethodReceiver` from Azure/iotedge tag `1.6.8` (`test/modules`). All four run on .NET 10 with Microsoft.Azure.Devices.Client 1.43.2-edgeLts, set to MQTT over TCP. |
| Cloud | An IoT hub on the free tier; `az iot` extension for the hub-side checks |

Microsoft does not publish `TemperatureFilter`, `DirectMethodSender` and `DirectMethodReceiver` as images, so [`interop/build-images.sh`](../interop/build-images.sh) builds them from the tag the way Microsoft's pipeline does (`dotnet publish` in the .NET SDK container, then each module's own Dockerfile), together with the Rust images. [`interop/deployment.json`](../interop/deployment.json) is the deployment; the locally built images use `imagePullPolicy: never`. Microsoft's `Relayer` is not used: run without Microsoft's TestResultCoordinator, it forwards the body and drops the properties, so it cannot carry the property checks.

The modules in the deployment:

| Module | Image | Role |
|---|---|---|
| `rustSensor` | `simulated-temperature-sensor` (Rust) | Sends readings; answers `reset` |
| `csharpSensor` | `azureiotedge-simulated-temperature-sensor:1.6.8` (C#) | The same, from Microsoft |
| `TemperatureFilter` | Microsoft (C#) | Parses readings with Json.NET; passes on those above 25 °C with their properties and `MessageType: Alert` |
| `DirectMethodSender` | Microsoft (C#) | Calls `reset` on `rustSensor` every 10 s (`TargetModuleId`, `DirectMethodName`) |
| `DirectMethodReceiver` | Microsoft (C#) | Answers `HelloWorldMethod` with 200 |
| `interopProbe` | `interop-probe` (Rust) | Records every message it receives; sends readings with escaped properties; calls `HelloWorldMethod` |
| `machineTelemetry` | `machine-telemetry` (Rust) | Sender for the outage tests |

Run without that coordinator, `DirectMethodSender` also opens a second client with the same module identity for its event reports, and edgeHub replaces one connection with the other several times a second. Its method calls still succeed; the results describe the effect on edgeHub's log.

And the routes:

```
FROM /messages/modules/rustSensor/outputs/temperatureOutput INTO BrokeredEndpoint("/modules/TemperatureFilter/inputs/input1")
FROM /messages/modules/interopProbe/outputs/probe INTO BrokeredEndpoint("/modules/TemperatureFilter/inputs/input1")
FROM /messages/modules/TemperatureFilter/outputs/alertOutput INTO BrokeredEndpoint("/modules/interopProbe/inputs/fromFilter")
FROM /messages/modules/csharpSensor/outputs/temperatureOutput INTO BrokeredEndpoint("/modules/interopProbe/inputs/fromCSharpSensor")
```

Nothing goes upstream except in I9 and O1: the free tier accepts 8,000 messages a day.

## Scenarios

| # | Scenario | Pass when | amd64 | arm64 |
|---|---|---|---|---|
| I1 | The Rust modules start and connect with the runtime identity | `iotedge list` shows them running; edgeHub logs a connection for each | [pass](../interop/results/2026-12-04-amd64/README.md) | [pass](../interop/results/2026-12-04-arm64/README.md) |
| I2 | Rust to C# through a route | `TemperatureFilter` parses every `rustSensor` reading (one `Received message` line each, no `Error in PrintAndFilterMessages`) and passes on those above 25 °C | [pass](../interop/results/2026-12-04-amd64/README.md) | [pass](../interop/results/2026-12-04-arm64/README.md) |
| I3 | C# to Rust through a route | The probe records every `csharpSensor` message with content type `application/json`, encoding `utf-8`, and `sequenceNumber` and `batchId` as sent | [pass](../interop/results/2026-12-04-amd64/README.md) | [pass](../interop/results/2026-12-04-arm64/README.md) |
| I4 | Properties through both SDKs and back | The probe's own messages come back from `TemperatureFilter` with `reserved` (`& = / + # % ?` and a space) and `nonAscii` byte for byte, `probeSequence` matching, and `MessageType: Alert` added. `rustSensor` readings above 25 °C come back with `sequenceNumber` and `batchId` intact | [pass](../interop/results/2026-12-04-amd64/README.md) | [pass](../interop/results/2026-12-04-arm64/README.md) |
| I5 | C# calls a direct method on the Rust module | Every `reset` call from `DirectMethodSender` returns 200, and `rustSensor` logs each reset | [pass](../interop/results/2026-12-04-amd64/README.md) | [pass](../interop/results/2026-12-04-arm64/README.md) |
| I6 | Rust calls a direct method on a C# module | Every `HelloWorldMethod` call from the probe returns 200, and `DirectMethodReceiver` logs its payload. The probe's call to a missing module records edgeHub's error status | [pass](../interop/results/2026-12-04-amd64/README.md) | [pass](../interop/results/2026-12-04-arm64/README.md) |
| I7 | Desired properties from the cloud | `module-twin update` with `SendInterval: 2` changes `rustSensor`'s rate, and it reports `{"SendData": true, "SendInterval": 2}`; `SendData: false` stops its messages. The same updates on `csharpSensor` give the same reported properties | [pass](../interop/results/2026-12-04-amd64/README.md) | [pass](../interop/results/2026-12-04-arm64/README.md) |
| I8 | Cloud calls a direct method | `reset` answers 200 on both sensors; an unknown method answers 501 on both, with the same payload | [pass](../interop/results/2026-12-04-amd64/README.md) | [pass](../interop/results/2026-12-04-arm64/README.md) |
| I9 | Rust to the cloud | One minute routed to `$upstream`: `az iot hub monitor-events --properties all` shows `rustSensor`'s messages with `sequenceNumber`, `batchId`, content type and encoding | [pass](../interop/results/2026-12-04-amd64/README.md) | [pass](../interop/results/2026-12-04-arm64/README.md) |
| I10 | Token renewal | Running for 2 hours with the default token lifetime: two renewals logged; no failed send, method call or twin update | [pass](../interop/results/2026-12-04-amd64/README.md) | [pass](../interop/results/2026-12-04-arm64/README.md) |

## Outage tests

Both tests run `machineTelemetry` with its telemetry routed to the probe, which records every reading, so missing and duplicated sequence numbers can be counted.

### O1: cloud lost, edgeHub up

`machineTelemetry` sends one message per second (`samplingIntervalMs` 1000), routed to `$upstream` as well. Block the gateway's outbound traffic to the IoT hub (ports 443, 5671 and 8883) for 10 minutes, then restore it. About 1,000 messages reach the hub, so O1 runs on a day with no other upstream test.

Expected:

- The module keeps sending and every send completes: edgeHub acknowledges into its store while the cloud is gone.
- The probe, which is local, keeps receiving with no gap.
- After restore, edgeHub forwards the stored messages; the cloud receives every sequence number. Duplicates, if any, are counted and reported.

| Measure | amd64 | arm64 |
|---|---|---|
| Messages sent during the outage | 601 | 602 |
| Missing sequence numbers at the cloud | 0 of 806 | 0 of 776 |
| Duplicates at the cloud | 0 | 0 |

### O2: edgeHub unavailable to the module

`machineTelemetry` sends ten messages per second (`samplingIntervalMs` 100), locally only. Stop the edgeHub container for 60 seconds (`docker stop edgeHub`), then let edgeAgent restart it.

Expected:

- The module reports `Disconnected` with the reason and the next retry delay; it does not exit.
- Sends queue up to the configured limits; beyond them `try_queue_output` rejects and the module counts the drops.
- When edgeHub is back, the module reconnects within the backoff ceiling (10 seconds), re-sends unacknowledged messages, resubscribes and reconciles the twin.
- A desired property changed during the outage is applied after reconnecting.

| Measure | amd64 | arm64 |
|---|---|---|
| Readings taken while disconnected, and bytes | 999, 116,598 bytes | 1,000, 116,653 bytes |
| Messages dropped by the module (queue full), all counted | 264 | 248 |
| Missing or duplicated sequence numbers at the probe | 264 (the dropped ones), 0 | 248 (the dropped ones), 0 |
| Desired change during the outage applied after reconnect | yes | yes |

How the two sensors come back from the same outage is measured in the [benchmark](benchmark.md) (Recovery phase).

## Commands

```sh
iotedge list
iotedge logs interopProbe --tail 100
iotedge logs TemperatureFilter --tail 100
iotedge logs edgeHub --tail 100
az iot hub monitor-events -n <hub> -d <device> -m rustSensor --properties all
az iot hub module-twin show -n <hub> -d <device> -m rustSensor
az iot hub module-twin update -n <hub> -d <device> -m rustSensor --desired '{"SendInterval": 2}'
az iot hub invoke-module-method -n <hub> -d <device> -m rustSensor --method-name reset
```

The probe writes one JSON object per line on standard output (`received`, `sent` and `invoked` records) and its diagnostics on standard error, so `docker logs interopProbe 2>/dev/null` gives the records alone.

## Running and recording

On the gateway, from a checkout of the commit under test:

```sh
interop/build-images.sh
```

From a machine with the `az iot` extension, deploy the manifest with the commit's short id in place of `RUST_REV`:

```sh
sed "s/RUST_REV/<rev>/g" interop/deployment.json > /tmp/deployment.json
az iot edge set-modules -n <hub> -d <device> --content /tmp/deployment.json
```

After the run, collect and check:

```sh
interop/collect.sh interop/results/<date>-<arch>      # on the gateway
python3 interop/check.py interop/results/<date>-<arch>
```

`collect.sh` keeps the host and runtime versions, the image behind each container and every module's log, replaces the hub's host name, and stops if it finds anything that looks like a key or token. `check.py` gives a verdict for I1 to I6 with the counts behind it. I7 to I10 are checked from the hub side with the commands above and recorded in the run's `README.md`.

The outage tests run from the machine with `az`, one gateway and one test at a time:

```sh
HUB=<hub> DEVICE=<device> HOST=<ssh host> RUST_REV=<rev> \
  interop/outage-tests.sh interop/results/<date>-outage o2
python3 interop/check_outage.py interop/results/<date>-outage/o2-<device>
```

The script deploys `machineTelemetry` and the probe with the test's routes ([outage-manifest.py](../interop/outage-manifest.py)), runs the outage, collects the logs, the module's `getSnapshot` answer and its reported properties, then removes the modules. O2 takes about six minutes. O1 takes about 20 minutes: it needs `sudo` on the gateway for the `iptables` rule, which it removes even when interrupted, then reads back every reading the hub received. `check_outage.py` prints the measures of the test's table and a verdict for each expectation above.

Commit each run under `interop/results/<date>-<arch>/` and replace "pending" with the outcome and a link. A failing scenario stays in the table with what happened and the issue that tracks it.
