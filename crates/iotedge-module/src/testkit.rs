//! Test doubles for the IoT Edge runtime: a PKI, the workload API and edgeHub.
//!
//! They follow the protocol as a module sees it, from the same sources as the
//! client, but do not share its code paths: HTTP is parsed by hand and tokens
//! are verified with `ring` directly. Only the MQTT packet codec is shared;
//! its byte layout is pinned by the codec's own tests against the
//! specification, and the interop tests run against a real edgeHub.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use bytes::{Bytes, BytesMut};
use percent_encoding::{NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use rustls_pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::net::{TcpListener, UnixListener};
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinHandle;
use tokio_rustls::TlsAcceptor;

use crate::client::ClientOptions;
use crate::config::EdgeEnvironment;
use crate::mqtt::codec::{self, ConnAck, Connect, ConnectReturnCode, Packet, Publish, QoS, SubAck};
use crate::{ModuleClient, ReconnectPolicy};

/// Deadline for every wait in the tests: generous, so slow CI runners pass,
/// but bounded, so a broken test fails instead of hanging.
pub(crate) const WAIT: Duration = Duration::from_secs(10);

pub(crate) const HUB: &str = "contoso.azure-devices.net";
pub(crate) const DEVICE: &str = "gateway01";
pub(crate) const MODULE: &str = "machine-telemetry";
const GENERATION: &str = "1234";
const MODULE_KEY: &[u8] = b"test-module-key";

/// A CA and a server certificate it issued, as the IoT Edge security daemon
/// provides them: the CA in the workload trust bundle, the server
/// certificate on edgeHub.
pub(crate) struct TestPki {
    pub(crate) ca_pem: String,
    server_chain: Vec<CertificateDer<'static>>,
    server_key: Vec<u8>,
}

impl TestPki {
    pub(crate) fn new(host: &str) -> Self {
        use rcgen::{
            BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair, KeyUsagePurpose,
        };

        let ca_key = KeyPair::generate().unwrap();
        let mut ca = CertificateParams::new(Vec::<String>::new()).unwrap();
        ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        ca.distinguished_name
            .push(DnType::CommonName, "Test Edge CA");
        ca.key_usages = vec![
            KeyUsagePurpose::KeyCertSign,
            KeyUsagePurpose::CrlSign,
            KeyUsagePurpose::DigitalSignature,
        ];
        let ca_cert = ca.self_signed(&ca_key).unwrap();
        let issuer = Issuer::new(ca, ca_key);

        let server_key = KeyPair::generate().unwrap();
        let mut server = CertificateParams::new(vec![host.to_owned()]).unwrap();
        server.distinguished_name.push(DnType::CommonName, host);
        let server_cert = server.signed_by(&server_key, &issuer).unwrap();

        Self {
            ca_pem: ca_cert.pem(),
            server_chain: vec![server_cert.der().clone(), ca_cert.der().clone()],
            server_key: server_key.serialize_der(),
        }
    }

    fn acceptor(&self) -> TlsAcceptor {
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(self.server_key.clone()));
        let config = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(self.server_chain.clone(), key)
        .unwrap();
        TlsAcceptor::from(Arc::new(config))
    }
}

// ---------------------------------------------------------------------------
// Workload API
// ---------------------------------------------------------------------------

/// One request the fake workload API received.
#[derive(Debug, Clone)]
pub(crate) struct WorkloadRequest {
    pub(crate) method: String,
    pub(crate) path: String,
}

struct WorkloadState {
    key: Vec<u8>,
    trust_bundle: String,
    requests: Vec<WorkloadRequest>,
    failures: VecDeque<u16>,
}

/// The IoT Edge workload API on a Unix socket: HMAC signing with the
/// module key and the trust bundle.
pub(crate) struct FakeWorkload {
    socket: PathBuf,
    state: Arc<Mutex<WorkloadState>>,
    task: JoinHandle<()>,
}

