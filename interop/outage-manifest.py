#!/usr/bin/env python3
"""Prints the deployment for outage test O1 or O2 of docs/interop.md.

Usage: interop/outage-manifest.py o1|o2 <rust-revision>

Both tests run machineTelemetry with its readings routed to interopProbe,
which records every reading it receives, so missing and duplicated sequence
numbers can be counted. O1 routes the readings to $upstream as well. Here the
probe only records: it sends nothing and calls no method. machineTelemetry
runs with the 32 MiB memory limit of its own sample deployment, and starts
at the sampling interval the test needs (O1 one reading a second, O2 ten).
"""

import json
import sys

INTERVAL_MS = {"o1": 1000, "o2": 100}


def module(image, env, create_options="{}"):
    return {
        "version": "1.0",
        "type": "docker",
        "status": "running",
        "restartPolicy": "always",
        "imagePullPolicy": "never",
        "settings": {"image": image, "createOptions": create_options},
        "env": {name: {"value": value} for name, value in env.items()},
    }


def manifest(test, revision):
    routes = {
        "telemetryToProbe": "FROM /messages/modules/machineTelemetry/outputs/telemetry "
                            "INTO BrokeredEndpoint(\"/modules/interopProbe/inputs/fromTelemetry\")",
    }
    if test == "o1":
        routes["telemetryToCloud"] = "FROM /messages/modules/machineTelemetry/outputs/telemetry INTO $upstream"
    memory = json.dumps({"HostConfig": {"Memory": 33554432, "MemorySwap": 33554432}})
    return {"modulesContent": {
        "$edgeAgent": {"properties.desired": {
            "schemaVersion": "1.1",
            "runtime": {"type": "docker", "settings": {"minDockerVersion": "v1.25"}},
            "systemModules": {
                "edgeAgent": {"type": "docker", "settings": {
                    "image": "mcr.microsoft.com/azureiotedge-agent:1.6", "createOptions": "{}"}},
                "edgeHub": {"type": "docker", "status": "running", "restartPolicy": "always", "settings": {
                    "image": "mcr.microsoft.com/azureiotedge-hub:1.6", "createOptions": "{}"}},
            },
            "modules": {
                "machineTelemetry": module(f"iotedge-interop/machine-telemetry:{revision}",
                                           {"RUST_LOG": "info"}, memory),
                # A blank target turns the calls off; a zero interval turns sending off.
                "interopProbe": module(f"iotedge-interop/interop-probe:{revision}",
                                       {"PROBE_SEND_INTERVAL": "0", "PROBE_TARGET_MODULE": " "}),
            },
        }},
        "$edgeHub": {"properties.desired": {
            "schemaVersion": "1.1",
            "routes": routes,
            "storeAndForwardConfiguration": {"timeToLiveSecs": 7200},
        }},
        "machineTelemetry": {"properties.desired": {"samplingIntervalMs": INTERVAL_MS[test]}},
    }}


if __name__ == "__main__":
    if len(sys.argv) != 3 or sys.argv[1] not in INTERVAL_MS:
        sys.exit(__doc__)
    print(json.dumps(manifest(sys.argv[1], sys.argv[2]), indent=2))
