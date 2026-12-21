//! Settings from the environment, read the way the original reads them.
//!
//! The C# module builds a .NET configuration from environment variables.
//! .NET compares configuration keys without case, so `TargetModuleId` and
//! `TARGETMODULEID` are the same setting; so are they here.
//!
//! The original also reads `config/settings.json`, but its image ships
//! `config/appsettings.json`, which it never opens. Its 10-second
//! `DirectMethodFrequency` therefore never applies: the effective default is
//! the code's 5 seconds, which the port uses.

use std::fmt;
use std::time::Duration;

/// Settings with the original's defaults.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Settings {
    /// Device of the target module: this device (`IOTEDGE_DEVICEID`).
    pub(crate) device_id: String,
    /// This module (`IOTEDGE_MODULEID`); names the source of each event.
    pub(crate) module_id: String,
    /// Module to call (`TargetModuleId`).
    pub(crate) target_module_id: String,
    /// Method to call (`DirectMethodName`).
    pub(crate) method_name: String,
    /// Pause before each call (`DirectMethodFrequency`).
    pub(crate) frequency: Duration,
    /// How long to keep calling; zero for no end (`testDuration`).
    pub(crate) test_duration: Duration,
    /// Pause before the first connection (`testStartDelay`).
    pub(crate) start_delay: Duration,
    /// Whether each successful call is reported as an event on `AnyOutput`.
    /// The original does so when it has no test result coordinator and the
    /// result type is the legacy one, its defaults.
    pub(crate) report_events: bool,
    /// `ReportingEndpointUrl`, kept for the warning: not ported.
    pub(crate) reporting_endpoint: Option<String>,
    /// `TransportType`, kept for the warning: the port speaks MQTT.
    pub(crate) transport: Option<String>,
    /// `RuntimeLogLevel`.
    pub(crate) log_level: String,
}

/// A setting that is missing or cannot be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SettingError {
    name: &'static str,
    value: Option<String>,
    expected: &'static str,
}

impl fmt::Display for SettingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.value {
            Some(value) => write!(
                f,
                "setting {} is {value:?}, expected {}",
                self.name, self.expected
            ),
            None => write!(
                f,
                "setting {} is missing, expected {}",
                self.name, self.expected
            ),
        }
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
        let required = |name: &'static str| {
            lookup(name)
                .filter(|value| !value.trim().is_empty())
                .ok_or(SettingError {
                    name,
                    value: None,
                    expected: "a value; IoT Edge sets it for every module",
                })
        };
        let duration = |name: &'static str, default: Duration| match lookup(name) {
            None => Ok(default),
            Some(value) => parse_timespan(&value).ok_or(SettingError {
                name,
                value: Some(value),
                expected: "a .NET TimeSpan such as 00:00:05, not negative",
            }),
        };

        // Calls from the cloud need IoT Hub service credentials, which a
        // module SDK does not hold; only calls through edgeHub are ported.
        if let Some(source) =
            lookup("InvocationSource").filter(|source| !source.trim().eq_ignore_ascii_case("Local"))
        {
            return Err(SettingError {
                name: "InvocationSource",
                value: Some(source),
                expected: "Local: calls from the cloud are not ported",
            });
        }
        // Enum.Parse, which the original uses here, is case-sensitive.
        let legacy = match lookup("DirectMethodResultType").as_deref() {
            None | Some("LegacyDirectMethodTestResult") => true,
            Some("DirectMethodTestResult") => false,
            Some(other) => {
                return Err(SettingError {
                    name: "DirectMethodResultType",
                    value: Some(other.to_owned()),
                    expected: "LegacyDirectMethodTestResult or DirectMethodTestResult",
                });
            }
        };
        let reporting_endpoint = lookup("ReportingEndpointUrl");

        let target_module_id = match lookup("TargetModuleId") {
            None => "DirectMethodReceiver".to_owned(),
            Some(value) if value.trim().is_empty() => {
                return Err(SettingError {
                    name: "TargetModuleId",
                    value: Some(value),
                    expected: "a module name",
                });
            }
            Some(value) => value,
        };

        Ok(Self {
            device_id: required("IOTEDGE_DEVICEID")?,
            module_id: required("IOTEDGE_MODULEID")?,
            target_module_id,
            method_name: lookup("DirectMethodName")
                .unwrap_or_else(|| "HelloWorldMethod".to_owned()),
            frequency: duration("DirectMethodFrequency", Duration::from_secs(5))?,
            test_duration: duration("testDuration", Duration::ZERO)?,
            start_delay: duration("testStartDelay", Duration::ZERO)?,
            report_events: legacy && reporting_endpoint.is_none(),
            reporting_endpoint,
            transport: lookup("TransportType"),
            log_level: lookup("RuntimeLogLevel").unwrap_or_else(|| "info".to_owned()),
        })
    }
}

