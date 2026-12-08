//! Blocking transport loop over the accessory file descriptor.
//!
//! Generic over `Read`/`Write` so tests can run it over a socket pair instead of USB.

use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};

use log::{debug, info};
use rakulens_proto::error::WireError;
use rakulens_proto::framing::{Channel, EnvelopeDecoder, decode_control};
use thiserror::Error;

use crate::media::SharedWriter;
use crate::session::AccessorySession;

/// Size of every `read()` on the accessory.
///
/// \[**NOTE**\]: Must stay >= 16 KiB. The kernel's accessory driver (f_accessory) receives
/// up to 16 KiB per USB request and copies at most the length we ask for into our buffer,
/// silently **dropping the rest**. A smaller read buffer loses protocol bytes.
pub const ACCESSORY_READ_SIZE: usize = 16 * 1024;

/// Why the transport loop stopped.
#[derive(Debug, Error)]
pub enum ServeError {
    #[error("Accessory I/O failed: {0}")]
    Io(#[from] std::io::Error),

    #[error("Malformed data from host: {0}")]
    Wire(#[from] WireError),
}

/// Runs the session until the host disconnects, an error occurs, or `stop` is set.
///
/// `writer` becomes the session's `SharedWriter`: control replies (this thread) and video
/// (the media backend's thread) share it. Capture is stopped when this returns.
///
/// Returns `Ok(())` on a clean end (end of stream or stop requested).
///
/// \[**NOTE**\]: `read()` blocks, so a stop request is noticed on the next incoming bytes.
/// The host pings every second while a session is up, so that's at most ~1 s.
// TODO: [feature] Notice a silently vanished host (no ping for N seconds) without relying
// on the cable being unplugged.
pub fn serve<R: Read, W: Write + Send + 'static>(
    reader: R,
    writer: W,
    mut session: AccessorySession,
    stop: &AtomicBool,
) -> Result<(), ServeError> {
    let writer = SharedWriter::new(writer);
    session.attach_writer(writer.clone());
    let result = serve_loop(reader, &writer, &mut session, stop);
    session.shutdown();
    result
}

fn serve_loop<R: Read>(
    mut reader: R,
    writer: &SharedWriter,
    session: &mut AccessorySession,
    stop: &AtomicBool,
) -> Result<(), ServeError> {
    let mut decoder = EnvelopeDecoder::default();
    let mut buf = vec![0u8; ACCESSORY_READ_SIZE];

    info!("Accessory transport started.");
    loop {
        if stop.load(Ordering::Relaxed) {
            info!("Stop requested.");
            return Ok(());
        }

        let n = reader.read(&mut buf)?;
        if n == 0 {
            info!("Host closed the accessory stream.");
            return Ok(());
        }
        decoder.push(&buf[..n]);

        let mut replies = Vec::new();
        while let Some(envelope) = decoder.next_envelope()? {
            match envelope.channel {
                Channel::Control => replies.extend(session.handle(decode_control(&envelope.payload)?)),
                // Host never sends media; reserved channels are skipped by design.
                Channel::Media | Channel::Reserved(_) => {
                    debug!("Skipping envelope on channel {:?}.", envelope.channel)
                }
            }
        }

        // One write per batch of replies. The kernel splits it into USB packets and ends it
        // with a zero-length packet when needed.
        writer.send_control(&replies)?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::BytesMut;
    use rakulens_proto::control::{
        ControlMessage, Hello, Ping, ProtocolVersion, Role, control_message::Message,
    };
    use rakulens_proto::framing::encode_control;
    use std::io::Cursor;
    use std::sync::{Arc, Mutex};

    /// Writer the test reads back after `serve` consumed (moved) it.
    #[derive(Clone, Default)]
    struct Capture(Arc<Mutex<Vec<u8>>>);

    impl Write for Capture {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn framed(messages: &[ControlMessage]) -> Vec<u8> {
        let mut out = BytesMut::new();
        for message in messages {
            encode_control(message, &mut out).unwrap();
        }
        out.to_vec()
    }

    #[test]
    fn answers_hello_and_ping_then_ends_at_eof() {
        let input = framed(&[
            ControlMessage {
                message: Some(Message::Hello(Hello {
                    protocol_version: Some(ProtocolVersion { major: 1, minor: 0 }),
                    role: Role::Host as i32,
                    ..Default::default()
                })),
            },
            ControlMessage {
                message: Some(Message::Ping(Ping { nonce: 3 })),
            },
        ]);
        let capture = Capture::default();
        let stop = AtomicBool::new(false);

        serve(
            Cursor::new(input),
            capture.clone(),
            AccessorySession::new(
                "Test Phone",
                "0.1.0",
                crate::capabilities::PhoneCapabilities::default(),
                Box::new(crate::media::NoMedia),
            ),
            &stop,
        )
        .unwrap();

        let mut decoder = EnvelopeDecoder::default();
        decoder.push(&capture.0.lock().unwrap());
        let mut kinds = Vec::new();
        while let Some(envelope) = decoder.next_envelope().unwrap() {
            match decode_control(&envelope.payload).unwrap().message.unwrap() {
                Message::Hello(_) => kinds.push("hello"),
                Message::CameraList(_) => kinds.push("cameras"),
                Message::CapabilityList(_) => kinds.push("capabilities"),
                Message::Pong(pong) => {
                    assert_eq!(pong.nonce, 3);
                    kinds.push("pong")
                }
                other => panic!("unexpected {other:?}"),
            }
        }
        assert_eq!(kinds, ["hello", "cameras", "capabilities", "pong"]);
    }
}
