#!/usr/bin/env python3
"""Turns a benchmark session's raw data into the numbers docs/benchmark.md reports.

Usage: python3 bench/analyze.py <results-dir> [<results-dir> ...]

Each results directory holds what bench/drive.sh wrote (events.tsv) and, per
gateway, the sampler's CSV copied from it (<device>/samples-*.csv, or the same
gzip-compressed as samples-*.csv.gz, the form the repository keeps). Several
directories (sessions on different days) are read together.

Prints, per gateway, one table per configuration with the median of the runs
and their range, and writes every per-run value to runs.csv in the first
directory so each number can be traced. Standard library only.

Windows: each phase is measured from a settling margin after its twin update
to the next phase's update. Memory is the container's cgroup memory.current;
CPU is the growth of cgroup usage_usec over the window, as a share of one core;
throughput is the growth of the logged sequence number over the window.
"""

import csv
import datetime as dt
import gzip
import re
import statistics
import sys
from collections import defaultdict
from pathlib import Path

SETTLE = {"idle": 30, "steady": 60, "fast": 30, "peak": 30}
PHASES = ["idle", "steady", "fast", "peak", "recovery"]
MIB = 1024 * 1024


def when(text):
    """Parses UTC times from the driver, Docker (nanoseconds) and the sampler."""
    text = text.strip().replace("Z", "+00:00")
    text = re.sub(r"(\.\d{6})\d+", r"\1", text)
    return dt.datetime.fromisoformat(text)


def read_events(dirs):
    runs = defaultdict(dict)  # (device, configuration, run) -> event -> value or time
    for d in dirs:
        with open(d / "events.tsv", newline="") as handle:
            for row in csv.DictReader(handle, delimiter="\t"):
                if not row["configuration"]:
                    continue
                key = (row["device"], row["configuration"], int(row["run"]))
                runs[key][row["event"]] = (when(row["time"]), row["value"])
    return runs


def read_samples(dirs):
    """Reads the sampler's rows, one per container per second at most.

    An older sampler, held up by a stalled Docker daemon, caught up by writing
    the missed seconds in a burst; rows less than half a second after the
    previous one for the same container are dropped so each second counts once.
    """
    samples = defaultdict(list)  # (device, container) -> [(time, row)]
    for d in dirs:
        for path in sorted(d.glob("*/samples-*.csv*")):
            device = path.parent.name
            opener = gzip.open if path.suffix == ".gz" else open
            with opener(path, "rt", newline="") as handle:
                for row in csv.DictReader(handle):
                    rows, t = samples[(device, row["container"])], when(row["time"])
                    if not rows or (t - rows[-1][0]).total_seconds() >= 0.5:
                        rows.append((t, row))
    return samples


def window(rows, start, end):
    return [row for t, row in rows if start <= t < end]


def measure(rows, start, end):
    inside = window(rows, start, end)
    if len(inside) < 2:
        return {}
    memory = [int(r["memory_current"]) for r in inside]
    seconds = (when(inside[-1]["time"]) - when(inside[0]["time"])).total_seconds()
    cpu = (int(inside[-1]["cpu_usec"]) - int(inside[0]["cpu_usec"])) / 1e6 / seconds
    return {
        "memory_mib": statistics.median(memory) / MIB,
        "memory_max_mib": max(memory) / MIB,
        "anon_mib": statistics.median(int(r["anon"]) for r in inside) / MIB,
        "file_mib": statistics.median(int(r["file"]) for r in inside) / MIB,
        "rss_mib": statistics.median(int(r["vmrss_kb"] or 0) for r in inside) / 1024,
        "cpu_percent": 100 * cpu,
        "min_available_mib": min(int(r["mem_available_kb"]) for r in inside) / 1024,
    }


def count(value):
    stamp, number = value.split()
    return when(stamp), int(number)


def per_run(runs, samples):
    results = []
    for (device, configuration, run), ev in sorted(runs.items()):
        if "removed" not in ev:
            continue  # incomplete run
        modules = sorted({e.split("-", 2)[-1] for e in ev if e.startswith("first-message-")})
        bounds = [ev[f"phase-{p}"][0] for p in PHASES] + [ev["removed"][0]]
        for module in modules:
            row = {"device": device, "configuration": configuration, "run": run, "module": module}
            started, first = ev[f"started-{module}"][1], ev[f"first-message-{module}"][1]
            if started and first:
                row["first_message_s"] = (when(first) - when(started)).total_seconds()
            for i, phase in enumerate(PHASES[:-1]):
                start = bounds[i] + dt.timedelta(seconds=SETTLE[phase])
                for key, value in measure(samples[(device, module)], start, bounds[i + 1]).items():
                    row[f"{phase}_{key}"] = value
            row.update(throughput(ev, module))
            recovered, listening = ev.get(f"recovered-{module}"), ev.get("outage-listening")
            if recovered and recovered[1] and listening:
                row["recovery_s"] = (when(recovered[1]) - when(listening[1])).total_seconds()
            peaks = [int(r["memory_peak"]) for r in window(samples[(device, module)], bounds[0], bounds[-1])]
            if peaks:
                row["memory_peak_mib"] = max(peaks) / MIB
            results.append(row)
    return results


