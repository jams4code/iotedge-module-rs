# Outage tests, 17 December 2026, amd64

Output of `interop/check_outage.py`. Runtime: aziot-edge 1.6.4, edgeHub 1.6.8.

## O1

| Measure | value |
|---|---|
| Messages sent during the outage | 601 |
| Missing sequence numbers at the cloud | 0 of 806 |
| Duplicates at the cloud | 0 |

- pass: module kept running, every send completed: restarts 0, delivery {'acknowledged': 820, 'dropped': 0, 'queued': 0}
- pass: probe kept receiving with no gap during the outage: 601 readings, missing [], duplicated 0
- pass: the cloud received every sequence number: missing []

## O2

| Measure | value |
|---|---|
| Readings taken while disconnected, and their bytes | 999 readings, 116,598 bytes |
| Unacknowledged messages re-sent on reconnect (replayed) | 0 |
| Readings dropped by the module (queue full) | 264 |
| Missing / duplicated sequence numbers at the probe | 264 / 0 |
| Desired change during the outage applied after reconnect | value 200, ac 200, av 2 |

- pass: module kept running: restarts 0
- pass: disconnect reported with reason and retry delay: lost at 2026-12-17 12:16:28.189394+00:00, 19 retries logged
- pass: reconnected within the backoff ceiling after edgeHub listened
- pass: nothing lost silently: every missing reading was counted as dropped: dropped 264, missing 264, duplicated 0
- pass: desired change applied after reconnect: reported {'ac': 200, 'ad': 'applied', 'av': 2, 'value': 200}, module log lines 1
