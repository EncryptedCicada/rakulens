//! Media fragments back into whole frames ("access units").
//!
//! The phone splits each encoded frame into fragments that fit `max_media_fragment_size`
//! (see `framing`). This module glues them back together and decides what to do when the
//! stream is damaged:
//!
//! * A gap in `seq`, a fragment out of order, or `DISCONTINUITY` discards the partial frame.
//! * After any damage (and at the very start) frames are dropped until the next keyframe,
//!   because an H.264 decoder can't decode delta frames whose reference frames it never saw.
//!   Codec configuration (SPS/PPS) always passes: the decoder needs it before the keyframe.
//! * Whenever it starts waiting for a keyframe, it raises a request the session turns into a
//!   `RequestKeyframe` message, so recovery doesn't have to wait for the encoder's next
//!   periodic keyframe.

use bytes::{Bytes, BytesMut};

use crate::wire::control::MediaFormat;
use crate::wire::framing::{MediaFlags, MediaHeader};

/// Largest frame we're willing to assemble (16 MiB). Far above any realistic H.264 frame;
/// it only exists so a broken stream that never sets `END_OF_FRAME` can't eat all memory.
pub const MAX_FRAME_SIZE: usize = 16 * 1024 * 1024;

/// One complete encoded frame, ready for the decoder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccessUnit {
    /// Presentation timestamp in nanoseconds (capture time on the phone).
    pub pts_ns: u64,
    pub format: MediaFormat,
    /// Frame is a keyframe (IDR): decoding can start here.
    pub keyframe: bool,
    /// Frame carries codec configuration (H.264 SPS/PPS) rather than a picture.
    pub codec_config: bool,
    pub data: Bytes,
}

/// Running counters, mostly for logs and later `StreamStats` comparisons.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReassemblyStats {
    /// Frames handed out.
    pub frames: u64,
    /// Frames thrown away (incomplete, damaged, or waiting for a keyframe).
    pub dropped_frames: u64,
    /// Times a `seq` gap was detected.
    pub seq_gaps: u64,
}

/// Frame being assembled.
struct Partial {
    pts_ns: u64,
    format: MediaFormat,
    flags: MediaFlags,
    next_fragment: u16,
    /// First fragment kept as-is: single fragment frames (the common case for small delta
    /// frames) then need no copy at all.
    first: Bytes,
    /// Only used once a second fragment arrives.
    rest: BytesMut,
}

impl Partial {
    fn len(&self) -> usize {
        self.first.len() + self.rest.len()
    }
}

/// Reassembles media fragments of one stream. Feed every media envelope's header and data
/// in arrival order.
pub struct FrameAssembler {
    partial: Option<Partial>,
    expected_seq: Option<u16>,
    waiting_for_keyframe: bool,
    keyframe_requested: bool,
    stats: ReassemblyStats,
}

impl Default for FrameAssembler {
    fn default() -> Self {
        Self {
            partial: None,
            expected_seq: None,
            // Nothing decodable before the first keyframe.
            waiting_for_keyframe: true,
            keyframe_requested: false,
            stats: ReassemblyStats::default(),
        }
    }
}

impl FrameAssembler {
    pub fn stats(&self) -> ReassemblyStats {
        self.stats
    }

    /// Returns `true` once after the assembler started waiting for a keyframe due to damage.
    /// The session sends `RequestKeyframe` when this fires.
    pub fn take_keyframe_request(&mut self) -> bool {
        std::mem::take(&mut self.keyframe_requested)
    }

    /// Forces a resync, e.g. when the consumer dropped a frame because it fell behind:
    /// later delta frames would reference a frame the decoder never got.
    pub fn require_keyframe(&mut self) {
        self.mark_damaged();
    }

