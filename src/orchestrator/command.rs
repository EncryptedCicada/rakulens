use crate::error::Result;
use crate::orientation::RotationChoice;
use crate::{
    database::DbKey,
    model::{
        classify::AndroidLikelihood, device::DeviceMetadata, mode::DeviceMode,
        state::DeviceState,
    },
    wire::control::{CameraList, CapabilityList, ControlSet, FormatProposal},
};
use tokio::sync::oneshot;

/* TODO: [refactor]
 * 1. Group commands into logical groups.
 * 2. Add separate commands to set/change timeout defaults.
 * 3. Add command to set persistence for a device.
 * 4. Add command to get all active devices.
*/
pub enum ManagerCommand {
    SelectDevice {
        identity: DbKey,
        reply: oneshot::Sender<Result<()>>,
    },

    DeselectDevice {
        identity: DbKey,
        reply: oneshot::Sender<Result<()>>,
    },

    /// Lists likely Android devices plus anything managed. With `include_all` set,
    /// every USB device in the database is listed.
    ListDevices {
        include_all: bool,
        reply: oneshot::Sender<Vec<DeviceSummary>>,
    },

    RenameDisplayName {
        identity: DbKey,
        name: String,
        reply: oneshot::Sender<Result<()>>,
    },

    /// Sets how the device's picture is rotated. Applies to the running stream at once
    /// (the camera node is rebuilt) and to later streams.
    SetRotation {
        identity: DbKey,
        rotation: RotationChoice,
        reply: oneshot::Sender<Result<()>>,
    },

    /// Turns left-right mirroring on or off. Applies to the running stream at once (the camera
    /// node is rebuilt) and to later streams.
    SetMirror {
        identity: DbKey,
        mirror: bool,
        reply: oneshot::Sender<Result<()>>,
    },

    GetCapabilities {
        identity: DbKey,
        reply: oneshot::Sender<Result<CapabilityList>>,
    },

    /// Cameras the phone reported after the protocol Hello (labels, facing, control ranges).
    GetCameras {
        identity: DbKey,
        reply: oneshot::Sender<Result<CameraList>>,
    },

    /// Negotiates `proposal` with the phone and starts streaming. Replies with the format
    /// actually committed (the phone may counter-offer something close).
    ProbeAndCommit {
        identity: DbKey,
        proposal: FormatProposal,
        reply: oneshot::Sender<Result<FormatProposal>>,
    },

    /// Stops streaming; the protocol session stays up.
    StopStream {
        identity: DbKey,
        reply: oneshot::Sender<Result<()>>,
    },

    SetCameraControls {
        identity: DbKey,
        control_set: ControlSet,
        reply: oneshot::Sender<Result<()>>,
    },
}

/// Read-only snapshot of a device handed out to clients. Decoupled from the database
/// entry so clients never hold references into manager owned state.
#[derive(Debug, Clone)]
pub struct DeviceSummary {
    pub key: DbKey,
    pub vendor_id: u16,
    pub product_id: u16,
    pub manufacturer: Option<String>,
    pub product: Option<String>,
    pub serial: Option<String>,
    pub mode: DeviceMode,
    /// How likely this is an Android device (see `model::classify`).
    pub likelihood: AndroidLikelihood,
    pub state: DeviceState,
    pub is_selected: bool,
    /// Custom display name for the camera node, if the user set one.
    pub pw_name: Option<String>,
}

impl DeviceSummary {
    pub fn from_metadata(key: DbKey, metadata: &DeviceMetadata) -> Self {
        Self {
            key,
            vendor_id: metadata.vendor_id,
            product_id: metadata.product_id,
            manufacturer: metadata.manufacturer.clone(),
            product: metadata.product.clone(),
            serial: metadata.serial.clone(),
            mode: metadata.mode.clone(),
            likelihood: metadata.likelihood,
            state: metadata.runtime_opts.state.clone(),
            is_selected: metadata.runtime_opts.is_selected,
            pw_name: metadata.runtime_opts.pw_name.clone(),
        }
    }
}
