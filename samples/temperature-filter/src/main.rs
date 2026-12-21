//! `temperature-filter`: a Rust port of Microsoft's `TemperatureFilter`
//! test module, the filter of the IoT Edge module tutorials.
//!
//! It reads the readings of `SimulatedTemperatureSensor` on input `input1`
//! and forwards those whose machine temperature is above a threshold to
//! output `alertOutput`, tagged `MessageType: Alert`. Behaviour, defaults
//! and names follow `test/modules/TemperatureFilter` in Azure/iotedge at tag
//! 1.6.8:
//!
//! - Threshold from the desired property `TemperatureThreshold`, else the
//!   environment variable of the same name, else 25.
//! - Every message is logged and acknowledged, alert or not, readable or not.
//! - An alert keeps the payload and the application properties.
//!
//! The README lists the deliberate differences. It uses the public API of
//! `iotedge-module` only.

mod filter;

use std::process::ExitCode;
use std::time::Duration;

use iotedge_module::{Error, InputStream, ModuleClient, UpdateKind};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::watch;

use crate::filter::Desired;

const INPUT: &str = "input1";
const OUTPUT: &str = "alertOutput";
/// The original's shutdown handler gives the module 5 s after SIGTERM.
const SHUTDOWN_DEADLINE: Duration = Duration::from_secs(5);

type BoxError = Box<dyn std::error::Error + Send + Sync>;

fn main() -> ExitCode {
    init_logging(
        std::env::var("RuntimeLogLevel")
            .as_deref()
            .unwrap_or("info"),
    );
    // One thread: a filter on a few messages a second needs no more.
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
            tracing::error!(%error, "TemperatureFilter stopped");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<(), BoxError> {
    tracing::info!("TemperatureFilter Main() started.");
    warn_about_transport();
    let fallback = filter::fallback_threshold(std::env::var(filter::THRESHOLD_KEY).ok().as_deref());

    let client = ModuleClient::from_env()?;
    let mut desired = client.desired_properties()?;
    let inputs = client.inputs()?;
    let mut terminate = signal(SignalKind::terminate())?;

    // Like the original, know the threshold before the first message.
    // Messages that arrive meanwhile wait in the input stream.
    let mut threshold = fallback;
    tokio::select! {
        Some(update) = desired.recv() => {
            threshold = apply(threshold, fallback, &update.properties, update.kind);
        }
        _ = terminate.recv() => return stop(client).await,
        _ = tokio::signal::ctrl_c() => return stop(client).await,
    }
    tracing::info!("Using TemperatureThreshold value of {threshold}");

    let (threshold_sender, threshold_receiver) = watch::channel(threshold);
    let worker = tokio::spawn(filter_messages(client.clone(), inputs, threshold_receiver));

    loop {
        tokio::select! {
            Some(update) = desired.recv() => {
                let next = apply(threshold, fallback, &update.properties, update.kind);
                if next != threshold {
                    threshold = next;
                    threshold_sender.send_replace(threshold);
                    tracing::info!("Using TemperatureThreshold value of {threshold}");
                }
            }
            _ = terminate.recv() => break,
            _ = tokio::signal::ctrl_c() => break,
        }
    }

    worker.abort();
    stop(client).await
}

/// The threshold after a desired properties update.
fn apply(current: i32, fallback: i32, properties: &serde_json::Value, kind: UpdateKind) -> i32 {
    match filter::desired_threshold(properties, kind == UpdateKind::Full) {
        Desired::Set(threshold) => threshold,
        Desired::Cleared => fallback,
        Desired::Unchanged => current,
        Desired::Unusable(value) => {
            tracing::warn!(
                %value,
                "desired TemperatureThreshold ignored: expected a whole number"
            );
            current
        }
    }
}

/// Handles the inputs one at a time, as the original's handler does. A
/// message is acknowledged only after its alert, if any, is stored by
/// edgeHub.
async fn filter_messages(
    client: ModuleClient,
    mut inputs: InputStream,
    threshold: watch::Receiver<i32>,
) {
    let mut counter: u64 = 0;
    while let Some(input) = inputs.recv().await {
        if input.input_name() != INPUT {
            // The original handles input1 only. Acknowledge anything else
            // so edgeHub does not redeliver it.
            tracing::debug!(input = input.input_name(), "message on an unknown input");
            input.complete();
            continue;
        }
        counter += 1;
        let message = input.message();
        tracing::info!(
            "Received message: {counter}, Body: [{}]",
            String::from_utf8_lossy(message.payload())
        );
        let threshold = *threshold.borrow();
        match filter::alert_temperature(message.payload(), threshold) {
            Ok(Some(temperature)) => {
                tracing::info!("Temperature {temperature} exceeds threshold {threshold}");
                match client
                    .send_output(OUTPUT, filter::alert_message(message))
                    .await
                {
                    Ok(()) => {}
                    Err(Error::Closed) => return,
                    Err(error) => tracing::error!(%error, "Error in PrintAndFilterMessages"),
                }
            }
            Ok(None) => {}
            Err(error) => tracing::error!(%error, "Error in PrintAndFilterMessages"),
        }
        input.complete();
    }
}

async fn stop(client: ModuleClient) -> Result<(), BoxError> {
    let report = client.shutdown(SHUTDOWN_DEADLINE).await;
    tracing::info!(
        unsent = report.unsent.len(),
        unconfirmed = report.unconfirmed.len(),
        "TemperatureFilter Main() finished."
    );
    Ok(())
}

/// The original reads `ClientTransportType` and defaults to AMQP. This port
/// speaks MQTT over TCP whatever the setting says.
fn warn_about_transport() {
    if let Some(transport) = std::env::var("ClientTransportType")
        .ok()
        .filter(|transport| !transport.to_ascii_lowercase().starts_with("mqtt"))
    {
        tracing::warn!(
            transport,
            "this port speaks MQTT over TCP only; ClientTransportType is ignored"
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
