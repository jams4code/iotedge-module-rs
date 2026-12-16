//! The module client.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use serde::Serialize;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;

use crate::backoff::ReconnectPolicy;
use crate::capacity::{Capacity, QueueLimits, ReserveError};
use crate::config::EdgeEnvironment;
use crate::input::InputStream;
use crate::invoke::Invoker;
use crate::message::Message;
use crate::method::{MethodInvocation, MethodResult, MethodStream};
use crate::mqtt::topic::{self, Topics};
use crate::session::{
    Command, Connector, Counters, Outbound, Session, SessionContext, TwinOp, TwinRequest,
    TwinResponse,
};
use crate::twin::{DesiredStream, Twin};
use crate::workload::WorkloadClient;
use crate::{Error, Result};

/// edgeHub rejects messages above 256 KB, counting the body and every property.
pub const MAX_MESSAGE_SIZE: usize = 256 * 1024;
/// MQTT limits a topic, which carries the properties, to 65 535 bytes.
const MAX_TOPIC_LEN: usize = 65_535;

/// Client behaviour. Start from [`ClientOptions::default`] and change fields.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ClientOptions {
    /// Limits on messages accepted for outputs and not yet acknowledged by
    /// edgeHub. When reached, [`ModuleClient::send_output`] waits and
    /// [`ModuleClient::try_queue_output`] fails with [`Error::QueueFull`].
    pub send_queue: QueueLimits,
    /// Limits on input messages delivered to the application and not yet
    /// dropped. When reached, the client stops reading from edgeHub until the
    /// application catches up, and TCP flow control slows edgeHub down.
    ///
    /// edgeHub sends one input at a time and waits for its acknowledgement,
    /// so with edgeHub the limit is reached only when the application holds
    /// messages past edgeHub's ack timeout and edgeHub sends them again. MQTT
    /// has one stream per connection: while reading is paused, the
    /// acknowledgements of sent messages, twin responses and method calls
    /// wait too. Process inputs promptly, or move them to your own queue.
    pub input_queue: QueueLimits,
    /// Messages written to edgeHub and not yet acknowledged (default 16).
    pub max_in_flight: usize,
    /// Fails a send that edgeHub has not acknowledged within this time.
    /// `None` (the default) waits as long as it takes, inside the queue limits.
    pub send_timeout: Option<Duration>,
    /// Deadline for twin reads and reported property updates (default 60 s).
    pub operation_timeout: Duration,
    /// MQTT keep-alive (default 60 s). A dead connection is detected within
    /// twice this time.
    pub keep_alive: Duration,
    /// Lifetime of the SAS token (default 1 hour, minimum 5 s). The client
    /// reconnects with a fresh token after 80% of it, so short lifetimes mean
    /// frequent reconnects.
    pub token_ttl: Duration,
    /// Delays between reconnection attempts.
    pub reconnect: ReconnectPolicy,
    /// Deadline for one connection attempt, TLS and MQTT included (default 10 s).
    /// edgeHub is local: an attempt that takes longer is retried after the
    /// reconnect delay instead of holding the module back.
    pub connect_timeout: Duration,
    /// Method calls waiting for the application; more are answered with 503 (default 16).
    pub method_queue: usize,
    /// Deadline for one workload API call (default 10 s).
    pub workload_timeout: Duration,
    pub(crate) gateway_port: u16,
    pub(crate) method_port: u16,
}

impl Default for ClientOptions {
    fn default() -> Self {
        Self {
            send_queue: QueueLimits::default(),
            input_queue: QueueLimits {
                max_messages: 100,
                max_bytes: 4 * 1024 * 1024,
            },
            max_in_flight: 16,
            send_timeout: None,
            operation_timeout: Duration::from_secs(60),
            keep_alive: Duration::from_secs(60),
            token_ttl: Duration::from_secs(3600),
            reconnect: ReconnectPolicy::default(),
            connect_timeout: Duration::from_secs(10),
            method_queue: 16,
            workload_timeout: Duration::from_secs(10),
            gateway_port: 8883,
            method_port: 443,
        }
    }
}

