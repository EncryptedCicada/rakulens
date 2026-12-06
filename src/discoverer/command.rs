/// Commands used by device manager to handle discovery engine
pub enum DiscovererCommand {
    /// Used to trigger discovery engine to re-enumerate all usb devices.
    TriggerRescan,
}