    /// Adds one fragment. Returns a frame when this fragment completed one that is worth
    /// decoding.
    pub fn push(&mut self, header: MediaHeader, data: Bytes) -> Option<AccessUnit> {
        // 1. Sequence continuity across all fragments.
        if let Some(expected) = self.expected_seq
            && header.seq != expected
        {
            self.stats.seq_gaps += 1;
            self.mark_damaged();
        }
        self.expected_seq = Some(header.seq.wrapping_add(1));

        if header.flags.contains(MediaFlags::DISCONTINUITY) {
            self.mark_damaged();
        }

        // 2. Fit the fragment into a frame.
        if header.fragment_index == 0 {
            if self.partial.take().is_some() {
                // Previous frame never got its END_OF_FRAME fragment.
                self.stats.dropped_frames += 1;
                self.mark_damaged();
            }
            self.partial = Some(Partial {
                pts_ns: header.pts_ns,
                format: header.format,
                flags: header.flags,
                next_fragment: 1,
                first: data,
                rest: BytesMut::new(),
            });
        } else {
            let fits = self.partial.as_ref().is_some_and(|p| {
                p.next_fragment == header.fragment_index && p.pts_ns == header.pts_ns
            });
            if !fits {
                // Middle of a frame whose start we don't have (or the wrong one).
                if self.partial.take().is_some() {
                    self.stats.dropped_frames += 1;
                }
                self.mark_damaged();
                return None;
            }

            let partial = self.partial.as_mut().expect("checked by `fits`");
            if partial.len() + data.len() > MAX_FRAME_SIZE {
                self.partial = None;
                self.stats.dropped_frames += 1;
                self.mark_damaged();
                return None;
            }
            partial.rest.extend_from_slice(&data);
            partial.next_fragment += 1;
            partial.flags = partial.flags | header.flags;
        }

        if !header.flags.contains(MediaFlags::END_OF_FRAME) {
            return None;
        }

        // 3. Frame complete: decide whether the decoder can use it.
        let partial = self.partial.take()?;
        let keyframe = partial.flags.contains(MediaFlags::KEYFRAME);
        let codec_config = partial.flags.contains(MediaFlags::CODEC_CONFIG);

        if self.waiting_for_keyframe {
            if keyframe {
                self.waiting_for_keyframe = false;
            } else if !codec_config {
                self.stats.dropped_frames += 1;
                return None;
            }
        }

        let data = if partial.rest.is_empty() {
            partial.first
        } else {
            let mut joined = BytesMut::with_capacity(partial.len());
            joined.extend_from_slice(&partial.first);
            joined.extend_from_slice(&partial.rest);
            joined.freeze()
        };

        self.stats.frames += 1;
        Some(AccessUnit {
            pts_ns: partial.pts_ns,
            format: partial.format,
            keyframe,
            codec_config,
            data,
        })
    }