impl ClientOptions {
    fn validate(&self) -> Result<()> {
        let invalid =
            |what: &str| Err(Error::Environment(format!("invalid client option: {what}")));
        if !(1..=1024).contains(&self.max_in_flight) {
            return invalid("max_in_flight must be between 1 and 1024");
        }
        if self.send_queue.max_messages == 0 || self.input_queue.max_messages == 0 {
            return invalid("queue limits must allow at least one message");
        }
        if self.send_queue.max_bytes < MAX_MESSAGE_SIZE
            || self.input_queue.max_bytes < MAX_MESSAGE_SIZE
        {
            return invalid("queue byte limits must hold at least one 256 KB message");
        }
        if self.keep_alive < Duration::from_secs(5)
            || self.keep_alive > Duration::from_secs(u64::from(u16::MAX))
        {
            return invalid("keep_alive must be between 5 s and 65 535 s");
        }
        if self.token_ttl < Duration::from_secs(5) {
            return invalid("token_ttl must be at least 5 s");
        }
        if self.method_queue == 0 {
            return invalid("method_queue must be at least 1");
        }
        Ok(())
    }
}

/// State of the connection to edgeHub.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ConnectionState {
    /// Opening a connection.
    Connecting,
    /// Connected and subscribed.
    Connected,
    /// Not connected; the next attempt starts after `retry_in`.
    Disconnected {
        /// Why the last attempt or connection failed.
        reason: String,
        /// Delay before the next attempt.
        retry_in: Duration,
    },
    /// Shut down; the client will not reconnect.
    Closed,
}

/// A message handed back by [`ModuleClient::shutdown`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputMessage {
    /// Output it was sent to.
    pub output: String,
    /// The message.
    pub message: Message,
}

/// Messages still held by the client when it shut down.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ShutdownReport {
    /// Never written to edgeHub.
    pub unsent: Vec<OutputMessage>,
    /// Written but not acknowledged: edgeHub may or may not have stored them.
    pub unconfirmed: Vec<OutputMessage>,
}

/// Counters and queue usage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Stats {
    /// Successful connections since start.
    pub connects: u64,
    /// Messages acknowledged by edgeHub.
    pub acknowledged: u64,
    /// Messages re-sent after a reconnect.
    pub retransmitted: u64,
    /// Sends that failed with a timeout.
    pub timed_out: u64,
    /// Input messages received.
    pub inputs_received: u64,
    /// Messages queued or in flight.
    pub queued_messages: usize,
    /// Bytes queued or in flight.
    pub queued_bytes: usize,
}

/// Resolves when edgeHub acknowledges a queued message.
///
/// Dropping it does not cancel the send: the message is still delivered.
#[derive(Debug)]
#[must_use = "await the Delivery to learn whether edgeHub stored the message"]
pub struct Delivery {
    receiver: oneshot::Receiver<Result<()>>,
}

impl Future for Delivery {
    type Output = Result<()>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.receiver)
            .poll(cx)
            .map(|result| result.unwrap_or(Err(Error::Closed)))
    }
}

/// Error of [`ModuleClient::try_queue_output`], carrying the message back so
/// the caller can retry, drop or divert it without having cloned it first.
#[derive(Debug)]
pub struct TryQueueError {
    error: Error,
    message: Box<Message>,
}

impl TryQueueError {
    fn new(error: Error, message: Message) -> Self {
        Self {
            error,
            message: Box::new(message),
        }
    }

    /// Why the message was not queued: [`Error::QueueFull`],
    /// [`Error::MessageTooLarge`], [`Error::Closed`] or an invalid output name.
    #[must_use]
    pub fn error(&self) -> &Error {
        &self.error
    }

    /// The message, unchanged.
    #[must_use]
    pub fn into_message(self) -> Message {
        *self.message
    }
}

impl std::fmt::Display for TryQueueError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.error.fmt(f)
    }
}

impl std::error::Error for TryQueueError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}