impl FakeWorkload {
    /// Starts serving. Must be called within a Tokio runtime.
    pub(crate) fn start(key: Vec<u8>, trust_bundle: String) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        // Short path: Unix socket paths are limited to about 100 bytes.
        let socket = std::env::temp_dir().join(format!(
            "iotedge-module-{}-{}.sock",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_file(&socket);
        let listener = UnixListener::bind(&socket).unwrap();
        let state = Arc::new(Mutex::new(WorkloadState {
            key,
            trust_bundle,
            requests: Vec::new(),
            failures: VecDeque::new(),
        }));
        let shared = Arc::clone(&state);
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(serve_workload(stream, Arc::clone(&shared)));
            }
        });
        Self {
            socket,
            state,
            task,
        }
    }

    /// Environment of a module whose workload socket is this fake.
    pub(crate) fn environment(&self, gateway_hostname: &str) -> EdgeEnvironment {
        EdgeEnvironment {
            workload_socket: self.socket.clone(),
            ..Self::detached_environment(gateway_hostname)
        }
    }

    /// Environment with a workload socket nobody listens on.
    pub(crate) fn detached_environment(gateway_hostname: &str) -> EdgeEnvironment {
        EdgeEnvironment {
            iothub_hostname: HUB.into(),
            gateway_hostname: gateway_hostname.into(),
            device_id: DEVICE.into(),
            module_id: MODULE.into(),
            generation_id: GENERATION.into(),
            workload_socket: "/nonexistent/workload.sock".into(),
            workload_api_version: "2022-08-03".into(),
        }
    }

    pub(crate) fn expected_digest(key: &[u8], data: &[u8]) -> String {
        hmac_base64(key, data)
    }

    pub(crate) fn requests(&self) -> Vec<WorkloadRequest> {
        lock(&self.state).requests.clone()
    }

    /// Answers the next `count` requests with `status`.
    pub(crate) fn fail_next(&self, status: u16, count: usize) {
        lock(&self.state)
            .failures
            .extend(std::iter::repeat_n(status, count));
    }

    fn key(&self) -> Vec<u8> {
        lock(&self.state).key.clone()
    }
}

impl Drop for FakeWorkload {
    fn drop(&mut self) {
        self.task.abort();
        let _ = std::fs::remove_file(&self.socket);
    }
}

async fn serve_workload(mut stream: tokio::net::UnixStream, state: Arc<Mutex<WorkloadState>>) {
    let Some(request) = read_http_request(&mut stream).await else {
        return;
    };
    let (status, body) = {
        let mut state = lock(&state);
        state.requests.push(WorkloadRequest {
            method: request.method.clone(),
            path: request.path.clone(),
        });
        if let Some(status) = state.failures.pop_front() {
            (status, json!({ "message": "injected failure" }))
        } else {
            workload_route(&state, &request)
        }
    };
    write_http_response(&mut stream, status, &body).await;
}

fn workload_route(state: &WorkloadState, request: &HttpRequest) -> (u16, Value) {
    let (path, query) = request.path.split_once('?').unwrap_or((&request.path, ""));
    if !query.starts_with("api-version=") {
        return (400, json!({ "message": "api-version is required" }));
    }
    match (request.method.as_str(), path) {
        ("GET", "/trust-bundle") => (200, json!({ "certificate": state.trust_bundle })),
        ("POST", path) if path == format!("/modules/{MODULE}/genid/{GENERATION}/sign") => {
            let Ok(body) = serde_json::from_slice::<Value>(&request.body) else {
                return (400, json!({ "message": "body is not JSON" }));
            };
            if body["keyId"] != "primary" || body["algo"] != "HMACSHA256" {
                return (400, json!({ "message": "unsupported key or algorithm" }));
            }
            let Some(data) = body["data"]
                .as_str()
                .and_then(|data| STANDARD.decode(data).ok())
            else {
                return (400, json!({ "message": "data is not base64" }));
            };
            (200, json!({ "digest": hmac_base64(&state.key, &data) }))
        }
        _ => (404, json!({ "message": "Module not found" })),
    }
}

// ---------------------------------------------------------------------------
// edgeHub
// ---------------------------------------------------------------------------

/// A CONNECT edgeHub received, and its verdict on the token.
#[derive(Debug, Clone)]
pub(crate) struct ConnectRecord {
    pub(crate) client_id: String,
    pub(crate) username: String,
    pub(crate) clean_session: bool,
    pub(crate) keep_alive_secs: u16,
    /// Token expiry when the token is valid; the reason otherwise.
    pub(crate) token: Result<u64, String>,
}

/// A message the module sent to an output.
#[derive(Debug, Clone)]
pub(crate) struct Event {
    pub(crate) topic: String,
    pub(crate) payload: Bytes,
    pub(crate) packet_id: u16,
    pub(crate) dup: bool,
}

impl Event {
    /// Value of a property in the topic's property bag, decoded.
    pub(crate) fn property(&self, key: &str) -> Option<String> {
        let bag = self
            .topic
            .split("/messages/events/")
            .nth(1)?
            .trim_end_matches('/');
        bag.split('&')
            .filter_map(|pair| pair.split_once('='))
            .find_map(|(k, v)| {
                (percent_decode_str(k).decode_utf8_lossy() == key)
                    .then(|| percent_decode_str(v).decode_utf8_lossy().into_owned())
            })
    }

