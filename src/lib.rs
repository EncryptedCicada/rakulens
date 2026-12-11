#[warn(missing_docs)]
pub mod aoa;
pub mod client;
pub mod database;
pub mod discoverer;
pub mod error;
pub mod model;
pub mod orchestrator;
pub mod orientation;
pub mod pipeline;
pub mod session;
pub mod wire;

use std::time::Duration;
use tokio::sync::{broadcast, mpsc};

use crate::{
    aoa::config::AccessoryConfig, client::ClientHandle, database::DbKey,
    discoverer::scanner::Discoverer, model::state::DeviceState,
    orchestrator::manager::DeviceManager,
};

/// Buffer size of the client -> manager command channel.
const COMMAND_BUFFER: usize = 64;
/// Buffer size of the discoverer -> manager event channel.
const DISCOVERY_EVENT_BUFFER: usize = 64;

/// Boots the discovery engine and the device manager on the current tokio runtime.
///
/// Order of operations:
/// 1. Discovery engine spawns and starts watching hotplug events.
/// 2. Device manager spawns and asks the engine for an initial scan.
/// 3. Device manager builds the database from that snapshot and starts serving commands.
///
/// `reconnect_timeout` is how long a selected device that disappeared is kept around
/// waiting to come back (`None` drops it immediately).
///
/// \[**NOTE**\]: Must be called from within a tokio runtime.
pub fn init(
    aoa_config: AccessoryConfig,
    reconnect_timeout: Option<Duration>,
) -> (ClientHandle, broadcast::Receiver<(DbKey, DeviceState)>) {
    let (cmd_tx, cmd_rx) = mpsc::channel(COMMAND_BUFFER);
    let (discovery_tx, discovery_rx) = mpsc::channel(DISCOVERY_EVENT_BUFFER);

    let discoverer_tx = Discoverer::spawn(discovery_tx);

    let (mut manager, state_rx) = DeviceManager::new(
        cmd_rx,
        discovery_rx,
        discoverer_tx,
        aoa_config,
        reconnect_timeout,
    );

    tokio::spawn(async move {
        manager.run().await;
    });

    (ClientHandle::new(cmd_tx), state_rx)
}
