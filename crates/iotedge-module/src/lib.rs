//! Native async client for [Azure IoT Edge] modules.
//!
//! A module deployed by IoT Edge gets its identity from the runtime. This
//! crate turns that identity into a connection to the local edgeHub and
//! exposes what a module does with it:
//!
//! - send messages to named outputs and receive them on named inputs, with
//!   their application and system properties;
//! - read the module twin, follow desired properties (reconciled after every
//!   reconnect) and patch reported properties;
//! - answer direct methods, and call direct methods on other modules;
//! - stay connected: reconnect with backoff, renew tokens, re-subscribe, and
//!   keep unacknowledged messages within explicit count and byte limits.
//!
//! No connection string or key is involved. Tokens are signed by the IoT
//! Edge workload API, and edgeHub's certificate is checked against the trust
//! bundle the runtime provides. MQTT topics, tokens and workload calls stay
//! inside the crate.
//!
//! This is a community project, not an official Microsoft SDK.
//!
//! # Example
//!
//! ```no_run
//! use iotedge_module::{Message, ModuleClient};
//!
//! # async fn run() -> iotedge_module::Result<()> {
//! let client = ModuleClient::from_env()?;
//! let mut methods = client.direct_methods()?;
//!
//! client.send_output("telemetry", Message::json(&serde_json::json!({ "rpm": 1200 }))?).await?;
//!
//! while let Some(call) = methods.recv().await {
//!     match call.name() {
//!         "ping" => call.respond(200, &"pong")?,
//!         _ => call.respond_status(404),
//!     }
//! }
//! # Ok(())
//! # }
//! ```
//!
//! # Delivery guarantees
//!
//! - [`ModuleClient::send_output`] resolves when edgeHub acknowledges the
//!   message. edgeHub acknowledges after routing it and persisting it in the
//!   store of every matching route, also while the cloud is unreachable.
//! - A message whose connection drops before the acknowledgement is sent
//!   again after reconnecting, so edgeHub can receive it twice. Use a message
//!   id or a sequence number when duplicates matter.
//! - Input messages are acknowledged when dropped. edgeHub redelivers inputs
//!   that are not acknowledged in time, so a handler can see one twice.
//! - Nothing is persisted by the client: messages it still holds when the
//!   process exits are lost. [`ModuleClient::shutdown`] hands them back.
//!
//! [Azure IoT Edge]: https://learn.microsoft.com/azure/iot-edge/

mod backoff;
mod capacity;
mod client;
mod config;
mod error;
mod input;
mod invoke;
mod message;
mod method;
mod mqtt;
mod sas;
mod session;
mod tls;
mod twin;
mod workload;

#[cfg(test)]
mod e2e;
#[cfg(test)]
mod testkit;

pub use backoff::ReconnectPolicy;
pub use capacity::QueueLimits;
pub use client::{
    ClientOptions, ConnectionState, Delivery, MAX_MESSAGE_SIZE, ModuleClient, OutputMessage,
    ShutdownReport, Stats, TryQueueError,
};
pub use config::EdgeEnvironment;
pub use error::{ConnectRefusal, Error, Result};
pub use input::{InputMessage, InputStream};
pub use message::Message;
pub use method::{MethodCall, MethodInvocation, MethodResult, MethodStream};
pub use twin::{DesiredStream, DesiredUpdate, Twin, UpdateKind};

/// Client name sent to edgeHub and the workload API.
pub(crate) const USER_AGENT: &str = concat!("iotedge-module-rs/", env!("CARGO_PKG_VERSION"));