    pub(crate) fn json(&self) -> Value {
        serde_json::from_slice(&self.payload).unwrap()
    }
}

/// A direct method call edgeHub received over HTTPS for another module.
#[derive(Debug, Clone)]
pub(crate) struct InvocationRecord {
    pub(crate) path: String,
    pub(crate) caller: Option<String>,
    pub(crate) body: Value,
}

enum Control {
    Send(Packet),
    Close,
    Freeze,
}

struct HubState {
    available: bool,
    refusals: VecDeque<ConnectReturnCode>,
    hold_acks: bool,
    held: Vec<u16>,
    desired: Value,
    reported: Value,
    connects: Vec<ConnectRecord>,
    graceful_disconnects: usize,
    subscriptions: Vec<Vec<String>>,
    events: Vec<Event>,
    input_acks: Vec<u16>,
    /// QoS 1 publishes sent to the module, in wire order, waiting for their
    /// PUBACK, and whether each one is an input.
    awaiting_ack: VecDeque<(u16, bool)>,
    /// PUBACKs that did not match the oldest publish waiting for one.
    ack_errors: Vec<String>,
    method_responses: HashMap<String, (u16, Bytes)>,
    invocations: Vec<InvocationRecord>,
    connection: Option<mpsc::UnboundedSender<Control>>,
    next_packet_id: u16,
    next_request_id: u64,
}

/// edgeHub for one module: MQTT over TLS on one port, direct method
/// invocation over HTTPS on another, the module twin, and switches to make it
/// refuse, disappear, drop connections or hold acknowledgements.
pub(crate) struct FakeEdgeHub {
    pub(crate) workload: FakeWorkload,
    mqtt_port: u16,
    https_port: u16,
    state: Arc<Mutex<HubState>>,
    changed: Arc<Notify>,
    tasks: Vec<JoinHandle<()>>,
}

impl FakeEdgeHub {
    pub(crate) async fn start() -> Self {
        let pki = TestPki::new("localhost");
        let workload = FakeWorkload::start(MODULE_KEY.to_vec(), pki.ca_pem.clone());
        let state = Arc::new(Mutex::new(HubState {
            available: true,
            refusals: VecDeque::new(),
            hold_acks: false,
            held: Vec::new(),
            desired: json!({ "$version": 1 }),
            reported: json!({ "$version": 1 }),
            connects: Vec::new(),
            graceful_disconnects: 0,
            subscriptions: Vec::new(),
            events: Vec::new(),
            input_acks: Vec::new(),
            awaiting_ack: VecDeque::new(),
            ack_errors: Vec::new(),
            method_responses: HashMap::new(),
            invocations: Vec::new(),
            connection: None,
            next_packet_id: 0,
            next_request_id: 0,
        }));
        let changed = Arc::new(Notify::new());
        let acceptor = pki.acceptor();
        let key = workload.key();

        let mqtt = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let https = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mqtt_port = mqtt.local_addr().unwrap().port();
        let https_port = https.local_addr().unwrap().port();

        let hub = Hub {
            state: Arc::clone(&state),
            changed: Arc::clone(&changed),
            key: key.into(),
        };
        let mqtt_task = {
            let (hub, acceptor) = (hub.clone(), acceptor.clone());
            tokio::spawn(async move {
                while let Ok((tcp, _)) = mqtt.accept().await {
                    if !lock(&hub.state).available {
                        // Gone: the module sees the connection reset during the TLS handshake.
                        drop(tcp);
                        continue;
                    }
                    let (hub, acceptor) = (hub.clone(), acceptor.clone());
                    tokio::spawn(async move {
                        if let Ok(stream) = acceptor.accept(tcp).await {
                            hub.serve_mqtt(stream).await;
                        }
                    });
                }
            })
        };
        let https_task = tokio::spawn(async move {
            while let Ok((tcp, _)) = https.accept().await {
                let (hub, acceptor) = (hub.clone(), acceptor.clone());
                tokio::spawn(async move {
                    if let Ok(stream) = acceptor.accept(tcp).await {
                        hub.serve_invocation(stream).await;
                    }
                });
            }
        });

        Self {
            workload,
            mqtt_port,
            https_port,
            state,
            changed,
            tasks: vec![mqtt_task, https_task],
        }
    }

