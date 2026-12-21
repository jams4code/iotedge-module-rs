#!/usr/bin/env python3
"""Prints the deployment of the validation kit (interop/validate.sh).

Usage: interop/validate-manifest.py [--none]

Microsoft's SimulatedTemperatureSensor, from MCR and unmodified, feeds the
Rust TemperatureFilter. The Rust DirectMethodSender calls the sensor's
`reset` method every 30 seconds, and the Rust DirectMethodReceiver waits
for calls from the cloud. Alerts and the sender's events go to $upstream,
where validate.sh reads them. With --none, the deployment keeps only the
runtime's own modules, to clean up after a run.

Environment:
  IMAGE_PREFIX  registry and namespace of the Rust images (ghcr.io/jams4code)
  TAG           their tag (0.2.0)
  PULL_POLICY   on-create (default) or never, for images built on the device
  EDGE_RUNTIME  tag of edgeAgent and edgeHub (1.6)

Reset cycle and threshold go together: the sensor sends one reading a second
and climbs from 21 °C by 0.5 a reading on average, so a reset every 30 s
lets it reach about 36 °C, above the filter's default threshold of 25 and
the threshold of 30 that validate.sh sets later.
"""

import json
import os
import sys

SENSOR_IMAGE = "mcr.microsoft.com/azureiotedge-simulated-temperature-sensor:1.6.8"
RESET_EVERY = "00:00:30"


def module(image, env=None, pull_policy="on-create"):
    return {
        "version": "1.0",
        "type": "docker",
        "status": "running",
        "restartPolicy": "always",
        "imagePullPolicy": pull_policy,
        "settings": {"image": image, "createOptions": "{}"},
        "env": {name: {"value": value} for name, value in (env or {}).items()},
    }


def manifest(with_modules):
    prefix = os.environ.get("IMAGE_PREFIX", "ghcr.io/jams4code").rstrip("/")
    tag = os.environ.get("TAG", "0.2.0")
    pull = os.environ.get("PULL_POLICY", "on-create")
    runtime = os.environ.get("EDGE_RUNTIME", "1.6")
    modules, routes = {}, {}
    if with_modules:
        modules = {
            # Microsoft's image speaks AMQP by default; MQTT is what the
            # Rust modules speak, so both sides use the same protocol.
            "SimulatedTemperatureSensor": module(SENSOR_IMAGE, {
                "MessageCount": "-1",
                "MessageDelay": "00:00:01",
                "ClientTransportType": "Mqtt_Tcp_Only",
            }),
            # No TemperatureThreshold: the run checks the default of 25 first.
            "TemperatureFilter": module(f"{prefix}/temperature-filter:{tag}", pull_policy=pull),
            "DirectMethodSender": module(f"{prefix}/direct-method-sender:{tag}", {
                "TargetModuleId": "SimulatedTemperatureSensor",
                "DirectMethodName": "reset",
                "DirectMethodFrequency": RESET_EVERY,
            }, pull),
            "DirectMethodReceiver": module(f"{prefix}/direct-method-receiver:{tag}", pull_policy=pull),
        }
        routes = {
            "sensorToFilter": "FROM /messages/modules/SimulatedTemperatureSensor/outputs/temperatureOutput "
                              "INTO BrokeredEndpoint(\"/modules/TemperatureFilter/inputs/input1\")",
            "filterToCloud": "FROM /messages/modules/TemperatureFilter/outputs/alertOutput INTO $upstream",
            "senderToCloud": "FROM /messages/modules/DirectMethodSender/outputs/AnyOutput INTO $upstream",
        }
    return {"modulesContent": {
        "$edgeAgent": {"properties.desired": {
            "schemaVersion": "1.1",
            "runtime": {"type": "docker", "settings": {"minDockerVersion": "v1.25"}},
            "systemModules": {
                "edgeAgent": {"type": "docker", "settings": {
                    "image": f"mcr.microsoft.com/azureiotedge-agent:{runtime}", "createOptions": "{}"}},
                "edgeHub": {"type": "docker", "status": "running", "restartPolicy": "always", "settings": {
                    "image": f"mcr.microsoft.com/azureiotedge-hub:{runtime}", "createOptions": "{}"}},
            },
            "modules": modules,
        }},
        "$edgeHub": {"properties.desired": {
            "schemaVersion": "1.1",
            "routes": routes,
            "storeAndForwardConfiguration": {"timeToLiveSecs": 7200},
        }},
    }}


if __name__ == "__main__":
    if sys.argv[1:] not in ([], ["--none"]):
        sys.exit(__doc__)
    print(json.dumps(manifest(sys.argv[1:] != ["--none"]), indent=2))
