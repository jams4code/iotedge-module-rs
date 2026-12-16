//! `interop-probe`: the Rust end of the interoperability tests in
//! `docs/interop.md`. It runs next to Microsoft's own C# modules and records
//! what crosses between them.
//!
//! - Every message it receives, on any input, is written to standard output
//!   as one JSON line with all its metadata, so a run can be compared field
//!   by field with what the sender sent.
//! - Every `PROBE_SEND_INTERVAL` seconds (default 10, `0` to stop) it sends
//!   on output `probe` a reading in the simulated temperature sensor's shape,
//!   hot enough for Microsoft's `TemperatureFilter` to pass on, with property
//!   values that hold every character the MQTT property bag has to escape.
//!   Routed through the filter and back, it shows the encoding survives both
//!   SDKs in both directions.
//! - Every `PROBE_INVOKE_INTERVAL` seconds (default 10) it calls
//!   `PROBE_METHOD` (default `HelloWorldMethod`) on `PROBE_TARGET_MODULE`
//!   (default `DirectMethodReceiver`, empty to stop) and records the status
//!   and payload. At start it also calls a module that does not exist, to
//!   record edgeHub's answer.
//!
//! Diagnostics go to standard error, so standard output holds only records.

use std::collections::BTreeMap;
use std::process::ExitCode;
use std::time::Duration;

use iotedge_module::{Message, MethodInvocation, ModuleClient};
use serde_json::{Value, json};
use tokio::signal::unix::{SignalKind, signal};
use tokio::time::{Interval, MissedTickBehavior};

/// Output for the probe's own messages.
const OUTPUT: &str = "probe";
/// A module id no deployment uses.
const MISSING_MODULE: &str = "interop-probe-missing-module";
/// Characters with a meaning in an MQTT topic: the property bag's separators
/// (`&`, `=`), the level separator (`/`), the wildcards (`+`, `#`), the escape
/// character (`%`), the query mark (`?`) and a space.
const RESERVED: &str = "a&b=c/d+e#f%g?h i";
/// Two-, three- and four-byte UTF-8.
const NON_ASCII: &str = "é ü ß 東京 🚀";
/// Above `TemperatureFilter`'s default threshold of 25.
const PROBE_TEMPERATURE: f64 = 30.5;

type BoxError = Box<dyn std::error::Error + Send + Sync>;

#[derive(Debug, Clone, PartialEq, Eq)]
struct Settings {
    send_interval: Option<Duration>,
    target_module: Option<String>,
    method: String,
    invoke_interval: Duration,
}

impl Settings {
    fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let seconds = |name: &str, default: u64| -> Result<u64, String> {
            lookup(name).map_or(Ok(default), |value| {
                value
                    .trim()
                    .parse()
                    .map_err(|_| format!("{name} is {value:?}, expected whole seconds"))
            })
        };
        let send = seconds("PROBE_SEND_INTERVAL", 10)?;
        let invoke = seconds("PROBE_INVOKE_INTERVAL", 10)?;
        if invoke == 0 {
            return Err("PROBE_INVOKE_INTERVAL must be at least 1".into());
        }
        let target = lookup("PROBE_TARGET_MODULE").unwrap_or_else(|| "DirectMethodReceiver".into());
        Ok(Self {
            send_interval: (send > 0).then(|| Duration::from_secs(send)),
            target_module: Some(target.trim().to_owned()).filter(|target| !target.is_empty()),
            method: lookup("PROBE_METHOD").unwrap_or_else(|| "HelloWorldMethod".into()),
            invoke_interval: Duration::from_secs(invoke),
        })
    }
}

fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_target(false)
        .init();
    let settings = match Settings::from_lookup(|name| std::env::var(name).ok()) {
        Ok(settings) => settings,
        Err(error) => {
            tracing::error!(%error, "cannot start");
            return ExitCode::FAILURE;
        }
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            tracing::error!(%error, "cannot start the async runtime");
            return ExitCode::FAILURE;
        }
    };
    match runtime.block_on(run(settings)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!(%error, "interop-probe stopped");
            ExitCode::FAILURE
        }
    }
}