/// Client for an IoT Edge module. Cheap to clone; clones share one connection.
///
/// Created from the environment the IoT Edge runtime injects. It connects in
/// the background and reconnects on its own; sends made while disconnected
/// wait in a bounded queue.
#[derive(Debug, Clone)]
pub struct ModuleClient {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    commands: mpsc::UnboundedSender<Command>,
    env: Arc<EdgeEnvironment>,
    topics: Topics,
    options: ClientOptions,
    send_capacity: Capacity,
    input_capacity: Capacity,
    counters: Arc<Counters>,
    state: watch::Receiver<ConnectionState>,
    invoker: Invoker,
    taken: Mutex<[bool; 3]>,
}

enum Feature {
    Inputs = 0,
    Methods = 1,
    Desired = 2,
}

impl ModuleClient {
    /// Creates a client from the `IOTEDGE_*` environment with default options.
    /// Must be called within a Tokio runtime.
    pub fn from_env() -> Result<Self> {
        Self::new(EdgeEnvironment::from_env()?, ClientOptions::default())
    }

    /// Creates a client from the `IOTEDGE_*` environment.
    pub fn from_env_with(options: ClientOptions) -> Result<Self> {
        Self::new(EdgeEnvironment::from_env()?, options)
    }

    /// Creates a client for an explicit environment.
    pub fn new(env: EdgeEnvironment, options: ClientOptions) -> Result<Self> {
        options.validate()?;
        let runtime = tokio::runtime::Handle::try_current().map_err(|_| {
            Error::Environment("ModuleClient must be created inside a Tokio runtime".into())
        })?;
        let env = Arc::new(env);
        let workload = WorkloadClient::new(&env, options.workload_timeout);
        let topics = Topics::new(&env.device_id, &env.module_id);
        let send_capacity = Capacity::new(options.send_queue);
        let input_capacity = Capacity::new(options.input_queue);
        let counters = Arc::new(Counters::default());
        let (state_tx, state) = watch::channel(ConnectionState::Connecting);
        let (commands, receiver) = mpsc::unbounded_channel();

        let context = SessionContext {
            connector: Arc::new(Connector {
                env: Arc::clone(&env),
                workload: workload.clone(),
                options: options.clone(),
            }),
            topics: topics.clone(),
            send_capacity: send_capacity.clone(),
            input_capacity: input_capacity.clone(),
            counters: Arc::clone(&counters),
            state: state_tx,
            commands_tx: commands.downgrade(),
        };
        runtime.spawn(Session::new(context, receiver).run());

        let invoker = Invoker {
            env: Arc::clone(&env),
            workload,
            port: options.method_port,
        };
        Ok(Self {
            inner: Arc::new(Inner {
                commands,
                env,
                topics,
                options,
                send_capacity,
                input_capacity,
                counters,
                state,
                invoker,
                taken: Mutex::new([false; 3]),
            }),
        })
    }

    /// Sends a message to a named output and waits until edgeHub has stored it.
    ///
    /// Waits for queue space first when the send queue is full. On success
    /// edgeHub has routed the message and persisted it for every matching
    /// route; delivery upstream follows edgeHub's store-and-forward rules.
    pub async fn send_output(&self, output: &str, message: Message) -> Result<()> {
        self.queue_output(output, message).await?.await
    }

    /// Queues a message for a named output, waiting only for queue space.
    /// Await the returned [`Delivery`] to learn when edgeHub stored it.
    pub async fn queue_output(&self, output: &str, message: Message) -> Result<Delivery> {
        let (topic, size) = self.prepare(output, &message)?;
        let reservation = self
            .inner
            .send_capacity
            .reserve(size)
            .await
            .map_err(reserve_error)?;
        Ok(self.enqueue(output, topic, message, reservation))
    }

