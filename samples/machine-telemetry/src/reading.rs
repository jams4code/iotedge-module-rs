//! A simulated machine and the readings it produces.

use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;

const NOMINAL_TEMPERATURE_C: f64 = 65.0;
const NOMINAL_RPM: i64 = 1_450;

/// One telemetry message, serialized as the `telemetry` output's JSON body.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Reading {
    pub(crate) machine_id: String,
    /// UTC, RFC 3339 with milliseconds.
    pub(crate) timestamp: String,
    /// Starts at 1 when the module starts; a reset means a restart.
    pub(crate) sequence: u64,
    pub(crate) temperature_c: f64,
    pub(crate) rpm: u32,
}

/// A machine drifting around its nominal temperature and speed.
pub(crate) struct Machine {
    id: String,
    sequence: u64,
    temperature_c: f64,
    rpm: i64,
    rng: fastrand::Rng,
    last: Option<Reading>,
}

impl Machine {
    pub(crate) fn new(machine_id: String) -> Self {
        Self::with_rng(machine_id, fastrand::Rng::new())
    }

    fn with_rng(machine_id: String, rng: fastrand::Rng) -> Self {
        Self {
            id: machine_id,
            sequence: 0,
            temperature_c: NOMINAL_TEMPERATURE_C,
            rpm: NOMINAL_RPM,
            rng,
            last: None,
        }
    }

    pub(crate) fn sample(&mut self, now: SystemTime) -> Reading {
        // Random walk with a pull back to nominal, so values stay plausible.
        let pull = (NOMINAL_TEMPERATURE_C - self.temperature_c) * 0.05;
        self.temperature_c = (self.temperature_c + self.rng.f64() - 0.5 + pull).clamp(20.0, 110.0);
        self.rpm =
            (self.rpm + self.rng.i64(-25..=25) + (NOMINAL_RPM - self.rpm) / 20).clamp(0, 3_000);
        self.sequence += 1;

        let reading = Reading {
            machine_id: self.id.clone(),
            timestamp: rfc3339_utc(now),
            sequence: self.sequence,
            temperature_c: (self.temperature_c * 10.0).round() / 10.0,
            rpm: u32::try_from(self.rpm).unwrap_or(0),
        };
        self.last = Some(reading.clone());
        reading
    }

    pub(crate) fn machine_id(&self) -> &str {
        &self.id
    }

    pub(crate) fn last(&self) -> Option<&Reading> {
        self.last.as_ref()
    }
}

/// Formats a time as `2026-12-03T09:15:30.123Z`.
pub(crate) fn rfc3339_utc(time: SystemTime) -> String {
    let since_epoch = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    let seconds = since_epoch.as_secs();
    let (year, month, day) = civil_from_days(seconds / 86_400);
    let of_day = seconds % 86_400;
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        of_day / 3_600,
        of_day % 3_600 / 60,
        of_day % 60,
        since_epoch.subsec_millis()
    )
}

/// Days since 1970-01-01 to a proleptic Gregorian date, after Howard
/// Hinnant's `civil_from_days`. Unsigned, since readings are after 1970.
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

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn at(seconds: u64, millis: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(seconds) + Duration::from_millis(millis)
    }

    #[test]
    fn formats_utc_timestamps() {
        assert_eq!(rfc3339_utc(at(0, 0)), "1970-01-01T00:00:00.000Z");
        assert_eq!(rfc3339_utc(at(951_782_400, 5)), "2000-02-29T00:00:00.005Z");
        assert_eq!(
            rfc3339_utc(at(1_700_000_000, 123)),
            "2023-11-14T22:13:20.123Z"
        );
        assert_eq!(
            rfc3339_utc(at(4_102_444_799, 999)),
            "2099-12-31T23:59:59.999Z"
        );
    }

    #[test]
    fn readings_are_sequenced_and_stay_in_range() {
        let mut machine = Machine::with_rng("press-4".into(), fastrand::Rng::with_seed(7));
        assert!(machine.last().is_none());
        for expected in 1..=10_000 {
            let reading = machine.sample(at(1_700_000_000, 0));
            assert_eq!(reading.sequence, expected);
            assert!((20.0..=110.0).contains(&reading.temperature_c));
            assert!(reading.rpm <= 3_000);
        }
        assert_eq!(machine.last().unwrap().sequence, 10_000);
    }

    #[test]
    fn serializes_with_the_documented_field_names() {
        let mut machine = Machine::with_rng("press-4".into(), fastrand::Rng::with_seed(1));
        let json = serde_json::to_value(machine.sample(at(0, 0))).unwrap();
        let mut keys: Vec<_> = json.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        assert_eq!(
            keys,
            ["machineId", "rpm", "sequence", "temperatureC", "timestamp"]
        );
    }
}
