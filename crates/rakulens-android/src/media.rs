//! Platform-independent media plumbing of the phone side.
//!
//! * `SharedWriter`: the one write path to the host. The session thread writes control
//!   replies through it, the stream thread writes video, never interleaving inside a message.
//! * Fragmentation: encoded frames are split into media envelopes (see
//!   `rakulens_proto::framing`).
//! * `MediaBackend`: what the session drives on Probe/Commit/StreamStart/Stop. The camera
//!   implements it on Android (`stream`), tests use `NoMedia` or `ScriptedFrames`.

use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use bytes::BytesMut;
use log::warn;
use rakulens_proto::control::{ControlMessage, ErrorCode, FormatProposal, MediaFormat};
use rakulens_proto::error::WireError;
use rakulens_proto::framing::{MEDIA_HEADER_LEN, MediaFlags, MediaHeader, encode_control, encode_media};

/// Largest media envelope payload we send (header + data). Well under the host's 1 MiB
/// limit; a 720p H.264 keyframe usually fits in one fragment, and a control reply never
/// waits behind more than one fragment.
pub const MAX_MEDIA_PAYLOAD: usize = 256 * 1024;
/// Codec bytes per fragment.
const MAX_FRAGMENT_DATA: usize = MAX_MEDIA_PAYLOAD - MEDIA_HEADER_LEN;

/// One encoded frame (or codec config buffer) as the encoder hands it out.
#[derive(Debug, Clone, Copy)]
pub struct EncodedFrame<'a> {
    pub data: &'a [u8],
    /// Presentation timestamp in nanoseconds (camera capture time).
    pub pts_ns: u64,
    pub keyframe: bool,
    /// H.264 SPS/PPS rather than a picture.
    pub codec_config: bool,
}

struct WriterState {
    writer: Box<dyn Write + Send>,
    out: BytesMut,
    /// Media fragment counter (`MediaHeader::seq`), wrapping.
    seq: u16,
    /// Set by `begin_stream`: the next fragment carries DISCONTINUITY.
    new_stream: bool,
}

/// Thread-safe write path to the host. Cheap to clone.
#[derive(Clone)]
pub struct SharedWriter {
    state: Arc<Mutex<WriterState>>,
}

