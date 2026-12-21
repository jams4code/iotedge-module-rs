//! The connection task.
//!
//! One task per client owns the MQTT connection to edgeHub. It reads and
//! writes from a single `select!` loop with bounded buffers, so a slow writer
//! never stops it from reading and the reverse. Client handles talk to it
//! through [`Command`]s; results go back through oneshot channels.
//!
//! Lifecycle:
//!
//! 1. Connect: fetch the trust bundle, sign a token through the workload API,
//!    open TLS to the gateway, send CONNECT with `CleanSession = 0` (as the
//!    Microsoft SDKs do).
//! 2. Serve: subscribe to the enabled features, re-send unacknowledged
//!    publishes with their original packet ids (MQTT 3.1.1, section 4.4),
//!    read the twin when desired properties are followed, then move queued
//!    work onto the wire within the in-flight limit.
//! 3. On loss, wait with backoff and jitter, then go back to 1. Queued and
//!    unacknowledged messages stay in memory, inside the configured limits.
//! 4. Before the token expires, drain in-flight messages briefly, disconnect
//!    and reconnect with a fresh token. MQTT 3.1.1 cannot re-authenticate a
//!    live connection, and edgeHub drops connections whose token expired.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;
use tokio_rustls::client::TlsStream;

use crate::backoff::Backoff;
use crate::capacity::{Capacity, Reservation, ReserveError};
use crate::client::{
    ClientOptions, ConnectionState, MAX_MESSAGE_SIZE, OutputMessage, ShutdownReport,
};
use crate::config::EdgeEnvironment;
use crate::input::InputMessage;
use crate::message::Message;
use crate::method::MethodCall;
use crate::mqtt::codec::{
    self, ConnAck, Connect, ConnectReturnCode, Packet, Publish, QoS, Subscribe,
};
use crate::mqtt::topic::{self, Inbound, Topics};
use crate::twin::{DesiredUpdate, UpdateKind};
use crate::workload::WorkloadClient;
use crate::{ConnectRefusal, Error, Result, sas, tls};

/// IoT Hub MQTT API version announced in the CONNECT username.
const MQTT_API_VERSION: &str = "2020-09-30";
/// Largest packet accepted from edgeHub. A 256 KB message with its property
/// bag, a 128 KB method payload or a twin document all fit.
const MAX_INBOUND_PACKET: usize = 512 * 1024;
/// Queued work stops moving onto the wire while this much is unwritten.
const WRITE_HIGH_WATER: usize = 256 * 1024;
/// Granularity of deadline checks.
const TICK: Duration = Duration::from_millis(250);
/// How long a token renewal waits for in-flight acknowledgements.
const RENEWAL_DRAIN: Duration = Duration::from_secs(5);
/// How long a clean close waits for edgeHub to take the last bytes.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(1);
/// Share of the token lifetime after which it is renewed (C SDK: 80%).
const RENEW_AT_FRACTION: f64 = 0.8;

type Tls = TlsStream<TcpStream>;

/// Query values are escaped like .NET's `Uri.EscapeDataString`, which the
/// C# SDK uses: everything except RFC 3986 unreserved characters.
const UNRESERVED: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

/// Requests from client handles to the connection task.
pub(crate) enum Command {
    Send(Box<Outbound>),
    Twin(TwinRequest),
    MethodResponse {
        epoch: u64,
        request_id: String,
        status: i32,
        payload: Bytes,
    },
    AckInput {
        epoch: u64,
        packet_id: u16,
    },
    EnableInputs(mpsc::UnboundedSender<InputMessage>),
    EnableMethods(mpsc::Sender<MethodCall>),
    EnableDesired(mpsc::Sender<DesiredUpdate>),
    Shutdown {
        deadline: Instant,
        reply: oneshot::Sender<ShutdownReport>,
    },
}

/// A message accepted for an output, waiting for edgeHub's acknowledgement.
pub(crate) struct Outbound {
    pub(crate) output: String,
    pub(crate) topic: String,
    pub(crate) message: Message,
    /// Queue space held until edgeHub acknowledges the message or the send
    /// fails; dropping it releases the space.
    #[allow(dead_code, reason = "held for its Drop, never read")]
    pub(crate) reservation: Reservation,
    pub(crate) deadline: Option<Instant>,
    pub(crate) done: oneshot::Sender<Result<()>>,
}

pub(crate) enum TwinOp {
    Get,
    PatchReported(Bytes),
}

pub(crate) struct TwinRequest {
    pub(crate) op: TwinOp,
    pub(crate) deadline: Instant,
    pub(crate) done: oneshot::Sender<Result<TwinResponse>>,
}

#[derive(Debug)]
pub(crate) struct TwinResponse {
    pub(crate) status: u16,
    pub(crate) version: Option<i64>,
    pub(crate) body: Bytes,
}

/// Counters behind `ModuleClient::stats`.
#[derive(Debug, Default)]
pub(crate) struct Counters {
    pub(crate) connects: AtomicU64,
    pub(crate) acknowledged: AtomicU64,
    pub(crate) retransmitted: AtomicU64,
    pub(crate) timed_out: AtomicU64,
    pub(crate) inputs_received: AtomicU64,
}

/// Opens authenticated connections. Owns everything it needs so a connection
/// attempt can run while the task keeps accepting commands.
pub(crate) struct Connector {
    pub(crate) env: Arc<EdgeEnvironment>,
    pub(crate) workload: WorkloadClient,
    pub(crate) options: ClientOptions,
}

