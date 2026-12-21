//! End-to-end tests of `ModuleClient` against the fake workload API and edgeHub.
//!
//! They live inside the crate because they point the client at local ports
//! through crate-private options. Every test uses the public API only.

use std::time::Duration;

use serde_json::json;
use tokio::time::timeout;

use crate::mqtt::codec::ConnectReturnCode;
use crate::testkit::{DEVICE, FakeEdgeHub, MODULE, WAIT};
use crate::{
    ConnectionState, Error, Message, MethodInvocation, ModuleClient, QueueLimits, UpdateKind,
};

const SHORT: Duration = Duration::from_millis(300);

fn reading(n: u64) -> Message {
    Message::json(&json!({ "sequence": n })).unwrap()
}

async fn connected(hub: &FakeEdgeHub, client: &ModuleClient) {
    timeout(WAIT, client.wait_connected())
        .await
        .expect("client did not connect")
        .unwrap();
    assert!(!hub.connects().is_empty());
}

// Identity ---------------------------------------------------------------------

#[tokio::test]
async fn connects_with_the_module_identity_from_the_workload_api() {
    let hub = FakeEdgeHub::start().await;
    let client = hub.client();
    connected(&hub, &client).await;

    let connect = &hub.connects()[0];
    assert_eq!(connect.client_id, format!("{DEVICE}/{MODULE}"));
    assert!(
        connect
            .username
            .contains("api-version=2020-09-30&DeviceClientType=iotedge-module-rs"),
        "{}",
        connect.username
    );
    assert!(
        !connect.clean_session,
        "edgeHub expects persistent sessions, as the Microsoft SDKs use"
    );
    assert_eq!(connect.keep_alive_secs, 60);
    let expiry = connect.token.clone().expect("edgeHub rejected the token");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    assert!(
        (now + 3500..=now + 3700).contains(&expiry),
        "token lifetime should be one hour"
    );

    let requests = hub.workload.requests();
    assert!(
        requests
            .iter()
            .any(|r| r.method == "GET" && r.path.starts_with("/trust-bundle?"))
    );
    assert!(
        requests
            .iter()
            .any(|r| r.method == "POST" && r.path.contains("/genid/1234/sign?"))
    );
    assert!(hub.subscriptions()[0].contains(&"$iothub/twin/res/#".to_owned()));
}

#[tokio::test]
async fn workload_failures_are_retried_until_the_runtime_answers() {
    let hub = FakeEdgeHub::start().await;
    // More failures than one connection attempt retries: the client backs off and tries again.
    hub.workload.fail_next(500, 4);
    let client = hub.client();
    connected(&hub, &client).await;
}

#[tokio::test]
async fn refused_connections_are_retried() {
    let hub = FakeEdgeHub::start().await;
    hub.refuse_next(ConnectReturnCode::NotAuthorized);
    let client = hub.client();
    connected(&hub, &client).await;
    assert_eq!(hub.connects().len(), 2);
}

#[tokio::test]
async fn invalid_options_are_rejected() {
    let hub = FakeEdgeHub::start().await;
    let mut options = hub.options();
    options.max_in_flight = 0;
    let error = ModuleClient::new(hub.environment(), options).unwrap_err();
    assert!(error.to_string().contains("max_in_flight"), "{error}");
}

// Routed messaging ---------------------------------------------------------------

#[tokio::test]
async fn send_output_carries_properties_and_resolves_on_acknowledgement() {
    let hub = FakeEdgeHub::start().await;
    let client = hub.client();
    let message = Message::json(&json!({ "rpm": 1200 }))
        .unwrap()
        .with_property("line", "4 & 5")
        .with_message_id("m-1");
    client.send_output("telemetry", message).await.unwrap();

    let event = &hub.events()[0];
    assert!(event.topic.starts_with(&format!(
        "devices/{DEVICE}/modules/{MODULE}/messages/events/"
    )));
    assert!(event.topic.ends_with('/'));
    assert_eq!(event.property("$.on").as_deref(), Some("telemetry"));
    assert_eq!(event.property("$.ct").as_deref(), Some("application/json"));
    assert_eq!(event.property("$.ce").as_deref(), Some("utf-8"));
    assert_eq!(event.property("$.mid").as_deref(), Some("m-1"));
    assert_eq!(event.property("line").as_deref(), Some("4 & 5"));
    assert_eq!(event.json(), json!({ "rpm": 1200 }));
    assert!(!event.dup);

    let stats = client.stats();
    assert_eq!(
        (
            stats.acknowledged,
            stats.queued_messages,
            stats.queued_bytes
        ),
        (1, 0, 0)
    );
}

