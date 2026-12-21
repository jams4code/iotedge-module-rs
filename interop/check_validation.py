#!/usr/bin/env python3
"""Checks a run of interop/validate.sh and prints a pass or fail per check.

Usage: interop/check_validation.py <results-dir>

Reads meta.json, cloud.txt (az iot hub monitor-events), invoke.json,
invoke-unknown.json and agent-end.json from the results directory. Exits 1
when a check fails.

Times: an alert is judged against the threshold in force when IoT Hub
enqueued it, and the twin change is dated by IoT Hub too (meta.json
twin_ms, from the twin's $metadata). Alerts within GRACE_S of the change are
not judged: the patch still has to travel from IoT Hub through edgeHub to
the filter.
"""

import json
import re
import sys
from pathlib import Path

GRACE_S = 15
MODULES = ("SimulatedTemperatureSensor", "TemperatureFilter", "DirectMethodSender", "DirectMethodReceiver")
EVENT = re.compile(r"^Source:DirectMethodSender\.send CreatedAt:\d{2}/\d{2}/\d{4} \d{2}:\d{2}:\d{2}\.$")


def events(path):
    """Events of a monitor-events capture, as (module, payload, app properties, enqueued ms)."""
    text = path.read_text(encoding="utf-8", errors="replace") if path.exists() else ""
    decoder, position, out = json.JSONDecoder(), text.find("{"), []
    while position != -1:
        try:
            record, end = decoder.raw_decode(text, position)
        except ValueError:
            position = text.find("{", position + 1)
            continue
        event = record.get("event") if isinstance(record, dict) else None
        if isinstance(event, dict):
            annotations = event.get("annotations", {})
            enqueued = annotations.get("iothub-enqueuedtime", annotations.get("iothub_enqueuedtime"))
            application = (event.get("properties") or {}).get("application") or {}
            out.append((event.get("module", ""), event.get("payload"), application, enqueued))
        position = text.find("{", end)
    return out


def temperature(payload):
    """machine.temperature of an alert body, which az prints as text or JSON."""
    if isinstance(payload, str):
        try:
            payload = json.loads(payload)
        except ValueError:
            return None
    try:
        return float(payload["machine"]["temperature"])
    except (TypeError, KeyError, ValueError):
        return None


def load(path, default=None):
    try:
        return json.loads(path.read_text())
    except (OSError, ValueError):
        return default


class Report:
    def __init__(self):
        self.lines, self.failed = [], 0

    def check(self, name, passed, detail):
        self.failed += not passed
        self.lines.append(f"{'pass' if passed else 'FAIL'}  {name}: {detail}")

    def print(self):
        print("\n".join(self.lines))
        print(f"\n{len(self.lines) - self.failed} of {len(self.lines)} checks passed")


def main(run):
    meta = load(run / "meta.json")
    if meta is None:
        sys.exit(f"{run}/meta.json is missing: is this a validate.sh results directory?")
    report = Report()
    captured = events(run / "cloud.txt")
    alerts = [e for e in captured if e[0] == "TemperatureFilter"]
    sent = [e for e in captured if e[0] == "DirectMethodSender"]
    twin_ms, grace = meta["twin_ms"], GRACE_S * 1000

    # 1. C# to Rust: the alerts carry what Microsoft's sensor put on the reading.
    tagged = [a for a in alerts if {"sequenceNumber", "batchId"} <= a[2].keys()
              and a[2].get("MessageType") == "Alert"]
    report.check("C# to Rust messages", bool(alerts) and len(tagged) == len(alerts),
                 f"{len(alerts)} alerts at the hub, {len(tagged)} with the sensor's sequenceNumber "
                 f"and batchId and MessageType=Alert")

    # 2. The filter's verdict: every judged alert is above the threshold in force.
    wrong, judged = [], 0
    for _, payload, _, enqueued in alerts:
        value = temperature(payload)
        if enqueued is None or abs(enqueued - twin_ms) < grace:
            continue
        judged += 1
        threshold = meta["threshold_before"] if enqueued < twin_ms else meta["threshold_after"]
        if value is None or value <= threshold:
            wrong.append(value)
    report.check("Filter verdicts", judged > 0 and not wrong,
                 f"{judged} alerts judged, {len(wrong)} at or below the threshold in force"
                 + (f" ({wrong[:5]})" if wrong else ""))

    # 3. Twin to Rust: after the change, alerts keep coming and obey the new threshold.
    after = [temperature(p) for _, p, _, enq in alerts if enq and enq >= twin_ms + grace]
    obeyed = [t for t in after if t is not None and t > meta["threshold_after"]]
    report.check("Desired property TemperatureThreshold", bool(after) and len(obeyed) == len(after),
                 f"{len(after)} alerts after the change to {meta['threshold_after']}, "
                 f"{len(obeyed)} above it")

    # 4. One reading, one alert: no sequence number twice within a batch.
    seen, duplicates = set(), 0
    for _, _, application, _ in alerts:
        key = (application.get("batchId"), application.get("sequenceNumber"))
        duplicates += key in seen
        seen.add(key)
    report.check("No duplicate alerts", bool(alerts) and duplicates == 0,
                 f"{duplicates} sequence numbers seen twice")

    # 5. Rust to C#: the sender's calls to the sensor's reset method answer 200.
    window_s = (meta["end_ms"] - meta["start_ms"]) / 1000
    expected = max(1, int(window_s // meta["reset_every_s"]) - 2)
    well_formed = [e for e in sent if isinstance(e[1], str) and EVENT.match(e[1])]
    report.check("Rust to C# direct methods", len(well_formed) >= expected and len(well_formed) == len(sent),
                 f"{len(well_formed)} calls to the sensor's reset answered 200 "
                 f"(at least {expected} expected in {window_s:.0f} s)")

    # 6. Cloud to Rust: the receiver answers its method, and 501 to others.
    invoke, unknown = load(run / "invoke.json", {}), load(run / "invoke-unknown.json", {})
    report.check("Cloud to Rust direct method",
                 invoke.get("status") == 200 and unknown.get("status") == 501,
                 f"HelloWorldMethod answered {invoke.get('status')}, an unknown method "
                 f"{unknown.get('status')} (expected 200 and 501)")

    # 7. Stability: every module still running, none restarted.
    agent = load(run / "agent-end.json", {}) or {}
    states = {m: (agent.get(m, {}).get("runtimeStatus"), agent.get(m, {}).get("restartCount", 0))
              for m in MODULES}
    unstable = {m: s for m, s in states.items() if s[0] != "running" or s[1]}
    report.check("Modules stable", not unstable,
                 "all four running, no restart" if not unstable else f"{unstable}")

    report.print()
    return 1 if report.failed else 0


if __name__ == "__main__":
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    sys.exit(main(Path(sys.argv[1])))
