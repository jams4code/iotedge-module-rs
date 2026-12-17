#!/usr/bin/env python3
"""Checks outage test O1 or O2 of docs/interop.md against a collected run.

Usage: python3 interop/check_outage.py <results-dir>/<o1|o2>-<device>

Reads what interop/outage-tests.sh wrote: events.txt, the module, probe and
edgeHub logs, snapshot.json, reported.json and, for O1, cloud.txt. Prints the
measures of the test's table in docs/interop.md and a verdict per expectation.
Exits 1 if an expectation fails. Standard library only.

Sequence numbers come from the readings themselves: the probe records every
reading it receives locally, and the hub capture holds every reading that
reached the cloud. A reading's own timestamp says when it was taken.
"""

import datetime as dt
import json
import re
import sys
from pathlib import Path

RECONNECT_CEILING_S = 10  # ClientOptions::default().reconnect.max_delay
# How long before the script's `stopped` mark a disconnect still counts.
NOTICE_MARGIN_S = 5


def when(text):
    text = text.strip().replace("Z", "+00:00")
    text = re.sub(r"(\.\d{6})\d+", r"\1", text)
    return dt.datetime.fromisoformat(text)


def events(run):
    """Maps each event to its first word (a time); `<event>+` holds the rest."""
    found = {}
    for line in (run / "events.txt").read_text().splitlines():
        name, _, value = line.partition(" ")
        first, _, rest = value.partition(" ")
        found[name], found[name + "+"] = first, rest
    return found


def stamped(path):
    """Yields (docker time, rest of line) for a `docker logs -t` file."""
    if not path.exists():
        return
    for line in path.read_text(encoding="utf-8", errors="replace").splitlines():
        stamp, _, rest = line.partition(" ")
        if stamp[:2] == "20":
            yield when(stamp), rest


def readings(run):
    """Readings the probe received: (received at, sequence, taken at, body bytes)."""
    out = []
    for at, rest in stamped(run / "logs" / "interopProbe.jsonl"):
        if not rest.startswith("{"):
            continue
        record = json.loads(rest)
        if record.get("event") == "received" and record.get("input") == "fromTelemetry":
            body = json.loads(record["body"])
            out.append((at, body["sequence"], when(body["timestamp"]), len(record["body"].encode())))
    return out


def cloud_readings(run):
    """Readings the hub received: (sequence, enqueued at)."""
    text = (run / "cloud.txt").read_text(encoding="utf-8", errors="replace")
    decoder, position, out = json.JSONDecoder(), text.find("{"), []
    while position != -1:
        event, end = decoder.raw_decode(text, position)
        event = event.get("event", {})
        payload = event.get("payload")
        if isinstance(payload, str):
            payload = json.loads(payload)
        if isinstance(payload, dict) and "sequence" in payload:
            enqueued = event.get("annotations", {}).get("iothub-enqueuedtime",
                                                         event.get("annotations", {}).get("iothub_enqueuedtime"))
            enqueued = dt.datetime.fromtimestamp(enqueued / 1000, dt.timezone.utc) if enqueued else None
            out.append((payload["sequence"], enqueued))
        position = text.find("{", end)
    return out


def gaps(sequences):
    if not sequences:
        return [], 0
    unique = set(sequences)
    missing = sorted(set(range(min(unique), max(unique) + 1)) - unique)
    return missing, len(sequences) - len(unique)


def module_log(run):
    return list(stamped(run / "logs" / "machineTelemetry.log"))


def snapshot(run):
    data = json.loads((run / "snapshot.json").read_text())
    return data.get("payload", data)


def restarts(run):
    for line in (run / "host.txt").read_text().splitlines():
        if line.startswith("/machineTelemetry "):
            return int(line.rsplit("restarts ", 1)[1])
    return None


class Report:
    def __init__(self):
        self.failed = False

    def measure(self, name, value):
        print(f"| {name} | {value} |")

    def expect(self, name, ok, detail):
        self.failed |= not ok
        print(f"{'pass' if ok else 'FAIL'}  {name}: {detail}")


