//! Settings from the environment, read the way the original reads them.
//!
//! The C# module builds a .NET configuration from `config/appsettings.json`
//! and environment variables. .NET compares configuration keys without case,
//! so `MessageCount` and `MESSAGECOUNT` are the same setting; so are they here.

use std::fmt;
use std::time::Duration;

/// Settings with the original's defaults.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Settings {
    /// Pause after each message (`MessageDelay`, default 5 s).
    pub(crate) message_delay: Duration,
    /// Messages to send before stopping (`MessageCount`, default 500).
    /// Negative means no limit.
    pub(crate) message_count: i32,
    pub(crate) simulator: Parameters,
    /// `RuntimeLogLevel`, default `info`.
    pub(crate) log_level: String,
    /// `ClientTransportType`, if set. This port speaks MQTT only.
    pub(crate) transport: Option<String>,
}

/// The ranges the simulated machine moves in.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Parameters {
    pub(crate) machine_temp_min: f64,
    pub(crate) machine_temp_max: f64,
    pub(crate) machine_pressure_min: f64,
    pub(crate) machine_pressure_max: f64,
    pub(crate) ambient_temp: f64,
}

impl Default for Parameters {
    fn default() -> Self {
        Self {
            machine_temp_min: 21.0,
            machine_temp_max: 100.0,
            machine_pressure_min: 1.0,
            machine_pressure_max: 10.0,
            ambient_temp: 21.0,
        }
    }
}

/// A setting that is present but cannot be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SettingError {
    name: &'static str,
    value: String,
    expected: &'static str,
}

impl fmt::Display for SettingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "setting {} is {:?}, expected {}",
            self.name, self.value, self.expected
        )
    }
}

impl std::error::Error for SettingError {}

impl Settings {
    /// Reads the settings from the process environment.
    pub(crate) fn from_env() -> Result<Self, SettingError> {
        let variables: Vec<(String, String)> = std::env::vars().collect();
        Self::from_lookup(|name| {
            variables
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.clone())
        })
    }

    /// Reads the settings through `lookup`, which finds a value by name.
    pub(crate) fn from_lookup(
        lookup: impl Fn(&str) -> Option<String>,
    ) -> Result<Self, SettingError> {
        let defaults = Parameters::default();
        let message_delay = match lookup("MessageDelay") {
            None => Duration::from_secs(5),
            Some(value) => parse_timespan(&value).ok_or(SettingError {
                name: "MessageDelay",
                value,
                expected: "a .NET TimeSpan such as 00:00:05 or 00:00:00.500",
            })?,
        };
        let message_count = match lookup("MessageCount") {
            None => 500,
            Some(value) => value.trim().parse().map_err(|_| SettingError {
                name: "MessageCount",
                value,
                expected: "a whole number; -1 for no limit",
            })?,
        };
        let simulator = Parameters {
            machine_temp_min: number(&lookup, "machineTempMin", defaults.machine_temp_min)?,
            machine_temp_max: number(&lookup, "machineTempMax", defaults.machine_temp_max)?,
            machine_pressure_min: number(
                &lookup,
                "machinePressureMin",
                defaults.machine_pressure_min,
            )?,
            machine_pressure_max: number(
                &lookup,
                "machinePressureMax",
                defaults.machine_pressure_max,
            )?,
            ambient_temp: number(&lookup, "ambientTemp", defaults.ambient_temp)?,
        };
        // The pressure follows the temperature through a ratio of the two
        // ranges; an empty temperature range would divide by zero.
        if simulator.machine_temp_max <= simulator.machine_temp_min {
            return Err(SettingError {
                name: "machineTempMax",
                value: simulator.machine_temp_max.to_string(),
                expected: "a value above machineTempMin",
            });
        }
        Ok(Self {
            message_delay,
            message_count,
            simulator,
            log_level: lookup("RuntimeLogLevel").unwrap_or_else(|| "info".to_owned()),
            transport: lookup("ClientTransportType"),
        })
    }

    /// Whether `MessageCount` asks for messages without end.
    pub(crate) fn unlimited(&self) -> bool {
        self.message_count < 0
    }
}

fn number(
    lookup: &impl Fn(&str) -> Option<String>,
    name: &'static str,
    default: f64,
) -> Result<f64, SettingError> {
    let Some(value) = lookup(name) else {
        return Ok(default);
    };
    match value.trim().parse::<f64>() {
        Ok(number) if number.is_finite() => Ok(number),
        _ => Err(SettingError {
            name,
            value,
            expected: "a number",
        }),
    }
}

/// Parses a .NET `TimeSpan` in the invariant formats `TimeSpan.Parse`
/// accepts: `d`, `[d.]hh:mm`, `[d.]hh:mm:ss[.fffffff]` and
/// `d:hh:mm:ss[.fffffff]`. As in .NET, a bare number is a count of days.
/// Negative values are refused: a negative delay has no meaning here.
pub(crate) fn parse_timespan(text: &str) -> Option<Duration> {
    let parts: Vec<&str> = text.trim().split(':').collect();
    let (days, hours, minutes, seconds) = match parts.as_slice() {
        [days] => (digits(days)?, 0, 0, "0"),
        [hours, minutes] => {
            let (days, hours) = days_and_hours(hours)?;
            (days, hours, digits(minutes)?, "0")
        }
        [hours, minutes, seconds] => {
            let (days, hours) = days_and_hours(hours)?;
            (days, hours, digits(minutes)?, *seconds)
        }
        [days, hours, minutes, seconds] => {
            (digits(days)?, digits(hours)?, digits(minutes)?, *seconds)
        }
        _ => return None,
    };
    let (whole_seconds, nanos) = seconds_and_fraction(seconds)?;
    if hours > 23 || minutes > 59 || whole_seconds > 59 {
        return None;
    }
    let total = days
        .checked_mul(86_400)?
        .checked_add(hours * 3_600 + minutes * 60 + whole_seconds)?;
    Some(Duration::new(total, nanos))
}

