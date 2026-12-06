use futures_lite::StreamExt;
use nusb::hotplug::HotplugEvent;
use std::collections::HashMap;
use tokio::sync::{mpsc, oneshot};
use tracing::{error, info};

use crate::{
    database::DbKey,
    discoverer::{command::DiscovererCommand, event::DiscoveryEvent},
    error::{DiscovererError, DiscovererResult},
    model::{device::DeviceMetadata, state::DeviceState},
};

/// Buffer size of the command channel into the discovery engine.
const COMMAND_BUFFER: usize = 16;

/// Handle to the usb bus event watcher.
pub struct Discoverer {
    /// Tokio mpsc channel tx for sending usb event notifications.
    event_tx: mpsc::Sender<DiscoveryEvent>,
    /// Tokio mpsc channel rx for receiving commands.
    cmd_rx: mpsc::Receiver<DiscovererCommand>,
    /// Map storing DeviceId against corresponding Dbkey.
    ///
    /// **NOTE**: DeviceId is used as a key since on a disconnect event,
    /// this is the only identifier of what went offline.
    /// Since this is not a stable UID, the corresponding entry must be
    /// flushed out promptly before sending disconnect event notification.
    device_map: HashMap<nusb::DeviceId, DbKey>,
}

impl Discoverer {
    /// Instantiate the USB device discovery engine and run in a tokio thread.
    pub fn spawn(event_tx: mpsc::Sender<DiscoveryEvent>) -> mpsc::Sender<DiscovererCommand> {
        // NOTE: Tokio caps bounded channels at `Semaphore::MAX_PERMITS` (usize::MAX >> 3)
        // and panics above that. Commands are rare so a small buffer is plenty.
        let (cmd_tx, cmd_rx) = mpsc::channel(COMMAND_BUFFER);

        let mut engine = Self {
            event_tx,
            cmd_rx,
            device_map: HashMap::new(),
        };

        tokio::spawn(async move {
            if let Err(e) = engine.run().await {
                error!("USB Discovery Engine crashed: {e}");
            }
        });

        cmd_tx
    }

    async fn run(&mut self) -> DiscovererResult<()> {
        info!("Starting USB Discovery Engine.");

        let mut watcher = match nusb::watch_devices() {
            Ok(w) => w,
            Err(e) => {
                info!("Hotplug watcher may not be supported on this platform.");
                return Err(DiscovererError::HotplugWatcherFailed(e));
            }
        };

        loop {
            tokio::select! {
                Some(cmd) = self.cmd_rx.recv() => {
                    match cmd {
                        DiscovererCommand::TriggerRescan => {
                            self.perform_scan().await?;
                        }
                    }
                }

                Some(event) = watcher.next() => {
                    self.handle_hotplug_event(event).await?;
                }

                // Every branch disabled (manager gone and watcher ended). Without this arm
                // `select!` panics.
                else => {
                    info!("USB Discovery Engine shutting down.");
                    return Ok(());
                }
            }
        }
    }

    /// Re-enumerate usb bus and reconstructing device map.
    /// DeviceMetadata is generated on each device enumeration
    /// instantly to avoid desync due to asynchronicity.
    ///
    /// Should only be used for first enumeration. Subsequent
    /// events are handled asynchronously in the select loop.
    ///
    // TODO: [feature] A second rescan re-sends every device. Diff against `device_map`
    // instead (synthetic disconnects for vanished ids, connects only for new ones).
    pub async fn perform_scan(&mut self) -> DiscovererResult<()> {
        let raw_devices = nusb::list_devices()
            .await
            .map_err(DiscovererError::EnumerationFailed)?
            .collect::<Vec<_>>();

        let mut snapshot = Vec::with_capacity(raw_devices.len());
        for raw_device in raw_devices {
            let mut dev_metadata = DeviceMetadata::from_nusb(&raw_device);
            dev_metadata.runtime_opts.state = DeviceState::Connected;
            snapshot.push(dev_metadata);
        }

        let (map_tx, map_rx) = oneshot::channel();

        self.event_tx
            .send(DiscoveryEvent::ScanSnapshot((snapshot, map_tx)))
            .await
            .map_err(|_| {
                error!("USB enumeration snapshot dropped. Can't build database without it.");
                DiscovererError::ResponseChannelClosed
            })?;

        match map_rx.await {
            Ok(response) => {
                for (dev_id, db_key) in response {
                    self.device_map.insert(dev_id, db_key);
                }
                info!(
                    "USB enumeration successful. Discovery engine will switch to hotplug monitoring."
                );
                Ok(())
            }
            Err(e) => {
                error!(
                    "Receiver ack never arrived. Subsequent events can't guarantee consistency with DB."
                );
                Err(DiscovererError::NoResponse(e))
            }
        }
    }

    async fn handle_hotplug_event(
        &mut self,
        event: nusb::hotplug::HotplugEvent,
    ) -> DiscovererResult<()> {
        match event {
            HotplugEvent::Connected(devinfo) => {
                // The watcher starts before the initial scan, so devices plugged in while
                // the scan runs show up both in the snapshot and as a queued hotplug event.
                if self.device_map.contains_key(&devinfo.id()) {
                    return Ok(());
                }

                let (reply_tx, reply_rx) = oneshot::channel();
                if self
                    .event_tx
                    .send(DiscoveryEvent::DeviceConnected((devinfo.clone(), reply_tx)))
                    .await
                    .is_err()
                {
                    error!("Hotplug event (connect) unserviced! Event receiver dropped.");
                    return Err(DiscovererError::ResponseChannelClosed);
                }

                match reply_rx.await {
                    Ok(db_key) => {
                        self.device_map.insert(devinfo.id(), db_key);
                    }
                    Err(e) => {
                        error!(
                            "Receiver ack never arrived. Subsequent events can't guarantee consistency with DB."
                        );
                        return Err(DiscovererError::NoResponse(e));
                    }
                };
            }
            HotplugEvent::Disconnected(devid) => {
                match self.device_map.remove(&devid) {
                    Some(db_key) => {
                        if self
                            .event_tx
                            .send(DiscoveryEvent::DeviceDisconnected(db_key))
                            .await
                            .is_err()
                        {
                            error!(
                                "Hotplug event (disconnect) unserviced! Event receiver dropped."
                            );
                            return Err(DiscovererError::ResponseChannelClosed);
                        }
                    }
                    None => {}
                };
            }
        }

        Ok(())
    }
}