/// Everything the task needs that does not change between connections.
pub(crate) struct SessionContext {
    pub(crate) connector: Arc<Connector>,
    pub(crate) topics: Topics,
    pub(crate) send_capacity: Capacity,
    pub(crate) input_capacity: Capacity,
    pub(crate) counters: Arc<Counters>,
    pub(crate) state: watch::Sender<ConnectionState>,
    pub(crate) commands_tx: mpsc::WeakUnboundedSender<Command>,
}

/// Why a connection ended.
#[derive(Debug)]
enum Ended {
    Lost(String),
    RenewToken,
    Closed,
}

struct Established {
    stream: Tls,
    leftover: BytesMut,
    renew_at: Instant,
}

struct TwinEntry {
    request: TwinRequest,
    request_id: String,
    /// A read issued by the task to reconcile desired properties.
    reconcile: bool,
}

struct InFlight {
    outbound: Outbound,
    packet_id: u16,
}

struct StalledInput {
    input_name: String,
    message: Message,
    packet_id: u16,
    qos: QoS,
}

impl StalledInput {
    /// Bytes charged against the input limit. edgeHub caps messages at
    /// 256 KB and the limit is at least that, so a reservation always fits.
    fn charge(&self) -> usize {
        self.message.payload.len().min(MAX_MESSAGE_SIZE)
    }
}

pub(crate) struct Session {
    cx: SessionContext,
    commands: mpsc::UnboundedReceiver<Command>,

    /// Accepted messages not written yet, oldest first.
    queued: VecDeque<Outbound>,
    /// Written messages waiting for PUBACK, by send order. Kept across
    /// reconnects and re-sent with their packet id and the DUP flag.
    in_flight: BTreeMap<u64, InFlight>,
    packet_index: HashMap<u16, u64>,
    next_seq: u64,
    next_packet_id: u16,

    twin_queued: VecDeque<TwinEntry>,
    twin_waiting: HashMap<String, TwinEntry>,
    next_request_id: u64,
    /// Method responses waiting to be written. Dropped when a connection
    /// ends: the call they answer belonged to that connection.
    method_responses: VecDeque<(String, Bytes)>,

    inputs: Option<mpsc::UnboundedSender<InputMessage>>,
    methods: Option<mpsc::Sender<MethodCall>>,
    desired: Option<mpsc::Sender<DesiredUpdate>>,
    desired_version: Option<i64>,
    desired_resync: bool,
    /// Filters of features enabled while connected, not subscribed yet.
    new_filters: Vec<String>,
    subscribe_ids: Vec<u16>,

    /// Connection number. Input acknowledgements from earlier connections are void.
    epoch: u64,
    ready: bool,
    /// Inbound QoS 1 packet ids in arrival order and whether they can be
    /// acknowledged: inputs once the application is done with them, every
    /// other publish on receipt. PUBACKs go out in this order (MQTT 3.1.1,
    /// 4.6), and edgeHub's MQTT gateway relies on it.
    inbound_acks: VecDeque<(u16, bool)>,
    acks_dirty: bool,
    /// An input waiting for capacity. Reading pauses until it is delivered.
    stalled_input: Option<StalledInput>,

    shutdown: Option<(Instant, oneshot::Sender<ShutdownReport>)>,
}

impl Session {
    pub(crate) fn new(cx: SessionContext, commands: mpsc::UnboundedReceiver<Command>) -> Self {
        Self {
            cx,
            commands,
            queued: VecDeque::new(),
            in_flight: BTreeMap::new(),
            packet_index: HashMap::new(),
            next_seq: 0,
            next_packet_id: 0,
            twin_queued: VecDeque::new(),
            twin_waiting: HashMap::new(),
            next_request_id: 0,
            method_responses: VecDeque::new(),
            inputs: None,
            methods: None,
            desired: None,
            desired_version: None,
            desired_resync: false,
            new_filters: Vec::new(),
            subscribe_ids: Vec::new(),
            epoch: 0,
            ready: false,
            inbound_acks: VecDeque::new(),
            acks_dirty: false,
            stalled_input: None,
            shutdown: None,
        }
    }

    fn options(&self) -> &ClientOptions {
        &self.cx.connector.options
    }

    pub(crate) async fn run(mut self) {
        let mut backoff = Backoff::new(self.options().reconnect);
        let mut delay = Duration::ZERO;
        while self.wait_disconnected(delay).await {
            self.cx.state.send_replace(ConnectionState::Connecting);
            let attempt = Arc::clone(&self.cx.connector).connect();
            tokio::pin!(attempt);
            let mut next_tick = Instant::now() + TICK;
            let outcome = loop {
                tokio::select! {
                    result = &mut attempt => break Some(result),
                    command = self.commands.recv() => {
                        if !self.accept(command) { break None; }
                    }
                    () = tokio::time::sleep_until(next_tick) => {
                        next_tick = Instant::now() + TICK;
                        self.expire_deadlines();
                        if self.should_stop() { break None; }
                    }
                }
            };
            let Some(outcome) = outcome else { break };
            match outcome {
                Ok(established) => {
                    backoff.reset();
                    self.cx.counters.connects.fetch_add(1, Ordering::Relaxed);
                    let ended = self.serve(established).await;
                    self.end_connection();
                    match ended {
                        Ended::Closed => break,
                        Ended::RenewToken => {
                            tracing::debug!("reconnecting with a renewed token");
                            delay = Duration::ZERO;
                        }
                        Ended::Lost(reason) => {
                            delay = backoff.next_delay();
                            tracing::warn!(%reason, retry_in = ?delay, "connection to edgeHub lost");
                            self.cx.state.send_replace(ConnectionState::Disconnected {
                                reason,
                                retry_in: delay,
                            });
                        }
                    }
                }
                Err(error) => {
                    delay = backoff.next_delay();
                    tracing::warn!(%error, retry_in = ?delay, attempt = backoff.attempts(), "cannot connect to edgeHub");
                    self.cx.state.send_replace(ConnectionState::Disconnected {
                        reason: error.to_string(),
                        retry_in: delay,
                    });
                }
            }
        }
        self.finish();
    }