#[tokio::test]
async fn a_send_completes_only_when_edgehub_acknowledges() {
    let hub = FakeEdgeHub::start().await;
    hub.hold_acks();
    let client = hub.client();
    let mut delivery = client.queue_output("telemetry", reading(1)).await.unwrap();
    hub.wait_events(1).await;
    assert!(
        timeout(SHORT, &mut delivery).await.is_err(),
        "delivery resolved without an acknowledgement"
    );
    hub.release_acks();
    timeout(WAIT, delivery).await.unwrap().unwrap();
}

#[tokio::test]
async fn unacknowledged_messages_are_resent_after_reconnecting() {
    let hub = FakeEdgeHub::start().await;
    hub.hold_acks();
    let client = hub.client();
    let mut deliveries = Vec::new();
    for n in 0..3 {
        deliveries.push(client.queue_output("telemetry", reading(n)).await.unwrap());
    }
    let first = hub.wait_events(3).await;

    hub.drop_connection();
    hub.wait_connects(2).await;
    hub.release_acks();
    for delivery in deliveries {
        timeout(WAIT, delivery).await.unwrap().unwrap();
    }

    let resent = &hub.events()[3..6];
    for (original, again) in first.iter().zip(resent) {
        assert!(again.dup, "a re-sent message must carry DUP");
        assert_eq!(
            again.packet_id, original.packet_id,
            "MQTT 3.1.1 re-sends with the original packet id"
        );
        assert_eq!(again.payload, original.payload);
    }
    assert_eq!(client.stats().retransmitted, 3);
}

#[tokio::test]
async fn messages_queued_during_an_outage_are_delivered_in_order() {
    let hub = FakeEdgeHub::start().await;
    let client = hub.client();
    connected(&hub, &client).await;

    hub.set_available(false);
    hub.drop_connection();
    let mut deliveries = Vec::new();
    for n in 0..5 {
        deliveries.push(client.queue_output("telemetry", reading(n)).await.unwrap());
    }
    tokio::time::sleep(SHORT).await;
    assert!(hub.events().is_empty());
    assert!(matches!(
        *client.connection_state().borrow(),
        ConnectionState::Disconnected { .. } | ConnectionState::Connecting
    ));

    hub.set_available(true);
    for delivery in deliveries {
        timeout(WAIT, delivery).await.unwrap().unwrap();
    }
    let sequence: Vec<_> = hub
        .events()
        .iter()
        .map(|event| event.json()["sequence"].clone())
        .collect();
    assert_eq!(sequence, [0, 1, 2, 3, 4]);
}

#[tokio::test]
async fn a_send_timeout_fails_the_send_and_frees_the_queue() {
    let hub = FakeEdgeHub::start().await;
    hub.hold_acks();
    let mut options = hub.options();
    options.send_timeout = Some(SHORT);
    let client = hub.client_with(options);

    let error = timeout(WAIT, client.send_output("telemetry", reading(1)))
        .await
        .unwrap()
        .unwrap_err();
    assert!(
        matches!(
            error,
            Error::Timeout {
                operation: "send",
                ..
            }
        ),
        "{error}"
    );
    let stats = client.stats();
    assert_eq!((stats.timed_out, stats.queued_messages), (1, 0));
}

#[tokio::test]
async fn a_timed_out_send_keeps_its_packet_id_until_edgehub_answers() {
    let hub = FakeEdgeHub::start().await;
    hub.hold_acks();
    let mut options = hub.options();
    options.send_timeout = Some(Duration::from_secs(1));
    options.max_in_flight = 1;
    let client = hub.client_with(options);

    assert!(matches!(
        client.send_output("telemetry", reading(1)).await,
        Err(Error::Timeout { .. })
    ));
    let second = client.queue_output("telemetry", reading(2)).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        hub.events().len(),
        1,
        "the timed-out message still occupies the window on the wire"
    );

    hub.release_acks();
    timeout(WAIT, second).await.unwrap().unwrap();
    let events = hub.events();
    assert_ne!(events[0].packet_id, events[1].packet_id);
}