fn days_and_hours(text: &str) -> Option<(u64, u64)> {
    match text.split_once('.') {
        Some((days, hours)) => Some((digits(days)?, digits(hours)?)),
        None => Some((0, digits(text)?)),
    }
}

/// Seconds with up to seven fraction digits, the precision of a .NET tick.
fn seconds_and_fraction(text: &str) -> Option<(u64, u32)> {
    let Some((seconds, fraction)) = text.split_once('.') else {
        return Some((digits(text)?, 0));
    };
    if !is_digits(fraction) || fraction.len() > 7 {
        return None;
    }
    let ticks: u32 = fraction.parse().ok()?;
    let scale = 10_u32.pow(7 - u32::try_from(fraction.len()).ok()?);
    Some((digits(seconds)?, ticks * scale * 100))
}

fn digits(text: &str) -> Option<u64> {
    if is_digits(text) {
        text.parse().ok()
    } else {
        None
    }
}

fn is_digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn settings(pairs: &[(&str, &str)]) -> Result<Settings, SettingError> {
        let values: HashMap<String, String> = pairs
            .iter()
            .map(|(key, value)| (key.to_ascii_lowercase(), (*value).to_owned()))
            .collect();
        Settings::from_lookup(|name| values.get(&name.to_ascii_lowercase()).cloned())
    }

    #[test]
    fn defaults_match_the_original() {
        let settings = settings(&[]).unwrap();
        assert_eq!(settings.message_delay, Duration::from_secs(5));
        assert_eq!(settings.message_count, 500);
        assert!(!settings.unlimited());
        assert_eq!(settings.simulator, Parameters::default());
        assert_eq!(settings.log_level, "info");
        assert_eq!(settings.transport, None);
    }

    #[test]
    fn reads_every_setting() {
        let settings = settings(&[
            ("MessageDelay", "00:00:00.250"),
            ("MessageCount", "-1"),
            ("machineTempMin", "10"),
            ("machineTempMax", "90.5"),
            ("machinePressureMin", "2"),
            ("machinePressureMax", "8"),
            ("ambientTemp", "19.5"),
            ("RuntimeLogLevel", "debug"),
            ("ClientTransportType", "Mqtt_Tcp_Only"),
        ])
        .unwrap();
        assert_eq!(settings.message_delay, Duration::from_millis(250));
        assert!(settings.unlimited());
        assert_eq!(
            settings.simulator,
            Parameters {
                machine_temp_min: 10.0,
                machine_temp_max: 90.5,
                machine_pressure_min: 2.0,
                machine_pressure_max: 8.0,
                ambient_temp: 19.5,
            }
        );
        assert_eq!(settings.log_level, "debug");
        assert_eq!(settings.transport.as_deref(), Some("Mqtt_Tcp_Only"));
    }

    #[test]
    fn names_ignore_case_as_in_dotnet() {
        let values = [("MESSAGECOUNT", "7")];
        let settings = Settings::from_lookup(|name| {
            values
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| (*value).to_owned())
        })
        .unwrap();
        assert_eq!(settings.message_count, 7);
    }

    #[test]
    fn unusable_values_name_the_setting() {
        let error = settings(&[("MessageDelay", "five seconds")]).unwrap_err();
        assert!(error.to_string().contains("MessageDelay"), "{error}");
        assert!(settings(&[("MessageCount", "1.5")]).is_err());
        assert!(settings(&[("ambientTemp", "warm")]).is_err());
        assert!(settings(&[("ambientTemp", "NaN")]).is_err());
        let error = settings(&[("machineTempMin", "50"), ("machineTempMax", "50")]).unwrap_err();
        assert!(error.to_string().contains("machineTempMax"), "{error}");
    }

    #[test]
    fn parses_dotnet_timespans() {
        let cases = [
            ("00:00:05", Duration::from_secs(5)),
            ("0:0:1", Duration::from_secs(1)),
            ("00:00:00.5", Duration::from_millis(500)),
            ("00:00:00.0100000", Duration::from_millis(10)),
            ("00:00:00.0000001", Duration::from_nanos(100)),
            ("00:01", Duration::from_secs(60)),
            ("01:02:03", Duration::from_secs(3_723)),
            ("1.00:00:00", Duration::from_secs(86_400)),
            ("2.03:00", Duration::from_secs(2 * 86_400 + 3 * 3_600)),
            (
                "1:02:03:04",
                Duration::from_secs(86_400 + 2 * 3_600 + 3 * 60 + 4),
            ),
            ("5", Duration::from_secs(5 * 86_400)),
            (" 00:00:05 ", Duration::from_secs(5)),
        ];
        for (text, expected) in cases {
            assert_eq!(parse_timespan(text), Some(expected), "{text}");
        }
    }

    #[test]
    fn refuses_what_dotnet_refuses_and_negative_delays() {
        for text in [
            "",
            "abc",
            "24:00:00",
            "00:60:00",
            "00:00:60",
            "00:00:05.12345678",
            "00:00:05.",
            "-00:00:05",
            "1.5",
            "1:2:3:4:5",
            "00:+1:00",
        ] {
            assert_eq!(parse_timespan(text), None, "{text:?}");
        }
    }
}