    /// Waits out a reconnect delay while accepting commands. Returns false
    /// when the task must stop.
    async fn wait_disconnected(&mut self, delay: Duration) -> bool {
        let until = Instant::now() + delay;
        loop {
            if self.should_stop() {
                return false;
            }
            if Instant::now() >= until {
                return true;
            }
            tokio::select! {
                () = tokio::time::sleep_until(until.min(Instant::now() + TICK)) => self.expire_deadlines(),
                command = self.commands.recv() => {
                    if !self.accept(command) { return false; }
                }
            }
        }
    }

    /// Serves one established connection until it ends.
    async fn serve(&mut self, established: Established) -> Ended {
        self.epoch += 1;
        self.ready = false;
        self.new_filters.clear();
        self.subscribe_ids.clear();
        let (mut reader, mut writer) = tokio::io::split(established.stream);
        let mut read_buf = established.leftover;
        let mut write_buf = BytesMut::with_capacity(16 * 1024);

        // Subscribe first; queued work waits for the SUBACK so that twin
        // responses and inputs have somewhere to arrive.
        let filters = self.filters();
        self.subscribe(filters, &mut write_buf);

        let keep_alive = self.options().keep_alive;
        let mut next_ping = Instant::now() + keep_alive;
        let mut next_tick = Instant::now() + TICK;
        let mut awaiting_ping = false;
        let mut flushed = true;
        let mut draining_since: Option<Instant> = None;

        loop {
            self.write_control(&mut write_buf);
            if self.ready {
                if self.desired_resync {
                    self.desired_resync = false;
                    self.queue_reconcile();
                }
                self.pump(&mut write_buf, draining_since.is_none());
            }
            if let Some(since) = draining_since {
                if self.in_flight.is_empty() || since.elapsed() >= RENEWAL_DRAIN {
                    return close_gracefully(&mut writer, write_buf, Ended::RenewToken).await;
                }
            }
            if self.shutdown.is_some() && (self.nothing_pending() || self.shutdown_due()) {
                return close_gracefully(&mut writer, write_buf, Ended::Closed).await;
            }

            let reading = self.stalled_input.is_none();
            let stalled_size = self.stalled_input.as_ref().map_or(0, StalledInput::charge);
            let input_capacity = self.cx.input_capacity.clone();
            tokio::select! {
                biased;

                // One branch writes, then flushes once the buffer is empty.
                // Both steps are cancel-safe: `write_buf` only advances the
                // buffer by what was written.
                result = async {
                    if write_buf.is_empty() {
                        writer.flush().await.map(|()| true)
                    } else {
                        writer.write_buf(&mut write_buf).await.map(|_| false)
                    }
                }, if !write_buf.is_empty() || !flushed => {
                    match result {
                        Ok(done) => flushed = done,
                        Err(error) => return Ended::Lost(format!("write to edgeHub failed: {error}")),
                    }
                }
                result = reader.read_buf(&mut read_buf), if reading => {
                    match result {
                        Ok(0) => return Ended::Lost("edgeHub closed the connection".into()),
                        Ok(_) => awaiting_ping = false,
                        Err(error) => return Ended::Lost(format!("read from edgeHub failed: {error}")),
                    }
                    if let Err(reason) = self.drain_packets(&mut read_buf, &mut write_buf) {
                        return Ended::Lost(reason);
                    }
                }
                reservation = input_capacity.reserve(stalled_size), if !reading => {
                    let stalled = self.stalled_input.take();
                    if let (Ok(reservation), Some(stalled)) = (reservation, stalled) {
                        self.deliver_input(stalled, reservation, &mut write_buf);
                    }
                    // Otherwise the client is shutting down: the input stays
                    // unacknowledged and edgeHub delivers it again later.
                    if let Err(reason) = self.drain_packets(&mut read_buf, &mut write_buf) {
                        return Ended::Lost(reason);
                    }
                }
                command = self.commands.recv() => {
                    if !self.accept(command) {
                        return close_gracefully(&mut writer, write_buf, Ended::Closed).await;
                    }
                }
                () = tokio::time::sleep_until(next_ping) => {
                    // While reads are paused a PINGRESP cannot be seen, so
                    // silence only means a dead connection while reading.
                    if awaiting_ping && reading {
                        return Ended::Lost(format!("edgeHub did not answer a PINGREQ within {keep_alive:?}"));
                    }
                    encode(&Packet::PingReq, &mut write_buf);
                    awaiting_ping = true;
                    next_ping = Instant::now() + keep_alive;
                }
                () = tokio::time::sleep_until(next_tick) => {
                    next_tick = Instant::now() + TICK;
                    self.expire_deadlines();
                    if draining_since.is_none() && Instant::now() >= established.renew_at {
                        tracing::debug!(in_flight = self.in_flight.len(), "token renewal due, draining");
                        draining_since = Some(Instant::now());
                    }
                }
            }
        }
    }

