#!/usr/bin/env python3
"""Checks scenarios I1 to I6 of docs/interop.md against a collected run.

Usage: python3 interop/check.py interop/results/<date>-<arch>

Reads what interop/collect.sh wrote and prints one verdict per scenario with
the counts behind it. Exits 1 if any scenario fails. Standard library only.
"""

import json
import re
import sys
from pathlib import Path

# Must match samples/interop-probe/src/main.rs.
RESERVED = "a&b=c/d+e#f%g?h i"
NON_ASCII = "é ü ß 東京 🚀"
THRESHOLD = 25.0  # TemperatureFilter's default TemperatureThreshold
# Messages or calls still in flight when the logs were collected: collect.sh
# reads one module's log after another, in name order.
IN_FLIGHT = 2

SENDING = re.compile(r"Sending message: (\d+), Body: \[(.*)\]")
RECEIVED = re.compile(r"Received message: \d+, Body: \[(.*)\]")
STATUS = re.compile(r"Calling Direct Method with count \d+ returned with status code (\d+)")


def lines(path):
    return path.read_text(encoding="utf-8", errors="replace").splitlines() if path.exists() else []


def sent_bodies(log):
    return [json.loads(m.group(2)) for m in map(SENDING.search, log) if m]


def split_startup(calls, succeeded):
    """Splits calls into those before the first success and the rest."""
    first = next((i for i, call in enumerate(calls) if succeeded(call)), len(calls))
    return calls[:first], calls[first:]


def outcome(record):
    return record.get("status", record.get("error"))


class Report:
    def __init__(self):
        self.failed = False

    def verdict(self, scenario, ok, detail):
        self.failed |= not ok
        print(f"{scenario}  {'pass' if ok else 'FAIL'}  {detail}")


def main(run):
    logs = run / "logs"
    report = Report()
    records = [json.loads(line) for line in lines(logs / "interopProbe.jsonl") if line.startswith("{")]
    received = [r for r in records if r["event"] == "received"]

    # I1: the Rust modules run and edgeHub saw them connect.
    listing = lines(run / "iotedge-list.txt")
    hub_log = "\n".join(lines(logs / "edgeHub.log"))
    rust = ["rustSensor", "interopProbe"]
    running = [m for m in rust if any(l.split()[:2] == [m, "running"] for l in listing)]
    connected = [m for m in rust if re.search(rf"[Cc]onnection for (device )?\S+/{m}\b", hub_log)]
    report.verdict("I1", running == rust and connected == rust,
                   f"running: {running}, connected in edgeHub log: {connected}")

    # I2: TemperatureFilter parses every rustSensor reading.
    filter_log = lines(logs / "TemperatureFilter.log")
    parsed = [json.loads(m.group(1)) for m in map(RECEIVED.search, filter_log) if m]
    from_rust = [b for b in parsed if "probeSequence" not in b]
    errors = sum("Error in PrintAndFilterMessages" in l for l in filter_log)
    rust_sent = sent_bodies(lines(logs / "rustSensor.log"))
    report.verdict("I2", errors == 0 and len(rust_sent) > 0 and len(from_rust) >= len(rust_sent) - IN_FLIGHT,
                   f"rustSensor sent {len(rust_sent)}, filter parsed {len(from_rust)}, parse errors {errors}")

    # I3: the C# sensor's messages reach the probe with their metadata.
    csharp_sent = sent_bodies(lines(logs / "csharpSensor.log"))
    from_csharp = [r for r in received if r["input"] == "fromCSharpSensor"]
    bad = [r for r in from_csharp
           if r["contentType"] != "application/json" or r["contentEncoding"] != "utf-8"
           or not {"sequenceNumber", "batchId"} <= r["properties"].keys()]
    report.verdict("I3", len(from_csharp) > 0 and not bad and len(from_csharp) >= len(csharp_sent) - IN_FLIGHT,
                   f"csharpSensor sent {len(csharp_sent)}, probe received {len(from_csharp)}, "
                   f"missing metadata {len(bad)}")

    # I4: properties survive both SDKs and come back from TemperatureFilter.
    from_filter = [r for r in received if r["input"] == "fromFilter"]
    own, readings = [], []
    for r in from_filter:
        (own if "probeSequence" in json.loads(r["body"]) else readings).append(r)
    own_bad = [r for r in own
               if r["properties"].get("reserved") != RESERVED
               or r["properties"].get("nonAscii") != NON_ASCII
               or r["properties"].get("probeSequence") != str(json.loads(r["body"])["probeSequence"])
               or r["properties"].get("MessageType") != "Alert"]
    probe_sent = [r for r in records if r["event"] == "sent" and r.get("acknowledged")]
    hot = [b for b in rust_sent if b["machine"]["temperature"] > THRESHOLD]
    readings_bad = [r for r in readings
                    if not {"sequenceNumber", "batchId"} <= r["properties"].keys()
                    or r["properties"].get("MessageType") != "Alert"]
    report.verdict("I4",
                   len(own) > 0 and not own_bad and len(own) >= len(probe_sent) - IN_FLIGHT
                   and not readings_bad and len(readings) >= len(hot) - IN_FLIGHT,
                   f"probe sent {len(probe_sent)}, came back {len(own)}, altered {len(own_bad)}; "
                   f"rustSensor readings above {THRESHOLD:g} °C {len(hot)}, came back {len(readings)}, "
                   f"altered {len(readings_bad)}")

    # I5: DirectMethodSender (C#) calls reset on rustSensor. Calls made before
    # the target first answers 200 fall in the start-up window: all modules
    # start together and the target may not be connected yet.
    sender_log = lines(logs / "DirectMethodSender.log")
    statuses = [int(m.group(1)) for m in map(STATUS.search, sender_log) if m]
    startup, steady = split_startup(statuses, lambda s: s == 200)
    exceptions = sum("exception caught" in l.lower() for l in sender_log)
    resets = sum("Received direct method call to reset temperature sensor" in l
                 for l in lines(logs / "rustSensor.log"))
    report.verdict("I5", len(steady) > 0 and set(steady) == {200} and exceptions == 0
                   and resets >= len(steady),
                   f"calls {len(steady)} after start-up, statuses {sorted(set(steady))}, "
                   f"exceptions {exceptions}, resets logged by rustSensor {resets}; "
                   f"before the target answered: {startup or 'none'}")

    # I6: the probe (Rust) calls HelloWorldMethod on DirectMethodReceiver (C#).
    invoked = [r for r in records if r["event"] == "invoked"]
    startup, to_receiver = split_startup(
        [r for r in invoked if r["module"] == "DirectMethodReceiver"], lambda r: r.get("status") == 200)
    receiver_calls = sum("Received direct method call" in l for l in lines(logs / "DirectMethodReceiver.log"))
    missing = [r for r in invoked if r["module"] != "DirectMethodReceiver"]
    report.verdict("I6", len(to_receiver) > 0 and all(r.get("status") == 200 for r in to_receiver)
                   and receiver_calls >= len(to_receiver) - IN_FLIGHT,
                   f"calls {len(to_receiver)} after start-up, "
                   f"statuses {sorted({r.get('status') for r in to_receiver}, key=str)}, "
                   f"logged by DirectMethodReceiver {receiver_calls}; "
                   f"before the target answered: {[outcome(r) for r in startup] or 'none'}; "
                   f"missing module: {[outcome(r) for r in missing] or 'none recorded'}")

    return 1 if report.failed else 0


if __name__ == "__main__":
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    sys.exit(main(Path(sys.argv[1])))
