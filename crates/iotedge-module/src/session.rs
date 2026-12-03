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
//! 2. Serve: move queued messages onto the wire within the in-flight limit.
//! 3. When the connection ends, fail what is still pending and stop.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use bytes::{Bytes, BytesMut};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;
use tokio_rustls::client::TlsStream;

use crate::capacity::{Capacity, Reservation};
use crate::client::{ClientOptions, ConnectionState};
use crate::config::EdgeEnvironment;
use crate::message::Message;
use crate::mqtt::codec::{self, ConnAck, Connect, ConnectReturnCode, Packet, Publish, QoS};
use crate::workload::WorkloadClient;
use crate::{ConnectRefusal, Error, Result, sas, tls};

/// IoT Hub MQTT API version announced in the CONNECT username.
const MQTT_API_VERSION: &str = "2020-09-30";
/// Largest packet accepted from edgeHub. A 256 KB message with its property
/// bag, a 128 KB method payload or a twin document all fit.
const MAX_INBOUND_PACKET: usize = 512 * 1024;
/// Queued work stops moving onto the wire while this much is unwritten.
const WRITE_HIGH_WATER: usize = 256 * 1024;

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
}

/// A message accepted for an output, waiting for edgeHub's acknowledgement.
pub(crate) struct Outbound {
    pub(crate) topic: String,
    pub(crate) message: Message,
    /// Queue space held until edgeHub acknowledges the message or the send
    /// fails; dropping it releases the space.
    #[allow(dead_code, reason = "held for its Drop, never read")]
    pub(crate) reservation: Reservation,
    pub(crate) done: oneshot::Sender<Result<()>>,
}

/// Counters behind `ModuleClient::stats`.
#[derive(Debug, Default)]
pub(crate) struct Counters {
    pub(crate) connects: AtomicU64,
    pub(crate) acknowledged: AtomicU64,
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
    pub(crate) send_capacity: Capacity,
    pub(crate) counters: Arc<Counters>,
    pub(crate) state: watch::Sender<ConnectionState>,
}

/// Why a connection ended.
#[derive(Debug)]
enum Ended {
    Lost(String),
    Closed,
}

struct Established {
    stream: Tls,
    leftover: BytesMut,
}

pub(crate) struct Session {
    cx: SessionContext,
    commands: mpsc::UnboundedReceiver<Command>,

