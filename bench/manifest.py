#!/usr/bin/env python3
"""Prints the deployment manifest for one benchmark configuration.

Usage: bench/manifest.py <configuration> <rust-image> [<heap-limit>]

Configurations:
    none              edgeAgent and edgeHub only (between runs)
    rust              the Rust port alone
    csharp            Microsoft's SimulatedTemperatureSensor alone, as shipped
    csharp-heaplimit  the same with DOTNET_GCHeapHardLimit=<heap-limit>
    side-by-side      both, as shipped

Both sensors get MessageCount=-1 and ClientTransportType=Mqtt_Tcp_Only. There
are no routes: edgeHub acknowledges every message and forwards none, so the
free IoT Hub tier is not used up (see docs/benchmark.md).
"""

import json
import sys

CSHARP_IMAGE = "mcr.microsoft.com/azureiotedge-simulated-temperature-sensor:1.6.8"
SENSOR_ENV = {"MessageCount": {"value": "-1"}, "ClientTransportType": {"value": "Mqtt_Tcp_Only"}}
CONFIGURATIONS = {
    "none": [],
    "rust": ["rustSensor"],
    "csharp": ["csharpSensor"],
    "csharp-heaplimit": ["csharpSensor"],
    "side-by-side": ["rustSensor", "csharpSensor"],
}


def module(image, env, local):
    spec = {
        "version": "1.0",
        "type": "docker",
        "status": "running",
        "restartPolicy": "always",
        "settings": {"image": image, "createOptions": "{}"},
        "env": env,
    }
    if local:
        spec["imagePullPolicy"] = "never"
    return spec


def manifest(configuration, rust_image, heap_limit=None):
    modules = {}
    for name in CONFIGURATIONS[configuration]:
        if name == "rustSensor":
            modules[name] = module(rust_image, dict(SENSOR_ENV), local=True)
        else:
            env = dict(SENSOR_ENV)
            if configuration == "csharp-heaplimit":
                env["DOTNET_GCHeapHardLimit"] = {"value": str(heap_limit)}
            modules[name] = module(CSHARP_IMAGE, env, local=False)
    system = {
        "edgeAgent": {"type": "docker", "settings": {
            "image": "mcr.microsoft.com/azureiotedge-agent:1.6", "createOptions": "{}"}},
        "edgeHub": {"type": "docker", "status": "running", "restartPolicy": "always", "settings": {
            "image": "mcr.microsoft.com/azureiotedge-hub:1.6", "createOptions": "{}"}},
    }
    return {"modulesContent": {
        "$edgeAgent": {"properties.desired": {
            "schemaVersion": "1.1",
            "runtime": {"type": "docker", "settings": {"minDockerVersion": "v1.25"}},
            "systemModules": system,
            "modules": modules,
        }},
        "$edgeHub": {"properties.desired": {
            "schemaVersion": "1.1",
            "routes": {},
            "storeAndForwardConfiguration": {"timeToLiveSecs": 7200},
        }},
    }}


if __name__ == "__main__":
    args = sys.argv[1:]
    if len(args) < 2 or args[0] not in CONFIGURATIONS or (args[0] == "csharp-heaplimit" and len(args) < 3):
        sys.exit(__doc__)
    print(json.dumps(manifest(*args[:3]), indent=2))
