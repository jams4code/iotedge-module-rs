//! What a call sends and how its end is reported, kept apart from the I/O
//! so it can be tested.

use std::time::{SystemTime, UNIX_EPOCH};

use iotedge_module::Error;
use serde_json::{Value, json};

/// Attempts per call when the request itself fails, as in the original.
pub(crate) const MAX_ATTEMPTS: u32 = 3;

/// The payload of call number `count`. The original writes the count as a
/// string, and Microsoft's receiver reads it that way.
pub(crate) fn payload(count: u64) -> Value {
    json!({ "Message": "Hello", "DirectMethodCount": count.to_string() })
}

/// How a failed request ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Failure {
    /// Try the same call again; after the last attempt, report 408 as the
    /// original does.
    Retry,
    /// Report this status.
    Status(i32),
    /// The client is shutting down.
    Closed,
}

/// Maps an error to the status the original reports for the matching C#
/// exception:
///
/// | Error | C# exception | Status |
/// |---|---|---|
/// | timeout, connection, TLS or token failure | transient `IotHubCommunicationException` | retried, then 408 |
/// | edgeHub answers 404 | `DeviceNotFoundException` | 404 |
/// | edgeHub answers 401 | `UnauthorizedException` | 401 |
/// | edgeHub answers another error | `IotHubException` | 424 |
/// | anything else | `Exception` | 500 |
pub(crate) fn failure(error: &Error) -> Failure {
    match error {
        Error::Closed => Failure::Closed,
        Error::Timeout { .. } | Error::Connect { .. } | Error::Tls(_) | Error::Workload { .. } => {
            Failure::Retry
        }
        Error::Invocation { status: 404, .. } => Failure::Status(404),
        Error::Invocation { status: 401, .. } => Failure::Status(401),
        Error::Invocation { .. } => Failure::Status(424),
        _ => Failure::Status(500),
    }
}

/// Status reported when every attempt failed with a retryable error.
pub(crate) const RETRIES_EXHAUSTED: i32 = 408;

/// Body of the event sent on `AnyOutput` after a successful call. The old
/// IoT Edge end-to-end tests look for it upstream to pass the test case.
pub(crate) fn event_body(module_id: &str, now: SystemTime) -> String {
    format!(
        "Source:{module_id}.send CreatedAt:{}.",
        invariant_general(now)
    )
}

/// A UTC time as .NET prints a `DateTime` in the invariant culture, the
/// culture of the original's container: `MM/dd/yyyy HH:mm:ss`.
fn invariant_general(time: SystemTime) -> String {
    let seconds = time
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let (year, month, day) = civil_from_days(seconds / 86_400);
    let of_day = seconds % 86_400;
    format!(
        "{month:02}/{day:02}/{year:04} {:02}:{:02}:{:02}",
        of_day / 3_600,
        of_day % 3_600 / 60,
        of_day % 60
    )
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

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn the_payload_carries_the_count_as_a_string() {
        assert_eq!(
            payload(7),
            json!({ "Message": "Hello", "DirectMethodCount": "7" })
        );
    }

    #[test]
    fn maps_errors_as_the_original_maps_exceptions() {
        let invocation = |status| Error::Invocation {
            status,
            message: String::new(),
        };
        assert_eq!(failure(&invocation(404)), Failure::Status(404));
        assert_eq!(failure(&invocation(401)), Failure::Status(401));
        assert_eq!(failure(&invocation(500)), Failure::Status(424));
        assert_eq!(failure(&invocation(504)), Failure::Status(424));
        assert_eq!(
            failure(&Error::Timeout {
                operation: "method invocation",
                after: Duration::from_secs(1)
            }),
            Failure::Retry
        );
        assert_eq!(failure(&Error::Closed), Failure::Closed);
        assert_eq!(
            failure(&Error::Protocol("unexpected".to_owned())),
            Failure::Status(500)
        );
    }

    #[test]
    fn the_event_names_the_module_and_the_time() {
        // 2026-12-16 21:30:05 UTC.
        let now = UNIX_EPOCH + Duration::from_secs(1_797_456_605);
        assert_eq!(
            event_body("directMethodSender", now),
            "Source:directMethodSender.send CreatedAt:12/16/2026 21:30:05."
        );
    }

    #[test]
    fn dates_follow_the_gregorian_calendar() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        // 2024-02-29, a leap day.
        assert_eq!(civil_from_days(19_782), (2024, 2, 29));
    }
}
