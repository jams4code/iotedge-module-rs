//! The `samplingIntervalMs` desired property.
//!
//! Every decision is acknowledged in the reported properties with the IoT
//! Plug and Play convention for writable properties, which Azure tooling
//! already understands:
//!
//! ```json
//! { "samplingIntervalMs": { "value": 1000, "ac": 200, "av": 7, "ad": "applied" } }
//! ```
//!
//! `value` is the interval in use, `ac` a status code, `av` the desired
//! version the decision answers, `ad` a description. An invalid value keeps
//! the last valid interval and says why, with `ac` 400.

use std::time::Duration;

use iotedge_module::{DesiredUpdate, UpdateKind};
use serde_json::{Value, json};

pub(crate) const PROPERTY: &str = "samplingIntervalMs";
pub(crate) const DEFAULT_MS: u64 = 1_000;
pub(crate) const MIN_MS: u64 = 100;
pub(crate) const MAX_MS: u64 = 3_600_000;

/// The interval in use and how desired updates change it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SamplingInterval {
    ms: u64,
}

impl Default for SamplingInterval {
    fn default() -> Self {
        Self { ms: DEFAULT_MS }
    }
}

impl SamplingInterval {
    pub(crate) fn millis(self) -> u64 {
        self.ms
    }

    pub(crate) fn period(self) -> Duration {
        Duration::from_millis(self.ms)
    }

    /// Applies a desired update. Returns the reported patch acknowledging
    /// it, or `None` when the update does not concern the interval.
    pub(crate) fn apply(&mut self, update: &DesiredUpdate) -> Option<Value> {
        let (code, description) = match (update.kind, update.properties.get(PROPERTY)) {
            // A patch that does not mention the property leaves it alone.
            (UpdateKind::Patch, None) => return None,
            // Absent from the full document, or removed by a patch: default.
            (UpdateKind::Full, None) | (_, Some(Value::Null)) => {
                self.ms = DEFAULT_MS;
                (200, format!("not set; default of {DEFAULT_MS} ms applied"))
            }
            (_, Some(value)) => match validate(value) {
                Ok(ms) => {
                    self.ms = ms;
                    (200, "applied".to_owned())
                }
                Err(reason) => (400, format!("{reason}; keeping {} ms", self.ms)),
            },
        };
        Some(
            json!({ PROPERTY: { "value": self.ms, "ac": code, "av": update.version, "ad": description } }),
        )
    }
}

fn validate(value: &Value) -> Result<u64, String> {
    let Some(ms) = value.as_u64() else {
        return Err(format!(
            "{PROPERTY} must be a whole number of milliseconds, got {value}"
        ));
    };
    if !(MIN_MS..=MAX_MS).contains(&ms) {
        return Err(format!(
            "{PROPERTY} must be between {MIN_MS} and {MAX_MS}, got {ms}"
        ));
    }
    Ok(ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn update(kind: UpdateKind, version: i64, properties: Value) -> DesiredUpdate {
        DesiredUpdate {
            kind,
            version,
            properties,
        }
    }

    #[test]
    fn a_valid_value_is_applied_and_acknowledged_with_its_version() {
        let mut interval = SamplingInterval::default();
        let report = interval
            .apply(&update(UpdateKind::Patch, 4, json!({ PROPERTY: 250 })))
            .unwrap();
        assert_eq!(interval.millis(), 250);
        assert_eq!(
            report,
            json!({ PROPERTY: { "value": 250, "ac": 200, "av": 4, "ad": "applied" } })
        );
    }

    #[test]
    fn an_invalid_value_keeps_the_last_valid_one_and_says_why() {
        let mut interval = SamplingInterval::default();
        interval.apply(&update(UpdateKind::Patch, 2, json!({ PROPERTY: 500 })));
        for (bad, reason) in [
            (json!(50), "between 100 and 3600000, got 50"),
            (json!(3_600_001), "got 3600001"),
            (json!(-1), "whole number"),
            (json!(1.5), "whole number"),
            (json!("1000"), "whole number"),
        ] {
            let report = interval
                .apply(&update(UpdateKind::Patch, 3, json!({ PROPERTY: bad })))
                .unwrap();
            assert_eq!(interval.millis(), 500);
            let ack = &report[PROPERTY];
            assert_eq!(
                (ack["value"].clone(), ack["ac"].clone(), ack["av"].clone()),
                (json!(500), json!(400), json!(3))
            );
            let description = ack["ad"].as_str().unwrap();
            assert!(
                description.contains(reason) && description.ends_with("keeping 500 ms"),
                "{description}"
            );
        }
    }

    #[test]
    fn the_bounds_are_inclusive() {
        let mut interval = SamplingInterval::default();
        interval.apply(&update(UpdateKind::Patch, 2, json!({ PROPERTY: MIN_MS })));
        assert_eq!(interval.millis(), MIN_MS);
        interval.apply(&update(UpdateKind::Patch, 3, json!({ PROPERTY: MAX_MS })));
        assert_eq!(interval.millis(), MAX_MS);
    }

    #[test]
    fn patches_about_other_properties_are_ignored() {
        let mut interval = SamplingInterval::default();
        assert!(
            interval
                .apply(&update(UpdateKind::Patch, 2, json!({ "other": 1 })))
                .is_none()
        );
        assert_eq!(interval, SamplingInterval::default());
    }

    #[test]
    fn a_missing_or_removed_value_falls_back_to_the_default() {
        let mut interval = SamplingInterval::default();
        interval.apply(&update(UpdateKind::Patch, 2, json!({ PROPERTY: 300 })));
        let report = interval
            .apply(&update(UpdateKind::Patch, 3, json!({ PROPERTY: null })))
            .unwrap();
        assert_eq!(
            (interval.millis(), report[PROPERTY]["ac"].clone()),
            (DEFAULT_MS, json!(200))
        );

        interval.apply(&update(UpdateKind::Patch, 4, json!({ PROPERTY: 300 })));
        let report = interval
            .apply(&update(UpdateKind::Full, 9, json!({ "$version": 9 })))
            .unwrap();
        assert_eq!(
            (interval.millis(), report[PROPERTY]["av"].clone()),
            (DEFAULT_MS, json!(9))
        );
    }
}
