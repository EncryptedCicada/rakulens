use crate::database::DbKey;
use crate::orientation::RotationChoice;
use crate::error::{ManagerError, Result};
use crate::orchestrator::command::{DeviceSummary, ManagerCommand};
use crate::wire::control::{CameraList, CapabilityList, ControlSet, FormatProposal};
use tokio::sync::{mpsc, oneshot};

/// Handle used by the application layer (CLI, later GUI) to talk to the device manager.
/// Cheap to clone; every clone talks to the same manager.
#[derive(Clone)]
pub struct ClientHandle {
    cmd_tx: mpsc::Sender<ManagerCommand>,
}

impl ClientHandle {
    /// Wraps the manager's command sender. Normally obtained from `rakulens::init`.
    pub fn new(cmd_tx: mpsc::Sender<ManagerCommand>) -> Self {
        Self { cmd_tx }
    }

    /// Sends a command built around a fresh reply channel and waits for the reply.
    async fn request<T>(
        &self,
        build: impl FnOnce(oneshot::Sender<T>) -> ManagerCommand,
    ) -> Result<T> {
        let (reply_tx, reply_rx) = oneshot::channel();

        self.cmd_tx
            .send(build(reply_tx))
            .await
            .map_err(|_| ManagerError::CommandChannelClosed)?;

        reply_rx
            .await
            .map_err(|_| ManagerError::ResponseDropped.into())
    }

    /// Asks device manager for likely Android devices (plus anything managed).
    /// With `include_all`, every USB device known to the manager is listed.
    pub async fn list_devices(&self, include_all: bool) -> Result<Vec<DeviceSummary>> {
        self.request(|reply| ManagerCommand::ListDevices { include_all, reply })
            .await
    }

    /// Notify device manager that a device is going to go active.
    /// Returns once the action started (e.g. handshake spawned), not once it finished.
    /// Follow progress through the state broadcast.
    pub async fn select_device(&self, identity: DbKey) -> Result<()> {
        self.request(|reply| ManagerCommand::SelectDevice { identity, reply })
            .await?
    }

    /// Notify device manager that a device is going to go idle.
    pub async fn deselect_device(&self, identity: DbKey) -> Result<()> {
        self.request(|reply| ManagerCommand::DeselectDevice { identity, reply })
            .await?
    }

    /// Sets the display name used for the device's camera node.
    pub async fn rename_device(&self, identity: DbKey, new_name: String) -> Result<()> {
        self.request(|reply| ManagerCommand::RenameDisplayName {
            identity,
            name: new_name,
            reply,
        })
        .await?
    }

    /// Sets the picture rotation: `Auto` follows the phone, `Fixed` forces an angle.
    pub async fn set_rotation(&self, identity: DbKey, rotation: RotationChoice) -> Result<()> {
        self.request(|reply| ManagerCommand::SetRotation {
            identity,
            rotation,
            reply,
        })
        .await?
    }

    /// Turns left-right mirroring of the picture on or off.
    pub async fn set_mirror(&self, identity: DbKey, mirror: bool) -> Result<()> {
        self.request(|reply| ManagerCommand::SetMirror {
            identity,
            mirror,
            reply,
        })
        .await?
    }

    /// Capabilities reported by the phone after the protocol Hello.
    /// Errors with `CapabilitiesNotAvailable` until a session has exchanged them.
    pub async fn get_capabilities(&self, identity: DbKey) -> Result<CapabilityList> {
        self.request(|reply| ManagerCommand::GetCapabilities { identity, reply })
            .await?
    }

    /// Cameras reported by the phone after the protocol Hello.
    /// Errors with `CapabilitiesNotAvailable` until a session has exchanged them.
    pub async fn get_cameras(&self, identity: DbKey) -> Result<CameraList> {
        self.request(|reply| ManagerCommand::GetCameras { identity, reply })
            .await?
    }

    /// Negotiates (probe) and locks (commit) a stream format with the phone, then starts
    /// streaming. Returns the committed format, which may differ from `proposal` when the
    /// phone counter-offered.
    pub async fn probe_and_commit(
        &self,
        identity: DbKey,
        proposal: FormatProposal,
    ) -> Result<FormatProposal> {
        self.request(|reply| ManagerCommand::ProbeAndCommit {
            identity,
            proposal,
            reply,
        })
        .await?
    }

    /// Stops streaming. The phone stays connected and can be asked to stream again.
    pub async fn stop_stream(&self, identity: DbKey) -> Result<()> {
        self.request(|reply| ManagerCommand::StopStream { identity, reply })
            .await?
    }

    /// Applies live camera controls (zoom, torch, exposure, focus).
    ///
    /// \[**NOTE**\]: Not implemented by the manager yet; currently fails with `ResponseDropped`.
    pub async fn set_camera_controls(&self, identity: DbKey, control_set: ControlSet) -> Result<()> {
        self.request(|reply| ManagerCommand::SetCameraControls {
            identity,
            control_set,
            reply,
        })
        .await?
    }
}