    /// Options pointing at this hub, with reconnect delays short enough for tests.
    pub(crate) fn options(&self) -> ClientOptions {
        ClientOptions {
            gateway_port: self.mqtt_port,
            method_port: self.https_port,
            reconnect: ReconnectPolicy {
                initial_delay: Duration::from_millis(20),
                max_delay: Duration::from_millis(200),
            },
            connect_timeout: Duration::from_secs(5),
            operation_timeout: Duration::from_secs(5),
            ..ClientOptions::default()
        }
    }

    pub(crate) fn environment(&self) -> EdgeEnvironment {
        self.workload.environment("localhost")
    }

    pub(crate) fn client(&self) -> ModuleClient {
        self.client_with(self.options())
    }

    pub(crate) fn client_with(&self, options: ClientOptions) -> ModuleClient {
        ModuleClient::new(self.environment(), options).unwrap()
    }

    // Switches -----------------------------------------------------------

    /// Accepts (true) or resets (false) new connections.
    pub(crate) fn set_available(&self, available: bool) {
        lock(&self.state).available = available;
    }

    /// Answers the next CONNECT with `code`.
    pub(crate) fn refuse_next(&self, code: ConnectReturnCode) {
        lock(&self.state).refusals.push_back(code);
    }

    /// Stops acknowledging messages until [`release_acks`](Self::release_acks).
    pub(crate) fn hold_acks(&self) {
        lock(&self.state).hold_acks = true;
    }

    pub(crate) fn release_acks(&self) {
        let mut state = lock(&self.state);
        state.hold_acks = false;
        let held = std::mem::take(&mut state.held);
        if let Some(connection) = &state.connection {
            for packet_id in held {
                let _ = connection.send(Control::Send(Packet::PubAck(packet_id)));
            }
        }
    }

    /// Stops reading and writing the current connection but keeps it open, as
    /// a hung edgeHub would.
    pub(crate) fn freeze(&self) {
        if let Some(connection) = &lock(&self.state).connection {
            let _ = connection.send(Control::Freeze);
        }
    }

    /// Drops the current connection without DISCONNECT, as a restart or a
    /// network failure would.
    pub(crate) fn drop_connection(&self) {
        if let Some(connection) = lock(&self.state).connection.take() {
            let _ = connection.send(Control::Close);
        }
    }

    // Traffic from the hub ----------------------------------------------

    /// Routes a message to one of the module's inputs (QoS 1). Returns its packet id.
    pub(crate) fn send_input(
        &self,
        input: &str,
        properties: &[(&str, &str)],
        payload: &[u8],
    ) -> u16 {
        let bag = properties
            .iter()
            .map(|(k, v)| {
                format!(
                    "{}={}",
                    utf8_percent_encode(k, NON_ALPHANUMERIC),
                    utf8_percent_encode(v, NON_ALPHANUMERIC)
                )
            })
            .collect::<Vec<_>>()
            .join("&");
        let mut state = lock(&self.state);
        state.next_packet_id = state.next_packet_id.wrapping_add(1).max(1);
        let packet_id = state.next_packet_id;
        let topic = format!("devices/{DEVICE}/modules/{MODULE}/inputs/{input}/{bag}");
        let publish = Publish {
            topic,
            payload: Bytes::copy_from_slice(payload),
            qos: QoS::AtLeastOnce,
            packet_id,
            dup: false,
        };
        state
            .connection
            .as_ref()
            .expect("no connection to send the input on")
            .send(Control::Send(Packet::Publish(publish)))
            .unwrap();
        packet_id
    }

    /// Applies a desired properties patch and pushes it to the module when
    /// connected. Returns the new version.
    pub(crate) fn update_desired(&self, patch: &Value) -> i64 {
        self.change_desired(patch, true)
    }

    /// Applies a patch without notifying the module, as a patch lost while
    /// the module was disconnected.
    pub(crate) fn update_desired_silently(&self, patch: &Value) -> i64 {
        self.change_desired(patch, false)
    }

    fn change_desired(&self, patch: &Value, push: bool) -> i64 {
        let mut state = lock(&self.state);
        merge(&mut state.desired, patch);
        let version = state.desired["$version"].as_i64().unwrap() + 1;
        state.desired["$version"] = json!(version);
        if push {
            if let Some(connection) = &state.connection {
                let mut body = patch.clone();
                body["$version"] = json!(version);
                let publish = Publish {
                    topic: format!("$iothub/twin/PATCH/properties/desired/?$version={version}"),
                    payload: Bytes::from(body.to_string()),
                    qos: QoS::AtMostOnce,
                    packet_id: 0,
                    dup: false,
                };
                let _ = connection.send(Control::Send(Packet::Publish(publish)));
            }
        }
        version
    }

