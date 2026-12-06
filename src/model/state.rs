#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceState {
    /// Describes state of a device handle expecting connection
    /// after recent disconnection. Used for handling hotplug events.
    Missing,
    /// Standard/Base state of a connected device.
    Connected,
    /// Indicates device attempting to enter accessory mode.
    /// Device disconnects and re-enumerates at this stage. This is used by the
    /// transition matcher logic to map a newly connected accessory to one
    /// pending transition.
    EnteringAccessory,
    /// State of the device in Accessory mode.
    ReadyAccessory,
    /// State of the device when streaming in Accessory mode.
    Streaming,
}

impl DeviceState {
    /// Device is expected back after a recent disconnection.
    pub fn is_missing(&self) -> bool {
        matches!(self, Self::Missing)
    }

    /// Device is in, or on its way into, accessory mode.
    pub fn is_accessory_side(&self) -> bool {
        matches!(
            self,
            Self::EnteringAccessory | Self::ReadyAccessory | Self::Streaming
        )
    }
}

// TODO: [state_update] Add more states which can indicate the device state with more detail
// with timeouts and stuff. When adding these, refactor everywhere these states are use in
// the codebase to check all conditionals involving these stay logically correct. Also,
// abstract functionality with helper functions for tasks like devices in a certain category
// may have their own helper function (can help database.get_devices_manageable for example).
