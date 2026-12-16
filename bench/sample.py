#!/usr/bin/env python3
"""Samples the memory and CPU of IoT Edge module containers once per second.

Usage, on the gateway:
    bench/sample.py <output.csv> <container> [<container> ...]

Writes one row per running container per second:

    time            UTC, ISO 8601
    container       container name, as edgeAgent gives it (the module name)
    memory_current  cgroup v2 memory.current, bytes
    memory_peak     cgroup v2 memory.peak, bytes
    anon, file      cgroup v2 memory.stat, bytes
    cpu_usec        cgroup v2 cpu.stat usage_usec, cumulative
    vmrss_kb        VmRSS of the container's first process, KiB
    rssanon_kb      RssAnon of the same process, KiB
    mem_available_kb  MemAvailable of the host, KiB

A container that is not running is skipped; a recreated one is picked up
again by name. It reads files only. A background thread runs `docker ps`
every ten seconds to map names to cgroups, so a Docker daemon slowed down by
memory pressure does not stop the sampling. When the host itself stalls,
the missed seconds are skipped rather than written late in a burst. Runs
until interrupted. Standard library only; the cgroup layout is Docker's
systemd driver on cgroup v2.
"""

import csv
import datetime
import re
import subprocess
import sys
import threading
import time
from pathlib import Path

CGROUPS = Path("/sys/fs/cgroup/system.slice")
FIELDS = ["time", "container", "memory_current", "memory_peak", "anon", "file", "cpu_usec",
          "vmrss_kb", "rssanon_kb", "mem_available_kb"]
REMAP_EVERY = 10  # seconds
DOCKER_TIMEOUT = 60  # seconds; a slower answer is dropped and the last map kept


def containers(names):
    """Maps each wanted name to its cgroup directory, for those running."""
    out = subprocess.run(["docker", "ps", "--no-trunc", "--format", "{{.ID}} {{.Names}}"],
                         capture_output=True, text=True, check=True, timeout=DOCKER_TIMEOUT).stdout
    found = {}
    for line in out.splitlines():
        cid, name = line.split(" ", 1)
        if name in names:
            found[name] = CGROUPS / f"docker-{cid}.scope"
    return found


def keyed(path, keys):
    """Reads `key value` (cgroup) and `Key:  value kB` (/proc) lines."""
    values = {}
    for line in path.read_text().splitlines():
        parts = re.split(r"[:\s]\s*", line, maxsplit=1)
        if len(parts) == 2 and parts[0] in keys:
            values[parts[0]] = int(parts[1].split()[0])
    return values


def remap_forever(names, state):
    """Keeps state["cgroups"] current; runs in its own thread."""
    while True:
        try:
            state["cgroups"] = containers(names)
        except (subprocess.SubprocessError, OSError):
            pass  # keep the last map; the next attempt may succeed
        time.sleep(REMAP_EVERY)


def sample(name, cgroup, now, available):
    stat = keyed(cgroup / "memory.stat", {"anon", "file"})
    pids = sorted(int(p) for p in (cgroup / "cgroup.procs").read_text().split())
    rss = keyed(Path(f"/proc/{pids[0]}/status"), {"VmRSS", "RssAnon"}) if pids else {}
    return {
        "time": now,
        "container": name,
        "memory_current": int((cgroup / "memory.current").read_text()),
        "memory_peak": int((cgroup / "memory.peak").read_text()),
        "anon": stat.get("anon"),
        "file": stat.get("file"),
        "cpu_usec": keyed(cgroup / "cpu.stat", {"usage_usec"})["usage_usec"],
        "vmrss_kb": rss.get("VmRSS"),
        "rssanon_kb": rss.get("RssAnon"),
        "mem_available_kb": available,
    }


def main(output, names):
    names = set(names)
    with open(output, "a", newline="", buffering=1) as handle:
        writer = csv.DictWriter(handle, FIELDS)
        if handle.tell() == 0:
            writer.writeheader()
        state = {"cgroups": {}}
        threading.Thread(target=remap_forever, args=(names, state), daemon=True).start()
        tick = time.monotonic()
        while True:
            now = datetime.datetime.now(datetime.timezone.utc).isoformat(timespec="milliseconds")
            available = keyed(Path("/proc/meminfo"), {"MemAvailable"})["MemAvailable"]
            for name, cgroup in state["cgroups"].items():
                try:
                    writer.writerow(sample(name, cgroup, now, available))
                except (FileNotFoundError, ProcessLookupError, IndexError):
                    pass  # stopped or recreated since the last map; the next map has it
            tick += 1.0
            delay = tick - time.monotonic()
            if delay < 0:
                tick, delay = time.monotonic(), 0.0  # the host stalled: skip, do not catch up
            time.sleep(delay)


if __name__ == "__main__":
    if len(sys.argv) < 3:
        sys.exit(__doc__)
    try:
        main(sys.argv[1], sys.argv[2:])
    except KeyboardInterrupt:
        pass
