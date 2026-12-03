//! Error types.

use std::time::Duration;

/// Result alias for this crate.
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Errors returned by the module client.
///
/// Messages are written to be acted on: each says what failed and, where the
/// cause is usually a deployment problem, what to check.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// The `IOTEDGE_*` environment the runtime injects is missing or invalid.
    #[error("IoT Edge environment: {0}")]
    Environment(String),

    /// A call to the IoT Edge workload API failed.
    #[error("workload API {operation} failed: {reason}")]
    Workload {
        /// The operation that failed, such as `sign` or `trust-bundle`.
        operation: &'static str,
        /// What went wrong.
        reason: String,
    },

    /// The TLS configuration could not be built or the handshake failed.
    #[error("TLS: {0}")]
    Tls(String),

    /// edgeHub could not be reached.
    #[error("cannot reach edgeHub at {endpoint}: {source}")]
    Connect {
        /// Host and port that were tried.
        endpoint: String,
        /// Underlying I/O error.
        #[source]
        source: std::io::Error,
    },

    /// edgeHub refused the MQTT connection.
    #[error("edgeHub refused the connection: {0}")]
    Refused(ConnectRefusal),

    /// edgeHub sent something this client does not understand.
    #[error("protocol error: {0}")]
    Protocol(String),

    /// The operation did not complete within its deadline.
    #[error("{operation} timed out after {after:?}")]
    Timeout {
        /// The operation that timed out.
        operation: &'static str,
        /// The deadline that expired.
        after: Duration,
    },

    /// The message is larger than edgeHub or the configured queue accepts.
    #[error("message of {size} bytes exceeds the limit of {limit} bytes")]
    MessageTooLarge {
        /// Size of the rejected message, payload plus topic and properties.
        size: usize,
        /// The limit it exceeded.
        limit: usize,
    },

    /// The outbound queue has no room (returned by the non-waiting send).
    #[error("outbound queue is full")]
    QueueFull,

    /// The client was shut down or its connection task stopped.
    #[error("client is closed")]
    Closed,

    /// edgeHub answered a twin request with an error status.
    #[error("twin request failed with status {status}")]
    TwinStatus {
        /// Status code returned by edgeHub.
        status: u16,
    },

    /// A direct method invocation through edgeHub failed before the target answered.
    #[error("method invocation failed with HTTP status {status}: {message}")]
    Invocation {
        /// HTTP status returned by edgeHub.
        status: u16,
        /// Error text returned by edgeHub, if any.
        message: String,
    },

    /// A payload could not be serialized or parsed as JSON.
    #[error("JSON: {0}")]
    Json(#[from] serde_json::Error),
}

/// Reason edgeHub gave for refusing a connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ConnectRefusal {
    /// edgeHub does not accept MQTT 3.1.1.
    #[error("protocol version not accepted")]
    ProtocolVersion,
    /// edgeHub rejected the client identifier.
    #[error("client identifier rejected; check IOTEDGE_DEVICEID and IOTEDGE_MODULEID")]
    IdentifierRejected,
    /// edgeHub is not ready to serve clients.
    #[error("edgeHub is unavailable; it may still be starting")]
    ServerUnavailable,
    /// The SAS token was rejected.
    #[error(
        "credentials rejected; edgeHub may not have synced this module's identity yet, \
         or the token was signed for another generation of the module"
    )]
    BadCredentials,
    /// The module identity is not authorized.
    #[error(
        "not authorized; edgeHub may not have synced this module's identity yet, \
         or the module is not part of the current deployment"
    )]
    NotAuthorized,
}

impl Error {
    /// Whether retrying the same operation later can succeed.
    #[must_use]
    pub fn is_transient(&self) -> bool {
        match self {
            Self::Refused(refusal) => *refusal != ConnectRefusal::ProtocolVersion,
            Self::Connect { .. }
            | Self::Timeout { .. }
            | Self::QueueFull
            | Self::Workload { .. }
            | Self::Tls(_) => true,
            Self::TwinStatus { status } | Self::Invocation { status, .. } => {
                *status == 429 || *status >= 500
            }
            Self::Environment(_)
            | Self::Protocol(_)
            | Self::MessageTooLarge { .. }
            | Self::Closed
            | Self::Json(_) => false,
        }
    }
}
