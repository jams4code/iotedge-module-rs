# Benchmark

The question this answers: how much memory and CPU does a module built on this crate use, compared with the same module built on the Microsoft C# SDK, on a gateway where memory is short?

> **Status: pending.** No measurement has been recorded yet. Numbers taken on a development laptop are not results and are not published here.

## What is compared

The C# side is Microsoft's own module, unmodified: `SimulatedTemperatureSensor`, the module every IoT Edge quickstart deploys. Nobody has to trust a C# module written for the occasion. The Rust side is [`samples/simulated-temperature-sensor`](../samples/simulated-temperature-sensor), a port that follows the original's source name for name and default for default; its README lists the few deliberate differences, none of which change the work done per message.

| | Rust | C# |
|---|---|---|
| Image | `ghcr.io/jams4code/simulated-temperature-sensor`, from a tagged release | `mcr.microsoft.com/azureiotedge-simulated-temperature-sensor:1.6.8` |
| Source | this repository, same tag | Azure/iotedge tag `1.6.8` (commit `dce73b6`) |
| SDK | this crate | Microsoft.Azure.Devices.Client 1.43.2-edgeLts |
| Runtime | native binary, `current_thread` Tokio runtime | .NET 10 on `mcr.microsoft.com/dotnet/runtime:10.0-alpine` |
| Base image | distroless `cc-debian13`, non-root | Alpine, non-root |

Both modules get the same environment: `MessageCount=-1` (no limit) and `ClientTransportType=Mqtt_Tcp_Only`, so both speak MQTT over TCP to edgeHub (the original defaults to AMQP). Both log every message at the default `info` level, as shipped.

The C# module runs in two configurations: as shipped, with .NET's default GC settings, and with `DOTNET_GCHeapHardLimit` set, which is how a .NET module is usually squeezed onto a small gateway. Both are environment variables on the unmodified image. The limit used is recorded with the results.

## Workloads

Both modules send one message, wait for edgeHub's acknowledgement, then pause for `SendInterval`. The phases are driven through the module twin, so the deployment does not change between them.

| Phase | Duration | Twin | Purpose |
|---|---|---|---|
| Idle | 10 min | `SendData: false` | Connected and subscribed, not sending |
| Steady | 30 min | `SendData: true`, `SendInterval: 5` | The quickstart's default rate |
| Fast | 10 min | `SendInterval: 1` | One message per second |
| Peak | 10 min | `SendInterval: 0` | Back to back; edgeHub's round trip sets the rate |
| Recovery | 60 s outage, then 5 min | `SendInterval: 1` | edgeHub stopped and restarted, as in interop test O2 |

Each module runs alone with edgeHub, then both run side by side. Each configuration runs three times; the report gives the median and the range.

The free IoT Hub tier accepts 8,000 messages a day, and the peak phase alone would use them up in minutes. The measured phases therefore route nothing upstream: edgeHub acknowledges the messages and forwards none. The first run checks that both modules keep counting with no route, since each counts only acknowledged messages. A separate one-minute check routes both outputs to `$upstream` at the default rate, 24 messages in all, and confirms with `az iot hub monitor-events` that the hub receives both streams with their properties.

## Measures

| Measure | Source |
|---|---|
| Memory, per phase | cgroup v2 `memory.current` of each module's container, sampled every second, and `memory.peak` |
| Memory, by kind | `memory.stat` `anon` and `file`: the .NET runtime maps its libraries from disk, so `file` pages count in `memory.current` but can be reclaimed under pressure |
| Resident set | `/proc/<pid>/status` `VmRSS` and `RssAnon` |
| Minimum MemAvailable on the gateway | `/proc/meminfo`, sampled every second |
| CPU | cgroup `cpu.stat` `usage_usec`, as a share of one core |
| Throughput | Acknowledged messages per second, from the sequence number in each module's `Sending message: N` log line |
| Time to first message | From `docker start` to the first `Sending message: 1` line |
| Recovery time | From edgeHub listening again to the module's next acknowledged message |
| Image size | `docker image inspect`, compressed and uncompressed |
| Saving per module | C# steady memory minus Rust steady memory, in MiB |

The sampling script and the raw samples are committed with the results, under `bench/results/<date>-<gateway>/`, so the numbers can be recomputed.

## Gateway

The target is a gateway with 1 GiB of memory, run once on amd64 and once on arm64, with IoT Edge 1.6 on Ubuntu 24.04. When the machine has more memory than that, the kernel is started with `mem=1G` and `free -m` is recorded with the results, so the module sees the memory of the gateway it stands for.

## Results

| Measure | Rust | C# as shipped | C# with heap limit | Saved per module |
|---|---|---|---|---|
| Memory, idle | pending | pending | pending | pending |
| Memory, steady | pending | pending | pending | pending |
| Memory, peak | pending | pending | pending | pending |
| Minimum MemAvailable | pending | pending | pending | |
| CPU, steady | pending | pending | pending | |
| CPU, peak | pending | pending | pending | |
| Throughput, peak | pending | pending | pending | |
| Time to first message | pending | pending | pending | |
| Recovery time | pending | pending | pending | |
| Image size | pending | pending | pending | |

Gateway: pending (model, CPU, memory, OS, IoT Edge version).

## Reading the numbers

A smaller module only matters if the saving holds across many modules on one gateway. The report states the saving per module and what it means for a gateway running N modules, and it says plainly where the Rust module is not better.
