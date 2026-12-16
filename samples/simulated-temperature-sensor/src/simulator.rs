//! The simulated machine, step for step as `SendEvents` in the original.
//!
//! The machine temperature climbs from the minimum by 0.5 on average per
//! message (a random step between -0.25 and 1.25), then wanders by up to 0.5
//! either way once above the maximum. Pressure follows the temperature
//! linearly across its own range. Ambient temperature jitters by up to 0.5
//! around its setting; humidity is a random whole number from 24 to 26.

use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;

use crate::settings::Parameters;

/// The body of a `temperatureOutput` message, with the original's names.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MessageBody {
    pub(crate) machine: Machine,
    pub(crate) ambient: Ambient,
    /// UTC, ISO 8601, as Json.NET writes a UTC `DateTime`.
    pub(crate) time_created: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct Machine {
    /// Degrees Celsius.
    pub(crate) temperature: f64,
    /// psi.
    pub(crate) pressure: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct Ambient {
    /// Degrees Celsius.
    pub(crate) temperature: f64,
    /// Percent.
    pub(crate) humidity: i32,
}

pub(crate) struct Simulator {
    parameters: Parameters,
    /// Pressure gained per degree.
    ratio: f64,
    temperature: f64,
    rng: fastrand::Rng,
}

impl Simulator {
    pub(crate) fn new(parameters: Parameters, rng: fastrand::Rng) -> Self {
        Self {
            parameters,
            ratio: (parameters.machine_pressure_max - parameters.machine_pressure_min)
                / (parameters.machine_temp_max - parameters.machine_temp_min),
            temperature: parameters.machine_temp_min,
            rng,
        }
    }

    /// Moves the machine temperature one step. After a reset the ramp starts
    /// again from the minimum, and this step is taken from there.
    pub(crate) fn step(&mut self, reset: bool) {
        if reset {
            self.temperature = self.parameters.machine_temp_min;
        }
        if self.temperature > self.parameters.machine_temp_max {
            self.temperature += self.rng.f64() - 0.5;
        } else {
            self.temperature += -0.25 + self.rng.f64() * 1.5;
        }
    }

    /// The reading for the current step. The original draws the ambient
    /// values only for messages it sends, so this is called only then.
    pub(crate) fn reading(&mut self, time_created: String) -> MessageBody {
        let parameters = self.parameters;
        MessageBody {
            machine: Machine {
                temperature: self.temperature,
                pressure: parameters.machine_pressure_min
                    + (self.temperature - parameters.machine_temp_min) * self.ratio,
            },
            ambient: Ambient {
                temperature: parameters.ambient_temp + self.rng.f64() - 0.5,
                humidity: self.rng.i32(24..27),
            },
            time_created,
        }
    }

    #[cfg(test)]
    fn temperature(&self) -> f64 {
        self.temperature
    }
}

/// Formats a time the way Json.NET writes a UTC `DateTime`:
/// `2026-12-04T09:15:30.1234567Z`, seven fraction digits for the 100 ns
/// tick, trailing zeros dropped, and no fraction at all on a whole second.
pub(crate) fn time_created(time: SystemTime) -> String {
    let since_epoch = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    let seconds = since_epoch.as_secs();
    let (year, month, day) = civil_from_days(seconds / 86_400);
    let of_day = seconds % 86_400;
    let mut text = format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}",
        of_day / 3_600,
        of_day % 3_600 / 60,
        of_day % 60,
    );
    let ticks = since_epoch.subsec_nanos() / 100;
    if ticks > 0 {
        let fraction = format!("{ticks:07}");
        text.push('.');
        text.push_str(fraction.trim_end_matches('0'));
    }
    text.push('Z');
    text
}

/// Days since 1970-01-01 to a proleptic Gregorian date, after Howard
/// Hinnant's `civil_from_days`.
fn civil_from_days(days: u64) -> (u64, u64, u64) {
    let z = days + 719_468;
    let era = z / 146_097;
    let day_of_era = z % 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + u64::from(month <= 2);
    (year, month, day)
}