impl fmt::Display for Settings {
    /// The settings as the original logs them at start, without secrets.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "Settings:")?;
        writeln!(f, "ModuleId={}", self.module_id)?;
        writeln!(f, "DeviceId={}", self.device_id)?;
        writeln!(f, "TargetModuleId={}", self.target_module_id)?;
        writeln!(f, "TestDuration={}", timespan_text(self.test_duration))?;
        writeln!(f, "TestStartDelay={}", timespan_text(self.start_delay))?;
        writeln!(f, "DirectMethodName={}", self.method_name)?;
        writeln!(f, "DirectMethodFrequency={}", timespan_text(self.frequency))?;
        writeln!(f, "InvocationSource=Local")?;
        write!(f, "ReportEvents={}", self.report_events)
    }
}

/// A duration in .NET's constant `TimeSpan` format, `[d.]hh:mm:ss[.fffffff]`,
/// the way the original prints its settings.
pub(crate) fn timespan_text(duration: Duration) -> String {
    let seconds = duration.as_secs();
    let (days, of_day) = (seconds / 86_400, seconds % 86_400);
    let days = if days > 0 {
        format!("{days}.")
    } else {
        String::new()
    };
    let ticks = duration.subsec_nanos() / 100;
    let fraction = if ticks > 0 {
        format!(".{ticks:07}")
    } else {
        String::new()
    };
    format!(
        "{days}{:02}:{:02}:{:02}{fraction}",
        of_day / 3_600,
        of_day % 3_600 / 60,
        of_day % 60
    )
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

    const IDENTITY: [(&str, &str); 2] =
        [("IOTEDGE_DEVICEID", "gw1"), ("IOTEDGE_MODULEID", "sender")];

    fn settings(pairs: &[(&str, &str)]) -> Result<Settings, SettingError> {
        let values: HashMap<String, String> = IDENTITY
            .iter()
            .chain(pairs)
            .map(|(key, value)| (key.to_ascii_lowercase(), (*value).to_owned()))
            .collect();
        Settings::from_lookup(|name| values.get(&name.to_ascii_lowercase()).cloned())
    }

    #[test]
    fn defaults_match_what_the_original_runs_with() {
        let settings = settings(&[]).unwrap();
        assert_eq!(settings.device_id, "gw1");
        assert_eq!(settings.module_id, "sender");
        assert_eq!(settings.target_module_id, "DirectMethodReceiver");
        assert_eq!(settings.method_name, "HelloWorldMethod");
        assert_eq!(settings.frequency, Duration::from_secs(5));
        assert_eq!(settings.test_duration, Duration::ZERO);
        assert_eq!(settings.start_delay, Duration::ZERO);
        assert!(settings.report_events);
    }

    #[test]
    fn reads_every_setting_without_case() {
        let settings = settings(&[
            ("targetmoduleid", "filter"),
            ("DIRECTMETHODNAME", "ping"),
            ("DirectMethodFrequency", "00:00:00.250"),
            ("TestDuration", "00:10:00"),
            ("testStartDelay", "00:00:30"),
            ("invocationsource", "local"),
        ])
        .unwrap();
        assert_eq!(settings.target_module_id, "filter");
        assert_eq!(settings.method_name, "ping");
        assert_eq!(settings.frequency, Duration::from_millis(250));
        assert_eq!(settings.test_duration, Duration::from_secs(600));
        assert_eq!(settings.start_delay, Duration::from_secs(30));
    }

    #[test]
    fn events_only_with_the_original_defaults() {
        assert!(
            !settings(&[("ReportingEndpointUrl", "http://trc:5001")])
                .unwrap()
                .report_events
        );
        assert!(
            !settings(&[("DirectMethodResultType", "DirectMethodTestResult")])
                .unwrap()
                .report_events
        );
        assert!(
            settings(&[("DirectMethodResultType", "LegacyDirectMethodTestResult")])
                .unwrap()
                .report_events
        );
    }

    #[test]
    fn refuses_what_it_cannot_do_and_names_the_setting() {
        for (name, value) in [
            ("InvocationSource", "Cloud"),
            ("DirectMethodResultType", "legacydirectmethodtestresult"),
            ("DirectMethodFrequency", "-00:00:05"),
            ("testDuration", "ten minutes"),
            ("TargetModuleId", " "),
        ] {
            let error = settings(&[(name, value)]).unwrap_err();
            assert!(error.to_string().contains(name), "{error}");
        }
    }

    #[test]
    fn identity_comes_from_iot_edge() {
        let error = Settings::from_lookup(|_| None).unwrap_err();
        assert!(error.to_string().contains("IOTEDGE_DEVICEID"), "{error}");
    }

    #[test]
    fn prints_timespans_as_dotnet_does() {
        assert_eq!(timespan_text(Duration::ZERO), "00:00:00");
        assert_eq!(timespan_text(Duration::from_secs(5)), "00:00:05");
        assert_eq!(
            timespan_text(Duration::from_millis(250)),
            "00:00:00.2500000"
        );
        assert_eq!(timespan_text(Duration::from_secs(90_061)), "1.01:01:01");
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
