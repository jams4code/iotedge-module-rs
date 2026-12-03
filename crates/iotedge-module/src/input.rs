//! Messages routed to this module's inputs.

use tokio::sync::mpsc;

use crate::capacity::Reservation;
use crate::message::Message;
use crate::session::Command;

/// A message edgeHub routed to one of this module's inputs.
///
/// edgeHub considers the message delivered when the client acknowledges it,
/// and the client acknowledges it when this value is dropped (or
/// [`complete`](Self::complete) is called). Finish processing first, then
/// drop it.
///
/// edgeHub sends a module's inputs one at a time: the next message, on any
/// input, leaves only after this one is acknowledged or after edgeHub's ack
/// timeout (`MessageAckTimeoutSecs`, 30 seconds by default). On that timeout
/// the route counts the delivery as failed and sends the message again, so a
/// handler that holds a message too long sees it twice.
///
/// Acknowledgements leave in the order messages arrived, as MQTT requires, so
/// holding one message delays the acknowledgement of later ones.
#[derive(Debug)]
pub struct InputMessage {
    input_name: String,
    message: Message,
    ack: Option<(u64, u16)>,
    commands: mpsc::WeakUnboundedSender<Command>,
    _capacity: Reservation,
}

impl InputMessage {
    pub(crate) fn new(
        input_name: String,
        message: Message,
        ack: Option<(u64, u16)>,
        commands: mpsc::WeakUnboundedSender<Command>,
        capacity: Reservation,
    ) -> Self {
        Self {
            input_name,
            message,
            ack,
            commands,
            _capacity: capacity,
        }
    }

    /// Name of the input the route delivered the message to.
    #[must_use]
    pub fn input_name(&self) -> &str {
        &self.input_name
    }

    /// The message.
    #[must_use]
    pub fn message(&self) -> &Message {
        &self.message
    }

    /// Acknowledges the message now. Same as dropping it.
    pub fn complete(self) {}
}

impl Drop for InputMessage {
    fn drop(&mut self) {
        if let Some((epoch, packet_id)) = self.ack.take() {
            if let Some(commands) = self.commands.upgrade() {
                let _ = commands.send(Command::AckInput { epoch, packet_id });
            }
        }
    }
}

/// Stream of messages for every input of this module, from
/// [`ModuleClient::inputs`](crate::ModuleClient::inputs).
#[derive(Debug)]
pub struct InputStream {
    pub(crate) receiver: mpsc::UnboundedReceiver<InputMessage>,
}

impl InputStream {
    /// Next message, or `None` once the client is shut down.
    pub async fn recv(&mut self) -> Option<InputMessage> {
        self.receiver.recv().await
    }
}
