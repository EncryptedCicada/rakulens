//! `rakulens` command line prototype.
//!
//! Runs the discovery engine and device manager in-process and offers a tiny interactive
//! prompt on stdin. Device keys are only valid for the lifetime of this process.
//!
//! Usage: `rakulens [--auto]`
//! * `--auto`: select the first likely Android device as soon as one shows up.
//!
//! Logging is controlled with `RUST_LOG` (default `info`), e.g. `RUST_LOG=rakulens=debug`.

use std::time::Duration;

use rakulens::aoa::config::AccessoryConfig;
use rakulens::client::ClientHandle;
use rakulens::database::DbKey;
use rakulens::model::classify::AndroidLikelihood;
use rakulens::orchestrator::command::DeviceSummary;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::broadcast::error::RecvError;
use tracing::warn;
use tracing_subscriber::EnvFilter;

/// How long a selected device that vanished is kept around waiting to come back.
const DEFAULT_RECONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Polling interval used by `--auto` while waiting for a candidate device.
const AUTO_SELECT_POLL: Duration = Duration::from_millis(500);

const HELP: &str = "\
commands:
  list | ls           list likely Android devices
  list all            list every USB device
  select <key>        switch a device into accessory mode (and keep it selected)
  deselect <key>      drop the selection
  rename <key> <name> set the display name used for the camera node
  help                this text
  quit | exit         leave (Ctrl-D works too)";

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let auto_select = std::env::args().skip(1).any(|arg| arg == "--auto");

    let (client, mut state_rx) =
        rakulens::init(AccessoryConfig::rakulens(), Some(DEFAULT_RECONNECT_TIMEOUT));

    // Print every state change the manager broadcasts.
    tokio::spawn(async move {
        loop {
            match state_rx.recv().await {
                Ok((key, state)) => println!("[{key}] -> {state:?}"),
                Err(RecvError::Lagged(skipped)) => {
                    warn!("State printer lagged behind, skipped {skipped} updates.")
                }
                Err(RecvError::Closed) => break,
            }
        }
    });

    if auto_select {
        tokio::spawn(auto_select_first(client.clone()));
    }

    println!("{HELP}");

    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    loop {
        let line = match lines.next_line().await {
            Ok(Some(line)) => line,
            // EOF (Ctrl-D) or a broken stdin both end the prompt.
            Ok(None) | Err(_) => break,
        };

        let mut words = line.split_whitespace();
        let Some(command) = words.next() else {
            continue;
        };

        match command {
            "list" | "ls" => {
                let include_all = words.next() == Some("all");
                match client.list_devices(include_all).await {
                    Ok(devices) => print_devices(&devices),
                    Err(e) => println!("error: {e}"),
                }
            }
            "select" | "deselect" | "rename" => {
                let Some(key) = words.next().and_then(|w| w.parse::<DbKey>().ok()) else {
                    println!("usage: {command} <key>");
                    continue;
                };
                let result = match command {
                    "select" => client.select_device(key).await,
                    "deselect" => client.deselect_device(key).await,
                    _ => {
                        let name = words.collect::<Vec<_>>().join(" ");
                        if name.is_empty() {
                            println!("usage: rename <key> <name>");
                            continue;
                        }
                        client.rename_device(key, name).await
                    }
                };
                if let Err(e) = result {
                    println!("error: {e}");
                }
            }
            "help" | "?" => println!("{HELP}"),
            "quit" | "exit" => break,
            other => println!("unknown command '{other}', try 'help'"),
        }
    }
}

/// Waits for the first device that is at least `Likely` Android and selects it.
async fn auto_select_first(client: ClientHandle) {
    loop {
        match client.list_devices(false).await {
            Ok(devices) => {
                if let Some(device) = devices
                    .iter()
                    .find(|d| d.likelihood >= AndroidLikelihood::Likely && !d.is_selected)
                {
                    println!("--auto: selecting [{}] {}", device.key, describe(device));
                    if let Err(e) = client.select_device(device.key).await {
                        println!("--auto: select failed: {e}");
                    }
                    return;
                }
            }
            Err(e) => {
                println!("--auto: giving up, manager unavailable: {e}");
                return;
            }
        }
        tokio::time::sleep(AUTO_SELECT_POLL).await;
    }
}

fn print_devices(devices: &[DeviceSummary]) {
    if devices.is_empty() {
        println!("no devices (try 'list all')");
        return;
    }
    println!(
        "{:>4}  {:<10} {:<18} {:<3} {:<9}  {}",
        "key", "android?", "state", "sel", "vid:pid", "device"
    );
    for device in devices {
        println!(
            "{:>4}  {:<10} {:<18} {:<3} {:04x}:{:04x}  {}",
            device.key.to_string(),
            format!("{:?}", device.likelihood),
            format!("{:?}", device.state),
            if device.is_selected { "*" } else { "" },
            device.vendor_id,
            device.product_id,
            describe(device),
        );
    }
}

fn describe(device: &DeviceSummary) -> String {
    let name = [device.manufacturer.as_deref(), device.product.as_deref()]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" ");
    let name = if name.is_empty() { "(unnamed)".to_string() } else { name };
    match &device.serial {
        Some(serial) => format!("{name} [{serial}]"),
        None => name,
    }
}
