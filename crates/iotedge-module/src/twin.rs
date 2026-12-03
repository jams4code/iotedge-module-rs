//! Module twin types.

use serde_json::Value;
use tokio::sync::mpsc;

/// The full module twin as edgeHub returns it.
#[derive(Debug, Clone, PartialEq)]
pub struct Twin {
    /// Desired properties, including `$version`.
    pub desired: Value,
    /// Reported properties, including `$version`.
    pub reported: Value,
}

impl Twin {
    /// Version of the desired properties.
    #[must_use]
    pub fn desired_version(&self) -> Option<i64> {
        self.desired.get("$version").and_then(Value::as_i64)
    }
}

/// Whether an update carries the whole desired document or a patch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateKind {
    /// The complete desired properties. Sent first, and again after a
    /// reconnect when they changed while the module was disconnected, or
    /// when patches were missed.
    Full,
    /// A patch with the next version: only the changed properties. A
    /// property set to `null` was removed.
    Patch,
}

/// A change of the desired properties.
#[derive(Debug, Clone, PartialEq)]
pub struct DesiredUpdate {
    /// Full document or patch.
    pub kind: UpdateKind,
    /// Desired properties version after this update.
    pub version: i64,
    /// The properties, including `$version`.
    pub properties: Value,
}

/// Stream of desired property updates, from
/// [`ModuleClient::desired_properties`](crate::ModuleClient::desired_properties).
///
/// The first update is the full document. After that, versions only grow:
/// the client never delivers an update older than one already delivered,
/// and turns any gap into a full update.
#[derive(Debug)]
pub struct DesiredStream {
    pub(crate) receiver: mpsc::Receiver<DesiredUpdate>,
}

impl DesiredStream {
    /// Next update, or `None` once the client is shut down.
    pub async fn recv(&mut self) -> Option<DesiredUpdate> {
        self.receiver.recv().await
    }
}
