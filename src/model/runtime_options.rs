use crate::model::state::DeviceState;
use crate::wire::control::{CapabilityList, MediaFormat};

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
    /// Stores the capabilities of the device camera hardware after negotiation.
    pub capabilities: Option<CapabilityList>,
    /// Stores the active format being used while streaming
    /// On hotplug event, if this is set, assume last state to be streaming.
    /// Re-attach to appropriate GStreamer/PW stream
    pub active_format: Option<MediaFormat>,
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
            capabilities: None,
            active_format: None,
        }
    }
}
