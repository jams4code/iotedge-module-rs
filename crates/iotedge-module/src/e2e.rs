//! End-to-end tests of `ModuleClient` against the fake workload API and edgeHub.
//!
//! They live inside the crate because they point the client at local ports
//! through crate-private options. Every test uses the public API only.

use std::time::Duration;

use serde_json::json;
use tokio::time::timeout;

use crate::testkit::{DEVICE, FakeEdgeHub, MODULE, WAIT};
use crate::{Error, Message, ModuleClient};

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