async fn run(settings: Settings) -> Result<(), BoxError> {
    let client = ModuleClient::from_env()?;
    let device_id = client.environment().device_id.clone();
    let mut inputs = client.inputs()?;
    let mut terminate = signal(SignalKind::terminate())?;
    tracing::info!(?settings, "interop-probe started");

    client.wait_connected().await?;
    tokio::spawn(invoke(
        client.clone(),
        device_id.clone(),
        MISSING_MODULE.to_owned(),
        settings.method.clone(),
        0,
    ));

    let mut sending = settings.send_interval.map(every);
    let mut invoking = settings
        .target_module
        .as_ref()
        .map(|_| every(settings.invoke_interval));
    let (mut sent, mut invoked) = (0_u64, 0_u64);
    loop {
        tokio::select! {
            Some(input) = inputs.recv() => {
                emit(&received(input.input_name(), input.message()));
                input.complete();
            }
            () = tick(&mut sending) => {
                sent += 1;
                tokio::spawn(send(client.clone(), sent));
            }
            () = tick(&mut invoking) => {
                invoked += 1;
                if let Some(target) = &settings.target_module {
                    tokio::spawn(invoke(
                        client.clone(),
                        device_id.clone(),
                        target.clone(),
                        settings.method.clone(),
                        invoked,
                    ));
                }
            }
            _ = terminate.recv() => break,
            _ = tokio::signal::ctrl_c() => break,
        }
    }
    let report = client.shutdown(Duration::from_secs(5)).await;
    tracing::info!(
        unsent = report.unsent.len(),
        unconfirmed = report.unconfirmed.len(),
        "interop-probe stopped"
    );
    Ok(())
}

/// A timer whose first tick comes after one period, and which does not catch
/// up on ticks missed while the module was busy.
fn every(period: Duration) -> Interval {
    let mut interval = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
    interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
    interval
}

/// The next tick, or never for a timer that is off.
async fn tick(interval: &mut Option<Interval>) {
    match interval {
        Some(interval) => {
            interval.tick().await;
        }
        None => std::future::pending().await,
    }
}

async fn send(client: ModuleClient, sequence: u64) {
    let outcome = client.send_output(OUTPUT, probe_message(sequence)).await;
    let mut record = json!({ "event": "sent", "output": OUTPUT, "sequence": sequence });
    match outcome {
        Ok(()) => record["acknowledged"] = json!(true),
        Err(error) => {
            record["acknowledged"] = json!(false);
            record["error"] = json!(error.to_string());
        }
    }
    emit(&record);
}

async fn invoke(client: ModuleClient, device: String, module: String, method: String, count: u64) {
    let mut record = json!({
        "event": "invoked",
        "module": module,
        "method": method,
        "count": count,
    });
    // The payload Microsoft's DirectMethodSender sends, so DirectMethodReceiver
    // reads it the way it reads its own sender's.
    let payload = json!({ "Message": "Hello", "DirectMethodCount": count.to_string() });
    let outcome = match MethodInvocation::new(&method).with_payload(&payload) {
        Ok(invocation) => {
            client
                .invoke_module_method(&device, &module, &invocation)
                .await
        }
        Err(error) => Err(error),
    };
    match outcome {
        Ok(result) => {
            record["status"] = json!(result.status);
            record["payload"] = result.payload;
        }
        Err(error) => record["error"] = json!(error.to_string()),
    }
    emit(&record);
}

/// The message sent on `probe`: a sensor-shaped body and properties that
/// need escaping, each numbered so a round trip can be matched.
fn probe_message(sequence: u64) -> Message {
    let body = json!({
        "machine": { "temperature": PROBE_TEMPERATURE, "pressure": 2.0 },
        "ambient": { "temperature": 21.0, "humidity": 25 },
        "probeSequence": sequence,
    });
    Message::new(body.to_string())
        .with_content_type("application/json")
        .with_content_encoding("utf-8")
        .with_message_id(format!("probe-{sequence}"))
        .with_correlation_id(format!("probe-correlation-{sequence}"))
        .with_property("probeSequence", sequence.to_string())
        .with_property("reserved", RESERVED)
        .with_property("nonAscii", NON_ASCII)
}

