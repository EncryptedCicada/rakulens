//! Byte framing for the AOA bulk pipe (Wire Protocol v1).
//!
//! AOA gives us exactly one bulk IN and one bulk OUT endpoint, and from the application's
//! point of view each direction is a plain byte stream: one USB transfer may carry half a
//! message or several messages. This module puts boundaries and a channel tag on that
//! stream so control messages and video can share it.
//!
//! It is deliberately *sans-IO*: it only turns bytes into values and back. The host feeds
//! it from nusb transfers, the Android side will feed it from a file descriptor, and tests
//! feed it byte arrays.
//!
//! ```text
//! Envelope (every unit, both directions, little-endian):
//!  0        1                5
//!  +--------+----------------+---------------------+
//!  | chan u8| length u32 LE  | payload (length B)  |
//!  +--------+----------------+---------------------+
//!  chan 0x00 = control  -> payload is one protobuf `ControlMessage`
//!  chan 0x01 = media    -> payload is a MediaHeader followed by codec bytes
//!  chan 0x02..=0x0F     -> reserved, skipped by length
//!
//! Media header (first 16 bytes of a media payload, little-endian):
//!  0      2      4               12     13     14     16
//!  +------+------+---------------+------+------+------+-------------
//!  |seq   |flags |pts_ns  u64    |fmt   |rsvd  |frag  | data ...
//!  |u16   |u16   |               |u8    |u8    |u16   |
//!  +------+------+---------------+------+------+------+-------------
//! ```

use bytes::{Buf, BufMut, Bytes, BytesMut};
use prost::Message;

use crate::error::{WireError, WireResult};
use crate::wire::control::{ControlMessage, MediaFormat};

/// Major protocol version sent in Hello. Bump on breaking framing/semantic changes.
pub const PROTOCOL_VERSION_MAJOR: u32 = 1;
/// Minor protocol version sent in Hello. Bump on additive changes.
pub const PROTOCOL_VERSION_MINOR: u32 = 0;

/// Size of the envelope header (channel + length).
pub const ENVELOPE_HEADER_LEN: usize = 5;
/// Size of the fixed header at the start of every media payload.
pub const MEDIA_HEADER_LEN: usize = 16;

/// Payload limit used until Hello negotiates real limits (1 MiB).
///
/// Large enough for any control message and a generously sized media fragment, small
/// enough that a corrupted length can't make us buffer gigabytes.
pub const DEFAULT_MAX_PAYLOAD: usize = 1 << 20;

/// Logical channel an envelope belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Channel {
    Control,
    Media,
    /// 0x02..=0x0F: reserved for future use (telemetry, audio...). Receivers skip these
    /// so newer peers can add channels without breaking older ones.
    Reserved(u8),
}

impl Channel {
    const CONTROL_ID: u8 = 0x00;
    const MEDIA_ID: u8 = 0x01;
    const RESERVED_IDS: std::ops::RangeInclusive<u8> = 0x02..=0x0F;

    /// Wire value of this channel.
    pub fn id(self) -> u8 {
        match self {
            Self::Control => Self::CONTROL_ID,
            Self::Media => Self::MEDIA_ID,
            Self::Reserved(id) => id,
        }
    }

    /// Parses a wire value. Anything above the reserved range is a protocol error.
    pub fn from_id(id: u8) -> WireResult<Self> {
        match id {
            Self::CONTROL_ID => Ok(Self::Control),
            Self::MEDIA_ID => Ok(Self::Media),
            id if Self::RESERVED_IDS.contains(&id) => Ok(Self::Reserved(id)),
            other => Err(WireError::InvalidChannel(other)),
        }
    }
}

/// One decoded unit of the stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Envelope {
    pub channel: Channel,
    /// Payload bytes. A cheap reference-counted slice of the decoder's buffer, no copy.
    pub payload: Bytes,
}

/// Appends an envelope (header + payload) to `out`.
pub fn encode_envelope(channel: Channel, payload: &[u8], out: &mut BytesMut) -> WireResult<()> {
    let len = u32::try_from(payload.len()).map_err(|_| WireError::PayloadTooLarge {
        len: payload.len(),
        max: u32::MAX as usize,
    })?;

    out.reserve(ENVELOPE_HEADER_LEN + payload.len());
    out.put_u8(channel.id());
    out.put_u32_le(len);
    out.put_slice(payload);
    Ok(())
}