    /// Decodes and handles every complete packet in `read_buf`, stopping
    /// early when an input has to wait for capacity.
    fn drain_packets(
        &mut self,
        read_buf: &mut BytesMut,
        write_buf: &mut BytesMut,
    ) -> std::result::Result<(), String> {
        while self.stalled_input.is_none() {
            match codec::decode(read_buf, MAX_INBOUND_PACKET) {
                Ok(Some(packet)) => self.handle_packet(packet, write_buf)?,
                Ok(None) => break,
                Err(error) => return Err(format!("protocol error from edgeHub: {error}")),
            }
        }
        Ok(())
    }

    fn handle_packet(
        &mut self,
        packet: Packet,
        write_buf: &mut BytesMut,
    ) -> std::result::Result<(), String> {
        match packet {
            Packet::PubAck(packet_id) => {
                let entry = self
                    .packet_index
                    .remove(&packet_id)
                    .and_then(|seq| self.in_flight.remove(&seq));
                if let Some(entry) = entry {
                    self.cx
                        .counters
                        .acknowledged
                        .fetch_add(1, Ordering::Relaxed);
                    let _ = entry.outbound.done.send(Ok(()));
                }
            }
            Packet::SubAck(ack) => {
                let Some(position) = self
                    .subscribe_ids
                    .iter()
                    .position(|id| *id == ack.packet_id)
                else {
                    return Ok(());
                };
                self.subscribe_ids.swap_remove(position);
                if ack.granted.iter().any(Option::is_none) {
                    return Err("edgeHub refused a subscription".into());
                }
                if !self.ready {
                    self.on_ready(write_buf);
                }
            }
            Packet::PingResp => {}
            Packet::Publish(publish) => self.handle_publish(publish, write_buf),
            Packet::Disconnect => return Err("edgeHub sent DISCONNECT".into()),
            other => return Err(format!("unexpected packet from edgeHub: {other:?}")),
        }
        Ok(())
    }

    /// The first SUBACK of a connection: replay what the last connection left
    /// unfinished, then let queued work flow.
    fn on_ready(&mut self, write_buf: &mut BytesMut) {
        self.ready = true;
        for entry in self.in_flight.values() {
            self.cx
                .counters
                .retransmitted
                .fetch_add(1, Ordering::Relaxed);
            encode_publish(
                &entry.outbound.topic,
                entry.outbound.message.payload.clone(),
                QoS::AtLeastOnce,
                entry.packet_id,
                true,
                write_buf,
            );
        }
        // Requests the last connection never answered are asked again.
        // Reconciliation reads are dropped: a fresh one is queued below.
        self.twin_queued.retain(|entry| !entry.reconcile);
        let waiting: Vec<_> = self
            .twin_waiting
            .drain()
            .map(|(_, entry)| entry)
            .filter(|entry| !entry.reconcile)
            .collect();
        for entry in waiting.into_iter().rev() {
            self.twin_queued.push_front(entry);
        }
        if self.desired.is_some() {
            self.desired_resync = true;
        }
        self.cx.state.send_replace(ConnectionState::Connected);
        tracing::info!(
            epoch = self.epoch,
            replayed = self.in_flight.len(),
            "connected to edgeHub"
        );
    }

    fn handle_publish(&mut self, publish: Publish, write_buf: &mut BytesMut) {
        let inbound = self.cx.topics.classify(&publish.topic);
        // Every subscription asks for QoS 1, so edgeHub sends twin responses,
        // desired patches and method requests at QoS 1 too, and pairs each
        // PUBACK with the oldest publish still waiting for one. A missing
        // PUBACK here would make every later input's PUBACK settle the wrong
        // message. Inputs are acknowledged when the application is done.
        if !matches!(inbound, Inbound::Input { .. }) {
            self.ack_on_receipt(publish.qos, publish.packet_id, write_buf);
        }
        match inbound {
            Inbound::Input {
                input_name,
                mut message,
            } => {
                self.cx
                    .counters
                    .inputs_received
                    .fetch_add(1, Ordering::Relaxed);
                message.payload = publish.payload;
                let stalled = StalledInput {
                    input_name,
                    message,
                    packet_id: publish.packet_id,
                    qos: publish.qos,
                };
                match self.cx.input_capacity.try_reserve(stalled.charge()) {
                    Ok(reservation) => self.deliver_input(stalled, reservation, write_buf),
                    Err(ReserveError::Closed) => {
                        tracing::debug!(input = %stalled.input_name, "shutting down; leaving the input to edgeHub");
                    }
                    Err(_) => {
                        tracing::debug!(input = %stalled.input_name, "input limit reached, pausing reads from edgeHub");
                        self.stalled_input = Some(stalled);
                    }
                }
            }
            Inbound::TwinResponse {
                status,
                request_id,
                version,
            } => {
                if let Some(entry) = self.twin_waiting.remove(&request_id) {
                    let response = TwinResponse {
                        status,
                        version,
                        body: publish.payload,
                    };
                    if entry.reconcile {
                        self.reconcile(&response);
                    }
                    let _ = entry.request.done.send(Ok(response));
                }
            }
            Inbound::DesiredUpdate { version } => {
                self.handle_desired_patch(version, &publish.payload);
            }
            Inbound::MethodRequest {
                method_name,
                request_id,
            } => {
                self.handle_method(method_name, request_id, publish.payload);
            }
            Inbound::Unknown => {
                tracing::debug!(topic = %publish.topic, "ignoring a publish on an unknown topic");
            }
        }
    }

