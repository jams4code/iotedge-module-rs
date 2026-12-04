//! The desired properties `SendInterval` and `SendData`.
//!
//! The original casts them with Json.NET's explicit conversions, so a number
//! held in a string works and a fractional interval is rounded to whole
//! seconds. After every patch it reports both back as they now stand.

use std::time::Duration;

use serde_json::{Value, json};

/// How the module sends, as the twin last set it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Sending {
    /// Pause after each message.
    pub(crate) interval: Duration,
    /// Whether messages are sent at all. The temperature keeps moving either
    /// way.
    pub(crate) enabled: bool,
}

/// A desired value that was ignored, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Ignored {
    pub(crate) name: &'static str,
    pub(crate) value: String,
}

impl Sending {
    pub(crate) fn new(interval: Duration) -> Self {
        Self {
            interval,
            enabled: true,
        }
    }

    /// Applies `SendInterval` (whole seconds) and `SendData` from a full
    /// desired document or a patch; properties absent from it keep their
    /// value. Unusable values are left out and returned.
    pub(crate) fn apply(&mut self, desired: &Value) -> Vec<Ignored> {
        let mut ignored = Vec::new();
        if let Some(value) = desired.get("SendInterval") {
            match seconds(value) {
                Some(seconds) => self.interval = Duration::from_secs(seconds),
                None => ignored.push(Ignored {
                    name: "SendInterval",
                    value: value.to_string(),
                }),
            }
        }
        if let Some(value) = desired.get("SendData") {
            match flag(value) {
                Some(enabled) => self.enabled = enabled,
                None => ignored.push(Ignored {
                    name: "SendData",
                    value: value.to_string(),
                }),
            }
        }
        ignored
    }

    /// The reported patch the original sends after each desired patch:
    /// `{"SendData": true, "SendInterval": 5}`. The interval is in seconds,
    /// whole when it is whole, as .NET prints `TimeSpan.TotalSeconds`.
    pub(crate) fn reported(&self) -> Value {
        let interval = if self.interval.subsec_nanos() == 0 {
            json!(self.interval.as_secs())
        } else {
            json!(self.interval.as_secs_f64())
        };
        json!({ "SendData": self.enabled, "SendInterval": interval })
    }
}

/// A whole, non-negative number of seconds that fits a .NET `int`. A
/// fraction is rounded half to even, as `Convert.ToInt32` does.
fn seconds(value: &Value) -> Option<u64> {
    let seconds = match value {
        Value::Number(number) => {
            if let Some(whole) = number.as_u64() {
                whole
            } else {
                rounded_seconds(number.as_f64()?)?
            }
        }
        Value::String(text) => text.trim().parse().ok()?,
        _ => return None,
    };
    (seconds <= u64::from(i32::MAX.unsigned_abs())).then_some(seconds)
}

/// Rounds half to even, as `Convert.ToInt32` does. `None` below zero or
/// beyond `i32::MAX`.
fn rounded_seconds(value: f64) -> Option<u64> {
    let rounded = value.round_ties_even();
    if !(0.0..=f64::from(i32::MAX)).contains(&rounded) {
        return None;
    }
    // In range and whole, so the conversion is exact.
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "checked to be a whole number from 0 to i32::MAX"
    )]
    let whole = rounded as u64;
    Some(whole)
}

fn flag(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(flag) => Some(*flag),
        Value::String(text) if text.trim().eq_ignore_ascii_case("true") => Some(true),
        Value::String(text) if text.trim().eq_ignore_ascii_case("false") => Some(false),
        Value::Number(number) => number.as_f64().map(|value| value != 0.0),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sending() -> Sending {
        Sending::new(Duration::from_secs(5))
    }

    #[test]
    fn applies_both_properties() {
        let mut sending = sending();
        let ignored = sending.apply(&json!({"SendInterval": 2, "SendData": false, "$version": 3}));
        assert_eq!(ignored, Vec::new());
        assert_eq!(sending.interval, Duration::from_secs(2));
        assert!(!sending.enabled);
    }

    #[test]
    fn a_patch_without_them_changes_nothing() {
        let mut sending = sending();
        assert_eq!(
            sending.apply(&json!({"other": 1, "$version": 4})),
            Vec::new()
        );
        assert_eq!(sending, self::sending());
    }

    #[test]
    fn converts_like_json_net() {
        let mut sending = sending();
        sending.apply(&json!({"SendInterval": "7", "SendData": "False"}));
        assert_eq!(sending.interval, Duration::from_secs(7));
        assert!(!sending.enabled);
        sending.apply(&json!({"SendInterval": 2.5, "SendData": 1}));
        assert_eq!(sending.interval, Duration::from_secs(2));
        assert!(sending.enabled);
        sending.apply(&json!({"SendInterval": 3.5}));
        assert_eq!(sending.interval, Duration::from_secs(4));
        sending.apply(&json!({"SendInterval": 0}));
        assert_eq!(sending.interval, Duration::ZERO);
    }

    #[test]
    fn ignores_values_it_cannot_use() {
        let mut sending = sending();
        let ignored = sending.apply(&json!({
            "SendInterval": -1,
            "SendData": "maybe",
        }));
        assert_eq!(
            ignored,
            [
                Ignored {
                    name: "SendInterval",
                    value: "-1".into()
                },
                Ignored {
                    name: "SendData",
                    value: r#""maybe""#.into()
                },
            ]
        );
        assert_eq!(sending, self::sending());
        for value in [json!(null), json!(true), json!("x"), json!(3e10), json!({})] {
            assert_eq!(sending.apply(&json!({ "SendInterval": value })).len(), 1);
        }
        assert_eq!(sending, self::sending());
    }

    #[test]
    fn reports_like_the_original() {
        assert_eq!(
            sending().reported(),
            json!({"SendData": true, "SendInterval": 5})
        );
        let half = Sending {
            interval: Duration::from_millis(500),
            enabled: false,
        };
        assert_eq!(
            serde_json::to_string(&half.reported()).unwrap(),
            r#"{"SendData":false,"SendInterval":0.5}"#
        );
    }
}
