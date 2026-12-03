# Benchmark

The question this answers: how much memory and CPU does a module built on this crate use, compared with the same module built on the Microsoft C# SDK, on a gateway where memory is short?

> **Status: pending.** No measurement has been recorded yet. Numbers taken on a development laptop are not results and are not published here.

## What is compared

Two modules that do the same work:

| | Rust | C# |
|---|---|---|
| Module | `samples/machine-telemetry` | `bench/csharp-machine-telemetry` (added in PR 5) |
| SDK | this crate | Microsoft.Azure.Devices.Client 1.42.4, MQTT transport |
| Runtime | native binary, `current_thread` Tokio runtime | .NET 8 and .NET 10, default GC settings, then `DOTNET_GCHeapHardLimit` as a second C# configuration |
| Image | distroless `cc-debian13`, non-root | `mcr.microsoft.com/dotnet/runtime`, non-root |

Same payload, same output name and properties, same desired property handling, same direct method. Each sends without waiting for the previous acknowledgement and counts drops when its queue is full.

## Workloads

| Phase | Duration | `samplingIntervalMs` | Purpose |
|---|---|---|---|
| Idle | 10 min | 3,600,000 | Connected, subscribed, not sending |
| Steady | 30 min | 1,000 | Typical telemetry |
| Peak | 10 min | 10 | Burst, about 100 messages per second |
| Recovery | 60 s outage, then 5 min | 100 | edgeHub stopped and restarted, as in interop test O2 |

Each module runs alone with edgeHub, then both run side by side. Each configuration runs three times; the report gives the median and the range.

## Measures

| Measure | Source |
|---|---|
| Memory, idle, steady and peak | cgroup v2 `memory.current` sampled every second, and `memory.peak` |
| Resident set | `/proc/<pid>/status` `VmRSS` and `RssAnon` |
| Minimum MemAvailable on the gateway | `/proc/meminfo`, sampled every second |
| CPU | cgroup `cpu.stat` `usage_usec`, as a share of one core |
| Throughput | Acknowledged sends per second, from the modules' own counters |
| Recovery time | From edgeHub listening again to the module's first acknowledged send |
| Image size | `docker image inspect` |
| Saving per module | C# steady memory minus Rust steady memory, in MiB |

The sampling script and the raw samples are committed with the results, under `bench/results/<date>-<gateway>/`, so the numbers can be recomputed.

## Results

| Measure | Rust | C# (.NET 8) | C# (.NET 10) | Saved per module |
|---|---|---|---|---|
| Memory, idle | pending | pending | pending | pending |
| Memory, steady | pending | pending | pending | pending |
| Memory, peak | pending | pending | pending | pending |
| Minimum MemAvailable | pending | pending | pending | |
| CPU, steady | pending | pending | pending | |
| CPU, peak | pending | pending | pending | |
| Throughput, peak | pending | pending | pending | |
| Recovery time | pending | pending | pending | |
| Image size | pending | pending | pending | |

Gateway: pending (model, CPU, memory, OS, IoT Edge version).

## Reading the numbers

A smaller module only matters if the saving holds across many modules on one gateway. The report states the saving per module and what it means for a gateway running N modules, and it says plainly where the Rust module is not better.