impl SharedWriter {
    pub fn new(writer: impl Write + Send + 'static) -> Self {
        Self {
            state: Arc::new(Mutex::new(WriterState {
                writer: Box::new(writer),
                out: BytesMut::new(),
                seq: 0,
                new_stream: true,
            })),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, WriterState> {
        // A panic while holding the lock leaves plain bytes behind, nothing inconsistent.
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Writes control messages as one batch.
    pub fn send_control(&self, messages: &[ControlMessage]) -> io::Result<()> {
        if messages.is_empty() {
            return Ok(());
        }
        let mut state = self.lock();
        for message in messages {
            encode_control(message, &mut state.out).map_err(wire_to_io)?;
        }
        flush(&mut state)
    }

    /// Marks the start of a new stream: its first fragment carries DISCONTINUITY so the host
    /// resets reassembly instead of treating the jump as damage.
    pub fn begin_stream(&self) {
        self.lock().new_stream = true;
    }

    /// Sends one frame, split into as many fragments as needed. Each fragment is written
    /// separately so control replies can slip in between.
    pub fn send_frame(&self, frame: &EncodedFrame<'_>) -> io::Result<()> {
        let chunks: Vec<&[u8]> = if frame.data.is_empty() {
            vec![&[][..]]
        } else {
            frame.data.chunks(MAX_FRAGMENT_DATA).collect()
        };
        let last = chunks.len() - 1;

        for (index, chunk) in chunks.into_iter().enumerate() {
            let mut state = self.lock();
            let mut flags = MediaFlags::default();
            if frame.keyframe {
                flags = flags | MediaFlags::KEYFRAME;
            }
            if frame.codec_config {
                flags = flags | MediaFlags::CODEC_CONFIG;
            }
            if index == last {
                flags = flags | MediaFlags::END_OF_FRAME;
            }
            if std::mem::take(&mut state.new_stream) {
                flags = flags | MediaFlags::DISCONTINUITY;
            }
            let header = MediaHeader {
                seq: state.seq,
                flags,
                pts_ns: frame.pts_ns,
                format: MediaFormat::H264,
                fragment_index: index as u16,
            };
            state.seq = state.seq.wrapping_add(1);
            encode_media(&header, chunk, &mut state.out).map_err(wire_to_io)?;
            flush(&mut state)?;
        }
        Ok(())
    }
}

/// One `write_all` per batch: the kernel splits it into USB packets and terminates it.
fn flush(state: &mut WriterState) -> io::Result<()> {
    let bytes = state.out.split();
    state.writer.write_all(&bytes)?;
    state.writer.flush()
}

fn wire_to_io(error: WireError) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

/// Why the backend couldn't do what the session asked. `code` goes to the host verbatim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackendError {
    pub code: ErrorCode,
    pub detail: String,
}

impl BackendError {
    pub fn new(code: ErrorCode, detail: impl Into<String>) -> Self {
        Self {
            code,
            detail: detail.into(),
        }
    }
}

/// Capture + encode, driven by the session.
pub trait MediaBackend: Send {
    /// Gets ready to stream `format` (open camera, configure encoder). Called on
    /// CommitRequest; an error refuses the commit, so failures stay negotiation failures.
    fn prepare(&mut self, format: &FormatProposal) -> Result<(), BackendError>;
    /// Starts producing frames into `sink` (StreamStart). Requires a successful `prepare`.
    fn start(&mut self, sink: SharedWriter) -> Result<(), BackendError>;
    /// Stops streaming and releases the camera and encoder. Safe to call any time.
    fn stop(&mut self);
    /// Asks the encoder for an IDR frame as soon as possible.
    fn request_keyframe(&mut self);
}

/// Backend that accepts everything and never produces frames. For hosts/tests that only
/// exercise the control path.
#[derive(Debug, Default)]
pub struct NoMedia;

impl MediaBackend for NoMedia {
    fn prepare(&mut self, _format: &FormatProposal) -> Result<(), BackendError> {
        Ok(())
    }
    fn start(&mut self, _sink: SharedWriter) -> Result<(), BackendError> {
        Ok(())
    }
    fn stop(&mut self) {}
    fn request_keyframe(&mut self) {}
}

/// Test backend: on start, plays fixed frames (data, keyframe, codec_config) on its own
/// thread at `interval`, like an encoder would. Lets desktop tests exercise the real
/// fragmentation and transport.
pub struct ScriptedFrames {
    frames: Vec<(Vec<u8>, bool, bool)>,
    interval: Duration,
    running: Option<(Arc<AtomicBool>, JoinHandle<()>)>,
}

impl ScriptedFrames {
    pub fn new(frames: Vec<(Vec<u8>, bool, bool)>, interval: Duration) -> Self {
        Self {
            frames,
            interval,
            running: None,
        }
    }
}

impl MediaBackend for ScriptedFrames {
    fn prepare(&mut self, _format: &FormatProposal) -> Result<(), BackendError> {
        Ok(())
    }

    fn start(&mut self, sink: SharedWriter) -> Result<(), BackendError> {
        self.stop();
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = stop.clone();
        let frames = self.frames.clone();
        let interval = self.interval;
        sink.begin_stream();
        let thread = std::thread::spawn(move || {
            for (index, (data, keyframe, codec_config)) in frames.iter().enumerate() {
                if thread_stop.load(Ordering::Relaxed) {
                    return;
                }
                let frame = EncodedFrame {
                    data,
                    pts_ns: index as u64 * interval.as_nanos() as u64,
                    keyframe: *keyframe,
                    codec_config: *codec_config,
                };
                if let Err(e) = sink.send_frame(&frame) {
                    warn!("Scripted frame write failed: {e}");
                    return;
                }
                std::thread::sleep(interval);
            }
        });
        self.running = Some((stop, thread));
        Ok(())
    }

    fn stop(&mut self) {
        if let Some((stop, thread)) = self.running.take() {
            stop.store(true, Ordering::Relaxed);
            let _ = thread.join();
        }
    }

    fn request_keyframe(&mut self) {}
}

impl Drop for ScriptedFrames {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rakulens_proto::framing::{Channel, EnvelopeDecoder};

    /// Writer whose bytes the test can read back.
    #[derive(Clone, Default)]
    struct Capture(Arc<Mutex<Vec<u8>>>);

    impl Write for Capture {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn media_headers(bytes: &[u8]) -> Vec<(MediaHeader, usize)> {
        let mut decoder = EnvelopeDecoder::default();
        decoder.push(bytes);
        let mut headers = Vec::new();
        while let Some(envelope) = decoder.next_envelope().unwrap() {
            assert_eq!(envelope.channel, Channel::Media);
            let mut payload = envelope.payload;
            let header = MediaHeader::parse(&mut payload).unwrap();
            headers.push((header, payload.len()));
        }
        headers
    }

    #[test]
    fn large_frame_is_fragmented_with_flags_on_the_right_fragments() {
        let capture = Capture::default();
        let writer = SharedWriter::new(capture.clone());
        let data = vec![7u8; MAX_FRAGMENT_DATA * 2 + 10];
        writer
            .send_frame(&EncodedFrame {
                data: &data,
                pts_ns: 99,
                keyframe: true,
                codec_config: false,
            })
            .unwrap();

        let headers = media_headers(&capture.0.lock().unwrap());
        assert_eq!(headers.len(), 3);
        for (i, (header, len)) in headers.iter().enumerate() {
            assert_eq!(header.fragment_index, i as u16);
            assert_eq!(header.seq, i as u16);
            assert_eq!(header.pts_ns, 99);
            assert!(header.flags.contains(MediaFlags::KEYFRAME));
            assert_eq!(header.flags.contains(MediaFlags::END_OF_FRAME), i == 2);
            assert_eq!(header.flags.contains(MediaFlags::DISCONTINUITY), i == 0);
            assert!(*len <= MAX_FRAGMENT_DATA);
        }
        assert_eq!(headers.iter().map(|(_, len)| len).sum::<usize>(), data.len());
    }

    #[test]
    fn seq_continues_across_frames_and_discontinuity_marks_new_streams() {
        let capture = Capture::default();
        let writer = SharedWriter::new(capture.clone());
        let frame = |data: &'static [u8]| EncodedFrame {
            data,
            pts_ns: 0,
            keyframe: false,
            codec_config: false,
        };
        writer.send_frame(&frame(b"a")).unwrap();
        writer.send_frame(&frame(b"b")).unwrap();
        writer.begin_stream();
        writer.send_frame(&frame(b"c")).unwrap();

        let headers = media_headers(&capture.0.lock().unwrap());
        let seqs: Vec<u16> = headers.iter().map(|(h, _)| h.seq).collect();
        let discontinuities: Vec<bool> = headers
            .iter()
            .map(|(h, _)| h.flags.contains(MediaFlags::DISCONTINUITY))
            .collect();
        assert_eq!(seqs, [0, 1, 2]);
        assert_eq!(discontinuities, [true, false, true]);
    }
}
