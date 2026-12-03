//! Messages exchanged with edgeHub through routes.

use bytes::Bytes;
use serde::Serialize;

use crate::Result;

/// A message sent to a named output or received on a named input.
///
/// Application properties travel with the message through edgeHub routes and
/// can be used in route conditions. System properties (content type,
/// encoding, message and correlation identifiers) have dedicated accessors.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Message {
    pub(crate) payload: Bytes,
    pub(crate) properties: Vec<(String, String)>,
    pub(crate) system: SystemProperties,
}

/// System properties carried in the MQTT topic property bag.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SystemProperties {
    pub(crate) content_type: Option<String>,
    pub(crate) content_encoding: Option<String>,
    pub(crate) message_id: Option<String>,
    pub(crate) correlation_id: Option<String>,
    pub(crate) user_id: Option<String>,
    pub(crate) creation_time_utc: Option<String>,
    /// Properties set by edgeHub on delivery (connection device and module ids,
    /// enqueued time, ...). Kept verbatim so nothing edgeHub adds is lost.
    pub(crate) other: Vec<(String, String)>,
}

impl Message {
    /// Creates a message with a binary payload.
    pub fn new(payload: impl Into<Bytes>) -> Self {
        Self {
            payload: payload.into(),
            ..Self::default()
        }
    }

    /// Creates a message with a JSON payload, content type `application/json`
    /// and content encoding `utf-8`.
    ///
    /// IoT Hub needs both system properties to evaluate route queries on the
    /// message body and to show the payload as JSON instead of base64.
    pub fn json<T: Serialize + ?Sized>(value: &T) -> Result<Self> {
        Ok(Self::new(serde_json::to_vec(value)?)
            .with_content_type("application/json")
            .with_content_encoding("utf-8"))
    }

    /// Adds an application property. Setting a key twice keeps the last value.
    #[must_use]
    pub fn with_property(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        let key = key.into();
        self.properties.retain(|(existing, _)| *existing != key);
        self.properties.push((key, value.into()));
        self
    }

    /// Sets the content type, for example `application/json`.
    #[must_use]
    pub fn with_content_type(mut self, content_type: impl Into<String>) -> Self {
        self.system.content_type = Some(content_type.into());
        self
    }

    /// Sets the content encoding, for example `utf-8`.
    #[must_use]
    pub fn with_content_encoding(mut self, encoding: impl Into<String>) -> Self {
        self.system.content_encoding = Some(encoding.into());
        self
    }

    /// Sets the message identifier.
    #[must_use]
    pub fn with_message_id(mut self, id: impl Into<String>) -> Self {
        self.system.message_id = Some(id.into());
        self
    }

    /// Sets the correlation identifier.
    #[must_use]
    pub fn with_correlation_id(mut self, id: impl Into<String>) -> Self {
        self.system.correlation_id = Some(id.into());
        self
    }

    /// Sets the creation time, in UTC, as an ISO 8601 string.
    #[must_use]
    pub fn with_creation_time_utc(mut self, time: impl Into<String>) -> Self {
        self.system.creation_time_utc = Some(time.into());
        self
    }

    /// Message body.
    #[must_use]
    pub fn payload(&self) -> &[u8] {
        &self.payload
    }

    /// Message body as a cheaply cloneable buffer.
    #[must_use]
    pub fn payload_bytes(&self) -> Bytes {
        self.payload.clone()
    }

    /// Parses the body as JSON.
    pub fn payload_json<T: serde::de::DeserializeOwned>(&self) -> Result<T> {
        Ok(serde_json::from_slice(&self.payload)?)
    }

    /// Application property value for `key`.
    #[must_use]
    pub fn property(&self, key: &str) -> Option<&str> {
        self.properties
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    /// All application properties in the order they were set or received.
    pub fn properties(&self) -> impl Iterator<Item = (&str, &str)> {
        self.properties
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
    }

    /// Content type system property.
    #[must_use]
    pub fn content_type(&self) -> Option<&str> {
        self.system.content_type.as_deref()
    }

    /// Content encoding system property.
    #[must_use]
    pub fn content_encoding(&self) -> Option<&str> {
        self.system.content_encoding.as_deref()
    }

    /// Message identifier system property.
    #[must_use]
    pub fn message_id(&self) -> Option<&str> {
        self.system.message_id.as_deref()
    }

    /// Correlation identifier system property.
    #[must_use]
    pub fn correlation_id(&self) -> Option<&str> {
        self.system.correlation_id.as_deref()
    }

    /// User identifier system property.
    #[must_use]
    pub fn user_id(&self) -> Option<&str> {
        self.system.user_id.as_deref()
    }

    /// Creation time system property.
    #[must_use]
    pub fn creation_time_utc(&self) -> Option<&str> {
        self.system.creation_time_utc.as_deref()
    }

    /// Other system properties edgeHub attached on delivery, by wire key.
    pub fn system_properties(&self) -> impl Iterator<Item = (&str, &str)> {
        self.system
            .other
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
    }

    /// Size the message occupies in the outbound queue: payload plus the
    /// encoded topic, which carries every property.
    pub(crate) fn queued_size(&self, topic_len: usize) -> usize {
        self.payload.len() + topic_len
    }
}