/// Appends a control-channel envelope carrying `message` to `out`.
pub fn encode_control(message: &ControlMessage, out: &mut BytesMut) -> WireResult<()> {
    let len = message.encoded_len();
    out.reserve(ENVELOPE_HEADER_LEN + len);
    out.put_u8(Channel::Control.id());
    // `encoded_len` is bounded by what fits in memory; a control message over 4 GiB
    // would be a bug long before it reached this point.
    out.put_u32_le(len as u32);
    message.encode(out)?;
    Ok(())
}

/// Decodes the payload of a control-channel envelope.
pub fn decode_control(payload: &[u8]) -> WireResult<ControlMessage> {
    Ok(ControlMessage::decode(payload)?)
}

/// Bit flags carried in the media header.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MediaFlags(pub u16);

impl MediaFlags {
    /// Last fragment of an access unit (frame). The receiver hands the reassembled
    /// frame to the decoder when it sees this.
    pub const END_OF_FRAME: Self = Self(1 << 0);
    /// Frame is a keyframe (IDR). Decoding can (re)start here.
    pub const KEYFRAME: Self = Self(1 << 1);
    /// Payload is codec configuration (H.264 SPS/PPS), not picture data.
    pub const CODEC_CONFIG: Self = Self(1 << 2);
    /// Timeline restarted (after renegotiation or dropped data). The receiver should
    /// discard partial frames and reset timestamp tracking.
    pub const DISCONTINUITY: Self = Self(1 << 3);

    /// Whether every bit of `other` is set in `self`.
    pub fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
}

impl std::ops::BitOr for MediaFlags {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

/// Fixed header at the start of every media payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MediaHeader {
    /// Per-fragment counter, wraps at u16::MAX. Gaps reveal lost or skipped fragments.
    pub seq: u16,
    pub flags: MediaFlags,
    /// Presentation timestamp in nanoseconds (capture time on the phone). Identical for
    /// every fragment of the same frame.
    pub pts_ns: u64,
    /// Codec of the payload. Always H.264 in v1.
    pub format: MediaFormat,
    /// Index of this fragment within its frame, starting at 0.
    pub fragment_index: u16,
}

impl MediaHeader {
    /// Appends the 16 byte header to `out`.
    pub fn write(&self, out: &mut BytesMut) {
        out.reserve(MEDIA_HEADER_LEN);
        out.put_u16_le(self.seq);
        out.put_u16_le(self.flags.0);
        out.put_u64_le(self.pts_ns);
        // MediaFormat values are tiny (<= 6) so they fit a byte; the numbering is shared
        // with the protobuf enum so no separate mapping table can drift.
        out.put_u8(self.format as i32 as u8);
        out.put_u8(0); // reserved
        out.put_u16_le(self.fragment_index);
    }

    /// Splits the header off the front of a media payload. On success `payload` is left
    /// holding only the codec bytes.
    pub fn parse(payload: &mut Bytes) -> WireResult<Self> {
        if payload.len() < MEDIA_HEADER_LEN {
            return Err(WireError::MediaHeaderTooShort { len: payload.len() });
        }

        let seq = payload.get_u16_le();
        let flags = MediaFlags(payload.get_u16_le());
        let pts_ns = payload.get_u64_le();
        let format_byte = payload.get_u8();
        let _reserved = payload.get_u8();
        let fragment_index = payload.get_u16_le();

        let format = MediaFormat::try_from(i32::from(format_byte))
            .map_err(|_| WireError::UnknownMediaFormat(format_byte))?;

        Ok(Self {
            seq,
            flags,
            pts_ns,
            format,
            fragment_index,
        })
    }
}

/// Appends a media-channel envelope (envelope header + media header + `data`) to `out`.
pub fn encode_media(header: &MediaHeader, data: &[u8], out: &mut BytesMut) -> WireResult<()> {
    let payload_len = MEDIA_HEADER_LEN + data.len();
    let len = u32::try_from(payload_len).map_err(|_| WireError::PayloadTooLarge {
        len: payload_len,
        max: u32::MAX as usize,
    })?;

    out.reserve(ENVELOPE_HEADER_LEN + payload_len);
    out.put_u8(Channel::Media.id());
    out.put_u32_le(len);
    header.write(out);
    out.put_slice(data);
    Ok(())
}

/// Incremental envelope parser. Push bytes in as they arrive, pull envelopes out.
///
/// ```ignore
/// decoder.push(&transfer_bytes);
/// while let Some(envelope) = decoder.next_envelope()? {
///     match envelope.channel { /* ... */ }
/// }
/// ```
#[derive(Debug)]
pub struct EnvelopeDecoder {
    buf: BytesMut,
    max_payload: usize,
}

