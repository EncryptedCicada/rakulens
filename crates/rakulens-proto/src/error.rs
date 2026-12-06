use thiserror::Error;

pub type WireResult<T> = std::result::Result<T, WireError>;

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