    fn deliver_input(
        &mut self,
        stalled: StalledInput,
        reservation: Reservation,
        write_buf: &mut BytesMut,
    ) {
        let StalledInput {
            input_name,
            message,
            packet_id,
            qos,
        } = stalled;
        let at_least_once = qos == QoS::AtLeastOnce;
        let Some(sink) = &self.inputs else {
            // Nobody reads inputs: acknowledge so edgeHub does not redeliver forever.
            self.ack_on_receipt(qos, packet_id, write_buf);
            return;
        };
        let ack = at_least_once.then_some((self.epoch, packet_id));
        if at_least_once {
            self.inbound_acks.push_back((packet_id, false));
        }
        let input = InputMessage::new(
            input_name,
            message,
            ack,
            self.cx.commands_tx.clone(),
            reservation,
        );
        if sink.send(input).is_err() {
            // The stream was dropped; the returned message acknowledges itself on drop.
            self.inputs = None;
        }
    }

    fn handle_method(&mut self, method_name: String, request_id: String, payload: Bytes) {
        let Some(sink) = &self.methods else {
            self.respond_now(
                501,
                "this module does not handle direct methods",
                &request_id,
            );
            return;
        };
        let call = MethodCall::new(
            method_name,
            request_id,
            payload,
            self.epoch,
            self.cx.commands_tx.clone(),
        );
        match sink.try_send(call) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(call)) => {
                let request_id = call.disarm();
                self.respond_now(
                    503,
                    "the module is busy: too many method calls are waiting",
                    &request_id,
                );
            }
            Err(mpsc::error::TrySendError::Closed(call)) => {
                let request_id = call.disarm();
                self.methods = None;
                self.respond_now(
                    501,
                    "this module stopped handling direct methods",
                    &request_id,
                );
            }
        }
    }

    fn respond_now(&mut self, status: i32, message: &str, request_id: &str) {
        let body = serde_json::json!({ "message": message }).to_string();
        self.method_responses.push_back((
            topic::method_response(status, request_id),
            Bytes::from(body),
        ));
    }

    fn handle_desired_patch(&mut self, version: Option<i64>, payload: &[u8]) {
        if self.desired.is_none() {
            return;
        }
        let Ok(properties) = serde_json::from_slice::<serde_json::Value>(payload) else {
            tracing::warn!("desired properties patch is not JSON; reading the full twin instead");
            self.desired_resync = true;
            return;
        };
        let version = version.or_else(|| {
            properties
                .get("$version")
                .and_then(serde_json::Value::as_i64)
        });
        match (self.desired_version, version) {
            (Some(last), Some(v)) if v <= last => {}
            (Some(last), Some(v)) if v == last + 1 => {
                self.emit_desired(UpdateKind::Patch, v, properties);
            }
            // Before the first full read, after a gap, or without a version:
            // only the full document is safe.
            _ => self.desired_resync = true,
        }
    }

    fn reconcile(&mut self, response: &TwinResponse) {
        if response.status != 200 {
            tracing::warn!(
                status = response.status,
                "twin read for reconciliation failed"
            );
            return;
        }
        let Ok(twin) = serde_json::from_slice::<serde_json::Value>(&response.body) else {
            return;
        };
        let Some(desired) = twin.get("desired").cloned() else {
            return;
        };
        let Some(version) = desired.get("$version").and_then(serde_json::Value::as_i64) else {
            return;
        };
        if self.desired_version.is_none_or(|last| version > last) {
            self.emit_desired(UpdateKind::Full, version, desired);
        }
    }

    fn emit_desired(&mut self, kind: UpdateKind, version: i64, properties: serde_json::Value) {
        let Some(sink) = &self.desired else { return };
        match sink.try_send(DesiredUpdate {
            kind,
            version,
            properties,
        }) {
            Ok(()) => self.desired_version = Some(version),
            // The application is behind. Skip this update and send the full
            // document once it catches up: bounded memory, no lost change.
            Err(mpsc::error::TrySendError::Full(_)) => self.desired_resync = true,
            Err(mpsc::error::TrySendError::Closed(_)) => self.desired = None,
        }
    }

    fn queue_reconcile(&mut self) {
        let Some(sink) = &self.desired else { return };
        let in_progress = self
            .twin_queued
            .iter()
            .chain(self.twin_waiting.values())
            .any(|entry| entry.reconcile);
        if in_progress || sink.capacity() == 0 {
            // A read in progress may predate the change that asked for this
            // one, and a full stream cannot take the result: try again once
            // the read answers or the application catches up.
            self.desired_resync = true;
            return;
        }
        let (done, _) = oneshot::channel();
        let deadline = Instant::now() + self.options().operation_timeout;
        let request_id = self.allocate_request_id();
        self.twin_queued.push_back(TwinEntry {
            request: TwinRequest {
                op: TwinOp::Get,
                deadline,
                done,
            },
            request_id,
            reconcile: true,
        });
    }

    /// Writes acknowledgements, method responses and new subscriptions.
    fn write_control(&mut self, write_buf: &mut BytesMut) {
        if self.acks_dirty {
            self.acks_dirty = false;
            self.release_acks(write_buf);
        }
        while let Some((topic, payload)) = self.method_responses.pop_front() {
            encode_publish(&topic, payload, QoS::AtMostOnce, 0, false, write_buf);
        }
        if !self.new_filters.is_empty() {
            let filters = std::mem::take(&mut self.new_filters);
            self.subscribe(filters, write_buf);
        }
    }

    /// Moves queued twin requests and messages onto the wire.
    fn pump(&mut self, write_buf: &mut BytesMut, send_messages: bool) {
        while write_buf.len() < WRITE_HIGH_WATER {
            let Some(entry) = self.twin_queued.pop_front() else {
                break;
            };
            let (topic, payload) = match &entry.request.op {
                TwinOp::Get => (topic::twin_get(&entry.request_id), Bytes::new()),
                TwinOp::PatchReported(patch) => {
                    (topic::twin_patch_reported(&entry.request_id), patch.clone())
                }
            };
            encode_publish(&topic, payload, QoS::AtMostOnce, 0, false, write_buf);
            self.twin_waiting.insert(entry.request_id.clone(), entry);
        }
        // The window counts packet ids on the wire, timed-out sends included.
        while send_messages
            && self.packet_index.len() < self.options().max_in_flight
            && write_buf.len() < WRITE_HIGH_WATER
        {
            let Some(outbound) = self.queued.pop_front() else {
                break;
            };
            let packet_id = self.allocate_packet_id();
            encode_publish(
                &outbound.topic,
                outbound.message.payload.clone(),
                QoS::AtLeastOnce,
                packet_id,
                false,
                write_buf,
            );
            let seq = self.next_seq;
            self.next_seq += 1;
            self.packet_index.insert(packet_id, seq);
            self.in_flight.insert(
                seq,
                InFlight {
                    outbound,
                    packet_id,
                },
            );
        }
    }

    /// Acknowledges a QoS 1 publish that needs nothing from the application.
    /// Its PUBACK still waits behind those of inputs that arrived earlier.
    fn ack_on_receipt(&mut self, qos: QoS, packet_id: u16, write_buf: &mut BytesMut) {
        if qos == QoS::AtLeastOnce {
            self.inbound_acks.push_back((packet_id, true));
            self.release_acks(write_buf);
        }
    }

    fn release_acks(&mut self, write_buf: &mut BytesMut) {
        while let Some(&(packet_id, true)) = self.inbound_acks.front() {
            self.inbound_acks.pop_front();
            encode(&Packet::PubAck(packet_id), write_buf);
        }
    }

    fn subscribe(&mut self, filters: Vec<String>, write_buf: &mut BytesMut) {
        let packet_id = self.allocate_packet_id();
        self.subscribe_ids.push(packet_id);
        let filters = filters
            .into_iter()
            .map(|filter| (filter, QoS::AtLeastOnce))
            .collect();
        encode(
            &Packet::Subscribe(Subscribe { packet_id, filters }),
            write_buf,
        );
    }

    fn filters(&self) -> Vec<String> {
        let mut filters = vec![topic::TWIN_RESPONSES.to_owned()];
        if self.inputs.is_some() {
            filters.push(self.cx.topics.inputs_filter().to_owned());
        }
        if self.methods.is_some() {
            filters.push(topic::METHOD_REQUESTS.to_owned());
        }
        if self.desired.is_some() {
            filters.push(topic::DESIRED_UPDATES.to_owned());
        }
        filters
    }

    /// Applies a command. Returns false when every client handle is gone.
    fn accept(&mut self, command: Option<Command>) -> bool {
        let Some(command) = command else { return false };
        match command {
            Command::Send(outbound) => self.queued.push_back(*outbound),
            Command::Twin(request) => {
                let request_id = self.allocate_request_id();
                self.twin_queued.push_back(TwinEntry {
                    request,
                    request_id,
                    reconcile: false,
                });
            }
            Command::MethodResponse {
                epoch,
                request_id,
                status,
                payload,
            } => {
                // A call from an earlier connection cannot be answered: its
                // caller was told the module disconnected.
                if epoch == self.epoch && self.ready {
                    self.method_responses
                        .push_back((topic::method_response(status, &request_id), payload));
                }
            }
            Command::AckInput { epoch, packet_id } => {
                if epoch == self.epoch {
                    if let Some(entry) = self
                        .inbound_acks
                        .iter_mut()
                        .find(|(id, done)| *id == packet_id && !*done)
                    {
                        entry.1 = true;
                        self.acks_dirty = true;
                    }
                }
            }
            Command::EnableInputs(sink) => {
                self.inputs = Some(sink);
                self.new_filters
                    .push(self.cx.topics.inputs_filter().to_owned());
            }
            Command::EnableMethods(sink) => {
                self.methods = Some(sink);
                self.new_filters.push(topic::METHOD_REQUESTS.to_owned());
            }
            Command::EnableDesired(sink) => {
                self.desired = Some(sink);
                self.desired_version = None;
                self.desired_resync = true;
                self.new_filters.push(topic::DESIRED_UPDATES.to_owned());
            }
            Command::Shutdown { deadline, reply } => {
                self.cx.send_capacity.close();
                self.shutdown = Some((deadline, reply));
            }
        }
        true
    }

    fn expire_deadlines(&mut self) {
        let now = Instant::now();
        let send_timeout = self.options().send_timeout.unwrap_or_default();
        let mut expired = 0;
        let mut index = 0;
        while index < self.queued.len() {
            if self.queued[index]
                .deadline
                .is_some_and(|deadline| now >= deadline)
            {
                if let Some(outbound) = self.queued.remove(index) {
                    let _ = outbound.done.send(Err(Error::Timeout {
                        operation: "send",
                        after: send_timeout,
                    }));
                    expired += 1;
                }
            } else {
                index += 1;
            }
        }
        let late: Vec<u64> = self
            .in_flight
            .iter()
            .filter(|(_, entry)| {
                entry
                    .outbound
                    .deadline
                    .is_some_and(|deadline| now >= deadline)
            })
            .map(|(seq, _)| *seq)
            .collect();
        for seq in late {
            if let Some(entry) = self.in_flight.remove(&seq) {
                // edgeHub may still store it. Its packet id stays in
                // `packet_index` until edgeHub acknowledges it or the
                // connection ends, so a late PUBACK is ignored instead of
                // completing another message that reused the id.
                let _ = entry.outbound.done.send(Err(Error::Timeout {
                    operation: "send",
                    after: send_timeout,
                }));
                expired += 1;
            }
        }
        if expired > 0 {
            self.cx
                .counters
                .timed_out
                .fetch_add(expired, Ordering::Relaxed);
        }
        let timeout = self.options().operation_timeout;
        let (late, kept): (Vec<_>, Vec<_>) = self
            .twin_queued
            .drain(..)
            .partition(|entry| now >= entry.request.deadline);
        self.twin_queued = kept.into();
        let late_ids: Vec<String> = self
            .twin_waiting
            .iter()
            .filter(|(_, entry)| now >= entry.request.deadline)
            .map(|(id, _)| id.clone())
            .collect();
        let late = late.into_iter().chain(
            late_ids
                .iter()
                .filter_map(|id| self.twin_waiting.remove(id)),
        );
        let mut retry_reconcile = false;
        for entry in late {
            if entry.reconcile {
                retry_reconcile = true;
            } else {
                let _ = entry.request.done.send(Err(Error::Timeout {
                    operation: "twin request",
                    after: timeout,
                }));
            }
        }
        if retry_reconcile {
            tracing::warn!("twin read for desired properties timed out; retrying");
            self.desired_resync = true;
        }
    }

    /// Clears per-connection state after a connection ends.
    fn end_connection(&mut self) {
        self.ready = false;
        // Ids of timed-out sends are free again: edgeHub acknowledges QoS 1
        // publishes per connection and will not answer the old ones.
        let in_flight = &self.in_flight;
        self.packet_index
            .retain(|_, seq| in_flight.contains_key(seq));
        self.inbound_acks.clear();
        self.acks_dirty = false;
        self.stalled_input = None;
        self.method_responses.clear();
    }

    fn nothing_pending(&self) -> bool {
        self.queued.is_empty()
            && self.in_flight.is_empty()
            && self
                .twin_queued
                .iter()
                .chain(self.twin_waiting.values())
                .all(|entry| entry.reconcile)
    }

    fn shutdown_due(&self) -> bool {
        self.shutdown
            .as_ref()
            .is_some_and(|(deadline, _)| Instant::now() >= *deadline)
    }

    fn should_stop(&self) -> bool {
        self.shutdown.is_some() && (self.nothing_pending() || self.shutdown_due())
    }

    /// Fails what is left and answers a pending shutdown.
    fn finish(&mut self) {
        self.cx.send_capacity.close();
        self.cx.input_capacity.close();
        let mut report = ShutdownReport::default();
        for (_, entry) in std::mem::take(&mut self.in_flight) {
            let _ = entry.outbound.done.send(Err(Error::Closed));
            report.unconfirmed.push(OutputMessage {
                output: entry.outbound.output,
                message: entry.outbound.message,
            });
        }
        for outbound in self.queued.drain(..) {
            let _ = outbound.done.send(Err(Error::Closed));
            report.unsent.push(OutputMessage {
                output: outbound.output,
                message: outbound.message,
            });
        }
        for entry in self
            .twin_queued
            .drain(..)
            .chain(self.twin_waiting.drain().map(|(_, entry)| entry))
        {
            let _ = entry.request.done.send(Err(Error::Closed));
        }
        self.cx.state.send_replace(ConnectionState::Closed);
        if let Some((_, reply)) = self.shutdown.take() {
            let _ = reply.send(report);
        }
    }

    fn allocate_packet_id(&mut self) -> u16 {
        // The in-flight limit is far below 65 535, so a free id always exists.
        loop {
            self.next_packet_id = self.next_packet_id.wrapping_add(1);
            if self.next_packet_id != 0
                && !self.packet_index.contains_key(&self.next_packet_id)
                && !self.subscribe_ids.contains(&self.next_packet_id)
            {
                return self.next_packet_id;
            }
        }
    }

    fn allocate_request_id(&mut self) -> String {
        self.next_request_id += 1;
        format!("{:x}", self.next_request_id)
    }
}

