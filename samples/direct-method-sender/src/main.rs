//! `direct-method-sender`: a Rust port of Microsoft's `DirectMethodSender`
//! test module.
//!
//! It calls a direct method on another module of the same device through
//! edgeHub at a fixed pace, logs the status of each call, and reports every
//! successful call as an event on `AnyOutput`. Paired with Microsoft's
//! `DirectMethodReceiver`, or with this repository's port of it, it checks
//! module-to-module method calls end to end. Behaviour, defaults and names
//! follow `test/modules/DirectMethodSender` in Azure/iotedge at tag 1.6.8:
//!
//! - After `testStartDelay`, one call every `DirectMethodFrequency` (5 s) to
//!   `HelloWorldMethod` on `DirectMethodReceiver`, for `testDuration` (no
//!   end by default), then idle until stopped.
//! - Payload `{"Message": "Hello", "DirectMethodCount": "<n>"}`, with edgeHub
//!   waiting up to 300 s for the target to connect and to answer.
//! - A request that fails is tried 3 times; statuses follow the original's
//!   mapping of exceptions (see `outcome.rs`).
//!
//! The README lists what is not ported: calls from the cloud and Microsoft's
//! test result coordinator. It uses the public API of `iotedge-module` only.

mod outcome;
mod settings;

use std::process::ExitCode;
use std::time::{Duration, Instant, SystemTime};

use iotedge_module::{Error, Message, MethodInvocation, ModuleClient};
use tokio::signal::unix::{SignalKind, signal};

use crate::outcome::Failure;
use crate::settings::{Settings, timespan_text};

/// Output of the events that report successful calls.
const EVENT_OUTPUT: &str = "AnyOutput";
/// The original asks edgeHub to wait up to 300 s for the target to connect
/// and for its answer.
const METHOD_TIMEOUT: Duration = Duration::from_secs(300);
/// The original's shutdown handler gives the module 5 s after SIGTERM.
const SHUTDOWN_DEADLINE: Duration = Duration::from_secs(5);
const OK: i32 = 200;

type BoxError = Box<dyn std::error::Error + Send + Sync>;

fn main() -> ExitCode {
    let settings = Settings::from_env();
    init_logging(
        settings
            .as_ref()
            .map_or("info", |settings| settings.log_level.as_str()),
    );
    let settings = match settings {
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
            tracing::error!(%error, "DirectMethodSender stopped");
            ExitCode::FAILURE
        }
    }
}

async fn run(settings: Settings) -> Result<(), BoxError> {
    tracing::info!("Starting DirectMethodSender with the following settings:\n{settings}");
    warn_about_unported(&settings);
    let mut terminate = signal(SignalKind::terminate())?;

    tracing::info!(
        "DirectMethodSender delay start for {}.",
        timespan_text(settings.start_delay)
    );
    tokio::select! {
        () = tokio::time::sleep(settings.start_delay) => {}
        _ = terminate.recv() => return Ok(()),
        _ = tokio::signal::ctrl_c() => return Ok(()),
    }

    let client = ModuleClient::from_env()?;
    let calls = tokio::spawn(call_until_done(client.clone(), settings));
    // Like the original, stay up after the test until edgeAgent stops the
    // module, so a finished test does not look like a crash.
    tokio::select! {
        _ = terminate.recv() => {}
        _ = tokio::signal::ctrl_c() => {}
    }
    calls.abort();

    let report = client.shutdown(SHUTDOWN_DEADLINE).await;
    tracing::info!(
        unsent = report.unsent.len(),
        unconfirmed = report.unconfirmed.len(),
        "DirectMethodSender Main() finished."
    );
    Ok(())
}

/// Calls the method at the configured pace until `testDuration` has passed.
async fn call_until_done(client: ModuleClient, settings: Settings) {
    let started = Instant::now();
    let within_test =
        || settings.test_duration.is_zero() || started.elapsed() < settings.test_duration;
    let mut count: u64 = 0;
    while within_test() {
        tokio::time::sleep(settings.frequency).await;
        count += 1;
        let Some(status) = call(&client, &settings, count).await else {
            return;
        };
        if status == OK && settings.report_events {
            let body = outcome::event_body(&settings.module_id, SystemTime::now());
            match client.send_output(EVENT_OUTPUT, Message::new(body)).await {
                Ok(()) => {}
                Err(Error::Closed) => return,
                Err(error) => tracing::error!(%error, "Failed to send testResult"),
            }
        }
    }
    tracing::info!("test duration reached after {count} calls; idle until stopped");
}

/// Makes call number `count` and returns its status, or `None` once the
/// client is closed. Log lines follow the original's.
async fn call(client: &ModuleClient, settings: &Settings, count: u64) -> Option<i32> {
    tracing::info!(
        "DirectMethodLocalSender : Calling Direct Method on device {} targeting module [{}] with count {count}.",
        settings.device_id,
        settings.target_module_id
    );
    let invocation = match MethodInvocation::new(settings.method_name.as_str())
        .with_payload(&outcome::payload(count))
    {
        Ok(invocation) => invocation
            .with_connect_timeout(METHOD_TIMEOUT)
            .with_response_timeout(METHOD_TIMEOUT),
        Err(error) => {
            tracing::error!(%error, "Exception caught with count {count}");
            return Some(500);
        }
    };

    let mut status = outcome::RETRIES_EXHAUSTED;
    for attempt in 1..=outcome::MAX_ATTEMPTS {
        let result = client
            .invoke_module_method(&settings.device_id, &settings.target_module_id, &invocation)
            .await;
        match result {
            Ok(answer) => {
                status = answer.status;
                break;
            }
            Err(error) => match outcome::failure(&error) {
                Failure::Closed => return None,
                Failure::Retry => {
                    tracing::info!(%error, "Transient error caught with count {count}. Retry: {attempt}");
                }
                Failure::Status(mapped) => {
                    tracing::info!(%error, "Call with count {count} failed");
                    status = mapped;
                    break;
                }
            },
        }
    }

    let message =
        format!("Calling Direct Method with count {count} returned with status code {status}");
    if status == OK {
        tracing::debug!("{message}");
    } else {
        tracing::error!("{message}");
    }
    tracing::info!("Invoke DirectMethod with count {count}: finished.");
    Some(status)
}

fn warn_about_unported(settings: &Settings) {
    if settings.reporting_endpoint.is_some() {
        tracing::warn!(
            "reporting to Microsoft's test result coordinator is not ported; calls are made but not reported"
        );
    }
    if let Some(transport) = settings
        .transport
        .as_deref()
        .filter(|transport| !transport.to_ascii_lowercase().starts_with("mqtt"))
    {
        tracing::warn!(
            transport,
            "this port speaks MQTT over TCP and HTTPS only; TransportType is ignored"
        );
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
