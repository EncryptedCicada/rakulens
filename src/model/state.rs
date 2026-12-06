#[derive(Debug, Clone)]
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

// TODO: [state_update] Add more states which can indicate the device state with more detail
// with timeouts and stuff.