impl Connector {
    /// Opens TLS to edgeHub and completes the MQTT handshake.
    async fn connect(self: Arc<Self>) -> Result<Established> {
        let timeout = self.options.connect_timeout;
        tokio::time::timeout(timeout, self.handshake())
            .await
            .unwrap_or(Err(Error::Timeout {
                operation: "connect",
                after: timeout,
            }))
    }

    async fn handshake(&self) -> Result<Established> {
        let env = &self.env;
        // Read the trust bundle on every attempt: the edge CA can be renewed
        // while the module runs.
        let trust_bundle = self.workload.trust_bundle().await?;
        let config = tls::client_config(&trust_bundle)?;
        let token = sas::issue(env, &self.workload, self.options.token_ttl).await?;
        let issued = Instant::now();

        let host = env.gateway_hostname.as_str();
        let port = self.options.gateway_port;
        let endpoint = format!("{host}:{port}");
        let tcp = TcpStream::connect((host, port))
            .await
            .map_err(|source| Error::Connect {
                endpoint: endpoint.clone(),
                source,
            })?;
        tcp.set_nodelay(true).map_err(|source| Error::Connect {
            endpoint: endpoint.clone(),
            source,
        })?;
        let mut stream = tokio_rustls::TlsConnector::from(config)
            .connect(tls::server_name(host)?, tcp)
            .await
            .map_err(|error| {
                Error::Tls(format!(
                    "handshake with {endpoint} failed: {error}; edgeHub's certificate must be issued for \
                     {host} by a CA in the workload trust bundle"
                ))
            })?;

        let connect = Packet::Connect(Connect {
            client_id: format!("{}/{}", env.device_id, env.module_id),
            username: Some(username(env)),
            password: Some(Bytes::from(token.value)),
            keep_alive_secs: u16::try_from(self.options.keep_alive.as_secs()).unwrap_or(u16::MAX),
            clean_session: false,
        });
        let mut buf = BytesMut::new();
        encode(&connect, &mut buf);
        let io_error = |source| Error::Connect {
            endpoint: endpoint.clone(),
            source,
        };
        stream.write_all(&buf).await.map_err(io_error)?;
        stream.flush().await.map_err(io_error)?;

        let mut read_buf = BytesMut::with_capacity(4096);
        loop {
            match codec::decode(&mut read_buf, MAX_INBOUND_PACKET)
                .map_err(|error| Error::Protocol(error.to_string()))?
            {
                Some(Packet::ConnAck(ConnAck {
                    code: ConnectReturnCode::Accepted,
                    ..
                })) => {
                    let ttl = self.options.token_ttl.mul_f64(RENEW_AT_FRACTION);
                    return Ok(Established {
                        stream,
                        leftover: read_buf,
                        renew_at: issued + ttl,
                    });
                }
                Some(Packet::ConnAck(ConnAck { code, .. })) => {
                    return Err(Error::Refused(refusal(code)));
                }
                Some(other) => {
                    return Err(Error::Protocol(format!("expected CONNACK, got {other:?}")));
                }
                None => {}
            }
            if stream.read_buf(&mut read_buf).await.map_err(io_error)? == 0 {
                return Err(Error::Protocol(
                    "edgeHub closed the connection before CONNACK".into(),
                ));
            }
        }
    }
}

