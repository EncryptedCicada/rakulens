use std::collections::{HashMap, HashSet};
use std::time::Duration;
use tokio::sync::{broadcast, mpsc, oneshot};
use tracing::{debug, error, info, warn};

use crate::orientation::Rotation;
use crate::pipeline::StreamSpec;
use crate::aoa::driver::AoaBulkDriver;
use crate::aoa::handshake::trigger_aoa_mode;
use crate::discoverer::command::DiscovererCommand;
use crate::discoverer::event::DiscoveryEvent;
use crate::error::{AoaError, NegotiationError, SessionError};
use crate::model::classify::AndroidLikelihood;
use crate::model::device::DeviceMetadata;
use crate::orchestrator::command::DeviceSummary;
use crate::pipeline;
use crate::session::{self, SessionChannels, SessionCommand, SessionConfig, SessionEvent};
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
    internal: InternalRW,
    sessions: SessionsRW,
    state_broadcast_tx: broadcast::Sender<(DbKey, DeviceState)>,
    device_db: DeviceDatabase,
    aoa_config: AccessoryConfig,
}

/// Reconnect timeout bookkeeping. Each running timer is a spawned task that sends its
/// `DbKey` on `tx` when it expires.
pub struct TimeoutHandler {
    pub rx: mpsc::Receiver<DbKey>,
    pub tx: mpsc::Sender<DbKey>,
    /// One per running timer. Sending on (or dropping) a canceller stops its timer.
    pub cancellers: HashMap<DbKey, oneshot::Sender<()>>,
    /// How long a vanished selected device is waited for. `None` drops it immediately.
    pub duration: Option<Duration>,
}

/// Manager's side of the discovery engine: events in, commands out.
pub struct DiscovererRW {
    pub rx: mpsc::Receiver<DiscoveryEvent>,
    pub tx: mpsc::Sender<DiscovererCommand>,
}

// TODO: [refactor] Fold reconnect timeout notifications (TimeoutHandler.rx) into this
// channel as another InternalEvent variant so the actor has a single internal inbox.
/// Events produced by tasks the manager spawned, reporting back into the actor loop.
/// Spawned tasks never touch manager state directly.
pub enum InternalEvent {
    /// The AOA handshake task failed for a device.
    HandshakeFailed { db_key: DbKey, error: AoaError },
    /// The AOA handshake task died without reporting (panicked or was cancelled).
    HandshakeAborted { db_key: DbKey },
}

/// Both ends of the internal event channel. The manager keeps `tx` to hand clones to
/// the tasks it spawns.
pub struct InternalRW {
    pub rx: mpsc::Receiver<InternalEvent>,
    pub tx: mpsc::Sender<InternalEvent>,
}

/// Protocol sessions the manager is running, plus the channel they report on.
pub struct SessionsRW {
    pub rx: mpsc::Receiver<SessionEvent>,
    pub tx: mpsc::Sender<SessionEvent>,
    /// One per running session.
    pub running: HashMap<DbKey, SessionHandle>,
    pub config: SessionConfig,
}

/// Manager's grip on one running session task.
pub struct SessionHandle {
    /// Aborting the task drops its USB handles (and its frame channel, ending the pipeline).
    pub abort: tokio::task::AbortHandle,
    pub commands: mpsc::Sender<SessionCommand>,
    /// Committed stream format, rotation and mirroring for the session's pipeline thread
    /// (`None` = not streaming).
    pub stream: tokio::sync::watch::Sender<Option<StreamSpec>>,
    /// The phone's rotation suggestion for the current stream, kept so a later `SetRotation`
    /// back to `Auto` can return to it.
    pub suggested_rotation: Rotation,
}

/// Commands queued for a session before the manager reports it busy.
const SESSION_COMMAND_BUFFER: usize = 4;

