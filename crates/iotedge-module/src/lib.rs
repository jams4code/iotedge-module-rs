//! Native async client for [Azure IoT Edge] modules.
//!
//! Under construction. The crate holds the MQTT 3.1.1 wire format, the
//! mapping between messages and edgeHub topics, the error model and the queue
//! limits the client is built on. `docs/design.md` describes the client.
//!
//! This is a community project, not an official Microsoft SDK.
//!
//! [Azure IoT Edge]: https://learn.microsoft.com/azure/iot-edge/

#[allow(dead_code, reason = "the client is the first user of the queue limits")]
mod capacity;
mod error;
#[allow(dead_code, reason = "the client is the first user of the queued size")]
mod message;
#[allow(dead_code, reason = "the client is the first user of the wire format")]
mod mqtt;

pub use capacity::QueueLimits;
pub use error::{ConnectRefusal, Error, Result};
pub use message::Message;
