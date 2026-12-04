//! `simulated-temperature-sensor`: a Rust port of Microsoft's
//! `SimulatedTemperatureSensor`, the module the IoT Edge quickstarts deploy.
//!
//! It exists for the benchmark in `docs/benchmark.md`, which runs Microsoft's
//! image unmodified against this port, so the two have to do the same work.
//! Behaviour, defaults and names follow `edge-modules/SimulatedTemperatureSensor`
//! in Azure/iotedge at tag 1.6.8 (commit dce73b6), the source of the
//! `mcr.microsoft.com/azureiotedge-simulated-temperature-sensor:1.6.8` image:
//!
//! - Output `temperatureOutput`, one message per `MessageDelay` (5 s), with
//!   the application properties `sequenceNumber` and `batchId`. It stops after
//!   `MessageCount` messages (500; -1 for no limit) and then stays connected.
//! - Desired properties `SendInterval` (seconds) and `SendData`; each patch
//!   is reported back.
//! - Direct method `reset` and input `control` restart the temperature ramp.
//!
//! The README lists the few deliberate differences. It uses the public API
//! of `iotedge-module` only.

mod control;
mod sending;
mod settings;
mod simulator;

use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use iotedge_module::{Error, InputMessage, Message, MethodCall, ModuleClient};
use serde_json::Value;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::watch;

use crate::sending::Sending;
use crate::settings::Settings;
use crate::simulator::Simulator;

const OUTPUT: &str = "temperatureOutput";
const CONTROL_INPUT: &str = "control";
/// The original's shutdown handler gives the module 5 s after SIGTERM.
const SHUTDOWN_DEADLINE: Duration = Duration::from_secs(5);
/// What the C# SDK answers for a method without a handler.
const NOT_IMPLEMENTED: i32 = 501;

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
    // One thread, as for the reference module: a message every few seconds
    // needs no more, and it keeps memory low.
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
            tracing::error!(%error, "SimulatedTemperatureSensor stopped");
            ExitCode::FAILURE
        }
    }
}

async fn run(settings: Settings) -> Result<(), BoxError> {
    tracing::info!("SimulatedTemperatureSensor Main() started.");
    let limit = if settings.unlimited() {
        "unlimited".to_owned()
    } else {
        settings.message_count.to_string()
    };
    tracing::info!(
        "Initializing simulated temperature sensor to send {limit} messages, at an interval of {} seconds.",
        settings.message_delay.as_secs_f64()
    );
    if let Some(transport) = settings
        .transport
        .as_deref()
        .filter(|transport| !transport.to_ascii_lowercase().starts_with("mqtt"))
    {
        tracing::warn!(
            transport,
            "this port speaks MQTT over TCP only; ClientTransportType is ignored"
        );
    }

    let client = ModuleClient::from_env()?;
    let mut desired = client.desired_properties()?;
    let mut methods = client.direct_methods()?;
    let mut inputs = client.inputs()?;
    let mut terminate = signal(SignalKind::terminate())?;

    // Like the original, read the twin before the first message, so a
    // deployment that sets SendInterval or SendData is obeyed from the start.
    let mut sending = Sending::new(settings.message_delay);
    tokio::select! {
        Some(update) = desired.recv() => apply(&mut sending, &update.properties),
        _ = terminate.recv() => return stop(client).await,
        _ = tokio::signal::ctrl_c() => return stop(client).await,
    }

    let reset = Arc::new(AtomicBool::new(false));
    let (send_settings, send_settings_rx) = watch::channel(sending);
    let (reports, pending_reports) = watch::channel(None);
    let reporter = tokio::spawn(report_properties(client.clone(), pending_reports));
    let mut rng = fastrand::Rng::new();
    let batch_id = simulator::batch_id(&mut rng);
    let sender = tokio::spawn(send_events(
        client.clone(),
        Simulator::new(settings.simulator, rng),
        settings.message_count,
        send_settings_rx,
        Arc::clone(&reset),
        batch_id,
    ));

    loop {
        tokio::select! {
            Some(update) = desired.recv() => {
                apply(&mut sending, &update.properties);
                send_settings.send_replace(sending);
                // The original reports after each patch. Here a full update
                // can also arrive, after a reconnect when desired properties
                // changed meanwhile; it is reported the same way.
                reports.send_replace(Some(sending.reported()));
            }
            Some(call) = methods.recv() => answer(call, &reset),
            Some(input) = inputs.recv() => handle_input(input, &reset),
            _ = terminate.recv() => break,
            _ = tokio::signal::ctrl_c() => break,
        }
    }

    sender.abort();
    reporter.abort();
    stop(client).await
}