/// Attempts at opening the accessory right after it re-enumerated. udev may still be
/// applying permissions (uaccess) to the fresh device node for a few milliseconds.
const SESSION_OPEN_ATTEMPTS: u32 = 5;
const SESSION_OPEN_RETRY_DELAY: Duration = Duration::from_millis(200);
/// Frames buffered between a session and its pipeline. Small on purpose: a full buffer
/// means the pipeline is behind, and dropping beats adding latency to a live camera.
const FRAME_BUFFER: usize = 4;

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
        let (internal_tx, internal_rx) = mpsc::channel(16);
        let (session_tx, session_rx) = mpsc::channel(32);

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
            internal: InternalRW {
                rx: internal_rx,
                tx: internal_tx,
            },
            sessions: SessionsRW {
                rx: session_rx,
                tx: session_tx,
                running: HashMap::new(),
                config: SessionConfig::default(),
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
        // NOTE: `send` is async. Without `.await` the future is dropped and nothing is sent.
        if self
            .discovery
            .tx
            .send(DiscovererCommand::TriggerRescan)
            .await
            .is_err()
        {
            error!("Discovery engine is not running. Device Manager can't build its database.");
            return;
        }

        loop {
            tokio::select! {
                Some(event) = self.discovery.rx.recv() => {
                    if let Err(e) = self.handle_discovery_event(event).await {
                        warn!("Failed to handle discovery event: {e}");
                    }
                }

                Some(cmd) = self.cmd_rx.recv() => {
                    if let Err(e) = self.handle_command(cmd).await {
                        warn!("Failed to handle command: {e}");
                    }
                }

                Some(timeout_event) = self.timeout.rx.recv() => {
                    if let Err(e) = self.handle_timeout(timeout_event).await {
                        warn!("Failed to handle reconnect timeout: {e}");
                    }
                }

                Some(session_event) = self.sessions.rx.recv() => {
                    self.handle_session_event(session_event);
                }

                Some(internal_event) = self.internal.rx.recv() => {
                    if let Err(e) = self.handle_internal_event(internal_event).await {
                        warn!("Failed to handle internal event: {e}");
                    }
                }

                // Every input closed. Can't normally happen since the manager owns the
                // internal/timeout senders, but without this arm `select!` would panic.
                else => {
                    info!("Device Manager shutting down.");
                    return;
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
        // NOTE: Replies are best effort. A client that stopped waiting dropped its
        // receiver, which is not an error for the manager.
        match cmd {
            ManagerCommand::SelectDevice { identity, reply } => {
                if let Some(item) = self.device_db.get_mut(&identity) {
                    item.0.runtime_opts.is_selected = true;
                    let state = item.0.runtime_opts.state.clone();
                    self.managed_device.insert(identity);

                    match state {
                        DeviceState::Connected => self.initiate_aoa_transition(identity),
                        DeviceState::ReadyAccessory => self.spawn_session(identity),
                        // Missing devices are handled on reconnect (see handle_device_connected).
                        _ => debug!("Device {identity} selected while {state:?}. Nothing to do yet."),
                    }
                    let _ = reply.send(Ok(()));
                } else {
                    let _ = reply.send(Err(ManagerError::DeviceNotFound.into()));
                }
            }
            ManagerCommand::DeselectDevice { identity, reply } => {
                if let Some(item) = self.device_db.get_mut(&identity) {
                    item.0.runtime_opts.is_selected = false;
                    // NOTE: The host can't send a phone back to standard mode, so accessory
                    // side devices stay accessory side (and managed) after a deselect.
                    // A device mid transition is allowed to finish its transition.
                    if !item.0.runtime_opts.is_manageable() {
                        self.managed_device.remove(&identity);
                    }
                    self.close_session(identity);
                    let _ = reply.send(Ok(()));
                } else {
                    let _ = reply.send(Err(ManagerError::DeviceNotFound.into()));
                }
            }
            ManagerCommand::ListDevices { include_all, reply } => {
                let mut listing: Vec<DeviceSummary> = self
                    .device_db
                    .iter()
                    .filter(|(_, value)| {
                        include_all
                            || value.0.likelihood.is_listed()
                            || value.0.runtime_opts.is_manageable()
                    })
                    .map(|(key, value)| DeviceSummary::from_metadata(*key, &value.0))
                    .collect();
                listing.sort_by_key(|summary| summary.key);
                let _ = reply.send(listing);
            }
            ManagerCommand::RenameDisplayName {
                identity,
                name,
                reply,
            } => {
                if let Some(item) = self.device_db.get_mut(&identity) {
                    // TODO: [feature] Update the PipeWire node description when streaming.
                    item.0.runtime_opts.pw_name = Some(name);
                    let _ = reply.send(Ok(()));
                } else {
                    let _ = reply.send(Err(ManagerError::DeviceNotFound.into()));
                }
            }
            ManagerCommand::SetRotation {
                identity,
                rotation,
                reply,
            } => {
                let Some(item) = self.device_db.get_mut(&identity) else {
                    let _ = reply.send(Err(ManagerError::DeviceNotFound.into()));
                    return Ok(());
                };
                item.0.runtime_opts.rotation = rotation;
                // Streaming: rebuild the camera node with the new rotation right away.
                if let Some(handle) = self.sessions.running.get(&identity) {
                    let applied = rotation.resolve(handle.suggested_rotation);
                    handle.stream.send_if_modified(|spec| match spec {
                        Some(spec) if spec.rotation != applied => {
                            spec.rotation = applied;
                            true
                        }
                        _ => false,
                    });
                }
                let _ = reply.send(Ok(()));
            }
            ManagerCommand::SetMirror {
                identity,
                mirror,
                reply,
            } => {
                let Some(item) = self.device_db.get_mut(&identity) else {
                    let _ = reply.send(Err(ManagerError::DeviceNotFound.into()));
                    return Ok(());
                };
                item.0.runtime_opts.mirror = mirror;
                // Streaming: rebuild the camera node mirrored (or not) right away.
                if let Some(handle) = self.sessions.running.get(&identity) {
                    handle.stream.send_if_modified(|spec| match spec {
                        Some(spec) if spec.mirror != mirror => {
                            spec.mirror = mirror;
                            true
                        }
                        _ => false,
                    });
                }
                let _ = reply.send(Ok(()));
            }
            ManagerCommand::GetCapabilities { identity, reply } => {
                let result = match self.device_db.get(&identity) {
                    Some(item) => item
                        .0
                        .runtime_opts
                        .capabilities
                        .clone()
                        .ok_or(ManagerError::CapabilitiesNotAvailable),
                    None => Err(ManagerError::DeviceNotFound),
                };
                let _ = reply.send(result.map_err(Into::into));
            }
            ManagerCommand::GetCameras { identity, reply } => {
                let result = match self.device_db.get(&identity) {
                    Some(item) => item
                        .0
                        .runtime_opts
                        .cameras
                        .clone()
                        .ok_or(ManagerError::CapabilitiesNotAvailable),
                    None => Err(ManagerError::DeviceNotFound),
                };
                let _ = reply.send(result.map_err(Into::into));
            }
            ManagerCommand::ProbeAndCommit {
                identity,
                proposal,
                reply,
            } => {
                let Some(handle) = self.live_session(&identity) else {
                    let _ = reply.send(Err(ManagerError::NoSession.into()));
                    return Ok(());
                };
                let (session_reply, session_result) = oneshot::channel();
                let command = SessionCommand::ProbeAndCommit {
                    proposal,
                    reply: session_reply,
                };
                if handle.commands.try_send(command).is_err() {
                    let _ = reply.send(Err(ManagerError::Negotiation(NegotiationError::Busy).into()));
                    return Ok(());
                }
                // Negotiation takes round trips to the phone; wait for it off the actor loop.
                // State changes arrive separately as SessionEvent::StreamStarted.
                tokio::spawn(async move {
                    let result = session_result
                        .await
                        .unwrap_or(Err(NegotiationError::SessionClosed))
                        .map_err(|e| ManagerError::Negotiation(e).into());
                    let _ = reply.send(result);
                });
            }
            ManagerCommand::StopStream { identity, reply } => {
                let result = match self.live_session(&identity) {
                    Some(handle) => {
                        let _ = handle.commands.try_send(SessionCommand::StopStream);
                        Ok(())
                    }
                    None => Err(ManagerError::NoSession.into()),
                };
                let _ = reply.send(result);
            }
            // TODO: [feature] SetCameraControls needs ControlSet support in the session.
            // Until then the reply sender is dropped and clients see `ResponseDropped`.
            _ => {
                warn!("Command handler unimplemented.")
            }
        }
        Ok(())
    }

    async fn handle_timeout(&mut self, db_key: DbKey) -> ManagerResult<()> {
        // TODO: [state_update] If there are more states in the future representing timeouts etc, add
        // a change of state here for the device.

        self.timeout.cancellers.remove(&db_key);

        // The timer may have fired just before the device came back (its notification
        // was already queued when the canceller ran), so re-check the state.
        let still_missing = self
            .device_db
            .get(&db_key)
            .is_some_and(|item| item.0.runtime_opts.state.is_missing());

        if still_missing {
            info!("Reconnect timeout expired for device db-key {db_key}. Dropping it.");
            self.drop_device(db_key).await;
        }

        Ok(())
    }

    async fn handle_internal_event(&mut self, event: InternalEvent) -> ManagerResult<()> {
        match event {
            InternalEvent::HandshakeFailed { db_key, error } => {
                // ACCESSORY_START frequently reports an error because the phone resets its
                // USB stack before acknowledging the request. Treat it as a possible success
                // and let the transition matcher decide.
                if matches!(error, AoaError::AccessoryStartFailed(..)) {
                    debug!(
                        "ACCESSORY_START for device db-key {db_key} errored ({error}). \
                        Device probably reset already; awaiting re-enumeration."
                    );
                    return Ok(());
                }

                warn!("AOA handshake failed for device db-key {db_key}: {error}");
                self.revert_failed_transition(db_key);
            }
            InternalEvent::HandshakeAborted { db_key } => {
                error!("AOA handshake task for device db-key {db_key} died unexpectedly.");
                self.revert_failed_transition(db_key);
            }
        }
        Ok(())
    }

    /// Puts a device whose handshake failed back to `Connected` and deselects it.
    /// No-op if the device is gone or already moved past `EnteringAccessory`.
    fn revert_failed_transition(&mut self, db_key: DbKey) {
        // Device may have been unplugged meanwhile.
        let Some(item) = self.device_db.get_mut(&db_key) else {
            return;
        };

        if item.0.runtime_opts.state == DeviceState::EnteringAccessory {
            // TODO: [state_update] Move to an Error state carrying the reason instead
            // of silently falling back to Connected.
            item.0.runtime_opts.state = DeviceState::Connected;
            // Deselect so a reconnect doesn't retry a handshake that can't work.
            item.0.runtime_opts.is_selected = false;
            self.managed_device.remove(&db_key);
            let _ = self
                .state_broadcast_tx
                .send((db_key, DeviceState::Connected));
        }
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

                // Cancel reconnect timeout for device if one is running. Devices that were
                // EnteringAccessory never have one, so absence is normal.
                if let Some(cancel_tx) = self.timeout.cancellers.remove(&match_key) {
                    let _ = cancel_tx.send(());
                }

                let old_db_item = self
                    .device_db
                    .get_mut(&match_key)
                    .expect(DB_VALUE_EXPECT_MSG);

                // Update critical fields representing physical usb device
                // NOTE: vendor_id/product_id/serial intentionally keep describing the phone
                // in standard mode so the entry can be re-matched once it leaves accessory mode.
                old_db_item.0.nusb_id = dev_meta.nusb_id;
                old_db_item.0.nusb_info = dev_meta.nusb_info;
                old_db_item.0.id = dev_meta.id;
                old_db_item.0.mode = dev_meta.mode;
                old_db_item.0.likelihood = AndroidLikelihood::Accessory;
                old_db_item.0.speed = dev_meta.speed;
                old_db_item.0.runtime_opts.state = DeviceState::ReadyAccessory;
                let is_selected = old_db_item.0.runtime_opts.is_selected;
                self.managed_device.insert(match_key);
                let _ = self
                    .state_broadcast_tx
                    .send((match_key, DeviceState::ReadyAccessory));

                // TODO: [feature] Resume the committed format once probe/commit exists.
                if is_selected {
                    self.spawn_session(match_key);
                }

                // Reply with appropriate db_key to scanner
                let _ = data.1.send(match_key);
            } else {
                // Handle new unique device in accessory
                // TODO: [feature] A Missing entry (cable bump) could come back directly in
                // accessory mode. Try `contains_get` against Missing entries before inserting.
                dev_meta.runtime_opts.state = DeviceState::ReadyAccessory;
                let new_dev_key = self.device_db.insert(dev_meta)?;
                self.managed_device.insert(new_dev_key);
                let _ = self
                    .state_broadcast_tx
                    .send((new_dev_key, DeviceState::ReadyAccessory));

                // Reply with appropriate db_key to scanner
                let _ = data.1.send(new_dev_key);
            }

            // Cleanup managed devices and timeout cancellers
            for key in expired_keys {
                warn!("AOA transition for device db-key {key} timed out.");
                self.managed_device.remove(&key);
                self.timeout.cancellers.remove(&key);

                // Update state of expired devices in db
                let expired_item = self.device_db.get_mut(&key).expect(DB_VALUE_EXPECT_MSG);
                expired_item.0.runtime_opts.state = DeviceState::Missing;
                // Deselect so a phone that can't enter accessory mode isn't handshaked
                // again in a loop every time it re-appears.
                expired_item.0.runtime_opts.is_selected = false;

                // Send broadcast updating state of missing devices.
                let _ = self.state_broadcast_tx.send((key, DeviceState::Missing));

                // Give it the usual reconnect grace (it may come back in standard mode),
                // otherwise forget it.
                if !self.start_reconnect_timer(key) {
                    self.drop_device(key).await;
                }
            }
        } else {
            // Handle actually new non accessory device entry to db

            // New device may be one which was entering accessory earlier but failed
            // Check presense in database and if present change things on old key
            if let Some(existing_key) = self.device_db.contains_get(&dev_meta) {
                // Device came back within its reconnect timeout.
                if let Some(cancel_tx) = self.timeout.cancellers.remove(&existing_key) {
                    let _ = cancel_tx.send(());
                }

                let db_value_mut = self
                    .device_db
                    .get_mut(&existing_key)
                    .expect(DB_VALUE_EXPECT_MSG);
                db_value_mut.0.runtime_opts.state = DeviceState::Connected;
                db_value_mut.0.id = dev_meta.id;
                db_value_mut.0.nusb_id = dev_meta.nusb_id;
                db_value_mut.0.nusb_info = dev_meta.nusb_info;
                db_value_mut.0.mode = dev_meta.mode;
                db_value_mut.0.likelihood = dev_meta.likelihood;
                db_value_mut.0.speed = dev_meta.speed;
                let is_selected = db_value_mut.0.runtime_opts.is_selected;

                let _ = self
                    .state_broadcast_tx
                    .send((existing_key, DeviceState::Connected));

                let _ = data.1.send(existing_key);

                // User intent survives the reconnect: switch it back into accessory mode.
                if is_selected {
                    info!("Selected device db-key {existing_key} reconnected. Re-entering accessory mode.");
                    self.initiate_aoa_transition(existing_key);
                }
            } else {
                dev_meta.runtime_opts.state = DeviceState::Connected;
                let new_dev_key = self.device_db.insert(dev_meta)?;

                let _ = self
                    .state_broadcast_tx
                    .send((new_dev_key, DeviceState::Connected));

                let _ = data.1.send(new_dev_key);
            }
        }

        Ok(())
    }

    async fn handle_device_disconnected(&mut self, db_key: DbKey) -> ManagerResult<()> {
        let Some(db_value) = self.device_db.get(&db_key) else {
            return Err(ManagerError::DeviceNotFound);
        };
        let state = db_value.0.runtime_opts.state.clone();
        let is_selected = db_value.0.runtime_opts.is_selected;

        if self.managed_device.contains(&db_key) {
            /*
             * Device was managed
             * Check if it needs pending transition
             * Or if it needs a timeout
             * Broadcast state
             * Else drop device from database
             */

            // Expected disconnect: the device is re-enumerating into accessory mode.
            // Keep the entry (and its EnteringAccessory state) for the matcher.
            if state == DeviceState::EnteringAccessory {
                self.matcher.register(db_key);
                return Ok(());
            }

            // Unexpected disconnect of a selected accessory side device: keep the entry
            // for the reconnect timeout so the same logical device can be resumed.
            // NOTE: Previously only Streaming devices got a timeout. A selected device
            // sitting in ReadyAccessory deserves the same grace.
            // The session's USB handles died with the device either way.
            self.stop_session(db_key);

            if is_selected
                && matches!(state, DeviceState::ReadyAccessory | DeviceState::Streaming)
                && self.start_reconnect_timer(db_key)
            {
                self.device_db
                    .get_mut(&db_key)
                    .expect(DB_VALUE_EXPECT_MSG)
                    .0
                    .runtime_opts
                    .state = DeviceState::Missing;
                let _ = self.state_broadcast_tx.send((db_key, DeviceState::Missing));
                return Ok(());
            }
        }

        // TODO: [state_update] Broadcasting Missing for a device that is about to be
        // dropped is ambiguous for clients. Add a dedicated "removed" notification.
        let _ = self.state_broadcast_tx.send((db_key, DeviceState::Missing));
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

        for mut entry in snapshot.0 {
            // Scanner marks everything Connected. Devices already in accessory mode at
            // startup (e.g. app restarted while a phone stayed plugged in) are ready.
            if entry.mode.is_aoa_true_accessory() {
                entry.runtime_opts.state = DeviceState::ReadyAccessory;
            }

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

        let _ = snapshot.1.send(response);

        for keys in self.device_db.get_devices_manageable() {
            self.managed_device.insert(keys);
        }

        Ok(())
    }

    /// Kick off the AOA handshake for a connected device.
    ///
    /// The handshake runs in its own task so the actor loop never waits on USB I/O.
    /// Success is observed indirectly: the device disconnects (transition gets registered)
    /// and re-enumerates in accessory mode (transition gets matched). Failures come back
    /// as `InternalEvent::HandshakeFailed`.
    fn initiate_aoa_transition(&mut self, db_key: DbKey) {
        let Some(item) = self.device_db.get_mut(&db_key) else {
            warn!("Asked to start AOA transition for unknown device db-key {db_key}.");
            return;
        };

        item.0.runtime_opts.state = DeviceState::EnteringAccessory;
        let device_info = item.0.nusb_info.clone();
        self.managed_device.insert(db_key);
        let _ = self
            .state_broadcast_tx
            .send((db_key, DeviceState::EnteringAccessory));
        info!("Initiating AOA transition for device db-key {db_key}.");

        let config = self.aoa_config.clone();
        let internal_tx = self.internal.tx.clone();
        let handshake = tokio::spawn(async move { trigger_aoa_mode(&device_info, &config).await });

        // Supervise the handshake task. A panic inside a spawned task only kills that
        // task, so without this the device would sit in EnteringAccessory forever.
        tokio::spawn(async move {
            let event = match handshake.await {
                Ok(Ok(())) => return,
                Ok(Err(error)) => InternalEvent::HandshakeFailed { db_key, error },
                Err(_join_error) => InternalEvent::HandshakeAborted { db_key },
            };
            let _ = internal_tx.send(event).await;
        });
    }

    /// Spawns a reconnect timer for `db_key` that notifies the actor through
    /// `TimeoutHandler.rx` unless cancelled first.
    ///
    /// Returns `false` (and spawns nothing) when no reconnect timeout is configured.
    fn start_reconnect_timer(&mut self, db_key: DbKey) -> bool {
        let Some(timeout_duration) = self.timeout.duration else {
            return false;
        };

        let (cancel_tx, cancel_rx) = oneshot::channel();

        // Replacing an older canceller drops it, which resolves the old task's
        // `cancel_rx` and ends that task.
        self.timeout.cancellers.insert(db_key, cancel_tx);
        let internal_tx = self.timeout.tx.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = tokio::time::sleep(timeout_duration) => {
                    let _ = internal_tx.send(db_key).await;
                }

                _ = cancel_rx => {}
            }
        });

        true
    }

    /// Starts the protocol session for an accessory side device, unless one is running.
    ///
    /// Opening the bulk endpoints and the whole Hello/Ping exchange happen in the spawned
    /// task. Results arrive as `SessionEvent`s on `SessionsRW.rx`.
    fn spawn_session(&mut self, db_key: DbKey) {
        if self.live_session(&db_key).is_some() {
            return;
        }

        let Some(item) = self.device_db.get(&db_key) else {
            warn!("Asked to start a session for unknown device db-key {db_key}.");
            return;
        };
        let device_info = item.0.nusb_info.clone();
        let link_speed = session::usb_speed_to_proto(item.0.speed);
        let config = self.sessions.config;
        let events = self.sessions.tx.clone();

        // Stable node name (serial survives reconnects and restarts); the description is
        // what apps show in their camera list.
        let node_name = format!(
            "rakulens.{}",
            item.0.serial.clone().unwrap_or_else(|| db_key.to_string())
        );
        let description = item.0.runtime_opts.pw_name.clone().unwrap_or_else(|| {
            let product = [item.0.manufacturer.as_deref(), item.0.product.as_deref()]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" ");
            format!("Rakulens ({product})")
        });

        let (frames_tx, frames_rx) = mpsc::channel(FRAME_BUFFER);
        let (commands_tx, commands_rx) = mpsc::channel(SESSION_COMMAND_BUFFER);
        let (stream_tx, stream_rx) = tokio::sync::watch::channel(None);
        // The consumer thread ends by itself once the session drops `frames_tx`.
        if let Err(e) =
            pipeline::spawn_consumer(db_key, node_name, description, frames_rx, stream_rx)
        {
            warn!("Couldn't start the video pipeline thread for device db-key {db_key}: {e}");
        }

        info!("Starting protocol session for device db-key {db_key}.");
        let task = tokio::spawn(async move {
            let mut attempt = 1;
            let driver = loop {
                match AoaBulkDriver::open(&device_info).await {
                    Ok(driver) => break Ok(driver),
                    Err(e) if attempt < SESSION_OPEN_ATTEMPTS => {
                        debug!("Opening accessory db-key {db_key} failed (attempt {attempt}): {e}");
                        attempt += 1;
                        tokio::time::sleep(SESSION_OPEN_RETRY_DELAY).await;
                    }
                    Err(e) => break Err(e),
                }
            };

            let reason = match driver {
                Ok(driver) => {
                    let (reader, writer) = driver.split();
                    let channels = SessionChannels {
                        events: events.clone(),
                        frames: Some(frames_tx),
                        commands: commands_rx,
                    };
                    session::run_session(db_key, reader, writer, link_speed, config, channels)
                        .await
                }
                Err(e) => e.into(),
            };
            let _ = events.send(SessionEvent::Closed { db_key, reason }).await;
        });

        self.sessions.running.insert(
            db_key,
            SessionHandle {
                abort: task.abort_handle(),
                commands: commands_tx,
                stream: stream_tx,
                suggested_rotation: Rotation::None,
            },
        );
    }

    /// The device's session, if its task is still running.
    fn live_session(&self, db_key: &DbKey) -> Option<&SessionHandle> {
        self.sessions
            .running
            .get(db_key)
            .filter(|handle| !handle.abort.is_finished())
    }

    /// Ends a session whose phone is still connected: the session sends StreamStop (so the
    /// camera turns off at once rather than after the phone's silence watchdog) and exits.
    /// The device leaves `Streaming` right away.
    ///
    /// \[**NOTE**\]: The session's `Closed` event arrives later (reason `Shutdown`); the handle
    /// is already gone by then, so a session started meanwhile is left alone.
    fn close_session(&mut self, db_key: DbKey) {
        if let Some(handle) = self.sessions.running.remove(&db_key) {
            // Can't queue the request (session busy or already ending): abort instead. The
            // phone then stops on its own once the host goes quiet.
            if handle.commands.try_send(SessionCommand::Shutdown).is_err() {
                handle.abort.abort();
            }
            debug!("Closing protocol session for device db-key {db_key}.");
        }
        self.set_streaming(db_key, None);
    }

    /// Aborts a running session, for devices that are gone (unplugged, dropped): there's no
    /// phone to say goodbye to. Its `Closed` event is never sent; the caller already knows,
    /// and the disconnect path sets the device state.
    fn stop_session(&mut self, db_key: DbKey) {
        if let Some(handle) = self.sessions.running.remove(&db_key) {
            handle.abort.abort();
            debug!("Stopped protocol session for device db-key {db_key}.");
        }
    }

    /// Moves a device between `Streaming` (with the committed format) and `ReadyAccessory`.
    /// Only touches accessory side devices that are still present.
    fn set_streaming(&mut self, db_key: DbKey, format: Option<crate::wire::control::FormatProposal>) {
        let Some(item) = self.device_db.get_mut(&db_key) else {
            return;
        };
        let state = &mut item.0.runtime_opts.state;
        let new_state = match (&format, &*state) {
            (Some(_), DeviceState::ReadyAccessory | DeviceState::Streaming) => DeviceState::Streaming,
            (None, DeviceState::Streaming) => DeviceState::ReadyAccessory,
            // Missing/Connected/...: leave alone.
            _ => return,
        };
        *state = new_state.clone();
        // NOTE: active_format is kept after a stop on purpose: it's what a resume re-commits.
        if format.is_some() {
            item.0.runtime_opts.active_format = format;
        }
        let _ = self.state_broadcast_tx.send((db_key, new_state));
    }

    /// Stores what a session learned about its phone.
    fn handle_session_event(&mut self, event: SessionEvent) {
        match event {
            SessionEvent::Established { db_key, peer } => {
                debug!("Device db-key {db_key} runs Rakulens app {}.", peer.app_version);
            }
            SessionEvent::Cameras { db_key, cameras } => {
                if let Some(item) = self.device_db.get_mut(&db_key) {
                    item.0.runtime_opts.cameras = Some(cameras);
                }
            }
            SessionEvent::Capabilities {
                db_key,
                capabilities,
            } => {
                if let Some(item) = self.device_db.get_mut(&db_key) {
                    item.0.runtime_opts.capabilities = Some(capabilities);
                }
            }
            SessionEvent::StreamStarted {
                db_key,
                format,
                rotation,
            } => {
                let (choice, mirror) = self
                    .device_db
                    .get(&db_key)
                    .map(|item| (item.0.runtime_opts.rotation, item.0.runtime_opts.mirror))
                    .unwrap_or_default();
                let applied = choice.resolve(rotation);
                info!("Device db-key {db_key}: phone suggests rotating {rotation}, setting is {choice}: rotating {applied}.");
                // The pipeline thread builds (or rebuilds) for this spec.
                if let Some(handle) = self.sessions.running.get_mut(&db_key) {
                    handle.suggested_rotation = rotation;
                    let _ = handle.stream.send(Some(StreamSpec {
                        format: format.clone(),
                        rotation: applied,
                        mirror,
                    }));
                }
                self.set_streaming(db_key, Some(format));
            }
            SessionEvent::StreamStopped { db_key } => {
                if let Some(handle) = self.sessions.running.get(&db_key) {
                    let _ = handle.stream.send(None);
                }
                self.set_streaming(db_key, None);
            }
            SessionEvent::Closed { db_key, reason } => {
                if matches!(reason, SessionError::Shutdown) {
                    // close_session already updated the state; a session started since (e.g.
                    // a quick re-select) must not be marked as stopped by this old one.
                    debug!("Protocol session for device db-key {db_key} closed.");
                } else {
                    warn!("Protocol session for device db-key {db_key} ended: {reason}");
                    // Device may still be plugged in (e.g. ping timeout): it's no longer
                    // streaming. Unplugs are handled by the disconnect path, which runs first.
                    self.set_streaming(db_key, None);
                }
                // Never remove a handle that is still running: it may belong to a newer
                // session started meanwhile. The ending task itself is usually still
                // finishing this very send, so its handle often stays behind; that's fine,
                // `spawn_session` treats finished handles as absent and overwrites them.
                if self
                    .sessions
                    .running
                    .get(&db_key)
                    .is_some_and(|handle| handle.abort.is_finished())
                {
                    self.sessions.running.remove(&db_key);
                }
                // TODO: [feature] Retry policy (e.g. reopen after a HelloTimeout once the user
                // accepted the Android prompt) and a session state visible to clients.
            }
        }
    }

    async fn drop_device(&mut self, db_key: DbKey) {
        // TODO: [persistence] add logic to sanitize stored device entries
        // Should probably go here instead of database logic.
        // Dropped devices can be managed or unmanaged in which case
        // conditional logic may be required.

        self.managed_device.remove(&db_key);
        self.stop_session(db_key);
        // Dropping a canceller ends its timer task.
        self.timeout.cancellers.remove(&db_key);
        self.matcher.cancel(&db_key);
        self.device_db.remove(&db_key);
    }
}