    /// Calls a direct method on the module and waits for its answer.
    pub(crate) async fn call_method(&self, name: &str, payload: &Value) -> (u16, Value) {
        let request_id = {
            let mut state = lock(&self.state);
            state.next_request_id += 1;
            let request_id = state.next_request_id.to_string();
            let publish = Publish {
                topic: format!("$iothub/methods/POST/{name}/?$rid={request_id}"),
                payload: Bytes::from(payload.to_string()),
                qos: QoS::AtMostOnce,
                packet_id: 0,
                dup: false,
            };
            state
                .connection
                .as_ref()
                .expect("no connection to call on")
                .send(Control::Send(Packet::Publish(publish)))
                .unwrap();
            request_id
        };
        let (status, body) = self
            .wait_for("a method response", |state| {
                state.method_responses.get(&request_id).cloned()
            })
            .await;
        (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
    }

    // Observations ----------------------------------------------------------

    pub(crate) fn connects(&self) -> Vec<ConnectRecord> {
        lock(&self.state).connects.clone()
    }

    pub(crate) fn events(&self) -> Vec<Event> {
        lock(&self.state).events.clone()
    }

    pub(crate) fn input_acks(&self) -> Vec<u16> {
        lock(&self.state).input_acks.clone()
    }

    pub(crate) fn subscriptions(&self) -> Vec<Vec<String>> {
        lock(&self.state).subscriptions.clone()
    }

    pub(crate) fn reported(&self) -> Value {
        lock(&self.state).reported.clone()
    }

    pub(crate) fn graceful_disconnects(&self) -> usize {
        lock(&self.state).graceful_disconnects
    }

    pub(crate) fn invocations(&self) -> Vec<InvocationRecord> {
        lock(&self.state).invocations.clone()
    }

    pub(crate) async fn wait_connects(&self, count: usize) -> Vec<ConnectRecord> {
        self.wait_for("connections", |state| {
            (state.connects.len() >= count).then(|| state.connects.clone())
        })
        .await
    }

    pub(crate) async fn wait_events(&self, count: usize) -> Vec<Event> {
        self.wait_for("events", |state| {
            (state.events.len() >= count).then(|| state.events.clone())
        })
        .await
    }

    pub(crate) async fn wait_input_acks(&self, count: usize) -> Vec<u16> {
        self.wait_for("input acknowledgements", |state| {
            (state.input_acks.len() >= count).then(|| state.input_acks.clone())
        })
        .await
    }

    pub(crate) async fn wait_subscriptions(&self, count: usize) -> Vec<Vec<String>> {
        self.wait_for("subscriptions", |state| {
            (state.subscriptions.len() >= count).then(|| state.subscriptions.clone())
        })
        .await
    }

    /// Waits until `check` returns a value, re-checking on every state change.
    async fn wait_for<T>(&self, what: &str, check: impl Fn(&HubState) -> Option<T>) -> T {
        let deadline = tokio::time::Instant::now() + WAIT;
        loop {
            // Register before checking, so a change between the two is not missed.
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(value) = check(&lock(&self.state)) {
                return value;
            }
            assert!(
                tokio::time::timeout_at(deadline, notified).await.is_ok(),
                "timed out waiting for {what}"
            );
        }
    }
}

impl Drop for FakeEdgeHub {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
        self.drop_connection();
        if !std::thread::panicking() {
            let errors = lock(&self.state).ack_errors.clone();
            assert!(
                errors.is_empty(),
                "the module acknowledged out of order: {errors:?}"
            );
        }
    }
}

#[derive(Clone)]
struct Hub {
    state: Arc<Mutex<HubState>>,
    changed: Arc<Notify>,
    key: Arc<[u8]>,
}

impl Hub {
    fn update<T>(&self, change: impl FnOnce(&mut HubState) -> T) -> T {
        let value = change(&mut lock(&self.state));
        self.changed.notify_waiters();
        value
    }