impl Default for EnvelopeDecoder {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_PAYLOAD)
    }
}

impl EnvelopeDecoder {
    /// Creates a decoder that rejects payloads larger than `max_payload` bytes.
    pub fn new(max_payload: usize) -> Self {
        Self {
            buf: BytesMut::new(),
            max_payload,
        }
    }

    /// Updates the payload limit, e.g. after Hello advertised the peer's sizes.
    pub fn set_max_payload(&mut self, max_payload: usize) {
        self.max_payload = max_payload;
    }

    /// Appends freshly received bytes.
    pub fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// Bytes received but not yet returned as envelopes.
    pub fn buffered_len(&self) -> usize {
        self.buf.len()
    }

    /// Returns the next complete envelope, `Ok(None)` if more bytes are needed.
    ///
    /// The header is validated as soon as its 5 bytes are present, so a bad channel or an
    /// oversized length fails immediately instead of after buffering the bogus payload.
    /// After an error the stream position is undefined; tear the session down.
    pub fn next_envelope(&mut self) -> WireResult<Option<Envelope>> {
        if self.buf.len() < ENVELOPE_HEADER_LEN {
            return Ok(None);
        }

        let channel = Channel::from_id(self.buf[0])?;
        let len = u32::from_le_bytes([self.buf[1], self.buf[2], self.buf[3], self.buf[4]]) as usize;
        if len > self.max_payload {
            return Err(WireError::PayloadTooLarge {
                len,
                max: self.max_payload,
            });
        }

        if self.buf.len() < ENVELOPE_HEADER_LEN + len {
            // Make room for the rest so upcoming pushes don't reallocate repeatedly.
            self.buf.reserve(ENVELOPE_HEADER_LEN + len - self.buf.len());
            return Ok(None);
        }

        self.buf.advance(ENVELOPE_HEADER_LEN);
        let payload = self.buf.split_to(len).freeze();
        Ok(Some(Envelope { channel, payload }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::control::{Ping, control_message};

    fn ping(nonce: u64) -> ControlMessage {
        ControlMessage {
            message: Some(control_message::Message::Ping(Ping { nonce })),
        }
    }

    // Golden vectors from the rakulens-proto submodule, shared with the Android app. If one of
    // these tests fails, the protocol changed (see rakulens-proto/testdata/README.md).

    /// Ping{nonce: 1} on the control channel.
    const GOLDEN_PING: &[u8] = include_bytes!("../../rakulens-proto/testdata/control_ping.bin");

    /// Media envelope: seq 0x0102, flags END_OF_FRAME|KEYFRAME, pts 0x0807060504030201,
    /// H.264, fragment 5, data [AA BB].
    const GOLDEN_MEDIA: &[u8] =
        include_bytes!("../../rakulens-proto/testdata/media_single_fragment.bin");

    /// One keyframe "KEY-FRAME" in two fragments (seq 7 and 8, pts 1000).
    const GOLDEN_TWO_FRAGMENTS: &[u8] =
        include_bytes!("../../rakulens-proto/testdata/media_two_fragments.bin");

    /// Reserved channel 0x02, payload [FF].
    const GOLDEN_RESERVED: &[u8] = include_bytes!("../../rakulens-proto/testdata/reserved_channel.bin");

    fn golden_media_header() -> MediaHeader {
        MediaHeader {
            seq: 0x0102,
            flags: MediaFlags::END_OF_FRAME | MediaFlags::KEYFRAME,
            pts_ns: 0x0807_0605_0403_0201,
            format: MediaFormat::H264,
            fragment_index: 5,
        }
    }

    #[test]
    fn control_encodes_to_golden_bytes() {
        let mut out = BytesMut::new();
        encode_control(&ping(1), &mut out).unwrap();
        assert_eq!(&out[..], GOLDEN_PING);
    }

    #[test]
    fn control_round_trips_through_decoder() {
        let mut decoder = EnvelopeDecoder::default();
        decoder.push(GOLDEN_PING);
        let envelope = decoder.next_envelope().unwrap().unwrap();
        assert_eq!(envelope.channel, Channel::Control);
        assert_eq!(decode_control(&envelope.payload).unwrap(), ping(1));
        assert_eq!(decoder.next_envelope().unwrap(), None);
    }

    #[test]
    fn media_encodes_to_golden_bytes() {
        let mut out = BytesMut::new();
        encode_media(&golden_media_header(), &[0xAA, 0xBB], &mut out).unwrap();
        assert_eq!(&out[..], GOLDEN_MEDIA);
    }

    #[test]
    fn media_header_parses_and_leaves_data() {
        let mut decoder = EnvelopeDecoder::default();
        decoder.push(GOLDEN_MEDIA);
        let mut payload = decoder.next_envelope().unwrap().unwrap().payload;
        let header = MediaHeader::parse(&mut payload).unwrap();
        assert_eq!(header, golden_media_header());
        assert!(header.flags.contains(MediaFlags::KEYFRAME));
        assert!(!header.flags.contains(MediaFlags::CODEC_CONFIG));
        assert_eq!(&payload[..], &[0xAA, 0xBB]);
    }

    #[test]
    fn decoder_handles_byte_by_byte_input() {
        let mut decoder = EnvelopeDecoder::default();
        for (i, byte) in GOLDEN_PING.iter().enumerate() {
            decoder.push(&[*byte]);
            let result = decoder.next_envelope().unwrap();
            // Only the very last byte completes the envelope.
            assert_eq!(result.is_some(), i == GOLDEN_PING.len() - 1);
        }
    }

    #[test]
    fn decoder_splits_coalesced_envelopes() {
        let mut decoder = EnvelopeDecoder::default();
        let mut stream = GOLDEN_PING.to_vec();
        stream.extend_from_slice(GOLDEN_MEDIA);
        decoder.push(&stream);
        assert_eq!(decoder.next_envelope().unwrap().unwrap().channel, Channel::Control);
        assert_eq!(decoder.next_envelope().unwrap().unwrap().channel, Channel::Media);
        assert_eq!(decoder.next_envelope().unwrap(), None);
        assert_eq!(decoder.buffered_len(), 0);
    }

    #[test]
    fn two_fragment_vector_reassembles_into_one_keyframe() {
        use crate::wire::reassembly::FrameAssembler;

        let mut decoder = EnvelopeDecoder::default();
        decoder.push(GOLDEN_TWO_FRAGMENTS);
        let mut assembler = FrameAssembler::default();
        let mut frames = Vec::new();
        while let Some(envelope) = decoder.next_envelope().unwrap() {
            let mut payload = envelope.payload;
            let header = MediaHeader::parse(&mut payload).unwrap();
            frames.extend(assembler.push(header, payload));
        }
        assert_eq!(frames.len(), 1);
        assert!(frames[0].keyframe);
        assert_eq!(frames[0].pts_ns, 1000);
        assert_eq!(&frames[0].data[..], b"KEY-FRAME");
    }

    #[test]
    fn reserved_channel_passes_through() {
        let mut decoder = EnvelopeDecoder::default();
        decoder.push(GOLDEN_RESERVED);
        let envelope = decoder.next_envelope().unwrap().unwrap();
        assert_eq!(envelope.channel, Channel::Reserved(0x02));
        assert_eq!(&envelope.payload[..], &[0xFF]);
    }

    #[test]
    fn invalid_channel_fails_fast() {
        let mut decoder = EnvelopeDecoder::default();
        decoder.push(&[0x10, 0x00, 0x00, 0x00, 0x00]);
        assert!(matches!(
            decoder.next_envelope(),
            Err(WireError::InvalidChannel(0x10))
        ));
    }

    #[test]
    fn oversized_payload_fails_before_buffering_it() {
        let mut decoder = EnvelopeDecoder::new(8);
        // Header announces 9 bytes, nothing of the payload has arrived yet.
        decoder.push(&[0x01, 0x09, 0x00, 0x00, 0x00]);
        assert!(matches!(
            decoder.next_envelope(),
            Err(WireError::PayloadTooLarge { len: 9, max: 8 })
        ));
    }

    #[test]
    fn short_media_payload_is_rejected() {
        let mut payload = Bytes::from_static(&[0u8; MEDIA_HEADER_LEN - 1]);
        assert!(matches!(
            MediaHeader::parse(&mut payload),
            Err(WireError::MediaHeaderTooShort { len: 15 })
        ));
    }

    #[test]
    fn unknown_media_format_is_rejected() {
        let mut bytes = BytesMut::new();
        golden_media_header().write(&mut bytes);
        bytes[12] = 0x7F;
        let mut payload = bytes.freeze();
        assert!(matches!(
            MediaHeader::parse(&mut payload),
            Err(WireError::UnknownMediaFormat(0x7F))
        ));
    }
}
