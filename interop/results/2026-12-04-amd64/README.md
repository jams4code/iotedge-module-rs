# Interop run, 4 December 2026, amd64

| | |
|---|---|
| Gateway | Azure Standard_D2als_v6 (2 vCPU, AMD EPYC 9V74, 4 GiB), Ubuntu 24.04.5 LTS, kernel 7.0.0-1020-azure |
| Runtime | aziot-edge 1.6.4; edgeAgent and edgeHub `1.6`, digests in [`containers.txt`](containers.txt); Docker 29.10.1 |
| Rust modules | commit `55024dc`, built on the gateway with `interop/build-images.sh` |
| Microsoft modules | `SimulatedTemperatureSensor` 1.6.8 from MCR; `TemperatureFilter`, `DirectMethodSender` and `DirectMethodReceiver` built from Azure/iotedge `1.6.8` (`dce73b6`) |
| Deployment | [`interop/deployment.json`](../../deployment.json) with `RUST_REV=55024dc`, deployed at 11:24 UTC |
| Collected | 13:28 UTC, after 2 hours 4 minutes |

## Outcome

| # | Outcome | Evidence |
|---|---|---|
| I1 | pass | running: ['rustSensor', 'interopProbe'], connected in edgeHub log: ['rustSensor', 'interopProbe'] |
| I2 | pass | rustSensor sent 1502, filter parsed 1501, parse errors 0 |
| I3 | pass | csharpSensor sent 1494, probe received 1495, missing metadata 0 |
| I4 | pass | probe sent 748, came back 748, altered 0; rustSensor readings above 25 °C 0, came back 0, altered 0. No `rustSensor` reading went above 25 °C (see below), so on this gateway the property check through `TemperatureFilter` rests on the probe's own messages. |
| I5 | pass | calls 743 after start-up, statuses [200], exceptions 0, resets logged by rustSensor 744; before the target answered: none |
| I6 | pass | Calls to `DirectMethodReceiver` after start-up all returned 200 (see [`check.txt`](check.txt)). The call to a module that does not exist returned 404 `Client iotlab-gw-amd64/interop-probe-missing-module not found`. |
| I7 | pass | `SendInterval: 2` doubled the rate of both sensors and both reported `{"SendData": true, "SendInterval": 2}`; `SendData: false` stopped both within one interval and both reported it. Restored to `SendData: true`, `SendInterval: 5`. [`i7-interval.txt`](../2026-12-04-hub/i7-interval.txt), [`i7-senddata.txt`](../2026-12-04-hub/i7-senddata.txt) |
| I8 | pass | `reset` returned 200 with a null payload on both sensors; an unknown method returned 501 with a null payload on both. [`i8-amd64-*.json`](../2026-12-04-hub) |
| I9 | pass | With `rustSensor` routed to `$upstream` for one minute (11:30:17 to 11:31:24), the hub received 13 of its messages, each with `sequenceNumber`, `batchId`, `application/json` and `utf-8`. [`i9-monitor.txt`](../2026-12-04-hub/i9-monitor.txt) |
| I10 | pass | `rustSensor` reconnected with a new token at 12:12:22 and 13:00:23 UTC, `interopProbe` at 12:12:36 and 13:00:36: every 48 minutes, 80% of the token's hour. No warning, no failed send or method call, no restart. [`logs/rustSensor.log`](logs/rustSensor.log), [`logs/interopProbe.stderr.log`](logs/interopProbe.stderr.log) |

`check.txt` is the output of `python3 interop/check.py` on this directory.

## Observations

- Both Rust modules started before edgeHub listened. They retried with backoff, starting at about 400 ms, and connected once edgeHub accepted connections, without a restart.
- `DirectMethodReceiver` was connected before the probe's first call, so every call returned 200.
- `DirectMethodSender` resets `rustSensor` every 10 seconds, which keeps its machine temperature near 21 °C. Readings above `TemperatureFilter`'s 25 °C threshold are therefore rare.
- Run without Microsoft's test result coordinator, `DirectMethodSender` opens a second `ModuleClient` with the same identity for its event reports. edgeHub accepts one connection per identity, so the two replace each other several times a second. Its method calls still succeed (I5). [`collect.sh`](../../collect.sh) counts those edgeHub lines in [`logs/edgeHub-DirectMethodSender-counts.txt`](logs/edgeHub-DirectMethodSender-counts.txt) instead of keeping them.
- Docker's `local` log driver keeps a bounded amount per container, and that churn filled edgeHub's share: its log starts at 12:15:12 UTC. The other logs are complete.
- Between 11:34 and 11:40 UTC, two short pilots for the benchmark added extra modules to this gateway's deployment for about two minutes each and removed them again. No interop module restarted (`containers.txt`).
