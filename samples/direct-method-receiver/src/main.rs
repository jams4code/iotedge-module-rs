//! `direct-method-receiver`: a Rust port of Microsoft's
//! `DirectMethodReceiver` test module.
//!
//! It answers the direct method `HelloWorldMethod` with status 200 and logs
//! each call, so a sender (Microsoft's `DirectMethodSender`, this
//! repository's port of it, or the cloud) can check that method calls reach
//! a Rust module. Behaviour and names follow `test/modules/DirectMethodReceiver`
//! in Azure/iotedge at tag 1.6.8:
//!
//! - `HelloWorldMethod` answers 200 with no payload, whatever the payload,
//!   as the original does once its handler has run.
//! - The call count the sender puts in `DirectMethodCount` is logged; the
//!   original reads it for its test result coordinator only.
//! - Other methods answer 501, as the C# SDK does without a handler.
//!
//! It uses the public API of `iotedge-module` only.

use std::process::ExitCode;
use std::time::Duration;

use iotedge_module::{MethodCall, ModuleClient};
use serde_json::Value;
use tokio::signal::unix::{SignalKind, signal};

const METHOD: &str = "HelloWorldMethod";
/// What the C# SDK answers for a method without a handler.
const NOT_IMPLEMENTED: i32 = 501;
/// The original's shutdown handler gives the module 5 s after SIGTERM.
const SHUTDOWN_DEADLINE: Duration = Duration::from_secs(5);

type BoxError = Box<dyn std::error::Error + Send + Sync>;

fn main() -> ExitCode {
    init_logging(
        std::env::var("RuntimeLogLevel")
            .as_deref()
            .unwrap_or("info"),
    );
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
    match runtime.block_on(run()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!(%error, "DirectMethodReceiver stopped");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<(), BoxError> {
    tracing::info!("DirectMethodReceiver Main() started.");
    if std::env::var_os("ReportingEndpointUrl").is_some() {
        tracing::warn!(
            "reporting to Microsoft's test result coordinator is not ported; ReportingEndpointUrl is ignored"
        );
    }

    let client = ModuleClient::from_env()?;
    let mut methods = client.direct_methods()?;
    let mut terminate = signal(SignalKind::terminate())?;

    loop {
        tokio::select! {
            Some(call) = methods.recv() => answer(call),
            _ = terminate.recv() => break,
            _ = tokio::signal::ctrl_c() => break,
        }
    }

    let report = client.shutdown(SHUTDOWN_DEADLINE).await;
    tracing::info!(
        unsent = report.unsent.len(),
        unconfirmed = report.unconfirmed.len(),
        "DirectMethodReceiver Main() finished."
    );
    Ok(())
}

fn answer(call: MethodCall) {
    if call.name() != METHOD {
        tracing::debug!(method = call.name(), "no handler for method");
        call.respond_status(NOT_IMPLEMENTED);
        return;
    }
    tracing::info!(
        "Received direct method call: {}",
        String::from_utf8_lossy(call.payload())
    );
    if let Some(count) = call_count(call.payload()) {
        tracing::debug!(count, "call counted");
    } else {
        // The original logs the same failure and still answers 200.
        tracing::error!(
            "Exception thrown from HelloWorldMethodAsync method: the payload has no DirectMethodCount"
        );
    }
    call.respond_status(200);
}

/// The sender's call count. Microsoft's sender writes it as a string
/// (`"DirectMethodCount": "7"`); a number is accepted too.
fn call_count(payload: &[u8]) -> Option<u64> {
    let payload: Value = serde_json::from_slice(payload).ok()?;
    match payload.get("DirectMethodCount")? {
        Value::String(text) => text.trim().parse().ok(),
        Value::Number(number) => number.as_u64(),
        _ => None,
    }
}

/// Maps the IoT Edge log level names (`RuntimeLogLevel`) onto tracing's.
fn init_logging(level: &str) {
    use tracing_subscriber::filter::LevelFilter;
    let filter = match level.trim().to_ascii_lowercase().as_str() {
        "verbose" | "trace" => LevelFilter::TRACE,
        "debug" => LevelFilter::DEBUG,
        "warning" | "warn" => LevelFilter::WARN,
        "error" | "fatal" | "critical" => LevelFilter::ERROR,
        _ => LevelFilter::INFO,
    };
    tracing_subscriber::fmt()
        .with_max_level(filter)
        .with_target(false)
        .init();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_count_as_microsofts_sender_writes_it() {
        assert_eq!(
            call_count(br#"{ "Message": "Hello", "DirectMethodCount": "7" }"#),
            Some(7)
        );
        assert_eq!(call_count(br#"{"DirectMethodCount": 12}"#), Some(12));
    }

    #[test]
    fn no_count_when_the_payload_lacks_one() {
        for payload in [
            &b"null"[..],
            b"{}",
            b"not json",
            br#"{"DirectMethodCount": "x"}"#,
        ] {
            assert_eq!(
                call_count(payload),
                None,
                "{}",
                String::from_utf8_lossy(payload)
            );
        }
    }
}