/// One record for a received message, with everything it carried.
fn received(input: &str, message: &Message) -> Value {
    json!({
        "event": "received",
        "input": input,
        "messageId": message.message_id(),
        "correlationId": message.correlation_id(),
        "contentType": message.content_type(),
        "contentEncoding": message.content_encoding(),
        "creationTimeUtc": message.creation_time_utc(),
        "userId": message.user_id(),
        "systemProperties": message.system_properties().collect::<BTreeMap<_, _>>(),
        "properties": message.properties().collect::<BTreeMap<_, _>>(),
        "body": String::from_utf8_lossy(message.payload()),
    })
}

/// Writes one record as one line on standard output.
fn emit(record: &Value) {
    println!("{record}");
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn settings(pairs: &[(&str, &str)]) -> Result<Settings, String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect();
        Settings::from_lookup(|name| map.get(name).cloned())
    }

    #[test]
    fn defaults_target_microsofts_receiver() {
        assert_eq!(
            settings(&[]),
            Ok(Settings {
                send_interval: Some(Duration::from_secs(10)),
                target_module: Some("DirectMethodReceiver".into()),
                method: "HelloWorldMethod".into(),
                invoke_interval: Duration::from_secs(10),
            })
        );
    }

    #[test]
    fn zero_and_empty_turn_parts_off() {
        let settings =
            settings(&[("PROBE_SEND_INTERVAL", "0"), ("PROBE_TARGET_MODULE", " ")]).unwrap();
        assert_eq!(settings.send_interval, None);
        assert_eq!(settings.target_module, None);
    }

    #[test]
    fn refuses_unusable_intervals() {
        assert!(settings(&[("PROBE_SEND_INTERVAL", "soon")]).is_err());
        assert!(settings(&[("PROBE_INVOKE_INTERVAL", "0")]).is_err());
        assert!(settings(&[("PROBE_INVOKE_INTERVAL", "-5")]).is_err());
    }

    #[test]
    fn the_probe_message_carries_what_the_test_checks() {
        let message = probe_message(7);
        assert_eq!(message.property("probeSequence"), Some("7"));
        assert_eq!(message.property("reserved"), Some(RESERVED));
        assert_eq!(message.property("nonAscii"), Some(NON_ASCII));
        assert_eq!(message.message_id(), Some("probe-7"));
        assert_eq!(message.correlation_id(), Some("probe-correlation-7"));
        assert_eq!(message.content_type(), Some("application/json"));
        assert_eq!(message.content_encoding(), Some("utf-8"));
        let body: Value = serde_json::from_slice(message.payload()).unwrap();
        assert!(body["machine"]["temperature"].as_f64().unwrap() > 25.0);
        assert_eq!(body["ambient"]["humidity"], 25);
        assert_eq!(body["probeSequence"], 7);
    }

    #[test]
    fn reserved_covers_every_character_the_topic_escapes() {
        for character in ['&', '=', '/', '+', '#', '%', '?', ' '] {
            assert!(RESERVED.contains(character), "{character:?}");
        }
        assert_eq!(
            NON_ASCII.chars().map(char::len_utf8).max(),
            Some(4),
            "covers four-byte UTF-8"
        );
    }

    #[test]
    fn records_everything_a_message_carried() {
        let record = received("fromFilter", &probe_message(3));
        assert_eq!(record["event"], "received");
        assert_eq!(record["input"], "fromFilter");
        assert_eq!(record["messageId"], "probe-3");
        assert_eq!(record["correlationId"], "probe-correlation-3");
        assert_eq!(record["contentType"], "application/json");
        assert_eq!(record["contentEncoding"], "utf-8");
        assert_eq!(record["userId"], Value::Null);
        assert_eq!(
            record["properties"],
            json!({ "nonAscii": NON_ASCII, "probeSequence": "3", "reserved": RESERVED })
        );
        let body: Value = serde_json::from_str(record["body"].as_str().unwrap()).unwrap();
        assert_eq!(body["probeSequence"], 3);
    }
}