    /// Prepares a packet for the wire as edgeHub's MQTT gateway does. Every
    /// subscription is granted QoS 1, so every publish leaves at QoS 1 with
    /// its own packet id and waits for a PUBACK, inputs and twin, desired
    /// and method publishes alike.
    fn outgoing(&self, packet: Packet) -> Packet {
        let Packet::Publish(mut publish) = packet else {
            return packet;
        };
        self.update(|state| {
            if publish.qos == QoS::AtMostOnce {
                state.next_packet_id = state.next_packet_id.wrapping_add(1).max(1);
                publish.qos = QoS::AtLeastOnce;
                publish.packet_id = state.next_packet_id;
            }
            let input = publish
                .topic
                .starts_with(&format!("devices/{DEVICE}/modules/{MODULE}/inputs/"));
            state.awaiting_ack.push_back((publish.packet_id, input));
        });
        Packet::Publish(publish)
    }

    async fn serve_mqtt<S: AsyncRead + AsyncWrite + Unpin>(&self, stream: S) {
        let (mut reader, mut writer) = tokio::io::split(stream);
        let mut buf = BytesMut::new();
        let Some(Packet::Connect(connect)) = read_packet(&mut reader, &mut buf).await else {
            return;
        };

        let record = self.check_connect(&connect);
        let refusal = self.update(|state| {
            let refusal = state.refusals.pop_front();
            state.connects.push(record.clone());
            refusal
        });
        let code = match (refusal, &record.token) {
            (Some(code), _) => code,
            (None, Err(_)) => ConnectReturnCode::BadUserNameOrPassword,
            (None, Ok(_)) if record.client_id != format!("{DEVICE}/{MODULE}") => {
                ConnectReturnCode::IdentifierRejected
            }
            (None, Ok(_)) => ConnectReturnCode::Accepted,
        };
        let mut out = BytesMut::new();
        codec::encode(
            &Packet::ConnAck(ConnAck {
                session_present: false,
                code,
            }),
            &mut out,
        )
        .unwrap();
        if writer.write_all(&out).await.is_err() || code != ConnectReturnCode::Accepted {
            return;
        }

        let (control, mut controls) = mpsc::unbounded_channel();
        self.update(|state| {
            if let Some(previous) = state.connection.replace(control.clone()) {
                let _ = previous.send(Control::Close);
            }
        });

        loop {
            tokio::select! {
                packet = read_packet(&mut reader, &mut buf) => {
                    let Some(packet) = packet else { break };
                    if matches!(packet, Packet::Disconnect) {
                        self.update(|state| state.graceful_disconnects += 1);
                        break;
                    }
                    for reply in self.handle(packet) {
                        let mut out = BytesMut::new();
                        codec::encode(&self.outgoing(reply), &mut out).unwrap();
                        if writer.write_all(&out).await.is_err() {
                            break;
                        }
                    }
                }
                control = controls.recv() => {
                    if matches!(control, Some(Control::Freeze)) {
                        std::future::pending::<()>().await;
                    }
                    let Some(Control::Send(packet)) = control else { break };
                    let mut out = BytesMut::new();
                    codec::encode(&self.outgoing(packet), &mut out).unwrap();
                    if writer.write_all(&out).await.is_err() {
                        break;
                    }
                }
            }
        }
        self.update(|state| {
            if state
                .connection
                .as_ref()
                .is_some_and(|current| current.same_channel(&control))
            {
                state.connection = None;
            }
            // Acknowledgements held for this connection die with it, and so
            // do the publishes waiting for the module's.
            state.held.clear();
            state.awaiting_ack.clear();
        });
    }

    fn check_connect(&self, connect: &Connect) -> ConnectRecord {
        let username = connect.username.clone().unwrap_or_default();
        let token =
            if username.starts_with(&format!("{HUB}/{DEVICE}/{MODULE}/?api-version=2020-09-30")) {
                let password = connect
                    .password
                    .as_deref()
                    .map(String::from_utf8_lossy)
                    .unwrap_or_default();
                verify_token(&password, &self.key)
            } else {
                Err(format!("unexpected username {username:?}"))
            };
        ConnectRecord {
            client_id: connect.client_id.clone(),
            username,
            clean_session: connect.clean_session,
            keep_alive_secs: connect.keep_alive_secs,
            token,
        }
    }

