# Security policy

## Reporting a vulnerability

Please do not open a public issue for a security problem. Report it privately through GitHub: **Security > Report a vulnerability** on this repository.

Include what you found, how to reproduce it, and the version or commit. You will get an answer within a week. Fixes are released as soon as they are ready, and the advisory is published with the release.

## Scope

In scope: this crate and the reference module in `samples/`. That includes, for example, TLS verification against the trust bundle, token handling, parsing of anything edgeHub or the workload API sends, and memory limits that can be bypassed.

Out of scope: the IoT Edge runtime, edgeHub and IoT Hub themselves. Report those to Microsoft through the [Microsoft Security Response Center](https://msrc.microsoft.com/).

## Supported versions

Before 1.0, only the latest release receives fixes.