    /// Accepted messages not written yet, oldest first.
    queued: VecDeque<Outbound>,
    /// Written messages waiting for PUBACK, by send order.
    in_flight: BTreeMap<u64, Outbound>,
    packet_index: HashMap<u16, u64>,
    next_seq: u64,
    next_packet_id: u16,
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
        }
    }

    fn options(&self) -> &ClientOptions {
        &self.cx.connector.options
    }

    pub(crate) async fn run(mut self) {
        self.cx.state.send_replace(ConnectionState::Connecting);
        let attempt = Arc::clone(&self.cx.connector).connect();
        tokio::pin!(attempt);
        let outcome = loop {
            tokio::select! {
                result = &mut attempt => break Some(result),
                command = self.commands.recv() => {
                    if !self.accept(command) { break None; }
                }
            }
        };
        match outcome {
            Some(Ok(established)) => {
                self.cx.counters.connects.fetch_add(1, Ordering::Relaxed);
                if let Ended::Lost(reason) = self.serve(established).await {
                    tracing::warn!(%reason, "connection to edgeHub lost");
                }
            }
            Some(Err(error)) => tracing::warn!(%error, "cannot connect to edgeHub"),
            None => {}
        }
        self.finish();
    }

    /// Serves one established connection until it ends.
    async fn serve(&mut self, established: Established) -> Ended {
        let (mut reader, mut writer) = tokio::io::split(established.stream);
        let mut read_buf = established.leftover;
        let mut write_buf = BytesMut::with_capacity(16 * 1024);
        self.cx.state.send_replace(ConnectionState::Connected);
        tracing::info!("connected to edgeHub");

        let keep_alive = self.options().keep_alive;
        let mut next_ping = Instant::now() + keep_alive;
        let mut awaiting_ping = false;
        let mut flushed = true;

        loop {
            self.pump(&mut write_buf);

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
                result = reader.read_buf(&mut read_buf) => {
                    match result {
                        Ok(0) => return Ended::Lost("edgeHub closed the connection".into()),
                        Ok(_) => awaiting_ping = false,
                        Err(error) => return Ended::Lost(format!("read from edgeHub failed: {error}")),
                    }
                    if let Err(reason) = self.drain_packets(&mut read_buf) {
                        return Ended::Lost(reason);
                    }
                }
                command = self.commands.recv() => {
                    if !self.accept(command) {
                        return close_gracefully(&mut writer, write_buf, Ended::Closed).await;
                    }
                }
                () = tokio::time::sleep_until(next_ping) => {
                    if awaiting_ping {
                        return Ended::Lost(format!("edgeHub did not answer a PINGREQ within {keep_alive:?}"));
                    }
                    encode(&Packet::PingReq, &mut write_buf);
                    awaiting_ping = true;
                    next_ping = Instant::now() + keep_alive;
                }
            }
        }
    }

    /// Decodes and handles every complete packet in `read_buf`.
    fn drain_packets(&mut self, read_buf: &mut BytesMut) -> std::result::Result<(), String> {
        loop {
            match codec::decode(read_buf, MAX_INBOUND_PACKET) {
                Ok(Some(packet)) => self.handle_packet(packet)?,
                Ok(None) => break,
                Err(error) => return Err(format!("protocol error from edgeHub: {error}")),
            }
        }
        Ok(())
    }

    fn handle_packet(&mut self, packet: Packet) -> std::result::Result<(), String> {
        match packet {
            Packet::PubAck(packet_id) => {
                let outbound = self
                    .packet_index
                    .remove(&packet_id)
                    .and_then(|seq| self.in_flight.remove(&seq));
                if let Some(outbound) = outbound {
                    self.cx
                        .counters
                        .acknowledged
                        .fetch_add(1, Ordering::Relaxed);
                    let _ = outbound.done.send(Ok(()));
                }
            }
            Packet::PingResp => {}
            Packet::Disconnect => return Err("edgeHub sent DISCONNECT".into()),
            other => return Err(format!("unexpected packet from edgeHub: {other:?}")),
        }
        Ok(())
    }

    /// Moves queued messages onto the wire.
    fn pump(&mut self, write_buf: &mut BytesMut) {
        // The window counts packet ids on the wire.
        while self.packet_index.len() < self.options().max_in_flight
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
            self.in_flight.insert(seq, outbound);
        }
    }

    /// Applies a command. Returns false when every client handle is gone.
    fn accept(&mut self, command: Option<Command>) -> bool {
        let Some(command) = command else { return false };
        match command {
            Command::Send(outbound) => self.queued.push_back(*outbound),
        }
        true
    }

    /// Fails what is left.
    fn finish(&mut self) {
        self.cx.send_capacity.close();
        for (_, outbound) in std::mem::take(&mut self.in_flight) {
            let _ = outbound.done.send(Err(Error::Closed));
        }
        for outbound in self.queued.drain(..) {
            let _ = outbound.done.send(Err(Error::Closed));
        }
        self.cx.state.send_replace(ConnectionState::Closed);
    }

    fn allocate_packet_id(&mut self) -> u16 {
        // The in-flight limit is far below 65 535, so a free id always exists.
        loop {
            self.next_packet_id = self.next_packet_id.wrapping_add(1);
            if self.next_packet_id != 0 && !self.packet_index.contains_key(&self.next_packet_id) {
                return self.next_packet_id;
            }
        }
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
                    return Ok(Established {
                        stream,
                        leftover: read_buf,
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
    let _ = writer.write_all(&write_buf).await;
    let _ = writer.shutdown().await;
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
