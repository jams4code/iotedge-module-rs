//! Native async client for [Azure IoT Edge] modules.
//!
//! A module deployed by IoT Edge gets its identity from the runtime. This
//! crate turns that identity into a connection to the local edgeHub and
//! exposes what a module does with it:
//!
//! - send messages to named outputs, with their application and system
//!   properties;
//! - keep queued messages within explicit count and byte limits.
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
//! client.send_output("telemetry", Message::json(&serde_json::json!({ "rpm": 1200 }))?).await?;
//! # Ok(())
//! # }
//! ```
//!
//! # Delivery guarantees
//!
//! - [`ModuleClient::send_output`] resolves when edgeHub acknowledges the
//!   message. edgeHub acknowledges after routing it and persisting it in the
//!   store of every matching route, also while the cloud is unreachable.
//! - Nothing is persisted by the client: messages it still holds when the
//!   process exits are lost.
//!
//! [Azure IoT Edge]: https://learn.microsoft.com/azure/iot-edge/

#[allow(dead_code, reason = "try_reserve serves inputs, which come next")]
mod capacity;
mod client;
mod config;
mod error;
mod message;
mod mqtt;
mod sas;
mod session;
mod tls;
mod workload;

#[cfg(test)]
mod e2e;
#[cfg(test)]
mod testkit;

pub use capacity::QueueLimits;
pub use client::{ClientOptions, ConnectionState, Delivery, MAX_MESSAGE_SIZE, ModuleClient, Stats};
pub use config::EdgeEnvironment;
pub use error::{ConnectRefusal, Error, Result};
pub use message::Message;

/// Client name sent to edgeHub and the workload API.
pub(crate) const USER_AGENT: &str = concat!("iotedge-module-rs/", env!("CARGO_PKG_VERSION"));