#[tokio::test]
async fn a_full_queue_rejects_or_waits() {
    let hub = FakeEdgeHub::start().await;
    hub.hold_acks();
    let mut options = hub.options();
    options.send_queue = QueueLimits {
        max_messages: 2,
        max_bytes: 1024 * 1024,
    };
    options.max_in_flight = 1;
    let client = hub.client_with(options);

    let first = client.try_queue_output("telemetry", reading(1)).unwrap();
    let second = client.try_queue_output("telemetry", reading(2)).unwrap();
    let rejected = client
        .try_queue_output("telemetry", reading(3))
        .unwrap_err();
    assert!(matches!(rejected.error(), Error::QueueFull));
    assert_eq!(
        rejected.into_message(),
        reading(3),
        "the message comes back unchanged"
    );

    let waiting = client.queue_output("telemetry", reading(3));
    tokio::pin!(waiting);
    assert!(
        timeout(SHORT, &mut waiting).await.is_err(),
        "queue_output must wait for space"
    );

    hub.release_acks();
    timeout(WAIT, first).await.unwrap().unwrap();
    timeout(WAIT, second).await.unwrap().unwrap();
    let third = timeout(WAIT, waiting).await.unwrap().unwrap();
    timeout(WAIT, third).await.unwrap().unwrap();
}

#[tokio::test]
async fn invalid_messages_are_rejected_before_queueing() {
    let hub = FakeEdgeHub::start().await;
    let client = hub.client();

    let error = client
        .send_output("telemetry", Message::new(vec![0u8; 256 * 1024]))
        .await
        .unwrap_err();
    assert!(matches!(error, Error::MessageTooLarge { .. }), "{error}");

    // Properties count towards edgeHub's 256 KB limit.
    let near_limit = Message::new(vec![0u8; 256 * 1024 - 64]).with_property("note", "x".repeat(64));
    let error = client
        .send_output("telemetry", near_limit)
        .await
        .unwrap_err();
    assert!(matches!(error, Error::MessageTooLarge { .. }), "{error}");

    let error = client.send_output("a/b", reading(1)).await.unwrap_err();
    assert!(error.to_string().contains("invalid output name"), "{error}");
    assert_eq!(client.stats().queued_messages, 0);
}

// Inputs ----------------------------------------------------------------------------