    /// Queues a message without waiting. Fails with [`Error::QueueFull`] and
    /// returns the message when the send queue has no room.
    pub fn try_queue_output(
        &self,
        output: &str,
        message: Message,
    ) -> Result<Delivery, TryQueueError> {
        let prepared = self.prepare(output, &message);
        let (topic, size) = match prepared {
            Ok(prepared) => prepared,
            Err(error) => return Err(TryQueueError::new(error, message)),
        };
        match self.inner.send_capacity.try_reserve(size) {
            Ok(reservation) => Ok(self.enqueue(output, topic, message, reservation)),
            Err(error) => Err(TryQueueError::new(reserve_error(error), message)),
        }
    }

    fn prepare(&self, output: &str, message: &Message) -> Result<(String, usize)> {
        if output.is_empty() || output.contains(['/', '#', '+']) {
            return Err(Error::Environment(format!(
                "invalid output name {output:?}"
            )));
        }
        let size = topic::charged_size(output, message);
        if size > MAX_MESSAGE_SIZE {
            return Err(Error::MessageTooLarge {
                size,
                limit: MAX_MESSAGE_SIZE,
            });
        }
        let topic = self.inner.topics.output(output, message);
        if topic.len() > MAX_TOPIC_LEN {
            return Err(Error::MessageTooLarge {
                size: topic.len(),
                limit: MAX_TOPIC_LEN,
            });
        }
        let queued = message.queued_size(topic.len());
        Ok((topic, queued))
    }

    fn enqueue(
        &self,
        output: &str,
        topic: String,
        message: Message,
        reservation: crate::capacity::Reservation,
    ) -> Delivery {
        let (done, receiver) = oneshot::channel();
        let deadline = self
            .inner
            .options
            .send_timeout
            .map(|timeout| Instant::now() + timeout);
        let outbound = Outbound {
            output: output.to_owned(),
            topic,
            message,
            reservation,
            deadline,
            done,
        };
        // If the task is gone, the dropped sender resolves the Delivery with Closed.
        let _ = self.inner.commands.send(Command::Send(Box::new(outbound)));
        Delivery { receiver }
    }

    /// Reads the full module twin.
    pub async fn twin(&self) -> Result<Twin> {
        let response = self.twin_request(TwinOp::Get).await?;
        if response.status != 200 {
            return Err(Error::TwinStatus {
                status: response.status,
            });
        }
        let mut document: serde_json::Value = serde_json::from_slice(&response.body)?;
        let mut take = |key: &str| {
            document
                .get_mut(key)
                .map_or_else(|| serde_json::json!({}), serde_json::Value::take)
        };
        Ok(Twin {
            desired: take("desired"),
            reported: take("reported"),
        })
    }

    /// Patches the reported properties. Returns the new reported version when
    /// edgeHub provides it (edgeHub answers locally and usually does not).
    pub async fn update_reported<T: Serialize + ?Sized>(&self, patch: &T) -> Result<Option<i64>> {
        let body = Bytes::from(serde_json::to_vec(patch)?);
        let response = self.twin_request(TwinOp::PatchReported(body)).await?;
        if !(200..300).contains(&response.status) {
            return Err(Error::TwinStatus {
                status: response.status,
            });
        }
        Ok(response.version)
    }

    async fn twin_request(&self, op: TwinOp) -> Result<TwinResponse> {
        let (done, receiver) = oneshot::channel();
        let deadline = Instant::now() + self.inner.options.operation_timeout;
        self.command(Command::Twin(TwinRequest { op, deadline, done }))?;
        receiver.await.unwrap_or(Err(Error::Closed))
    }

    /// Starts receiving messages routed to this module's inputs. Can be
    /// called once per client.
    pub fn inputs(&self) -> Result<InputStream> {
        self.take(Feature::Inputs, "inputs")?;
        let (sender, receiver) = mpsc::unbounded_channel();
        self.command(Command::EnableInputs(sender))?;
        Ok(InputStream { receiver })
    }

    /// Starts receiving direct method calls. Can be called once per client.
    /// Until then, calls are answered with 501.
    pub fn direct_methods(&self) -> Result<MethodStream> {
        self.take(Feature::Methods, "direct methods")?;
        let (sender, receiver) = mpsc::channel(self.inner.options.method_queue);
        self.command(Command::EnableMethods(sender))?;
        Ok(MethodStream { receiver })
    }