    /// Handles one packet from the module; returns the packets to answer with.
    fn handle(&self, packet: Packet) -> Vec<Packet> {
        match packet {
            Packet::PingReq => vec![Packet::PingResp],
            Packet::Subscribe(subscribe) => {
                let filters: Vec<String> = subscribe
                    .filters
                    .into_iter()
                    .map(|(filter, _)| filter)
                    .collect();
                let granted = vec![Some(QoS::AtLeastOnce); filters.len()];
                self.update(|state| state.subscriptions.push(filters));
                vec![Packet::SubAck(SubAck {
                    packet_id: subscribe.packet_id,
                    granted,
                })]
            }
            // edgeHub's MQTT gateway pairs each PUBACK with the oldest
            // publish still waiting for one, and ignores it otherwise.
            Packet::PubAck(packet_id) => {
                self.update(|state| match state.awaiting_ack.front() {
                    Some(&(expected, input)) if expected == packet_id => {
                        state.awaiting_ack.pop_front();
                        if input {
                            state.input_acks.push(packet_id);
                        }
                    }
                    expected => state.ack_errors.push(format!(
                        "PUBACK {packet_id} while {:?} was expected",
                        expected.map(|(id, _)| id)
                    )),
                });
                Vec::new()
            }
            Packet::Publish(publish) => self.handle_publish(publish),
            other => panic!("edgeHub does not expect {other:?} from a module"),
        }
    }

    fn handle_publish(&self, publish: Publish) -> Vec<Packet> {
        let topic = publish.topic.as_str();
        if topic.starts_with(&format!(
            "devices/{DEVICE}/modules/{MODULE}/messages/events/"
        )) {
            assert_eq!(
                publish.qos,
                QoS::AtLeastOnce,
                "telemetry must be sent at QoS 1"
            );
            let packet_id = publish.packet_id;
            let event = Event {
                topic: publish.topic,
                payload: publish.payload,
                packet_id,
                dup: publish.dup,
            };
            let hold = self.update(|state| {
                state.events.push(event);
                if state.hold_acks {
                    state.held.push(packet_id);
                }
                state.hold_acks
            });
            return if hold {
                Vec::new()
            } else {
                vec![Packet::PubAck(packet_id)]
            };
        }
        if let Some(query) = topic.strip_prefix("$iothub/twin/GET/?") {
            let request_id = query_value(query, "$rid");
            let body = self
                .update(|state| json!({ "desired": state.desired, "reported": state.reported }));
            return vec![publish_qos0(
                format!("$iothub/twin/res/200/?$rid={request_id}"),
                body.to_string(),
            )];
        }
        if let Some(query) = topic.strip_prefix("$iothub/twin/PATCH/properties/reported/?") {
            let request_id = query_value(query, "$rid");
            let Ok(patch) = serde_json::from_slice::<Value>(&publish.payload) else {
                return vec![publish_qos0(
                    format!("$iothub/twin/res/400/?$rid={request_id}"),
                    String::new(),
                )];
            };
            self.update(|state| {
                merge(&mut state.reported, &patch);
                let version = state.reported["$version"].as_i64().unwrap_or(0) + 1;
                state.reported["$version"] = json!(version);
            });
            // edgeHub answers 204 without $version, unlike IoT Hub.
            return vec![publish_qos0(
                format!("$iothub/twin/res/204/?$rid={request_id}"),
                String::new(),
            )];
        }
        if let Some(rest) = topic.strip_prefix("$iothub/methods/res/") {
            let (status, query) = rest.split_once("/?").unwrap();
            let request_id = query_value(query, "$rid");
            let status = status.parse().unwrap();
            self.update(|state| {
                state
                    .method_responses
                    .insert(request_id, (status, publish.payload))
            });
            return Vec::new();
        }
        panic!("unexpected publish topic {topic}");
    }

    async fn serve_invocation<S: AsyncRead + AsyncWrite + Unpin>(&self, mut stream: S) {
        let Some(request) = read_http_request(&mut stream).await else {
            return;
        };
        let body: Value = serde_json::from_slice(&request.body).unwrap_or(Value::Null);
        let caller = request.header("x-ms-edge-moduleid").map(str::to_owned);
        self.update(|state| {
            state.invocations.push(InvocationRecord {
                path: request.path.clone(),
                caller: caller.clone(),
                body: body.clone(),
            });
        });
        let token = request.header("authorization").map_or_else(
            || Err("no token".into()),
            |token| verify_token(token, &self.key),
        );
        let (status, answer) = if request.method != "POST" {
            (405, json!({ "message": "method not allowed" }))
        } else if token.is_err() || caller.as_deref() != Some(&format!("{DEVICE}/{MODULE}")) {
            (401, json!({ "message": "Unauthorized" }))
        } else if request.path
            == format!("/twins/{DEVICE}/modules/echo/methods?api-version=2020-09-30")
        {
            (
                200,
                json!({ "status": 200, "payload": { "method": body["methodName"], "echo": body["payload"] } }),
            )
        } else {
            (404, json!({ "message": "Device or module not found" }))
        };
        write_http_response(&mut stream, status, &answer).await;
    }
}