async fn stop(client: ModuleClient) -> Result<(), BoxError> {
    let report = client.shutdown(SHUTDOWN_DEADLINE).await;
    tracing::info!(
        unsent = report.unsent.len(),
        unconfirmed = report.unconfirmed.len(),
        "SimulatedTemperatureSensor Main() finished."
    );
    Ok(())
}

fn apply(sending: &mut Sending, desired: &Value) {
    let was_enabled = sending.enabled;
    for ignored in sending.apply(desired) {
        tracing::warn!(
            property = ignored.name,
            value = ignored.value,
            "desired property ignored"
        );
    }
    if was_enabled && !sending.enabled {
        tracing::info!("Sending data disabled. Change twin configuration to start sending again.");
    }
}

/// Sends the readings, as `SendEvents` does: one message, then the pause,
/// until `message_count` messages are out. Each send waits for edgeHub's
/// acknowledgement, like `SendEventAsync`.
async fn send_events(
    client: ModuleClient,
    mut simulator: Simulator,
    message_count: i32,
    mut sending: watch::Receiver<Sending>,
    reset: Arc<AtomicBool>,
    batch_id: String,
) {
    let limit = u64::try_from(message_count).ok();
    let mut count: u64 = 1;
    while limit.is_none_or(|limit| count <= limit) {
        simulator.step(reset.swap(false, Ordering::Relaxed));
        if sending.borrow().enabled {
            let body = simulator.reading(simulator::time_created(SystemTime::now()));
            let json = match serde_json::to_string(&body) {
                Ok(json) => json,
                Err(error) => {
                    tracing::error!(%error, "cannot serialize a reading");
                    return;
                }
            };
            tracing::info!("Sending message: {count}, Body: [{json}]");
            let message = Message::new(json)
                .with_content_encoding("utf-8")
                .with_content_type("application/json")
                .with_property("sequenceNumber", count.to_string())
                .with_property("batchId", batch_id.as_str());
            match client.send_output(OUTPUT, message).await {
                Ok(()) => count += 1,
                Err(Error::Closed) => return,
                // The sequence number is used again for the next attempt.
                Err(error) => tracing::warn!(%error, "message {count} not sent"),
            }
        }
        let (pause, enabled) = {
            let sending = sending.borrow();
            (sending.interval, sending.enabled)
        };
        if !pause.is_zero() {
            tokio::time::sleep(pause).await;
        } else if enabled {
            // Back to back: Task.Delay(TimeSpan.Zero) completes at once,
            // while a zero sleep would wait for Tokio's next 1 ms timer tick.
            tokio::task::yield_now().await;
        } else if sending.changed().await.is_err() {
            // Nothing to send and no pause: wait for the next twin change
            // instead of spinning, which is what the original does here.
            return;
        }
    }
    tracing::info!("Done sending {message_count} messages");
}

fn answer(call: MethodCall, reset: &AtomicBool) {
    if call.name() == "reset" {
        tracing::info!("Received direct method call to reset temperature sensor...");
        reset.store(true, Ordering::Relaxed);
        call.respond_status(200);
    } else {
        tracing::debug!(method = call.name(), "no handler for method");
        call.respond_status(NOT_IMPLEMENTED);
    }
}

/// Handles a message on any input. Only `control` has a meaning. Every
/// message is acknowledged, whatever it held, as the original completes
/// every control message.
fn handle_input(input: InputMessage, reset: &AtomicBool) {
    if input.input_name() == CONTROL_INPUT {
        let body = input.message().payload();
        tracing::info!("Received message Body: [{}]", String::from_utf8_lossy(body));
        match control::wants_reset(body) {
            Ok(true) => {
                tracing::info!("Resetting temperature sensor..");
                reset.store(true, Ordering::Relaxed);
            }
            Ok(false) => {}
            Err(error) => tracing::error!(%error, "Failed to deserialize control command"),
        }
    } else {
        tracing::debug!(input = input.input_name(), "message on an unknown input");
    }
    input.complete();
}

/// Reports the latest state, one patch at a time and in order. Only the
/// newest is kept while edgeHub is away, so an outage costs one patch.
async fn report_properties(client: ModuleClient, mut reports: watch::Receiver<Option<Value>>) {
    while reports.changed().await.is_ok() {
        let Some(patch) = reports.borrow_and_update().clone() else {
            continue;
        };
        loop {
            match client.update_reported(&patch).await {
                Ok(_) => break,
                Err(Error::Closed) => return,
                Err(error) => {
                    tracing::warn!(%error, "cannot report properties, retrying");
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    // A newer report replaces this one.
                    if reports.has_changed().unwrap_or(false) {
                        break;
                    }
                }
            }
        }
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
