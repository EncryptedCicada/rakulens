use std::collections::{HashMap, HashSet};
use std::time::Duration;
use tokio::sync::{broadcast, mpsc, oneshot};
use tracing::info;

use crate::discoverer::command::DiscovererCommand;
use crate::discoverer::event::DiscoveryEvent;
use crate::model::device::DeviceMetadata;
use crate::{
    aoa::config::AccessoryConfig,
    database::{DbKey, DeviceDatabase},
    error::{ManagerError, ManagerResult},
    model::mode::DeviceMode,
    model::state::DeviceState,
    orchestrator::{command::ManagerCommand, transition::TransitionMatcher},
};

/// Device Manager is responsible for being the single actor
/// in charge of handling user intent and matching that with backend actions.
pub struct DeviceManager {
    managed_device: HashSet<DbKey>,
    matcher: TransitionMatcher,
    cmd_rx: mpsc::Receiver<ManagerCommand>,
    discovery: DiscovererRW,
    timeout: TimeoutHandler,
    state_broadcast_tx: broadcast::Sender<(DbKey, DeviceState)>,
    device_db: DeviceDatabase,
    aoa_config: AccessoryConfig,
}

pub struct TimeoutHandler {
    pub rx: mpsc::Receiver<DbKey>,
    pub tx: mpsc::Sender<DbKey>,
    pub cancellers: HashMap<DbKey, oneshot::Sender<()>>,
    pub duration: Option<Duration>,
}

pub struct DiscovererRW {
    pub rx: mpsc::Receiver<DiscoveryEvent>,
    pub tx: mpsc::Sender<DiscovererCommand>,
}

const DB_VALUE_EXPECT_MSG: &str = "Lookup keys in managed devices map are \
stored as references of actual keys from database.";

impl DeviceManager {
    pub fn new(
        cmd_rx: mpsc::Receiver<ManagerCommand>,
        discoverer_rx: mpsc::Receiver<DiscoveryEvent>,
        discoverer_tx: mpsc::Sender<DiscovererCommand>,
        aoa_config: AccessoryConfig,
        reconnect_timeout: Option<Duration>,
    ) -> (Self, broadcast::Receiver<(DbKey, DeviceState)>) {
        let (state_broadcast_tx, state_broadcast_rx) = broadcast::channel(64);
        let (timeout_tx, timeout_rx) = mpsc::channel(16);

        let manager = Self {
            managed_device: HashSet::new(),
            matcher: TransitionMatcher::default(),
            cmd_rx,
            discovery: DiscovererRW {
                rx: discoverer_rx,
                tx: discoverer_tx,
            },
            timeout: TimeoutHandler {
                rx: timeout_rx,
                tx: timeout_tx,
                cancellers: HashMap::new(),
                duration: reconnect_timeout,
            },
            state_broadcast_tx,
            device_db: DeviceDatabase::new(),
            aoa_config,
        };

        (manager, state_broadcast_rx)
    }

    /// \[**NOTE**\]: Device reconnect timeout conditions and persistence are
    /// different concepts. Persistence is like an unlimited timeout meaning the device,
    /// on connection will set up downstream and related pipelines from scratch wherever
    /// necessary whereas timeouts are there to recover the same stream within a time limit.
    pub async fn run(&mut self) {
        /*
         * TODO: [persistence]
         * Database restore across sessions here.
         * Make sure the discovery handler checks for existing entries
         * when populating database on first scan.
         * Also handle device disconnect/connect events accordingly.
         */

        info!("Device Manager started. Performing initialization.");
        self.discovery.tx.send(DiscovererCommand::TriggerRescan);
        loop {
            tokio::select! {
                Some(event) = self.discovery.rx.recv() => {
                    self.handle_discovery_event(event).await;
                }

                Some(cmd) = self.cmd_rx.recv() => {
                    self.handle_command(cmd).await;
                }

                Some(timeout_event) = self.timeout.rx.recv() => {
                    self.handle_timeout(timeout_event).await;
                }
            }
        }
    }

    async fn handle_discovery_event(&mut self, event: DiscoveryEvent) -> ManagerResult<()> {
        match event {
            DiscoveryEvent::DeviceConnected(data) => self.handle_device_connected(data).await,
            DiscoveryEvent::DeviceDisconnected(data) => self.handle_device_disconnected(data).await,
            DiscoveryEvent::ScanSnapshot(data) => self.handle_scan_snapshot(data).await,
        }
    }

    async fn handle_command(&mut self, cmd: ManagerCommand) -> ManagerResult<()> {
        match cmd {
            ManagerCommand::SelectDevice { identity, reply } => {
                if let Some(item) = self.device_db.get_mut(&identity) {
                    
                }
            }
            _ => {}
        }
        todo!()
    }

    async fn handle_timeout(&mut self, db_key: DbKey) -> ManagerResult<()> {
        // TODO: [state_update] If there are more states in the future representing timeouts etc, add
        // a change of state here for the device.

        self.drop_device(db_key);

        Ok(())
    }