    fn mark_damaged(&mut self) {
        if let Some(_dropped) = self.partial.take() {
            self.stats.dropped_frames += 1;
        }
        if !self.waiting_for_keyframe {
            self.keyframe_requested = true;
        }
        self.waiting_for_keyframe = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds a header. `seq` must be passed explicitly so tests can create gaps.
    fn header(seq: u16, pts: u64, fragment: u16, flags: MediaFlags) -> MediaHeader {
        MediaHeader {
            seq,
            flags,
            pts_ns: pts,
            format: MediaFormat::H264,
            fragment_index: fragment,
        }
    }

    const EOF: MediaFlags = MediaFlags::END_OF_FRAME;
    const KEY: MediaFlags = MediaFlags::KEYFRAME;
    const CFG: MediaFlags = MediaFlags::CODEC_CONFIG;

    fn data(bytes: &'static [u8]) -> Bytes {
        Bytes::from_static(bytes)
    }

    /// Feeds a keyframe as the first frame so the assembler is in "decoding" mode.
    fn primed() -> (FrameAssembler, u16) {
        let mut assembler = FrameAssembler::default();
        assert!(assembler.push(header(0, 0, 0, KEY | EOF), data(b"K")).is_some());
        (assembler, 1)
    }

    #[test]
    fn single_fragment_frame_passes_without_copy() {
        let mut assembler = FrameAssembler::default();
        let payload = data(b"keyframe");
        let frame = assembler.push(header(0, 10, 0, KEY | EOF), payload.clone()).unwrap();
        assert!(frame.keyframe);
        assert_eq!(frame.data, payload);
        // Same underlying buffer: no copy was made.
        assert_eq!(frame.data.as_ptr(), payload.as_ptr());
    }

    #[test]
    fn fragments_are_joined_in_order() {
        let mut assembler = FrameAssembler::default();
        assert!(assembler.push(header(0, 5, 0, KEY), data(b"ab")).is_none());
        assert!(assembler.push(header(1, 5, 1, MediaFlags::default()), data(b"cd")).is_none());
        let frame = assembler.push(header(2, 5, 2, EOF), data(b"ef")).unwrap();
        assert_eq!(&frame.data[..], b"abcdef");
        assert_eq!(frame.pts_ns, 5);
        assert!(frame.keyframe, "keyframe flag from the first fragment is kept");
    }

    #[test]
    fn delta_frames_before_first_keyframe_are_dropped() {
        let mut assembler = FrameAssembler::default();
        assert!(assembler.push(header(0, 0, 0, EOF), data(b"delta")).is_none());
        assert_eq!(assembler.stats().dropped_frames, 1);
        assert!(assembler.push(header(1, 1, 0, KEY | EOF), data(b"key")).is_some());
        assert!(assembler.push(header(2, 2, 0, EOF), data(b"delta")).is_some());
    }

    #[test]
    fn codec_config_passes_while_waiting_for_keyframe() {
        let mut assembler = FrameAssembler::default();
        let config = assembler.push(header(0, 0, 0, CFG | EOF), data(b"sps/pps")).unwrap();
        assert!(config.codec_config);
        // Still waiting: a delta frame is dropped.
        assert!(assembler.push(header(1, 1, 0, EOF), data(b"delta")).is_none());
    }

    #[test]
    fn seq_gap_drops_until_keyframe_and_requests_one() {
        let (mut assembler, seq) = primed();
        assert!(!assembler.take_keyframe_request());

        // seq jumps from 1 to 3: fragment 2 was lost.
        assert!(assembler.push(header(seq + 2, 1, 0, EOF), data(b"delta")).is_none());
        assert_eq!(assembler.stats().seq_gaps, 1);
        assert!(assembler.take_keyframe_request());
        assert!(!assembler.take_keyframe_request(), "request fires once");

        assert!(assembler.push(header(seq + 3, 2, 0, EOF), data(b"delta")).is_none());
        assert!(assembler.push(header(seq + 4, 3, 0, KEY | EOF), data(b"key")).is_some());
        assert!(assembler.push(header(seq + 5, 4, 0, EOF), data(b"delta")).is_some());
    }

    #[test]
    fn frame_missing_its_end_is_dropped() {
        let (mut assembler, seq) = primed();
        assert!(assembler.push(header(seq, 1, 0, MediaFlags::default()), data(b"a")).is_none());
        // New frame starts although the previous one never ended.
        assert!(assembler.push(header(seq + 1, 2, 0, KEY | EOF), data(b"b")).is_some());
        assert_eq!(assembler.stats().dropped_frames, 1);
    }

    #[test]
    fn orphan_middle_fragment_is_dropped() {
        let (mut assembler, seq) = primed();
        assert!(assembler.push(header(seq, 1, 1, EOF), data(b"x")).is_none());
        assert!(assembler.take_keyframe_request());
    }

    #[test]
    fn fragment_with_different_pts_is_dropped() {
        let (mut assembler, seq) = primed();
        assert!(assembler.push(header(seq, 1, 0, MediaFlags::default()), data(b"a")).is_none());
        assert!(assembler.push(header(seq + 1, 99, 1, EOF), data(b"b")).is_none());
        assert_eq!(assembler.stats().dropped_frames, 1);
    }

    #[test]
    fn discontinuity_forces_keyframe_wait() {
        let (mut assembler, seq) = primed();
        let flags = MediaFlags::DISCONTINUITY | EOF;
        assert!(assembler.push(header(seq, 1, 0, flags), data(b"delta")).is_none());
        assert!(assembler.take_keyframe_request());
    }

    #[test]
    fn seq_wraps_around_without_gap() {
        let mut assembler = FrameAssembler::default();
        assert!(assembler.push(header(u16::MAX, 0, 0, KEY | EOF), data(b"k")).is_some());
        assert!(assembler.push(header(0, 1, 0, EOF), data(b"d")).is_some());
        assert_eq!(assembler.stats().seq_gaps, 0);
    }

    #[test]
    fn consumer_drop_requires_keyframe() {
        let (mut assembler, seq) = primed();
        assembler.require_keyframe();
        assert!(assembler.take_keyframe_request());
        assert!(assembler.push(header(seq, 1, 0, EOF), data(b"delta")).is_none());
    }
}
