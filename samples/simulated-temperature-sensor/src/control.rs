//! Messages on the `control` input.
//!
//! The original accepts `{"command": "reset"}` or an array of such objects
//! and resets the temperature ramp when any of them says `reset`. It reads
//! them with Json.NET's defaults, and this keeps their effects:
//!
//! - property and command names match without case;
//! - a command can be its enum value, `0` for reset and `1` for no operation;
//! - an object without `command` holds the enum's first value, which is
//!   reset.

use serde_json::{Map, Value};

/// Why a control message was not understood.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ControlError(String);

impl std::fmt::Display for ControlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Whether a control message asks for a reset.
pub(crate) fn wants_reset(body: &[u8]) -> Result<bool, ControlError> {
    let value: Value =
        serde_json::from_slice(body).map_err(|error| ControlError(format!("not JSON: {error}")))?;
    match value {
        Value::Array(commands) => {
            let mut reset = false;
            for command in &commands {
                reset |= is_reset(command)?;
            }
            Ok(reset)
        }
        command @ Value::Object(_) => is_reset(&command),
        other => Err(ControlError(format!(
            "expected a command object or an array of them, got {other}"
        ))),
    }
}

fn is_reset(command: &Value) -> Result<bool, ControlError> {
    let Value::Object(fields) = command else {
        return Err(ControlError(format!(
            "expected a command object, got {command}"
        )));
    };
    match field(fields, "command") {
        // Json.NET leaves the property at its default, the first enum value.
        None => Ok(true),
        Some(Value::Number(number)) => match number.as_i64() {
            Some(value) if i32::try_from(value).is_ok() => Ok(value == 0),
            _ => Err(ControlError(format!(
                "command {number} is not an enum value"
            ))),
        },
        Some(Value::String(name)) => {
            let name = name.trim();
            if name.eq_ignore_ascii_case("reset") {
                Ok(true)
            } else if name.eq_ignore_ascii_case("nooperation") {
                Ok(false)
            } else if let Ok(value) = name.parse::<i32>() {
                Ok(value == 0)
            } else {
                Err(ControlError(format!("unknown command {name:?}")))
            }
        }
        Some(other) => Err(ControlError(format!(
            "command {other} is not an enum value"
        ))),
    }
}

/// A property by name, compared without case as Json.NET does.
fn field<'a>(fields: &'a Map<String, Value>, name: &str) -> Option<&'a Value> {
    fields.get(name).or_else(|| {
        fields
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reset(body: &str) -> Result<bool, ControlError> {
        wants_reset(body.as_bytes())
    }

    #[test]
    fn reset_as_documented() {
        assert_eq!(reset(r#"{"command": "reset"}"#), Ok(true));
        assert_eq!(reset(r#"[{"command": "reset"}]"#), Ok(true));
        assert_eq!(reset(r#"{"command": "Reset"}"#), Ok(true));
        assert_eq!(reset(r#"{"Command": "RESET"}"#), Ok(true));
    }

    #[test]
    fn enum_values_and_no_operation() {
        assert_eq!(reset(r#"{"command": 0}"#), Ok(true));
        assert_eq!(reset(r#"{"command": "0"}"#), Ok(true));
        assert_eq!(reset(r#"{"command": 1}"#), Ok(false));
        assert_eq!(reset(r#"{"command": "NoOperation"}"#), Ok(false));
        assert_eq!(reset(r#"{"command": 7}"#), Ok(false));
        assert_eq!(reset(r#"[{"command": 1}, {"command": "reset"}]"#), Ok(true));
        assert_eq!(reset(r#"[{"command": 1}, {"command": 1}]"#), Ok(false));
        assert_eq!(reset("[]"), Ok(false));
    }

    #[test]
    fn a_missing_command_is_the_first_enum_value() {
        assert_eq!(reset("{}"), Ok(true));
        assert_eq!(reset(r#"[{"other": 1}]"#), Ok(true));
    }

    #[test]
    fn refuses_what_json_net_refuses() {
        for body in [
            "",
            "reset",
            "null",
            "42",
            r#""reset""#,
            r#"{"command": "stop"}"#,
            r#"{"command": null}"#,
            r#"{"command": true}"#,
            r#"{"command": 0.5}"#,
            r#"{"command": 3000000000}"#,
            r#"[{"command": "reset"}, "x"]"#,
        ] {
            assert!(reset(body).is_err(), "{body:?}");
        }
    }
}
