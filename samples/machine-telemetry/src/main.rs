//! `machine-telemetry`: the reference module for `iotedge-module`.
//!
//! - Sends one JSON reading per sampling interval to the `telemetry` output.
//! - Takes its interval from the desired property `samplingIntervalMs` and
//!   acknowledges every change in the reported properties.
//! - Answers the direct method `getSnapshot` with the latest reading.
//!
//! It uses the public API of `iotedge-module` only.

mod reading;
mod sampling;

use std::process::ExitCode;
use std::time::{Duration, SystemTime};

use iotedge_module::{Error, Message, MethodCall, ModuleClient};
use serde_json::{Value, json};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::watch;
use tokio::time::MissedTickBehavior;

use crate::reading::Machine;
use crate::sampling::SamplingInterval;

const OUTPUT: &str = "telemetry";
/// Time left to edgeHub to acknowledge queued readings when the module stops.
/// Docker waits 10 s after SIGTERM before it kills the container.
const SHUTDOWN_DEADLINE: Duration = Duration::from_secs(5);

type BoxError = Box<dyn std::error::Error + Send + Sync>;

fn main() -> ExitCode {
    init_logging();
    // One thread is plenty for a reading per interval and keeps memory low.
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
            tracing::error!(%error, "machine-telemetry stopped");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<(), BoxError> {
    let client = ModuleClient::from_env()?;
    let machine_id =
        std::env::var("MACHINE_ID").unwrap_or_else(|_| client.environment().device_id.clone());
    let mut desired = client.desired_properties()?;
    let mut methods = client.direct_methods()?;
    let mut terminate = signal(SignalKind::terminate())?;

    let mut machine = Machine::new(machine_id);
    let mut interval = SamplingInterval::default();
    let mut ticker = ticker(interval);
    let mut dropped: u64 = 0;
    let (acknowledgements, pending) = watch::channel(None);
    let reporting = tokio::spawn(report_properties(client.clone(), pending));
    tracing::info!(
        machine_id = machine.machine_id(),
        "machine-telemetry started"
    );

    loop {
        tokio::select! {
            _ = ticker.tick() => {
                let reading = machine.sample(SystemTime::now());
                // `Message::json` sets content type application/json and
                // encoding utf-8, which IoT Hub routing needs to query the body.
                match client.try_queue_output(OUTPUT, Message::json(&reading)?) {
                    // edgeHub acknowledges in the background; client.stats() counts it.
                    Ok(delivery) => drop(delivery),
                    // A long outage filled the queue: newer readings are dropped
                    // so memory stays bounded. Older ones are kept and sent first.
                    Err(full) if matches!(full.error(), Error::QueueFull) => {
                        dropped += 1;
                        if dropped.is_power_of_two() {
                            tracing::warn!(dropped, "send queue full, dropping readings");
                        }
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            Some(update) = desired.recv() => {
                let before = interval;
                if let Some(acknowledgement) = interval.apply(&update) {
                    tracing::info!(version = update.version, ack = %acknowledgement, "desired properties");
                    acknowledgements.send_replace(Some(acknowledgement));
                }
                if interval != before {
                    ticker = self::ticker(interval);
                }
            }
            Some(call) = methods.recv() => answer(call, &machine, interval, &client, dropped),
            _ = terminate.recv() => break,
            _ = tokio::signal::ctrl_c() => break,
        }
    }

    tracing::info!("stopping");
    reporting.abort();
    let report = client.shutdown(SHUTDOWN_DEADLINE).await;
    tracing::info!(
        unsent = report.unsent.len(),
        unconfirmed = report.unconfirmed.len(),
        "stopped"
    );
    Ok(())
}

fn ticker(interval: SamplingInterval) -> tokio::time::Interval {
    let mut ticker = tokio::time::interval(interval.period());
    // After a stall, resume the cadence instead of sending a burst.
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    ticker
}

/// Answers a direct method call.
///
/// `getSnapshot` returns 200 with the latest reading. Before the first
/// reading, `lastReading` is `null`: the module is running, there is just
/// nothing to show yet. Other methods get 404.
fn answer(
    call: MethodCall,
    machine: &Machine,
    interval: SamplingInterval,
    client: &ModuleClient,
    dropped: u64,
) {
    if call.name() != "getSnapshot" {
        let message = format!("unknown method {}", call.name());
        let _ = call.respond(404, &json!({ "message": message }));
        return;
    }
    let stats = client.stats();
    let snapshot = json!({
        "machineId": machine.machine_id(),
        "samplingIntervalMs": interval.millis(),
        "lastReading": machine.last(),
        "delivery": {
            "acknowledged": stats.acknowledged,
            "queued": stats.queued_messages,
            "dropped": dropped,
        },
    });
    if let Err(error) = call.respond(200, &snapshot) {
        tracing::warn!(%error, "cannot answer getSnapshot");
    }
}

/// Reports the latest acknowledgement, one at a time and in order. Only the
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
                    // A newer acknowledgement replaces this one.
                    if reports.has_changed().unwrap_or(false) {
                        break;
                    }
                }
            }
        }
    }
}

fn init_logging() {
    let level = std::env::var("RUST_LOG")
        .ok()
        .and_then(|level| {
            level
                .parse::<tracing_subscriber::filter::LevelFilter>()
                .ok()
        })
        .unwrap_or(tracing_subscriber::filter::LevelFilter::INFO);
    tracing_subscriber::fmt()
        .with_max_level(level)
        .with_target(false)
        .init();
}