async fn close_gracefully(
    writer: &mut tokio::io::WriteHalf<Tls>,
    mut write_buf: BytesMut,
    ended: Ended,
) -> Ended {
    encode(&Packet::Disconnect, &mut write_buf);
    // edgeHub can be connected and not reading. Without a limit, a full socket
    // would hold the task past the shutdown deadline or the token renewal.
    let _ = tokio::time::timeout(CLOSE_TIMEOUT, async {
        let _ = writer.write_all(&write_buf).await;
        let _ = writer.shutdown().await;
    })
    .await;
    ended
}

/// CONNECT username: hub, device and module, then the API version edgeHub
/// requires and a client type it records for diagnostics.
fn username(env: &EdgeEnvironment) -> String {
    format!(
        "{}/{}/{}/?api-version={MQTT_API_VERSION}&DeviceClientType={}",
        env.iothub_hostname,
        env.device_id,
        env.module_id,
        percent_encoding::utf8_percent_encode(crate::USER_AGENT, UNRESERVED)
    )
}

fn refusal(code: ConnectReturnCode) -> ConnectRefusal {
    match code {
        ConnectReturnCode::UnacceptableProtocolVersion => ConnectRefusal::ProtocolVersion,
        ConnectReturnCode::IdentifierRejected => ConnectRefusal::IdentifierRejected,
        ConnectReturnCode::ServerUnavailable | ConnectReturnCode::Accepted => {
            ConnectRefusal::ServerUnavailable
        }
        ConnectReturnCode::BadUserNameOrPassword => ConnectRefusal::BadCredentials,
        ConnectReturnCode::NotAuthorized => ConnectRefusal::NotAuthorized,
    }
}

fn encode(packet: &Packet, write_buf: &mut BytesMut) {
    // Packets built here are valid by construction: topic and payload sizes
    // are checked when a message is accepted.
    if let Err(error) = codec::encode(packet, write_buf) {
        tracing::error!(%error, "dropping a packet that cannot be encoded");
    }
}

fn encode_publish(
    topic: &str,
    payload: Bytes,
    qos: QoS,
    packet_id: u16,
    dup: bool,
    write_buf: &mut BytesMut,
) {
    encode(
        &Packet::Publish(Publish {
            topic: topic.to_owned(),
            payload,
            qos,
            packet_id,
            dup,
        }),
        write_buf,
    );
}