#[tokio::test]
async fn inputs_carry_properties_and_are_acknowledged_when_dropped() {
    let hub = FakeEdgeHub::start().await;
    let client = hub.client();
    let mut inputs = client.inputs().unwrap();
    connected(&hub, &client).await;

    let properties = [
        ("$.cid", "c-9"),
        ("$.ct", "application/json"),
        ("priority", "high"),
    ];
    let packet_id = hub.send_input("commands", &properties, br#"{"cmd":"stop"}"#);
    let input = timeout(WAIT, inputs.recv()).await.unwrap().unwrap();
    assert_eq!(input.input_name(), "commands");
    assert_eq!(input.message().property("priority"), Some("high"));
    assert_eq!(input.message().correlation_id(), Some("c-9"));
    assert_eq!(input.message().content_type(), Some("application/json"));
    assert_eq!(input.message().payload(), br#"{"cmd":"stop"}"#);

    tokio::time::sleep(SHORT).await;
    assert!(
        hub.input_acks().is_empty(),
        "acknowledged before the application was done"
    );
    drop(input);
    assert_eq!(hub.wait_input_acks(1).await, [packet_id]);
}

#[tokio::test]
async fn input_acknowledgements_leave_in_arrival_order() {
    let hub = FakeEdgeHub::start().await;
    let client = hub.client();
    let mut inputs = client.inputs().unwrap();
    connected(&hub, &client).await;

    let first_id = hub.send_input("commands", &[], b"1");
    let second_id = hub.send_input("commands", &[], b"2");
    let first = timeout(WAIT, inputs.recv()).await.unwrap().unwrap();
    let second = timeout(WAIT, inputs.recv()).await.unwrap().unwrap();

    drop(second);
    tokio::time::sleep(SHORT).await;
    assert!(
        hub.input_acks().is_empty(),
        "MQTT 3.1.1 requires acknowledgements in arrival order"
    );
    first.complete();
    assert_eq!(hub.wait_input_acks(2).await, [first_id, second_id]);
}

#[tokio::test]
async fn inputs_are_acknowledged_alongside_twin_desired_and_method_publishes() {
    // edgeHub delivers twin responses, desired patches and method requests at
    // QoS 1 too. One left unacknowledged makes every later input PUBACK pair
    // with the wrong publish: edgeHub then times each input out and sends it
    // again. The hub's drop checks the order of every PUBACK.
    let hub = FakeEdgeHub::start().await;
    let client = hub.client();
    let mut desired = client.desired_properties().unwrap();
    let mut methods = client.direct_methods().unwrap();
    let mut inputs = client.inputs().unwrap();
    let full = timeout(WAIT, desired.recv()).await.unwrap().unwrap();
    assert_eq!(full.kind, UpdateKind::Full);

    let first = hub.send_input("input1", &[], b"1");
    drop(timeout(WAIT, inputs.recv()).await.unwrap().unwrap());
    assert_eq!(hub.wait_input_acks(1).await, [first]);

    let handler = async {
        let call = timeout(WAIT, methods.recv()).await.unwrap().unwrap();
        call.respond(200, &json!(null)).unwrap();
    };
    let ((status, _), ()) = tokio::join!(hub.call_method("ping", &json!(null)), handler);
    assert_eq!(status, 200);
    hub.update_desired(&json!({ "threshold": 30 }));
    let patch = timeout(WAIT, desired.recv()).await.unwrap().unwrap();
    assert_eq!(patch.kind, UpdateKind::Patch);

    let second = hub.send_input("input1", &[], b"2");
    drop(timeout(WAIT, inputs.recv()).await.unwrap().unwrap());
    assert_eq!(hub.wait_input_acks(2).await, [first, second]);
}

#[tokio::test]
async fn a_full_input_queue_pauses_reading_until_the_application_catches_up() {
    let hub = FakeEdgeHub::start().await;
    let mut options = hub.options();
    options.input_queue = QueueLimits {
        max_messages: 1,
        max_bytes: 1024 * 1024,
    };
    let client = hub.client_with(options);
    let mut inputs = client.inputs().unwrap();
    connected(&hub, &client).await;

    hub.send_input("commands", &[], b"1");
    hub.send_input("commands", &[], b"2");
    let first = timeout(WAIT, inputs.recv()).await.unwrap().unwrap();
    assert!(
        timeout(SHORT, inputs.recv()).await.is_err(),
        "the limit allows one message at a time"
    );

    drop(first);
    let second = timeout(WAIT, inputs.recv()).await.unwrap().unwrap();
    assert_eq!(second.message().payload(), b"2");
}

// Twin ------------------------------------------------------------------------------

#[tokio::test]
async fn reads_the_twin_and_patches_reported_properties() {
    let hub = FakeEdgeHub::start().await;
    hub.update_desired(&json!({ "samplingIntervalMs": 2000 }));
    let client = hub.client();

    let twin = client.twin().await.unwrap();
    assert_eq!(twin.desired["samplingIntervalMs"], 2000);
    assert_eq!(twin.desired_version(), Some(2));

    let patch = json!({ "samplingIntervalMs": { "value": 2000, "desiredVersion": 2, "status": "applied" } });
    assert_eq!(
        client.update_reported(&patch).await.unwrap(),
        None,
        "edgeHub does not return the reported version"
    );
    assert_eq!(hub.reported()["samplingIntervalMs"]["status"], "applied");
}

#[tokio::test]
async fn desired_updates_start_with_the_full_document_then_follow_patches() {
    let hub = FakeEdgeHub::start().await;
    hub.update_desired(&json!({ "samplingIntervalMs": 1000 }));
    let client = hub.client();
    let mut desired = client.desired_properties().unwrap();

    let full = timeout(WAIT, desired.recv()).await.unwrap().unwrap();
    assert_eq!((full.kind, full.version), (UpdateKind::Full, 2));
    assert_eq!(full.properties["samplingIntervalMs"], 1000);

    hub.update_desired(&json!({ "samplingIntervalMs": 500 }));
    let patch = timeout(WAIT, desired.recv()).await.unwrap().unwrap();
    assert_eq!((patch.kind, patch.version), (UpdateKind::Patch, 3));
    assert_eq!(patch.properties["samplingIntervalMs"], 500);
}

#[tokio::test]
async fn desired_changes_made_while_disconnected_are_reconciled() {
    let hub = FakeEdgeHub::start().await;
    let client = hub.client();
    let mut desired = client.desired_properties().unwrap();
    assert_eq!(
        timeout(WAIT, desired.recv())
            .await
            .unwrap()
            .unwrap()
            .version,
        1
    );

    hub.set_available(false);
    hub.drop_connection();
    hub.update_desired_silently(&json!({ "samplingIntervalMs": 750 }));
    hub.set_available(true);

    let update = timeout(WAIT, desired.recv()).await.unwrap().unwrap();
    assert_eq!((update.kind, update.version), (UpdateKind::Full, 2));
    assert_eq!(update.properties["samplingIntervalMs"], 750);
}

#[tokio::test]
async fn a_missed_patch_is_repaired_with_a_full_read() {
    let hub = FakeEdgeHub::start().await;
    let client = hub.client();
    let mut desired = client.desired_properties().unwrap();
    assert_eq!(
        timeout(WAIT, desired.recv())
            .await
            .unwrap()
            .unwrap()
            .version,
        1
    );

    hub.update_desired_silently(&json!({ "a": 1 }));
    hub.update_desired(&json!({ "b": 2 }));

    let update = timeout(WAIT, desired.recv()).await.unwrap().unwrap();
    assert_eq!(
        (update.kind, update.version),
        (UpdateKind::Full, 3),
        "version 2 was skipped"
    );
    assert_eq!(
        (
            update.properties["a"].clone(),
            update.properties["b"].clone()
        ),
        (json!(1), json!(2))
    );
}

// Direct methods ----------------------------------------------------------------------

#[tokio::test]
async fn answers_direct_methods() {
    let hub = FakeEdgeHub::start().await;
    let client = hub.client();
    let mut methods = client.direct_methods().unwrap();
    connected(&hub, &client).await;

    let handler = async {
        let call = timeout(WAIT, methods.recv()).await.unwrap().unwrap();
        assert_eq!(call.name(), "getSnapshot");
        assert_eq!(
            call.payload_json::<serde_json::Value>().unwrap(),
            json!({ "verbose": true })
        );
        call.respond(200, &json!({ "sequence": 7 })).unwrap();
    };
    let request = json!({ "verbose": true });
    let ((status, payload), ()) = tokio::join!(hub.call_method("getSnapshot", &request), handler);
    assert_eq!((status, payload), (200, json!({ "sequence": 7 })));
}

#[tokio::test]
async fn a_dropped_method_call_is_answered_with_500() {
    let hub = FakeEdgeHub::start().await;
    let client = hub.client();
    let mut methods = client.direct_methods().unwrap();
    connected(&hub, &client).await;

    let handler = async { drop(timeout(WAIT, methods.recv()).await.unwrap().unwrap()) };
    let request = json!(null);
    let ((status, _), ()) = tokio::join!(hub.call_method("reset", &request), handler);
    assert_eq!(status, 500);
}

#[tokio::test]
async fn method_calls_after_the_stream_is_dropped_are_answered_with_501() {
    let hub = FakeEdgeHub::start().await;
    let client = hub.client();
    drop(client.direct_methods().unwrap());
    connected(&hub, &client).await;

    let (status, body) = hub.call_method("reset", &json!(null)).await;
    assert_eq!(status, 501);
    assert!(
        body["message"]
            .as_str()
            .unwrap()
            .contains("stopped handling")
    );
}

#[tokio::test]
async fn invokes_a_method_on_another_module_through_edgehub() {
    let hub = FakeEdgeHub::start().await;
    let client = hub.client();
    let invocation = MethodInvocation::new("ping")
        .with_payload(&json!({ "n": 1 }))
        .unwrap()
        .with_response_timeout(Duration::from_secs(10));

    let result = client
        .invoke_module_method(DEVICE, "echo", &invocation)
        .await
        .unwrap();
    assert_eq!(result.status, 200);
    assert_eq!(
        result.payload,
        json!({ "method": "ping", "echo": { "n": 1 } })
    );

    let record = &hub.invocations()[0];
    assert_eq!(
        record.path,
        format!("/twins/{DEVICE}/modules/echo/methods?api-version=2020-09-30")
    );
    assert_eq!(
        record.caller.as_deref(),
        Some(format!("{DEVICE}/{MODULE}").as_str())
    );
    assert_eq!(record.body["responseTimeoutInSeconds"], 10);
}

#[tokio::test]
async fn invocation_errors_carry_the_edgehub_status() {
    let hub = FakeEdgeHub::start().await;
    let client = hub.client();
    let error = client
        .invoke_module_method(DEVICE, "missing", &MethodInvocation::new("ping"))
        .await
        .unwrap_err();
    assert!(
        matches!(&error, Error::Invocation { status: 404, message } if message.contains("not found")),
        "{error}"
    );
    assert!(!error.is_transient());
}

// Lifecycle ----------------------------------------------------------------------------

#[tokio::test]
async fn an_edgehub_restart_restores_subscriptions() {
    let hub = FakeEdgeHub::start().await;
    let client = hub.client();
    let mut inputs = client.inputs().unwrap();
    let _methods = client.direct_methods().unwrap();
    connected(&hub, &client).await;
    let before = hub.wait_subscriptions(1).await;

    hub.drop_connection();
    let after = hub.wait_subscriptions(2).await;
    let (mut before, mut after) = (before[0].clone(), after[1].clone());
    before.sort();
    after.sort();
    assert_eq!(before, after);

    timeout(WAIT, client.wait_connected())
        .await
        .unwrap()
        .unwrap();
    hub.send_input("commands", &[], b"after restart");
    assert_eq!(
        timeout(WAIT, inputs.recv())
            .await
            .unwrap()
            .unwrap()
            .message()
            .payload(),
        b"after restart"
    );
}

#[tokio::test]
async fn tokens_are_renewed_before_they_expire() {
    let hub = FakeEdgeHub::start().await;
    let mut options = hub.options();
    options.token_ttl = Duration::from_secs(5);
    let client = hub.client_with(options);

    let connects = hub.wait_connects(2).await;
    let (first, second) = (
        connects[0].token.clone().unwrap(),
        connects[1].token.clone().unwrap(),
    );
    assert!(second > first, "the second connection must use a new token");
    assert_eq!(hub.graceful_disconnects(), 1, "renewal disconnects cleanly");
    client.send_output("telemetry", reading(1)).await.unwrap();
}

#[tokio::test]
async fn shutdown_flushes_what_is_queued() {
    let hub = FakeEdgeHub::start().await;
    let client = hub.client();
    let mut deliveries = Vec::new();
    for n in 0..5 {
        deliveries.push(client.queue_output("telemetry", reading(n)).await.unwrap());
    }
    let report = client.shutdown(WAIT).await;
    assert!(
        report.unsent.is_empty() && report.unconfirmed.is_empty(),
        "{report:?}"
    );
    for delivery in deliveries {
        delivery.await.unwrap();
    }
    assert_eq!(hub.events().len(), 5);
    assert_eq!(*client.connection_state().borrow(), ConnectionState::Closed);
    assert!(matches!(
        client.send_output("telemetry", reading(9)).await,
        Err(Error::Closed)
    ));
}

#[tokio::test]
async fn shutdown_hands_back_what_edgehub_did_not_confirm() {
    let hub = FakeEdgeHub::start().await;
    hub.hold_acks();
    let mut options = hub.options();
    options.max_in_flight = 2;
    let client = hub.client_with(options);
    let mut deliveries = Vec::new();
    for n in 0..4 {
        deliveries.push(client.queue_output("telemetry", reading(n)).await.unwrap());
    }
    hub.wait_events(2).await;

    let report = client.shutdown(SHORT).await;
    assert_eq!(report.unconfirmed.len(), 2, "written, not acknowledged");
    assert_eq!(report.unsent.len(), 2, "never written");
    assert_eq!(report.unsent[0].message, reading(2));
    for delivery in deliveries {
        assert!(matches!(delivery.await, Err(Error::Closed)));
    }
}

// A frozen edgeHub ------------------------------------------------------------

/// Freezes edgeHub, then queues far more than the socket buffers hold, so the
/// client is left with bytes it cannot write.
async fn fill_the_socket(hub: &FakeEdgeHub, client: &ModuleClient) {
    connected(hub, client).await;
    hub.freeze();
    tokio::time::sleep(SHORT).await;
    for _ in 0..16 {
        let message = Message::new(vec![b'x'; 200 * 1024]);
        drop(client.queue_output("telemetry", message).await.unwrap());
    }
    tokio::time::sleep(SHORT).await;
}

#[tokio::test]
async fn shutdown_ends_when_edgehub_stops_reading() {
    let hub = FakeEdgeHub::start().await;
    let client = hub.client();
    fill_the_socket(&hub, &client).await;

    let report = timeout(WAIT, client.shutdown(SHORT))
        .await
        .expect("shutdown outlived its deadline");
    assert_eq!(report.unconfirmed.len() + report.unsent.len(), 16);
}

#[tokio::test]
async fn token_renewal_leaves_an_edgehub_that_stopped_reading() {
    let hub = FakeEdgeHub::start().await;
    let mut options = hub.options();
    options.token_ttl = Duration::from_secs(5);
    let client = hub.client_with(options);
    fill_the_socket(&hub, &client).await;

    // Renewal is due after 4 s, drains for 5 s, then closes within 1 s.
    timeout(Duration::from_secs(20), hub.wait_connects(2))
        .await
        .expect("the client stayed on the frozen connection");
    client.send_output("telemetry", reading(1)).await.unwrap();
}