fn publish_qos0(topic: String, payload: String) -> Packet {
    Packet::Publish(Publish {
        topic,
        payload: Bytes::from(payload),
        qos: QoS::AtMostOnce,
        packet_id: 0,
        dup: false,
    })
}

async fn read_packet<R: AsyncRead + Unpin>(reader: &mut R, buf: &mut BytesMut) -> Option<Packet> {
    loop {
        if let Some(packet) =
            codec::decode(buf, 1024 * 1024).expect("module sent a malformed packet")
        {
            return Some(packet);
        }
        if reader.read_buf(buf).await.ok()? == 0 {
            return None;
        }
    }
}

/// Checks a module SAS token the way IoT Hub does: resource, expiry and
/// signature over `{sr}\n{se}` with the module key. Returns the expiry.
fn verify_token(token: &str, key: &[u8]) -> Result<u64, String> {
    let fields = token
        .strip_prefix("SharedAccessSignature ")
        .ok_or("missing SharedAccessSignature scheme")?;
    let (mut sr, mut sig, mut se) = (None, None, None);
    for pair in fields.split('&') {
        match pair.split_once('=').ok_or("malformed token field")? {
            ("sr", value) => sr = Some(value),
            ("sig", value) => sig = Some(value),
            ("se", value) => se = Some(value),
            (other, _) => return Err(format!("unexpected token field {other}")),
        }
    }
    let (sr, sig, se) = (sr.ok_or("no sr")?, sig.ok_or("no sig")?, se.ok_or("no se")?);
    let resource = percent_decode_str(sr).decode_utf8_lossy();
    if resource != format!("{HUB}/devices/{DEVICE}/modules/{MODULE}") {
        return Err(format!("token is for {resource}"));
    }
    let expiry: u64 = se.parse().map_err(|_| "se is not a number")?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    if expiry <= now {
        return Err("token expired".into());
    }
    let signature = percent_decode_str(sig).decode_utf8_lossy();
    if signature != hmac_base64(key, format!("{sr}\n{se}").as_bytes()) {
        return Err("signature does not match".into());
    }
    Ok(expiry)
}

fn hmac_base64(key: &[u8], data: &[u8]) -> String {
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, key);
    STANDARD.encode(ring::hmac::sign(&key, data).as_ref())
}

/// JSON merge patch (RFC 7396), as the twin applies it: `null` removes.
fn merge(target: &mut Value, patch: &Value) {
    let (Some(target), Some(patch)) = (target.as_object_mut(), patch.as_object()) else {
        return;
    };
    for (key, value) in patch {
        if value.is_null() {
            target.remove(key);
        } else if value.is_object() && target.get(key).is_some_and(Value::is_object) {
            merge(target.get_mut(key).unwrap(), value);
        } else {
            target.insert(key.clone(), value.clone());
        }
    }
}

fn query_value(query: &str, key: &str) -> String {
    query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find_map(|(k, v)| (k == key).then(|| v.to_owned()))
        .unwrap_or_default()
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

// ---------------------------------------------------------------------------
// Minimal HTTP/1.1, one request per connection
// ---------------------------------------------------------------------------

struct HttpRequest {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl HttpRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

async fn read_http_request<S: AsyncRead + Unpin>(stream: &mut S) -> Option<HttpRequest> {
    let mut data = Vec::new();
    let head_end = loop {
        if let Some(position) = data.windows(4).position(|window| window == b"\r\n\r\n") {
            break position;
        }
        let mut chunk = [0u8; 4096];
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        data.extend_from_slice(&chunk[..read]);
    };
    let head = String::from_utf8_lossy(&data[..head_end]).into_owned();
    let mut lines = head.split("\r\n");
    let mut request_line = lines.next()?.split(' ');
    let (method, path) = (
        request_line.next()?.to_owned(),
        request_line.next()?.to_owned(),
    );
    let headers: Vec<(String, String)> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(key, value)| (key.trim().to_owned(), value.trim().to_owned()))
        .collect();
    let length = headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = data[head_end + 4..].to_vec();
    while body.len() < length {
        let mut chunk = vec![0u8; length - body.len()];
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        body.extend_from_slice(&chunk[..read]);
    }
    Some(HttpRequest {
        method,
        path,
        headers,
        body,
    })
}

async fn write_http_response<S: AsyncWrite + Unpin>(stream: &mut S, status: u16, body: &Value) {
    let body = body.to_string();
    let response = format!(
        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}