    /// Starts following the desired properties. The stream begins with the
    /// full document. Can be called once per client.
    pub fn desired_properties(&self) -> Result<DesiredStream> {
        self.take(Feature::Desired, "desired properties")?;
        let (sender, receiver) = mpsc::channel(8);
        self.command(Command::EnableDesired(sender))?;
        Ok(DesiredStream { receiver })
    }

    /// Invokes a direct method on another module of this device, through edgeHub.
    pub async fn invoke_module_method(
        &self,
        device_id: &str,
        module_id: &str,
        invocation: &MethodInvocation,
    ) -> Result<MethodResult> {
        self.inner
            .invoker
            .invoke(device_id, Some(module_id), invocation)
            .await
    }

    /// Invokes a direct method on a downstream device, through edgeHub.
    pub async fn invoke_device_method(
        &self,
        device_id: &str,
        invocation: &MethodInvocation,
    ) -> Result<MethodResult> {
        self.inner.invoker.invoke(device_id, None, invocation).await
    }

    /// Watches the connection state.
    #[must_use]
    pub fn connection_state(&self) -> watch::Receiver<ConnectionState> {
        self.inner.state.clone()
    }

    /// Waits until the client is connected.
    pub async fn wait_connected(&self) -> Result<()> {
        let mut state = self.inner.state.clone();
        let reached = state
            .wait_for(|state| matches!(state, ConnectionState::Connected | ConnectionState::Closed))
            .await
            .map_err(|_| Error::Closed)?;
        if *reached == ConnectionState::Closed {
            Err(Error::Closed)
        } else {
            Ok(())
        }
    }

    /// Counters and current queue usage.
    #[must_use]
    pub fn stats(&self) -> Stats {
        let counters = &self.inner.counters;
        let (queued_messages, queued_bytes) = self.inner.send_capacity.in_use();
        Stats {
            connects: counters.connects.load(Ordering::Relaxed),
            acknowledged: counters.acknowledged.load(Ordering::Relaxed),
            retransmitted: counters.retransmitted.load(Ordering::Relaxed),
            timed_out: counters.timed_out.load(Ordering::Relaxed),
            inputs_received: counters.inputs_received.load(Ordering::Relaxed),
            queued_messages,
            queued_bytes,
        }
    }

    /// The module's identity and endpoints.
    #[must_use]
    pub fn environment(&self) -> &EdgeEnvironment {
        &self.inner.env
    }

    /// Stops accepting messages, keeps sending what is queued until it is
    /// acknowledged or `timeout` passes, then disconnects. Messages left over
    /// are handed back. Every clone of the client is closed.
    pub async fn shutdown(&self, timeout: Duration) -> ShutdownReport {
        self.inner.send_capacity.close();
        self.inner.input_capacity.close();
        let (reply, receiver) = oneshot::channel();
        let deadline = Instant::now() + timeout;
        if self.command(Command::Shutdown { deadline, reply }).is_err() {
            return ShutdownReport::default();
        }
        receiver.await.unwrap_or_default()
    }

    fn command(&self, command: Command) -> Result<()> {
        self.inner.commands.send(command).map_err(|_| Error::Closed)
    }

    fn take(&self, feature: Feature, what: &str) -> Result<()> {
        let mut taken = self
            .inner
            .taken
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let slot = &mut taken[feature as usize];
        if *slot {
            return Err(Error::Environment(format!(
                "{what} are already being received by another stream"
            )));
        }
        *slot = true;
        Ok(())
    }
}

fn reserve_error(error: ReserveError) -> Error {
    match error {
        ReserveError::LargerThanQueue { size, max_bytes } => Error::MessageTooLarge {
            size,
            limit: max_bytes,
        },
        ReserveError::Full => Error::QueueFull,
        ReserveError::Closed => Error::Closed,
    }
}
