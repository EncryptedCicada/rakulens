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
use rakulens::model::state::DeviceState;
use rakulens::orchestrator::command::DeviceSummary;
use rakulens::orientation::RotationChoice;
use rakulens::session::describe_format;
use rakulens::wire::control::{
    CameraList, CapabilityList, FocusMode, FormatProposal, MediaFormat, Resolution,
};
use tokio::sync::broadcast::error::RecvError;
use tracing::warn;
use tracing_subscriber::EnvFilter;

/// How long a selected device that vanished is kept around waiting to come back.
const DEFAULT_RECONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Format requested by `stream` when none is given.
const DEFAULT_STREAM_SPEC: (u32, u32, u32) = (1280, 720, 30);

/// Polling interval used by `--auto` while waiting for a candidate device.
const AUTO_SELECT_POLL: Duration = Duration::from_millis(500);

/// How long to wait for phones to acknowledge StreamStop when the CLI exits.
const SHUTDOWN_STOP_TIMEOUT: Duration = Duration::from_secs(2);

const HELP: &str = "\
commands:
  list | ls           list likely Android devices
  list all            list every USB device
  select <key>        switch a device into accessory mode (and keep it selected)
  deselect <key>      drop the selection
  rename <key> <name> set the display name used for the camera node
  rotate <key> <auto|0|90|180|270>
                      rotate the picture clockwise; auto follows how the phone was
                      held when the stream started (applies at once while streaming)
  mirror <key> <on|off>
                      flip the picture left-right (applies at once while streaming)
  cameras <key>       cameras, sizes and controls the phone reports
  stream <key> [WxH[@fps]] [camera]
                      negotiate a format and start streaming (default 1280x720@30)
  stop <key>          stop streaming (phone stays connected)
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

    let mut lines = spawn_stdin_reader();
    loop {
        let line = tokio::select! {
            line = lines.recv() => match line {
                Some(line) => line,
                // EOF (Ctrl-D) or a broken stdin both end the prompt.
                None => break,
            },
            // Without this, Ctrl-C kills the process and the phone keeps capturing until
            // its host-silence watchdog fires.
            _ = tokio::signal::ctrl_c() => {
                println!();
                break;
            }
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
            "cameras" => {
                let Some(key) = words.next().and_then(|w| w.parse::<DbKey>().ok()) else {
                    println!("usage: cameras <key>");
                    continue;
                };
                match (client.get_cameras(key).await, client.get_capabilities(key).await) {
                    (Ok(cameras), Ok(capabilities)) => print_cameras(&cameras, &capabilities),
                    (Err(e), _) | (_, Err(e)) => println!("error: {e}"),
                }
            }
            "rotate" => {
                let key = words.next().and_then(|w| w.parse::<DbKey>().ok());
                let choice = words.next().and_then(RotationChoice::parse);
                let (Some(key), Some(choice)) = (key, choice) else {
                    println!("usage: rotate <key> <auto|0|90|180|270>");
                    continue;
                };
                match client.set_rotation(key, choice).await {
                    Ok(()) => println!("rotation set to {choice}"),
                    Err(e) => println!("error: {e}"),
                }
            }
            "mirror" => {
                let key = words.next().and_then(|w| w.parse::<DbKey>().ok());
                let mirror = match words.next() {
                    Some("on") => Some(true),
                    Some("off") => Some(false),
                    _ => None,
                };
                let (Some(key), Some(mirror)) = (key, mirror) else {
                    println!("usage: mirror <key> <on|off>");
                    continue;
                };
                match client.set_mirror(key, mirror).await {
                    Ok(()) => println!("mirroring {}", if mirror { "on" } else { "off" }),
                    Err(e) => println!("error: {e}"),
                }
            }
            "stream" => {
                let Some(key) = words.next().and_then(|w| w.parse::<DbKey>().ok()) else {
                    println!("usage: stream <key> [WxH[@fps]] [camera]");
                    continue;
                };
                let Some(proposal) = parse_stream_args(words) else {
                    println!("usage: stream <key> [WxH[@fps]] [camera]   e.g. stream 2 1920x1080@30 0");
                    continue;
                };
                println!("negotiating {} ...", describe_format(&proposal));
                match client.probe_and_commit(key, proposal).await {
                    Ok(committed) => println!("streaming {}", describe_format(&committed)),
                    Err(e) => println!("error: {e}"),
                }
            }
            "stop" => {
                let Some(key) = words.next().and_then(|w| w.parse::<DbKey>().ok()) else {
                    println!("usage: stop <key>");
                    continue;
                };
                if let Err(e) = client.stop_stream(key).await {
                    println!("error: {e}");
                }
            }
            "help" | "?" => println!("{HELP}"),
            "quit" | "exit" => break,
            other => println!("unknown command '{other}', try 'help'"),
        }
    }

    stop_all_streams(&client).await;
}

/// Reads stdin lines on a plain thread and forwards them.
///
/// \[**NOTE**\]: Not `tokio::io::stdin()`: its read runs on tokio's blocking pool, and the
/// runtime waits for that read to finish before it can shut down, so Ctrl-C would hang until
/// Enter is pressed. A detached thread just ends with the process.
fn spawn_stdin_reader() -> tokio::sync::mpsc::Receiver<String> {
    let (tx, rx) = tokio::sync::mpsc::channel(16);
    std::thread::spawn(move || {
        for line in std::io::stdin().lines() {
            let Ok(line) = line else { break };
            if tx.blocking_send(line).is_err() {
                break;
            }
        }
    });
    rx
}

