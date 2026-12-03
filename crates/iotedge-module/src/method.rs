//! Direct methods: calls to this module, and calls from it to other modules.

use std::time::Duration;

use bytes::Bytes;
use serde::Serialize;
use serde_json::Value;
use tokio::sync::mpsc;

use crate::Result;
use crate::session::Command;

/// A direct method call to this module.
///
/// Answer it with [`respond`](Self::respond). A call dropped without an
/// answer gets status 500, so the caller never waits for its timeout because
/// of a forgotten branch.
#[derive(Debug)]
pub struct MethodCall {
    name: String,
    request_id: String,
    payload: Bytes,
    epoch: u64,
    commands: mpsc::WeakUnboundedSender<Command>,
    answered: bool,
}

impl MethodCall {
    pub(crate) fn new(
        name: String,
        request_id: String,
        payload: Bytes,
        epoch: u64,
        commands: mpsc::WeakUnboundedSender<Command>,
    ) -> Self {
        Self {
            name,
            request_id,
            payload,
            epoch,
            commands,
            answered: false,
        }
    }

    /// Method name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Request payload: JSON, or empty when the caller sent none.
    #[must_use]
    pub fn payload(&self) -> &[u8] {
        &self.payload
    }

    /// Parses the payload as JSON.
    pub fn payload_json<T: serde::de::DeserializeOwned>(&self) -> Result<T> {
        Ok(serde_json::from_slice(&self.payload)?)
    }

    /// Answers with a status and a JSON payload. IoT Hub requires method
    /// payloads to be JSON.
    pub fn respond<T: Serialize + ?Sized>(mut self, status: i32, payload: &T) -> Result<()> {
        let payload = Bytes::from(serde_json::to_vec(payload)?);
        self.send(status, payload);
        Ok(())
    }

    /// Answers with a status and no payload.
    pub fn respond_status(mut self, status: i32) {
        self.send(status, Bytes::from_static(b"null"));
    }

    fn send(&mut self, status: i32, payload: Bytes) {
        self.answered = true;
        if let Some(commands) = self.commands.upgrade() {
            let command = Command::MethodResponse {
                epoch: self.epoch,
                request_id: self.request_id.clone(),
                status,
                payload,
            };
            let _ = commands.send(command);
        }
    }

    /// Drops the call without the automatic answer, because the client
    /// answers it itself. Returns the request id to answer.
    pub(crate) fn disarm(mut self) -> String {
        self.answered = true;
        std::mem::take(&mut self.request_id)
    }
}

impl Drop for MethodCall {
    fn drop(&mut self) {
        if !self.answered {
            let body =
                serde_json::json!({ "message": "the module did not answer this method call" });
            self.send(500, Bytes::from(body.to_string()));
        }
    }
}

/// Stream of direct method calls, from
/// [`ModuleClient::direct_methods`](crate::ModuleClient::direct_methods).
#[derive(Debug)]
pub struct MethodStream {
    pub(crate) receiver: mpsc::Receiver<MethodCall>,
}

impl MethodStream {
    /// Next call, or `None` once the client is shut down.
    pub async fn recv(&mut self) -> Option<MethodCall> {
        self.receiver.recv().await
    }
}

/// A direct method call to another module or device on the same gateway.
#[derive(Debug, Clone, PartialEq)]
pub struct MethodInvocation {
    pub(crate) method_name: String,
    pub(crate) payload: Value,
    pub(crate) response_timeout: Option<Duration>,
    pub(crate) connect_timeout: Option<Duration>,
}

impl MethodInvocation {
    /// A call to `method_name` with a `null` payload.
    pub fn new(method_name: impl Into<String>) -> Self {
        Self {
            method_name: method_name.into(),
            payload: Value::Null,
            response_timeout: None,
            connect_timeout: None,
        }
    }

    /// Sets the JSON payload.
    pub fn with_payload<T: Serialize + ?Sized>(mut self, payload: &T) -> Result<Self> {
        self.payload = serde_json::to_value(payload)?;
        Ok(self)
    }

    /// How long edgeHub waits for the target's answer (5 to 300 seconds; edgeHub default 30).
    #[must_use]
    pub fn with_response_timeout(mut self, timeout: Duration) -> Self {
        self.response_timeout = Some(timeout);
        self
    }

    /// How long edgeHub waits for the target to be connected (0 to 300 seconds; edgeHub default 0).
    #[must_use]
    pub fn with_connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = Some(timeout);
        self
    }
}

/// Answer of the invoked method.
#[derive(Debug, Clone, PartialEq)]
pub struct MethodResult {
    /// Status chosen by the target.
    pub status: i32,
    /// Payload returned by the target.
    pub payload: Value,
}
