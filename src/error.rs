use thiserror::Error;
use tokio::sync::oneshot::error::RecvError;

pub type Result<T> = std::result::Result<T, Error>;
pub type DiscovererResult<T> = std::result::Result<T, DiscovererError>;
pub type AoaResult<T> = std::result::Result<T, AoaError>;
pub type ManagerResult<T> = std::result::Result<T, ManagerError>;
pub type DatabaseResult<T> = std::result::Result<T, DatabaseError>;

/// Meta error variant for the library.
#[derive(Debug, Error)]
pub enum Error {
    #[error("Discovery subsystem error: {0}")]
    Discoverer(#[from] DiscovererError),

    #[error("AOA handshake error: {0}")]
    Aoa(#[from] AoaError),

    #[error("Manager orchestration error: {0}")]
    Manager(#[from] ManagerError),
}

/// Errors from the discovery subsystem
#[derive(Debug, Error)]
pub enum DiscovererError {
    #[error("Event receiver dropped")]
    ResponseChannelClosed,

    #[error("Hotplug watcher could not be created")]
    HotplugWatcherFailed(#[source] nusb::Error),

    #[error("Expected response for event not received")]
    NoResponse(#[source] RecvError),

    #[error("Failed to enumerate USB devices on host: {0}")]
    EnumerationFailed(#[source] nusb::Error),
}

/// Errors occurring during the AOA control transfer.
#[derive(Debug, Error)]
pub enum AoaError {
    #[error("Failed to claim control interface {interface}: {source}")]
    InterfaceClaimFailed {
        interface: u8,
        #[source]
        source: nusb::Error,
    },

    #[error("Failed to open device handle for an AOA routine: {0}")]
    DeviceOpenFailed(#[source] nusb::Error),

    // ----- Handshake errors -----
    #[error("AOA GET_PROTOCOL control transfer failed: {0}")]
    GetProtocolFailed(#[source] nusb::transfer::TransferError),

    #[error("AOA GET_PROTOCOL returned invalid response length (expected 2 bytes, got {received})")]
    InvalidProtocolResponseLength { received: usize },

    #[error("Device does not support AOA protocol (reported v{version}, requires >= v{required})")]
    UnsupportedProtocolVersion { version: u16, required: u16 },

    #[error("Failed to send AOA string {string_id} ({name}): {source}")]
    SendStringFailed {
        string_id: u16,
        name: &'static str,
        #[source]
        source: nusb::transfer::TransferError,
    },

    #[error("AOA ACCESSORY_START control transfer failed: {0}")]
    AccessoryStartFailed(#[source] nusb::transfer::TransferError),

    // ----- Bulk driver errors -----
    #[error("Bulk endpoint discovery failed: {0}")]
    EndpointDiscoveryFailed(#[source] nusb::Error),

    #[error("Bulk IN read failed: {0}")]
    BulkReadFailed(#[source] nusb::transfer::TransferError),

    #[error("Bulk OUT write failed: {0}")]
    BulkWriteFailed(#[source] nusb::transfer::TransferError),
}

/// Errors in manager orchestration routines.
#[derive(Debug, Error)]
pub enum ManagerError {
    #[error("Device store raised error: {0}")]
    DeviceStoreError(#[from] DatabaseError),
}

#[derive(Debug, Error)]
pub enum DatabaseError {
    #[error("Database key space exhausted")]
    KeySpaceExhausted,
}
