use thiserror::Error;

use tokio::sync::oneshot::error::RecvError;

pub type Result<T> = std::result::Result<T, Error>;
pub type DiscovererResult<T> = std::result::Result<T, DiscovererError>;
pub type AoaResult<T> = std::result::Result<T, AoaError>;
pub type ManagerResult<T> = std::result::Result<T, ManagerError>;
pub type DatabaseResult<T> = std::result::Result<T, DatabaseError>;
pub type WireResult<T> = std::result::Result<T, WireError>;
pub type SessionResult<T> = std::result::Result<T, SessionError>;
pub type PipelineResult<T> = std::result::Result<T, PipelineError>;

/// Meta error variant for the library.
#[derive(Debug, Error)]
pub enum Error {
    #[error("Discovery subsystem error: {0}")]
    Discoverer(#[from] DiscovererError),

    #[error("AOA handshake error: {0}")]
    Aoa(#[from] AoaError),

    #[error("Manager orchestration error: {0}")]
    Manager(#[from] ManagerError),

    #[error("Wire protocol error: {0}")]
    Wire(#[from] WireError),

    #[error("Protocol session error: {0}")]
    Session(#[from] SessionError),

    #[error("Video pipeline error: {0}")]
    Pipeline(#[from] PipelineError),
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

    #[error("Accessory interface lacks bulk endpoints (found IN: {has_in}, OUT: {has_out})")]
    NoBulkEndpoints { has_in: bool, has_out: bool },

    // NOTE: nusb's buffered reader/writer report failures as `std::io::Error`
    // (wrapping the underlying `TransferError`).
    #[error("Bulk IN read failed: {0}")]
    BulkReadFailed(#[source] std::io::Error),

    #[error("Bulk OUT write failed: {0}")]
    BulkWriteFailed(#[source] std::io::Error),
}

/// Errors in manager orchestration routines.
#[derive(Debug, Error)]
pub enum ManagerError {
    #[error("Device store raised error: {0}")]
    DeviceStoreError(#[from] DatabaseError),

    #[error("Device not registered.")]
    DeviceNotFound,

    #[error("Device cannot perform '{action}' while in state {state:?}")]
    InvalidState {
        state: crate::model::state::DeviceState,
        action: &'static str,
    },

    #[error("Device capabilities not yet discovered.")]
    CapabilitiesNotAvailable,

    #[error("Manager command channel closed. Is the device manager running?")]
    CommandChannelClosed,

    #[error("Manager dropped the reply channel without responding.")]
    ResponseDropped,

    #[error("Device has no protocol session (select it and wait for the session to start).")]
    NoSession,

    #[error("Format negotiation failed: {0}")]
    Negotiation(#[from] NegotiationError),
}

#[derive(Debug, Error)]
pub enum DatabaseError {
    #[error("Database key space exhausted")]
    KeySpaceExhausted,
}

/// Reasons a protocol session with a phone ended (see `session`).
#[derive(Debug, Error)]
pub enum SessionError {
    #[error("USB transport failed: {0}")]
    Transport(#[from] AoaError),

    #[error("Malformed data from phone: {0}")]
    Wire(#[from] WireError),

    #[error("Phone closed the connection")]
    EndOfStream,

    /// Usually the Rakulens app isn't installed, or the user hasn't accepted Android's
    /// "open Rakulens for this accessory?" prompt yet.
    #[error("No Hello from the phone within {0:?}")]
    HelloTimeout(std::time::Duration),

    #[error("Phone speaks protocol v{peer_major}.x, host speaks v{host_major}.x")]
    VersionMismatch { peer_major: u32, host_major: u32 },

    #[error("Phone stopped answering pings (none for {0:?})")]
    PingTimeout(std::time::Duration),

    /// A USB write didn't complete: the phone stopped reading the accessory (app frozen or
    /// killed, phone asleep without a wake lock, ...). Bulk writes otherwise wait forever.
    #[error("Phone stopped reading (a write didn't complete within {0:?})")]
    WriteTimeout(std::time::Duration),

    #[error("Phone reported error {code}: {detail}")]
    PeerError { code: i32, detail: String },

    /// Not a failure: the host ended the session (e.g. the device was deselected).
    #[error("Session closed by the host")]
    Shutdown,
}

/// Failures of the GStreamer video pipeline (see `pipeline`).
#[derive(Debug, Error)]
pub enum PipelineError {
    #[error("GStreamer failed to initialise: {0}")]
    Init(#[source] gstreamer::glib::Error),

    /// The plugin providing it isn't installed (see the GStreamer plugin sets in flake.nix).
    #[error("GStreamer element '{0}' is not available")]
    MissingElement(&'static str),

    #[error("No usable H.264 decoder (tried: {tried})")]
    NoDecoder { tried: String },

    #[error("Couldn't link pipeline elements: {0}")]
    Link(#[source] gstreamer::glib::BoolError),

    #[error("Pipeline refused to change state: {0}")]
    StateChange(#[from] gstreamer::StateChangeError),

    #[error("Pipeline rejected a frame: {0:?}")]
    Push(gstreamer::FlowError),

    /// Error message posted on the pipeline bus by one of its elements.
    #[error("{element}: {message}")]
    Element { element: String, message: String },

    #[error("Pipeline didn't finish within {0:?}")]
    FinishTimeout(std::time::Duration),
}

/// Why a format negotiation (probe/commit) asked of a session failed. The session itself
/// keeps running in every case except `SessionClosed`.
#[derive(Debug, Error)]
pub enum NegotiationError {
    #[error("Session not established yet (no Hello from the phone)")]
    NotEstablished,

    #[error("Another negotiation is already in progress")]
    Busy,

    #[error("Phone rejected the request ({code}): {detail}")]
    Rejected { code: i32, detail: String },

    #[error("Phone can't deliver anything close to the requested format")]
    NoAchievableFormat,

    #[error("Phone didn't answer within {0:?}")]
    Timeout(std::time::Duration),

    #[error("Session ended during negotiation")]
    SessionClosed,
}

/// Errors from encoding/decoding the wire framing (see `wire::framing`).
///
/// \[**NOTE**\]: USB bulk delivery is reliable and ordered, so any of these means a bug
/// or a version mismatch on one side. The session should be torn down, not resynced.
#[derive(Debug, Error)]
pub enum WireError {
    #[error("Unknown channel id 0x{0:02X} in envelope header")]
    InvalidChannel(u8),

    #[error("Envelope payload of {len} bytes exceeds the negotiated limit of {max} bytes")]
    PayloadTooLarge { len: usize, max: usize },

    #[error("Media payload of {len} bytes is shorter than the media header")]
    MediaHeaderTooShort { len: usize },

    #[error("Media header names unknown format {0}")]
    UnknownMediaFormat(u8),

    #[error("Failed to decode control message: {0}")]
    ControlDecode(#[from] prost::DecodeError),

    #[error("Failed to encode control message: {0}")]
    ControlEncode(#[from] prost::EncodeError),
}