/// A random version 4 UUID in the lower-case form .NET's `Guid.ToString()`
/// gives. The original tags every message of a run with one such `batchId`.
pub(crate) fn batch_id(rng: &mut fastrand::Rng) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut bytes = [0_u8; 16];
    rng.fill(&mut bytes);
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let mut id = String::with_capacity(36);
    for (index, byte) in bytes.iter().enumerate() {
        if matches!(index, 4 | 6 | 8 | 10) {
            id.push('-');
        }
        id.push(char::from(HEX[usize::from(byte >> 4)]));
        id.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    id
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn simulator(seed: u64) -> Simulator {
        Simulator::new(Parameters::default(), fastrand::Rng::with_seed(seed))
    }

    #[test]
    fn climbs_from_the_minimum_then_wanders_above_the_maximum() {
        let mut simulator = simulator(3);
        let mut previous = simulator.temperature();
        let mut crossed_at = None;
        for step in 1..=2_000 {
            simulator.step(false);
            let delta = simulator.temperature() - previous;
            if previous > 100.0 {
                crossed_at.get_or_insert(step);
                assert!((-0.5..=0.5).contains(&delta), "step {step}: {delta}");
            } else {
                assert!((-0.25..=1.25).contains(&delta), "step {step}: {delta}");
            }
            previous = simulator.temperature();
        }
        // 79 degrees at 0.5 on average: around 160 steps.
        let crossed_at = crossed_at.expect("the ramp reaches the maximum");
        assert!((100..=260).contains(&crossed_at), "{crossed_at}");
    }

    #[test]
    fn reset_restarts_the_ramp() {
        let mut simulator = simulator(5);
        for _ in 0..300 {
            simulator.step(false);
        }
        assert!(simulator.temperature() > 90.0);
        simulator.step(true);
        assert!((20.75..=22.25).contains(&simulator.temperature()));
    }

    #[test]
    fn pressure_follows_temperature_and_ambient_stays_in_range() {
        let mut simulator = simulator(11);
        for _ in 0..1_000 {
            simulator.step(false);
            let reading = simulator.reading(String::new());
            let expected = 1.0 + (reading.machine.temperature - 21.0) * 9.0 / 79.0;
            assert!((reading.machine.pressure - expected).abs() < 1e-9);
            assert!((20.5..21.5).contains(&reading.ambient.temperature));
            assert!((24..=26).contains(&reading.ambient.humidity));
        }
    }

    #[test]
    fn serializes_like_the_original() {
        let body = MessageBody {
            machine: Machine {
                temperature: 21.5,
                pressure: 1.0,
            },
            ambient: Ambient {
                temperature: 20.75,
                humidity: 25,
            },
            time_created: "2026-12-04T09:15:30.1234567Z".into(),
        };
        assert_eq!(
            serde_json::to_string(&body).unwrap(),
            r#"{"machine":{"temperature":21.5,"pressure":1.0},"ambient":{"temperature":20.75,"humidity":25},"timeCreated":"2026-12-04T09:15:30.1234567Z"}"#
        );
    }

    #[test]
    fn formats_time_like_json_net() {
        let at = |seconds, nanos| UNIX_EPOCH + Duration::new(seconds, nanos);
        assert_eq!(time_created(at(0, 0)), "1970-01-01T00:00:00Z");
        assert_eq!(
            time_created(at(1_700_000_000, 123_456_789)),
            "2023-11-14T22:13:20.1234567Z"
        );
        assert_eq!(
            time_created(at(951_782_400, 500_000_000)),
            "2000-02-29T00:00:00.5Z"
        );
        assert_eq!(
            time_created(at(4_102_444_799, 10_000)),
            "2099-12-31T23:59:59.00001Z"
        );
        // Below one tick is below .NET's precision.
        assert_eq!(time_created(at(60, 99)), "1970-01-01T00:01:00Z");
    }

    #[test]
    fn batch_ids_are_version_4_uuids() {
        let mut rng = fastrand::Rng::with_seed(2);
        let id = batch_id(&mut rng);
        assert_eq!(id.len(), 36);
        let groups: Vec<&str> = id.split('-').collect();
        assert_eq!(
            groups.iter().map(|group| group.len()).collect::<Vec<_>>(),
            [8, 4, 4, 4, 12]
        );
        assert!(groups[2].starts_with('4'));
        assert!(matches!(groups[3].as_bytes()[0], b'8' | b'9' | b'a' | b'b'));
        assert!(
            id.bytes()
                .all(|byte| byte == b'-' || byte.is_ascii_hexdigit())
        );
        assert_eq!(id, id.to_ascii_lowercase());
        assert_ne!(id, batch_id(&mut rng));
    }
}
