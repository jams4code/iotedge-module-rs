//! The filter's decisions, kept apart from the I/O so they can be tested.

use iotedge_module::Message;
use serde::Deserialize;
use serde_json::Value;

/// Threshold when neither the twin nor the environment sets one.
pub(crate) const DEFAULT_THRESHOLD: i32 = 25;
/// Desired property and environment variable holding the threshold.
pub(crate) const THRESHOLD_KEY: &str = "TemperatureThreshold";

/// What a desired properties update says about the threshold.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Desired {
    /// The update sets the threshold.
    Set(i32),
    /// The threshold is absent from a full document, or removed by a patch:
    /// fall back to the environment or the default.
    Cleared,
    /// A patch that does not touch the threshold.
    Unchanged,
    /// A value the filter cannot use, kept for the warning.
    Unusable(Value),
}

/// Reads the threshold from desired properties. `full` tells a complete
/// document, where a missing key means "not set", from a patch, where it
/// means "unchanged".
pub(crate) fn desired_threshold(properties: &Value, full: bool) -> Desired {
    match properties.get(THRESHOLD_KEY) {
        None if full => Desired::Cleared,
        None => Desired::Unchanged,
        Some(Value::Null) => Desired::Cleared,
        Some(value) => value
            .as_i64()
            .and_then(|number| i32::try_from(number).ok())
            .map_or_else(|| Desired::Unusable(value.clone()), Desired::Set),
    }
}

/// The threshold from the environment, as `int.TryParse` reads it, or the
/// default. Surrounding spaces and a sign are accepted, as in .NET.
pub(crate) fn fallback_threshold(environment: Option<&str>) -> i32 {
    environment
        .and_then(|text| text.trim().parse().ok())
        .unwrap_or(DEFAULT_THRESHOLD)
}

/// The part of the sensor's body the filter reads. Other fields are
/// ignored, as Json.NET ignores them.
#[derive(Debug, Deserialize)]
struct Body {
    machine: Option<Machine>,
}

#[derive(Debug, Deserialize)]
struct Machine {
    /// Json.NET leaves a missing number at 0; so does the port.
    #[serde(default)]
    temperature: f64,
}

/// Why a message could not be read. The original logs the exception and
/// still completes the message; so does the port.
#[derive(Debug, thiserror::Error)]
pub(crate) enum BodyError {
    /// The payload is not JSON of the expected shape.
    #[error("cannot read the body: {0}")]
    Json(#[from] serde_json::Error),
    /// The body has no `machine` object. The original fails here with a
    /// null reference.
    #[error("the body has no machine object")]
    NoMachine,
}

/// The machine temperature when it is above `threshold`, `None` when the
/// message is not an alert. A JSON `null` body is not an alert, as in the
/// original.
pub(crate) fn alert_temperature(payload: &[u8], threshold: i32) -> Result<Option<f64>, BodyError> {
    let Some(body) = serde_json::from_slice::<Option<Body>>(payload)? else {
        return Ok(None);
    };
    let machine = body.machine.ok_or(BodyError::NoMachine)?;
    Ok((machine.temperature > f64::from(threshold)).then_some(machine.temperature))
}

/// The alert sent for `received`: the same payload and application
/// properties, plus `MessageType: Alert`. Like the original, it carries no
/// content type or encoding: those are system properties, which it does not
/// copy.
pub(crate) fn alert_message(received: &Message) -> Message {
    received
        .properties()
        .fold(
            Message::new(received.payload_bytes()),
            |alert, (key, value)| alert.with_property(key, value),
        )
        .with_property("MessageType", "Alert")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const READING: &str = r#"{"machine":{"temperature":58.4,"pressure":5.2},"ambient":{"temperature":20.7,"humidity":25},"timeCreated":"2026-12-16T09:15:30.1234567Z"}"#;

    #[test]
    fn a_full_document_without_the_key_clears_the_threshold() {
        let document = json!({ "$version": 3 });
        assert_eq!(desired_threshold(&document, true), Desired::Cleared);
        assert_eq!(desired_threshold(&document, false), Desired::Unchanged);
    }

    #[test]
    fn reads_whole_numbers_and_removal() {
        assert_eq!(
            desired_threshold(&json!({ "TemperatureThreshold": 60 }), false),
            Desired::Set(60)
        );
        assert_eq!(
            desired_threshold(&json!({ "TemperatureThreshold": -5 }), true),
            Desired::Set(-5)
        );
        assert_eq!(
            desired_threshold(&json!({ "TemperatureThreshold": null }), false),
            Desired::Cleared
        );
    }

    #[test]
    fn refuses_what_is_not_a_32_bit_whole_number() {
        for value in [
            json!(25.5),
            json!("30"),
            json!(true),
            json!(3_000_000_000_i64),
        ] {
            assert_eq!(
                desired_threshold(&json!({ "TemperatureThreshold": value.clone() }), false),
                Desired::Unusable(value)
            );
        }
    }

    #[test]
    fn the_environment_is_parsed_as_dotnet_does() {
        assert_eq!(fallback_threshold(None), 25);
        assert_eq!(fallback_threshold(Some(" 70 ")), 70);
        assert_eq!(fallback_threshold(Some("+70")), 70);
        assert_eq!(fallback_threshold(Some("-3")), -3);
        assert_eq!(fallback_threshold(Some("70.5")), 25);
        assert_eq!(fallback_threshold(Some("")), 25);
    }

    #[test]
    fn alerts_only_above_the_threshold() {
        assert_eq!(
            alert_temperature(READING.as_bytes(), 25).unwrap(),
            Some(58.4)
        );
        assert_eq!(
            alert_temperature(READING.as_bytes(), 58).unwrap(),
            Some(58.4)
        );
        assert_eq!(alert_temperature(READING.as_bytes(), 59).unwrap(), None);
    }

    #[test]
    fn reads_bodies_as_leniently_as_the_original() {
        // A null body is skipped, a missing temperature counts as 0.
        assert_eq!(alert_temperature(b"null", 25).unwrap(), None);
        assert_eq!(alert_temperature(br#"{"machine":{}}"#, 25).unwrap(), None);
        assert_eq!(
            alert_temperature(br#"{"machine":{}}"#, -1).unwrap(),
            Some(0.0)
        );
    }

    #[test]
    fn reports_bodies_it_cannot_read() {
        assert!(matches!(
            alert_temperature(br#"{"ambient":{}}"#, 25),
            Err(BodyError::NoMachine)
        ));
        assert!(matches!(
            alert_temperature(b"not json", 25),
            Err(BodyError::Json(_))
        ));
    }

    #[test]
    fn the_alert_keeps_payload_and_properties_and_adds_its_type() {
        let received = Message::new(READING)
            .with_content_type("application/json")
            .with_property("sequenceNumber", "7")
            .with_property("batchId", "b1");
        let alert = alert_message(&received);
        assert_eq!(alert.payload(), READING.as_bytes());
        assert_eq!(alert.property("sequenceNumber"), Some("7"));
        assert_eq!(alert.property("batchId"), Some("b1"));
        assert_eq!(alert.property("MessageType"), Some("Alert"));
        assert_eq!(alert.content_type(), None);
    }

    #[test]
    fn an_existing_message_type_is_replaced() {
        let received = Message::new(READING).with_property("MessageType", "Reading");
        let alert = alert_message(&received);
        let types: Vec<_> = alert
            .properties()
            .filter(|(key, _)| *key == "MessageType")
            .collect();
        assert_eq!(types, [("MessageType", "Alert")]);
    }
}
