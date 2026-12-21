# Design

This document explains how `iotedge-module` talks to the IoT Edge runtime, what it promises about delivery and resources, and how each promise is tested. Read it before changing the connection task or the public API.

## Scope

- IoT Edge 1.6 LTS on Linux, amd64 and arm64.
- One transport: MQTT 3.1.1 over TLS to the local edgeHub.
- Module identity issued by the runtime (`IOTEDGE_AUTHSCHEME=sasToken`). No connection strings, no X.509 module identities.
- Out of scope for now: AMQP, WebSockets, file upload, device (non-module) identities, and persistence on disk.

## Sources

The protocol is not specified in one document. The behaviour implemented here is taken from the runtime and the Microsoft SDKs at these commits:

| Source | Commit | Used for |
|---|---|---|
| [Azure/iotedge](https://github.com/Azure/iotedge/tree/3758f18d04f3e3742100cb8bc4539b1b713dda22) `release/1.6` | `3758f18` | edgeHub MQTT head, message handling, workload API |
| [Azure/azure-iot-sdk-csharp](https://github.com/Azure/azure-iot-sdk-csharp/tree/f312dc48b84b372f2ac7aaa0b26b449063a8d831) | `f312dc4` | CONNECT username, topic layout, property bags |
| [Azure/azure-iot-sdk-c](https://github.com/Azure/azure-iot-sdk-c/tree/3cae3971ab65dd7fd900bc1dd7f68e4d910c4496) | `3cae397` | Cross-check of the same, through azure-iot-rs |

Between `release/1.5` and `release/1.6`, the edgeHub MQTT head and the workload API changed only in package versions and formatting, so the same behaviour holds for 1.5.

## Architecture

```
application ──> ModuleClient (cheap to clone) ──commands──> connection task ──MQTT/TLS──> edgeHub
                                                                  │
                                                                  └──> workload API (Unix socket)
```

Each `ModuleClient` owns one background task. The task owns the TCP stream, the MQTT session state and every queue. Handles send it commands over a channel and get results back on oneshot channels. Nothing else touches the socket, so the protocol state has one owner and no locks.

The task runs a single `select!` loop over: writing pending bytes, reading, accepting a stalled input once there is room, commands, keep-alive and a 250 ms tick for deadlines. Writing and reading are separate branches with bounded buffers (256 KiB of pending writes, 512 KiB maximum inbound packet), so a slow peer on one side never stops the other.

### Why not an existing MQTT crate

`rumqttc` was the obvious candidate. It was set aside for two reasons that go to the core of the delivery guarantees:

- `AsyncClient::publish` returns once the request reaches its event loop, and PUBACKs come back as events, so resolving the caller's future on the PUBACK of *its* message means rebuilding packet id tracking on top;
- its request channel is sized by count only, while the limits here must hold in bytes too.

The subset of MQTT 3.1.1 a module needs (CONNECT, PUBLISH QoS 0 and 1, PUBACK, SUBSCRIBE, PING, DISCONNECT) fits in one file, `mqtt/codec.rs`, tested against the byte layouts in the specification and with 20,000 random inputs.

## Identity

edgeAgent starts each module with `IOTEDGE_*` variables: hub and gateway host names, device and module ids, generation id, workload URI and API version. `EdgeEnvironment::from_env` reads them and refuses what it cannot use (another auth scheme, a TCP workload URI), naming the variable.

Connecting goes through three steps:

1. **Trust bundle.** `GET /trust-bundle` on the workload socket returns the PEM certificates edgeHub's server certificate chains to. They become the only roots of the TLS client: the system store is not used.
2. **Token.** The client builds the resource URI `{hub}/devices/{device}/modules/{module}` (ids percent-encoded, then the whole URI encoded again, as the service expects), an expiry, and asks the workload API to sign `"{sr}\n{se}"` with `POST /modules/{module}/genid/{generation}/sign`, key `primary`, HMAC-SHA256. The key never leaves the runtime.
3. **TLS and CONNECT.** TLS 1.2 or 1.3 to `IOTEDGE_GATEWAYHOSTNAME:8883`, with the host name verified against edgeHub's certificate. CONNECT carries client id `{device}/{module}`, user name `{hub}/{device}/{module}/?api-version=2020-09-30&DeviceClientType=iotedge-module-rs%2F<version>` and the token as password. `CleanSession` is 0, as in the Microsoft SDKs, so edgeHub keeps subscriptions and pending deliveries across reconnects.

MQTT 3.1.1 cannot re-authenticate a live connection, and edgeHub closes a connection whose token expires. At 80% of the token lifetime (default one hour), the task stops taking new sends, gives in-flight messages up to five seconds to be acknowledged, disconnects cleanly and connects again with a fresh token. Unacknowledged messages are re-sent on the new connection.

## Topics and properties

| Purpose | Direction | Topic |
|---|---|---|
| Send to output `o` | module to edgeHub | `devices/{d}/modules/{m}/messages/events/{properties with $.on=o}/` |
| Receive on an input | edgeHub to module | `devices/{d}/modules/{m}/inputs/{input}/{properties}` |
| Read twin | module to edgeHub | `$iothub/twin/GET/?$rid={r}` |
| Patch reported properties | module to edgeHub | `$iothub/twin/PATCH/properties/reported/?$rid={r}` |
| Twin responses | edgeHub to module | `$iothub/twin/res/{status}/?$rid={r}` |
| Desired property patches | edgeHub to module | `$iothub/twin/PATCH/properties/desired/?$version={v}` |
| Method requests | edgeHub to module | `$iothub/methods/POST/{name}/?$rid={r}` |
| Method responses | module to edgeHub | `$iothub/methods/res/{status}/?$rid={r}` |

Properties travel in the topic as a URL-encoded query string. System properties use `$.` names on the wire (`$.ct` content type, `$.ce` content encoding, `$.mid` message id, `$.cid` correlation id, `$.on` output name; `$.cdid` and `$.cmid` mark the sender of an input). Application properties are plain keys. `Message` exposes typed accessors for the system properties and a map for the rest; the topic format stays internal.

edgeHub rejects messages over 256 KiB (`Constants.MaxMessageSize`), counting the body plus property names and values. The client checks the same sum before queueing and returns `Error::MessageTooLarge`, so an oversized message fails at the call site instead of closing the connection.

Method calls to another module do not use MQTT. edgeHub serves them over HTTPS: `POST https://{gateway}:443/twins/{device}/modules/{module}/methods?api-version=2020-09-30`, with a token signed the same way and the header `x-ms-edge-moduleId: {device}/{module}`. `invoke_module_method` opens that connection on demand with the same trust bundle; it is not kept open between calls.

## Delivery semantics

### Sending

- `send_output` resolves when edgeHub sends PUBACK. edgeHub acknowledges after routing the message and storing it for every matching route, including while the cloud is unreachable. From that point the message is edgeHub's responsibility.
- `queue_output` returns a `Delivery` future once the message is accepted into the queue; awaiting it gives the same result as `send_output`. Dropping it does not cancel the send.
- `try_queue_output` never waits. When the queue is full it returns the message inside `TryQueueError`, so the caller decides whether to drop, retry or count it.
- If the connection drops before PUBACK, the message is re-sent on the next connection with its original packet id and the DUP flag (MQTT 3.1.1, section 4.4). edgeHub may then receive it twice. Applications that care set a message id or include a sequence number.
- With `send_timeout`, a message still unacknowledged after the deadline fails with `Error::Timeout`, and its queue space is released. Its packet id stays reserved until edgeHub answers or the connection ends, so a late PUBACK can never acknowledge a different message.
- Messages keep their order within one client, also across reconnects.

### Receiving

- Inputs arrive as `InputMessage` values on one `InputStream`. The client acknowledges an input when the value is dropped or `complete()` is called, not when it is received.
- edgeHub sends a module's inputs one at a time. Its `DeviceMessageHandler` holds a lock per module, sends one message and waits for the acknowledgement, up to `MessageAckTimeoutSecs` (30 seconds by default). On timeout, the route counts the delivery as failed and sends the message again. A handler that holds a message longer than that will see it twice, and every other input to the module waits meanwhile.
- MQTT requires acknowledgements in arrival order. When inputs are completed out of order, the client holds back later acknowledgements until the earlier ones are done.
- Every subscription asks for QoS 1, so twin responses, desired patches and method requests arrive at QoS 1 too. The client acknowledges them on receipt, in order with the inputs. edgeHub's MQTT gateway pairs each PUBACK with the oldest message still waiting for one: a single missing acknowledgement would make every later input's PUBACK settle the wrong message.
- Inputs that arrive while no `InputStream` exists are acknowledged at once, so edgeHub does not retry them forever. Call `inputs()` before the first message can arrive.

### What is lost

The client keeps nothing on disk. Messages it holds (queued, or sent but not acknowledged) are lost if the process dies. `shutdown(deadline)` stops new sends, keeps flushing until the deadline and returns a `ShutdownReport` with the messages that were never sent and those sent without confirmation, so the application can log or persist them. Inputs not yet acknowledged are left for edgeHub to deliver again.

## Resource control

All memory the client holds for the application is bounded.

| Resource | Limit | Default | When full |
|---|---|---|---|
| Send queue (queued plus unacknowledged) | count and bytes | 1,000 messages, 4 MiB | `send_output` waits; `try_queue_output` returns `QueueFull` with the message |
| In flight on the wire | count | 16 | Later messages wait in the queue |
| Input queue (delivered, not dropped) | count and bytes | 100 messages, 4 MiB | The task stops reading until there is room |
| Method calls waiting for the application | count | 16 | Further calls are answered with 503 |
| Desired property updates | channel | 8 | The update is dropped and replaced by one full read when there is room |

The default in-flight window of 16 matches edgeHub's own `MaxPendingInboundAcknowledgements`.

A message larger than the whole queue fails immediately instead of waiting forever. Byte charges count the payload plus property names and values, the same sum edgeHub enforces.

Pausing reads is the only form of backpressure MQTT offers on inputs: TCP flow control then slows edgeHub down. The cost is that one connection carries everything, so while reading is paused, PUBACKs for sent messages, twin responses and method calls wait too. Keep-alive failure is only declared while reading, so a paused connection is not mistaken for a dead one. Because edgeHub sends one input at a time, the input limit is reached in practice only when the application holds messages past edgeHub's ack timeout.

## Twin

- `twin()` returns the full document: desired and reported properties with their versions.
- `update_reported(patch)` sends a JSON merge patch. edgeHub answers 204 without a version, so the result is `Option<i64>` and is usually `None`.
- `desired_properties()` returns a stream that starts with the full desired document (`UpdateKind::Full`), then delivers patches (`UpdateKind::Patch`) with their `$version`.

Desired properties can change while the module is disconnected, and patches can be missed. The client reconciles in two cases:

- after every reconnect, it reads the full twin and delivers it as `Full`;
- when a patch arrives whose version is not the next one, it reads the full twin instead of applying a patch that would skip a change.

An application that applies each update in order, and treats `Full` as a replacement, always ends with the current document. A patch that arrives while a reconciliation read is queued or in flight schedules another read after it, so a change made between the read and the patch cannot be lost. When the application's update channel is full, the client drops the update and reads the full twin once there is room.

## Direct methods

- `direct_methods()` returns a stream of `MethodCall`. `respond(status, &payload)` answers with JSON; `respond_status(status)` without a body.
- A `MethodCall` dropped without an answer is answered with 500, so the caller is never left waiting for its timeout.
- Calls that arrive when no stream exists, or after it was dropped, are answered with 501. Calls beyond the method queue limit are answered with 503.
- A response is only sent on the connection the request came from. After a reconnect, edgeHub has already failed the old request; sending the answer on the new connection could reach the wrong call.

## Lifecycle

| Event | What the client does |
|---|---|
| edgeHub not listening, TLS or workload failure | Retry with backoff; `connection_state()` shows the reason and the next delay |
| CONNECT refused | Retry with backoff; edgeHub's reason (bad credentials, not authorised, unavailable) is in `connection_state()` |
| Connection lost | Re-send unacknowledged messages, resubscribe, reconcile the twin |
| Token near expiry | Drain briefly, reconnect with a new token |
| edgeHub restart | Same as connection lost; every module on the gateway reconnects at once, which is what the jitter is for |
| `shutdown(deadline)` | Stop new sends, flush until the deadline, DISCONNECT (one second at most, in case edgeHub no longer reads), return what was not delivered |

Reconnect delays grow from 500 ms to a 10 second ceiling, the ceiling of the default retry policy of Microsoft's C# device SDK. The first version used 30 seconds and recovered in 16 to 19 seconds after an edgeHub restart, against 6 to 8 for the C# module: the module was asleep when edgeHub came back (see the [benchmark](benchmark.md)). One connection attempt, TLS and MQTT included, is abandoned after 10 seconds. Attempt `n` waits a random time in `[c/2, c]` where `c = min(max, initial × 2^n)`. Keeping half the ceiling as a floor avoids a burst of near-zero retries when many modules reconnect together; the random half spreads them.

`Error::is_transient()` tells the application whether retrying the same call later can succeed: true for connection, TLS, workload, timeout and queue errors, and for twin or invocation statuses 429 and 5xx.

## Dependencies

| Crate | Why |
|---|---|
| `tokio` | Runtime, Unix socket, timers, channels |
| `tokio-rustls`, `rustls` with the `ring` provider, `rustls-pki-types` | TLS to edgeHub and for method invocation |
| `hyper` 1 (`http1`, `client`), `hyper-util`, `http-body-util` | Workload API over the Unix socket, HTTPS invocation |
| `serde`, `serde_json` | Twin, method payloads, workload API bodies |
| `percent-encoding` | Topics and tokens |
| `bytes`, `thiserror`, `tracing`, `base64`, `fastrand` | Buffers, errors, logs, token signature, jitter |

The only native code is `ring`: C and assembly built by the `cc` crate with the target's C compiler. No CMake, no Perl, no OpenSSL. rustls defaults to `aws-lc-rs`, which builds the larger AWS-LC library and needs CMake for some targets; `ring` keeps cross-compilation to arm64 down to a C toolchain. `cargo deny` checks licences, advisories and duplicates in CI.

## Capabilities, interfaces and tests

The tests in `src/e2e.rs` use only the public API against two test doubles in `src/testkit.rs`: a workload API on a Unix socket that signs with a known key, and an edgeHub that verifies the token with the same key, speaks MQTT over TLS with a certificate from the fake trust bundle, and serves the HTTPS invocation endpoint. Both can fail on demand.

| Capability | Interface | Tests |
|---|---|---|
| Identity from the runtime | `ModuleClient::from_env`, `EdgeEnvironment` | `connects_with_the_module_identity_from_the_workload_api`, `workload_failures_are_retried_until_the_runtime_answers`, `config::*`, `sas::*`, `tls::*`, `workload::*` |
| Connection refusal and options | `ClientOptions`, `ConnectionState` | `refused_connections_are_retried`, `invalid_options_are_rejected` |
| Send to an output | `send_output`, `queue_output`, `try_queue_output`, `Message` | `send_output_carries_properties_and_resolves_on_acknowledgement`, `a_send_completes_only_when_edgehub_acknowledges`, `invalid_messages_are_rejected_before_queueing` |
| Re-send and order | (internal) | `unacknowledged_messages_are_resent_after_reconnecting`, `messages_queued_during_an_outage_are_delivered_in_order` |
| Send limits | `QueueLimits`, `send_timeout`, `TryQueueError` | `a_full_queue_rejects_or_waits`, `a_send_timeout_fails_the_send_and_frees_the_queue`, `a_timed_out_send_keeps_its_packet_id_until_edgehub_answers`, `capacity::*` |
| Inputs | `inputs`, `InputMessage` | `inputs_carry_properties_and_are_acknowledged_when_dropped`, `input_acknowledgements_leave_in_arrival_order`, `inputs_are_acknowledged_alongside_twin_desired_and_method_publishes`, `a_full_input_queue_pauses_reading_until_the_application_catches_up` |
| Twin | `twin`, `update_reported`, `desired_properties` | `reads_the_twin_and_patches_reported_properties`, `desired_updates_start_with_the_full_document_then_follow_patches`, `desired_changes_made_while_disconnected_are_reconciled`, `a_missed_patch_is_repaired_with_a_full_read` |
| Direct methods | `direct_methods`, `MethodCall` | `answers_direct_methods`, `a_dropped_method_call_is_answered_with_500`, `method_calls_after_the_stream_is_dropped_are_answered_with_501` |
| Invoke another module | `invoke_module_method`, `MethodInvocation` | `invokes_a_method_on_another_module_through_edgehub`, `invocation_errors_carry_the_edgehub_status` |
| Recovery | (internal) | `an_edgehub_restart_restores_subscriptions`, `tokens_are_renewed_before_they_expire`, `token_renewal_leaves_an_edgehub_that_stopped_reading`, `backoff::*` |
| Shutdown | `shutdown`, `ShutdownReport` | `shutdown_flushes_what_is_queued`, `shutdown_hands_back_what_edgehub_did_not_confirm`, `shutdown_ends_when_edgehub_stops_reading` |
| Wire format | (internal) | `mqtt::codec::*`, `mqtt::topic::*` |

The fakes are only as faithful as this document. Behaviour against a real runtime is covered separately in [interop.md](interop.md).

## Known limits

- One connection per client carries everything; see resource control for what that means when reads pause.
- Method invocation opens a new HTTPS connection per call. Fine for control traffic; not meant for high call rates.
- QoS 0 sends are not offered. Every send is acknowledged.
- The client does not throttle itself to IoT Hub quotas. edgeHub's store absorbs bursts while the cloud is slow.