/// Tells every streaming phone to stop, so cameras turn off when the CLI exits.
///
/// \[**LIMITATION**\]: A crash or `kill -9` skips this; the phone's host-silence watchdog
/// covers that case.
async fn stop_all_streams(client: &ClientHandle) {
    let Ok(devices) = client.list_devices(true).await else {
        return;
    };
    let streaming: Vec<DbKey> = devices
        .iter()
        .filter(|d| d.state == DeviceState::Streaming)
        .map(|d| d.key)
        .collect();
    if streaming.is_empty() {
        return;
    }

    println!("stopping {} stream(s) ...", streaming.len());
    let stops = async {
        for key in streaming {
            if let Err(e) = client.stop_stream(key).await {
                warn!("Couldn't stop the stream of device {key}: {e}");
            }
        }
    };
    if tokio::time::timeout(SHUTDOWN_STOP_TIMEOUT, stops).await.is_err() {
        warn!("Phones didn't confirm StreamStop in time; exiting anyway.");
    }
}

/// Parses `[WxH[@fps]] [camera]` into an H.264 proposal. `None` on malformed input.
fn parse_stream_args<'a>(mut words: impl Iterator<Item = &'a str>) -> Option<FormatProposal> {
    let (mut width, mut height, mut fps) = DEFAULT_STREAM_SPEC;
    let mut camera_id = String::new();

    if let Some(first) = words.next() {
        if first.contains('x') {
            let (size, rate) = match first.split_once('@') {
                Some((size, rate)) => (size, Some(rate)),
                None => (first, None),
            };
            let (w, h) = size.split_once('x')?;
            width = w.parse().ok()?;
            height = h.parse().ok()?;
            if let Some(rate) = rate {
                fps = rate.parse().ok()?;
            }
            camera_id = words.next().unwrap_or_default().to_string();
        } else {
            camera_id = first.to_string();
        }
    }

    Some(FormatProposal {
        format: MediaFormat::H264 as i32,
        resolution: Some(Resolution { width, height }),
        frame_rate_fps: fps,
        camera_id,
        // 0: let the phone pick a bitrate for the format and link.
        target_bitrate_kbps: 0,
    })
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

fn print_cameras(cameras: &CameraList, capabilities: &CapabilityList) {
    if cameras.cameras.is_empty() {
        println!("phone reports no usable cameras");
        return;
    }
    for camera in &cameras.cameras {
        println!(
            "camera {:>3}  {}  (sensor rotated {}°)",
            camera.id, camera.label, camera.sensor_orientation_degrees
        );
        for entry in capabilities.entries.iter().filter(|e| e.camera_id == camera.id) {
            let sizes: Vec<String> = entry
                .supported_resolutions
                .iter()
                .map(|r| format!("{}x{}", r.width, r.height))
                .collect();
            let fps = entry
                .frame_rate_range
                .map(|r| format!("{}-{} fps", r.min_fps, r.max_fps))
                .unwrap_or_else(|| "fps unknown".into());
            println!("             {}: {fps}", entry.format().as_str_name().trim_start_matches("MEDIA_FORMAT_"));
            println!("             sizes: {}", sizes.join(" "));
        }
        if let Some(controls) = camera.control_ranges.as_ref() {
            let focus: Vec<&str> = controls
                .focus_modes()
                .map(|m| match m {
                    FocusMode::Continuous => "continuous",
                    FocusMode::Auto => "auto",
                    FocusMode::Manual => "manual",
                    FocusMode::Unspecified => "?",
                })
                .collect();
            println!(
                "             zoom {:.1}-{:.1}x, exposure {}..{}, torch {}, focus: {}",
                controls.zoom_ratio_min,
                controls.zoom_ratio_max,
                controls.exposure_compensation_min,
                controls.exposure_compensation_max,
                if controls.torch_available { "yes" } else { "no" },
                if focus.is_empty() { "fixed".to_string() } else { focus.join("/") },
            );
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(input: &str) -> Option<(u32, u32, u32, String)> {
        parse_stream_args(input.split_whitespace()).map(|p| {
            let r = p.resolution.unwrap();
            (r.width, r.height, p.frame_rate_fps, p.camera_id)
        })
    }

    #[test]
    fn defaults_when_nothing_given() {
        assert_eq!(spec(""), Some((1280, 720, 30, String::new())));
    }

    #[test]
    fn size_rate_and_camera() {
        assert_eq!(spec("1920x1080@60 1"), Some((1920, 1080, 60, "1".into())));
        assert_eq!(spec("640x480"), Some((640, 480, 30, String::new())));
    }

    #[test]
    fn camera_only() {
        assert_eq!(spec("0"), Some((1280, 720, 30, "0".into())));
    }

    #[test]
    fn malformed_size_is_rejected() {
        assert_eq!(spec("axb"), None);
        assert_eq!(spec("1920x1080@fast"), None);
    }
}