    async fn handle_device_connected(
        &mut self,
        data: (nusb::DeviceInfo, oneshot::Sender<DbKey>),
    ) -> ManagerResult<()> {
        let mut dev_meta = DeviceMetadata::from_nusb(&data.0);

        // TODO: [cleanup] Change to helper function on DeviceMode
        if matches!(dev_meta.mode, DeviceMode::Accessory(..)) {
            let (matched_key, expired_keys) = self
                .matcher
                .find_matching_and_expired(&dev_meta, &self.device_db);

            if let Some(match_key) = matched_key {
                // Handle matched
                let cancel_tx = self
                    .timeout
                    .cancellers
                    .remove(&match_key)
                    .expect(DB_VALUE_EXPECT_MSG);

                // Cancel timeout for device
                cancel_tx.send(());

                let old_db_item = self
                    .device_db
                    .get_mut(&match_key)
                    .expect(DB_VALUE_EXPECT_MSG);

                // Update critical fields representing physical usb device
                old_db_item.0.nusb_id = dev_meta.nusb_id;
                old_db_item.0.id = dev_meta.id;
                old_db_item.0.runtime_opts.state = DeviceState::ReadyAccessory;
                self.state_broadcast_tx
                    .send((match_key, DeviceState::ReadyAccessory));

                // Reply with appropriate db_key to scanner
                data.1.send(match_key);
            } else {
                // Handle new unique device in accessory
                dev_meta.runtime_opts.state = DeviceState::ReadyAccessory;
                let new_dev_key = self.device_db.insert(dev_meta)?;
                self.managed_device.insert(new_dev_key);
                self.state_broadcast_tx
                    .send((new_dev_key, DeviceState::ReadyAccessory));

                // Reply with appropriate db_key to scanner
                data.1.send(new_dev_key);
            }

            // Cleanup managed devices and timeout cancellers
            for key in expired_keys {
                self.managed_device.remove(&key);
                self.timeout.cancellers.remove(&key);

                // Update state of expired devices in db
                self.device_db
                    .get_mut(&key)
                    .expect(DB_VALUE_EXPECT_MSG)
                    .0
                    .runtime_opts
                    .state = DeviceState::Missing;

                // Send broadcast updating state of missing devices.
                self.state_broadcast_tx.send((key, DeviceState::Missing));
            }
        } else {
            // Handle actually new non accessory device entry to db

            // New device may be one which was entering accessory earlier but failed
            // Check presense in database and if present change things on old key
            if let Some(existing_key) = self.device_db.contains_get(&dev_meta) {
                let db_value_mut = self
                    .device_db
                    .get_mut(&existing_key)
                    .expect(DB_VALUE_EXPECT_MSG);
                db_value_mut.0.runtime_opts.state = DeviceState::Connected;
                db_value_mut.0.id = dev_meta.id;
                db_value_mut.0.nusb_id = dev_meta.nusb_id;

                self.state_broadcast_tx
                    .send((existing_key, DeviceState::Connected));

                data.1.send(existing_key);
            } else {
                dev_meta.runtime_opts.state = DeviceState::Connected;
                let new_dev_key = self.device_db.insert(dev_meta)?;

                self.state_broadcast_tx
                    .send((new_dev_key, DeviceState::Connected));

                data.1.send(new_dev_key);
            }
        }

        Ok(())
    }

    async fn handle_device_disconnected(&mut self, db_key: DbKey) -> ManagerResult<()> {
        if self.managed_device.contains(&db_key) {
            /*
             * Device was managed
             * Check if it needs pending transition
             * Or if it needs a timeout
             * Broadcast state
             * Else drop device from database
             */
            let db_value = self
                .device_db
                .get_mut(&db_key)
                .expect(DB_VALUE_EXPECT_MSG);

            if matches!(
                db_value.0.runtime_opts.state,
                DeviceState::EnteringAccessory
            ) {
                self.matcher.register(db_key);
            }

            if matches!(db_value.0.runtime_opts.state, DeviceState::Streaming) {
                if let Some(timeout_duration) = self.timeout.duration {
                    let (cancel_tx, cancel_rx) = oneshot::channel();

                    self.timeout.cancellers.insert(db_key, cancel_tx);
                    let internal_tx = self.timeout.tx.clone();
                    tokio::spawn(async move {
                        tokio::select! {
                            _ = tokio::time::sleep(timeout_duration) => {
                                internal_tx.send(db_key).await;
                            }

                            _ = cancel_rx => {}
                        }
                    });
                }
            }

            db_value.0.runtime_opts.state = DeviceState::Missing;
            self.state_broadcast_tx.send((db_key, DeviceState::Missing));
        }
        self.drop_device(db_key).await;
        Ok(())
    }

    async fn handle_scan_snapshot(
        &mut self,
        snapshot: (
            Vec<DeviceMetadata>,
            oneshot::Sender<Vec<(nusb::DeviceId, DbKey)>>,
        ),
    ) -> ManagerResult<()> {
        let mut response: Vec<(nusb::DeviceId, DbKey)> = Vec::with_capacity(snapshot.0.len());

        /*
         * TODO: [persistence] When implementing device cache restore
         * add logic here to compare for existing entries in the reconstructed
         * database and just extract associated keys to return to discoverer.
         *
         * Also, add async logic to resume state as appropriate for devices after
         * querying manageable devices in which case get_manageable_devices will
         * no longer fit our needs as we need manageable+resumeable devices.
         */

        for entry in snapshot.0 {
            let key = self
                .device_db
                .insert(entry)
                .map_err(ManagerError::DeviceStoreError)?;

            let nusb_id = self
                .device_db
                .nusb_id_from(&key)
                .expect("Query right after insert.");
            response.push((nusb_id, key));
        }

        snapshot.1.send(response);

        for keys in self.device_db.get_devices_manageable() {
            self.managed_device.insert(keys);
        }

        Ok(())
    }

    async fn drop_device(&mut self, db_key: DbKey) {
        // TODO: [persistence] add logic to sanitize stored device entries
        // Should probably go here instead of database logic.
        // Dropped devices can be managed or unmanaged in which case
        // conditional logic may be required.

        self.managed_device.remove(&db_key);
        self.device_db.remove(&db_key);
    }
}