def throughput(ev, module):
    """Messages per second per phase, from the counts logged at phase changes.

    drive.sh logs count-<module> just before each phase change, and
    settled-<module> 30 seconds into each phase.
    """
    counts = ev.get(f"_counts-{module}", [])
    settled = ev.get(f"_settled-{module}", [])
    starts = [ev[f"phase-{p}"][0] for p in PHASES]
    out = {}
    for phase, begin, end in zip(PHASES, starts, starts[1:]):
        # From the count taken once the phase settled to the one taken just
        # before the next phase began.
        first = [c for t, c in settled if begin <= t <= end]
        until = [c for t, c in counts if t <= end]
        if first and until:
            (t0, n0), (t1, n1) = first[0], until[-1]
            if t1 > t0:
                out[f"{phase}_messages_per_s"] = (n1 - n0) / (t1 - t0).total_seconds()
    return out


def read_counts(dirs, runs):
    """Adds the ordered count events per module, which read_events collapses."""
    for d in dirs:
        with open(d / "events.tsv", newline="") as handle:
            for row in csv.DictReader(handle, delimiter="\t"):
                kind, _, module = row["event"].partition("-")
                if kind in ("count", "settled") and row["value"].strip():
                    key = (row["device"], row["configuration"], int(row["run"]))
                    name = f"_{'counts' if kind == 'count' else 'settled'}-{module}"
                    runs[key].setdefault(name, []).append((when(row["time"]), count(row["value"])))


def summary(values):
    values = [v for v in values if v is not None]
    if not values:
        return "n/a"
    median = statistics.median(values)
    digits = 1 if median >= 10 else 2
    if len(values) == 1:
        return f"{median:.{digits}f}"
    return f"{median:.{digits}f} ({min(values):.{digits}f} to {max(values):.{digits}f})"


ROWS = [
    ("Memory, idle (MiB)", "idle_memory_mib"),
    ("Memory, steady (MiB)", "steady_memory_mib"),
    ("Memory, fast (MiB)", "fast_memory_mib"),
    ("Memory, peak phase (MiB)", "peak_memory_mib"),
    ("Memory, highest in run (MiB, memory.peak)", "memory_peak_mib"),
    ("Anonymous memory, steady (MiB)", "steady_anon_mib"),
    ("File pages, steady (MiB)", "steady_file_mib"),
    ("Resident set, steady (MiB)", "steady_rss_mib"),
    ("Minimum MemAvailable, peak phase (MiB)", "peak_min_available_mib"),
    ("CPU, steady (% of one core)", "steady_cpu_percent"),
    ("CPU, peak phase (% of one core)", "peak_cpu_percent"),
    ("Throughput, peak phase (messages/s)", "peak_messages_per_s"),
    ("Time to first message (s)", "first_message_s"),
    ("Recovery time (s)", "recovery_s"),
]


def main(dirs):
    runs = read_events(dirs)
    read_counts(dirs, runs)
    samples = read_samples(dirs)
    results = per_run(runs, samples)

    fields = sorted({k for r in results for k in r}, key=lambda k: (k not in ("device", "configuration", "run", "module"), k))
    with open(dirs[0] / "runs.csv", "w", newline="") as handle:
        writer = csv.DictWriter(handle, fields)
        writer.writeheader()
        writer.writerows(results)

    for device in sorted({r["device"] for r in results}):
        print(f"\n## {device}\n")
        columns = []
        for configuration in ["rust", "csharp", "csharp-heaplimit", "side-by-side"]:
            for module in ["rustSensor", "csharpSensor"]:
                chosen = [r for r in results if r["device"] == device
                          and r["configuration"] == configuration and r["module"] == module]
                if chosen:
                    columns.append((f"{configuration} / {module} (runs: {len(chosen)})", chosen))
        print("| Measure | " + " | ".join(name for name, _ in columns) + " |")
        print("|---|" + "---|" * len(columns))
        for label, key in ROWS:
            print(f"| {label} | " + " | ".join(summary([r.get(key) for r in chosen]) for _, chosen in columns) + " |")


if __name__ == "__main__":
    if len(sys.argv) < 2:
        sys.exit(__doc__)
    main([Path(p) for p in sys.argv[1:]])
