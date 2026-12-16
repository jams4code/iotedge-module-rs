//! The module client.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::sync::{mpsc, oneshot, watch};

use crate::capacity::{Capacity, QueueLimits, Reservation, ReserveError};
use crate::config::EdgeEnvironment;
use crate::message::Message;
use crate::mqtt::topic::{self, Topics};
use crate::session::{Command, Connector, Counters, Outbound, Session, SessionContext};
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
    /// edgeHub. When reached, [`ModuleClient::send_output`] and
    /// [`ModuleClient::queue_output`] wait for space.
    pub send_queue: QueueLimits,
    /// Messages written to edgeHub and not yet acknowledged (default 16).
    pub max_in_flight: usize,
    /// MQTT keep-alive (default 60 s). A dead connection is detected within
    /// twice this time.
    pub keep_alive: Duration,
    /// Lifetime of the SAS token (default 1 hour, minimum 5 s).
    pub token_ttl: Duration,
    /// Deadline for one connection attempt, TLS and MQTT included (default 30 s).
    pub connect_timeout: Duration,
    /// Deadline for one workload API call (default 10 s).
    pub workload_timeout: Duration,
    pub(crate) gateway_port: u16,
}

impl Default for ClientOptions {
    fn default() -> Self {
        Self {
            send_queue: QueueLimits::default(),
            max_in_flight: 16,
            keep_alive: Duration::from_secs(60),
            token_ttl: Duration::from_secs(3600),
            connect_timeout: Duration::from_secs(30),
            workload_timeout: Duration::from_secs(10),
            gateway_port: 8883,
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
        if self.send_queue.max_messages == 0 {
            return invalid("queue limits must allow at least one message");
        }
        if self.send_queue.max_bytes < MAX_MESSAGE_SIZE {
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
        Ok(())
    }
}

/// State of the connection to edgeHub.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ConnectionState {
    /// Opening a connection.
    Connecting,
    /// Connected to edgeHub.
    Connected,
    /// The connection ended or could not be opened, or every handle was
    /// dropped. The client is done.
    Closed,
}

/// Counters and queue usage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Stats {
    /// Successful connections since start.
    pub connects: u64,
    /// Messages acknowledged by edgeHub.
    pub acknowledged: u64,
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

/// Client for an IoT Edge module. Cheap to clone; clones share one connection.
///
/// Created from the environment the IoT Edge runtime injects. It connects in
/// the background; sends made before the connection is up wait in a bounded
/// queue.
#[derive(Debug, Clone)]
pub struct ModuleClient {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    commands: mpsc::UnboundedSender<Command>,
    env: Arc<EdgeEnvironment>,
    topics: Topics,
    send_capacity: Capacity,
    counters: Arc<Counters>,
    state: watch::Receiver<ConnectionState>,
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
        let counters = Arc::new(Counters::default());
        let (state_tx, state) = watch::channel(ConnectionState::Connecting);
        let (commands, receiver) = mpsc::unbounded_channel();

        let context = SessionContext {
            connector: Arc::new(Connector {
                env: Arc::clone(&env),
                workload,
                options,
            }),
            send_capacity: send_capacity.clone(),
            counters: Arc::clone(&counters),
            state: state_tx,
        };
        runtime.spawn(Session::new(context, receiver).run());

        Ok(Self {
            inner: Arc::new(Inner {
                commands,
                env,
                topics,
                send_capacity,
                counters,
                state,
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
        Ok(self.enqueue(topic, message, reservation))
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

    fn enqueue(&self, topic: String, message: Message, reservation: Reservation) -> Delivery {
        let (done, receiver) = oneshot::channel();
        let outbound = Outbound {
            topic,
            message,
            reservation,
            done,
        };
        // If the task is gone, the dropped sender resolves the Delivery with Closed.
        let _ = self.inner.commands.send(Command::Send(Box::new(outbound)));
        Delivery { receiver }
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
            queued_messages,
            queued_bytes,
        }
    }

    /// The module's identity and endpoints.
    #[must_use]
    pub fn environment(&self) -> &EdgeEnvironment {
        &self.inner.env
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