def o2(run, ev, report):
    stopped, listening = when(ev["outage-stopped"]), when(ev["outage-listening"])
    log = module_log(run)
    # The module can notice before the script sees `docker stop` return.
    noticed_from = stopped - dt.timedelta(seconds=NOTICE_MARGIN_S)
    lost = next((t for t, line in log if t >= noticed_from and "connection to edgeHub lost" in line), None)
    retries = [line for t, line in log if t >= noticed_from and "cannot connect to edgeHub" in line]
    connected = next(((t, line) for t, line in log if t >= stopped and "connected to edgeHub epoch=" in line), None)
    match = re.search(r"replayed=(\d+)", connected[1]) if connected else None
    replayed = match.group(1) if match else "?"
    received = readings(run)
    first_after = next((at for at, *_ in received if at >= listening), None)
    disconnected_from = lost or stopped
    reconnected_at = connected[0] if connected else None
    queued = [(seq, size) for _, seq, taken, size in received
              if reconnected_at and disconnected_from <= taken < reconnected_at]
    missing, duplicates = gaps([seq for _, seq, *_ in received])
    delivery = snapshot(run).get("delivery", {})
    reported = json.loads((run / "reported.json").read_text()).get("samplingIntervalMs", {})
    applied = [line for t, line in log if reconnected_at and t >= reconnected_at and "desired properties" in line]

    print("| Measure | value |\n|---|---|")
    report.measure("Time from edgeHub listening to the module connected (crate log)",
                   f"{(reconnected_at - listening).total_seconds():.1f} s" if reconnected_at else "not connected")
    report.measure("Time from edgeHub listening to the first reading at the probe",
                   f"{(first_after - listening).total_seconds():.1f} s" if first_after else "none")
    report.measure("Readings taken while disconnected, and their bytes",
                   f"{len(queued)} readings, {sum(size for _, size in queued):,} bytes")
    report.measure("Unacknowledged messages re-sent on reconnect (replayed)", replayed)
    report.measure("Readings dropped by the module (queue full)", delivery.get("dropped", "?"))
    report.measure("Missing / duplicated sequence numbers at the probe", f"{len(missing)} / {duplicates}")
    report.measure("Desired change during the outage applied after reconnect",
                   f"value {reported.get('value')}, ac {reported.get('ac')}, av {reported.get('av')}")
    print()
    report.expect("module kept running", restarts(run) == 0, f"restarts {restarts(run)}")
    report.expect("disconnect reported with reason and retry delay",
                  lost is not None and all("retry_in=" in line for line in retries) and len(retries) > 0,
                  f"lost at {lost}, {len(retries)} retries logged")
    report.expect("reconnected within the backoff ceiling after edgeHub listened",
                  reconnected_at is not None
                  and (reconnected_at - listening).total_seconds() <= RECONNECT_CEILING_S + 5,
                  f"{(reconnected_at - listening).total_seconds():.1f} s" if reconnected_at else "never")
    # Beyond the queue limits the module drops new readings and counts them
    # (docs/interop.md, O2). What must not happen is a loss nobody counted.
    report.expect("nothing lost silently: every missing reading was counted as dropped",
                  delivery.get("dropped") == len(missing) and duplicates == 0,
                  f"dropped {delivery.get('dropped')}, missing {len(missing)}, duplicated {duplicates}")
    report.expect("desired change applied after reconnect",
                  reported.get("value") == 200 and reported.get("ac") == 200 and bool(applied),
                  f"reported {reported}, module log lines {len(applied)}")
    if duplicates:
        print(f"note  {duplicates} duplicated readings at the probe (at-least-once delivery)")


def o1(run, ev, report):
    blocked, restored = when(ev["blocked"]), when(ev["restored"])
    drained = when(ev["drained"])
    received = readings(run)
    during = [seq for _, seq, taken, _ in received if blocked <= taken < restored]
    local_missing, local_duplicates = gaps([seq for _, seq, taken, _ in received if blocked <= taken < restored])
    expected = {seq for _, seq, taken, _ in received if when(ev["start"]) <= taken <= drained}
    cloud = cloud_readings(run)
    cloud_sequences = [seq for seq, _ in cloud]
    missing = sorted(expected - set(cloud_sequences))
    duplicates = len(cloud_sequences) - len(set(cloud_sequences))
    outage_set = set(during)
    outage_enqueued = [enq for seq, enq in cloud if seq in outage_set and enq]
    drain = (max(outage_enqueued) - restored).total_seconds() if outage_enqueued else None
    delivery = snapshot(run).get("delivery", {})

    print("| Measure | value |\n|---|---|")
    report.measure("Messages sent during the outage", len(during))
    report.measure("Missing sequence numbers at the cloud", f"{len(missing)} of {len(expected)}")
    report.measure("Duplicates at the cloud", duplicates)
    report.measure("Time to drain the store after restore (last outage reading enqueued at the hub)",
                   f"{drain:.1f} s" if drain is not None else "n/a")
    print()
    report.expect("module kept running, every send completed",
                  restarts(run) == 0 and delivery.get("dropped") == 0,
                  f"restarts {restarts(run)}, delivery {delivery}")
    report.expect("probe kept receiving with no gap during the outage",
                  bool(during) and not local_missing,
                  f"{len(during)} readings, missing {local_missing[:10]}, duplicated {local_duplicates}")
    report.expect("the cloud received every sequence number", not missing and bool(expected),
                  f"missing {missing[:20]}")
    print(f"note  edgeHub queue check at {ev['drained']} ({ev['drained+']}); "
          f"{len(cloud)} readings captured at the hub")


def main(run):
    ev = events(run)
    report = Report()
    print(f"## {run.name}\n")
    (o1 if run.name.startswith("o1-") else o2)(run, ev, report)
    return 1 if report.failed else 0


if __name__ == "__main__":
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    sys.exit(main(Path(sys.argv[1])))
