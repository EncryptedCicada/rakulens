use crate::model::state::DeviceState;
use crate::orientation::RotationChoice;
use crate::wire::control::{CameraList, CapabilityList, FormatProposal};

pub struct RuntimeOptions {
    /// Flag determining whether device configuration
    /// should persist across sessions.
    pub is_persist: bool,
    /// User facing toggle managing device state change
    /// between EnteringAccessory and ReadyAccessory from Connected.
    /// On hotplug event, if this is set, assume capabilities to be set
    /// but do a CommitRequest(see control protocol in proto/v1) and
    /// restore device state to last known.
    pub is_selected: bool,
    /// Indicates device state status a.k.a. the stage
    /// among Missing/Connected...Streaming/Error.
    pub state: DeviceState,
    /// \[**OPTIONAL**\] Set when user wants a custom Pipewire Node Name.
    pub pw_name: Option<String>,
    /// How to rotate the picture: the phone's suggestion (default) or a fixed angle.
    pub rotation: RotationChoice,
    /// Flip the picture left-right (after rotating). Off by default: like a real webcam we
    /// send the true picture, and call apps mirror only their own preview.
    pub mirror: bool,
    /// Cameras the phone reported after the protocol Hello.
    pub cameras: Option<CameraList>,
    /// Stores the capabilities of the device camera hardware after negotiation.
    pub capabilities: Option<CapabilityList>,
    /// Stores the active format being used while streaming
    /// On hotplug event, if this is set, assume last state to be streaming.
    /// Re-attach to appropriate GStreamer/PW stream
    ///
    /// \[**NOTE**\]: The full committed proposal (codec, resolution, fps, camera, bitrate)
    /// rather than just the codec, so a resume can re-commit exactly the same format.
    pub active_format: Option<FormatProposal>,
}

impl RuntimeOptions {
    /// A device is "managed" when the user selected it or it is accessory side
    /// (see `DeviceState::is_accessory_side`). Plain connected devices that nobody
    /// selected are only tracked in the database, never managed.
    pub fn is_manageable(&self) -> bool {
        self.is_selected || self.state.is_accessory_side()
    }
}

impl Default for RuntimeOptions {
    /// Safe defaults representing an uninitialized missing device.
    ///
    /// \[**WARNING**\]: DeviceState is set to Missing. Caller is responsible for updating
    /// state to match actual device state.
    fn default() -> Self {
        Self {
            is_persist: false,
            is_selected: false,
            state: DeviceState::Missing,
            pw_name: None,
            rotation: RotationChoice::Auto,
            mirror: false,
            cameras: None,
            capabilities: None,
            active_format: None,
        }
    }
}
