//! Host session vs. a phone, connected by a Unix socket pair instead of USB.
//!
//! * The control tests use the real Android-side transport (`rakulens_android`).
//! * The media test uses a scripted phone, since the real app can't stream yet.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream as StdUnixStream;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use bytes::BytesMut;

use rakulens::database::DbKey;
use rakulens::error::{AoaError, AoaResult, SessionError};
use rakulens::session::{MessageSink, SessionConfig, SessionEvent, run_session};
use rakulens::wire::control::{
    ControlMessage, Hello, MediaFormat, ProtocolVersion, Role, UsbSpeed, control_message::Message,
};
use rakulens::wire::framing::{
    Channel, EnvelopeDecoder, MediaFlags, MediaHeader, decode_control, encode_control,
    encode_media,
};
use rakulens::wire::reassembly::AccessUnit;
use rakulens_android::session::AccessorySession;
use tokio::io::AsyncWriteExt;
use tokio::net::unix::OwnedWriteHalf;
use tokio::sync::mpsc;

/// Socket write half standing in for `AoaWriter`.
struct SocketSink(OwnedWriteHalf);

impl MessageSink for SocketSink {
    async fn send(&mut self, bytes: &[u8]) -> AoaResult<()> {
        self.0.write_all(bytes).await.map_err(AoaError::BulkWriteFailed)?;
        self.0.flush().await.map_err(AoaError::BulkWriteFailed)
    }
}

fn fast_config() -> SessionConfig {
    SessionConfig {
        hello_timeout: Duration::from_millis(500),
        ping_interval: Duration::from_millis(20),
        ping_timeout: Duration::from_millis(200),
    }
}

/// Starts the phone side on a blocking thread and returns the host's socket end.
fn spawn_fake_phone() -> tokio::net::UnixStream {
    let (host_end, phone_end) = StdUnixStream::pair().unwrap();
    std::thread::spawn(move || {
        let writer = phone_end.try_clone().unwrap();
        let stop = AtomicBool::new(false);
        let session = AccessorySession::new("Loopback Phone", "test");
        // Ends when the host side drops its socket.
        let _ = rakulens_android::transport::serve(phone_end, writer, session, &stop);
    });
    host_end.set_nonblocking(true).unwrap();
    tokio::net::UnixStream::from_std(host_end).unwrap()
}

/// Next session event, failing the test if none arrives within 2 s.
async fn next(rx: &mut mpsc::Receiver<SessionEvent>) -> SessionEvent {
    tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("no session event within 2 s")
        .expect("session event channel closed")
}

#[tokio::test]
async fn session_establishes_and_keeps_pinging() {
    let (reader, writer) = spawn_fake_phone().into_split();
    let (events_tx, mut events_rx) = mpsc::channel(16);
    let key: DbKey = "7".parse().unwrap();

    let session = tokio::spawn(run_session(
        key,
        reader,
        SocketSink(writer),
        UsbSpeed::High,
        fast_config(),
        events_tx,
        None,
    ));

    match next(&mut events_rx).await {
        SessionEvent::Established { peer, .. } => assert_eq!(peer.device_id, "Loopback Phone"),
        other => panic!("expected Established, got {other:?}"),
    }
    assert!(matches!(next(&mut events_rx).await, SessionEvent::Cameras { .. }));
    assert!(matches!(next(&mut events_rx).await, SessionEvent::Capabilities { .. }));

    // Many ping intervals and well past the ping timeout: the phone keeps answering, so
    // the session must still be alive.
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(!session.is_finished(), "session ended although the phone answers pings");
    session.abort();
}

#[tokio::test]
async fn silent_phone_times_out_waiting_for_hello() {
    // A peer that never answers: like a phone without the Rakulens app opened.
    let (host_end, _phone_end) = StdUnixStream::pair().unwrap();
    host_end.set_nonblocking(true).unwrap();
    let (reader, writer) = tokio::net::UnixStream::from_std(host_end).unwrap().into_split();
    let (events_tx, _events_rx) = mpsc::channel(16);

    let reason = run_session(
        "1".parse().unwrap(),
        reader,
        SocketSink(writer),
        UsbSpeed::High,
        fast_config(),
        events_tx,
        None,
    )
    .await;

    assert!(matches!(reason, SessionError::HelloTimeout(_)), "got {reason:?}");
}

/// One media fragment of the scripted stream.
fn fragment(out: &mut BytesMut, seq: u16, pts: u64, index: u16, flags: MediaFlags, data: &[u8]) {
    let header = MediaHeader {
        seq,
        flags,
        pts_ns: pts,
        format: MediaFormat::H264,
        fragment_index: index,
    };
    encode_media(&header, data, out).unwrap();
}

/// Phone that answers the host's Hello, plays `script` (raw envelopes), then keeps reading
/// and reports whether the host ever sent `RequestKeyframe`.
fn spawn_scripted_phone(
    script: Vec<u8>,
) -> (tokio::net::UnixStream, std::sync::mpsc::Receiver<()>) {
    let (host_end, mut phone) = StdUnixStream::pair().unwrap();
    let (keyframe_tx, keyframe_rx) = std::sync::mpsc::channel();

    std::thread::spawn(move || {
        let mut decoder = EnvelopeDecoder::default();
        let mut buf = [0u8; 4096];
        let mut answered = false;
        loop {
            let n = match phone.read(&mut buf) {
                Ok(0) | Err(_) => return,
                Ok(n) => n,
            };
            decoder.push(&buf[..n]);
            while let Some(envelope) = decoder.next_envelope().unwrap() {
                if envelope.channel != Channel::Control {
                    continue;
                }
                match decode_control(&envelope.payload).unwrap().message {
                    Some(Message::Hello(_)) if !answered => {
                        answered = true;
                        let mut out = BytesMut::new();
                        let hello = ControlMessage {
                            message: Some(Message::Hello(Hello {
                                protocol_version: Some(ProtocolVersion { major: 1, minor: 0 }),
                                role: Role::Accessory as i32,
                                device_id: "Scripted Phone".into(),
                                ..Default::default()
                            })),
                        };
                        encode_control(&hello, &mut out).unwrap();
                        out.extend_from_slice(&script);
                        phone.write_all(&out).unwrap();
                    }
                    Some(Message::RequestKeyframe(_)) => {
                        let _ = keyframe_tx.send(());
                    }
                    // Pings are left unanswered; the test ends well before the ping timeout.
                    _ => {}
                }
            }
        }
    });

    host_end.set_nonblocking(true).unwrap();
    (tokio::net::UnixStream::from_std(host_end).unwrap(), keyframe_rx)
}

#[tokio::test]
async fn media_fragments_become_frames_and_loss_requests_a_keyframe() {
    use MediaFlags as F;
    let none = F::default();
    let mut script = BytesMut::new();
    fragment(&mut script, 0, 0, 0, F::CODEC_CONFIG | F::END_OF_FRAME, b"SPSPPS");
    // Keyframe split into three fragments.
    fragment(&mut script, 1, 100, 0, F::KEYFRAME, b"KEY-");
    fragment(&mut script, 2, 100, 1, none, b"FRAME-");
    fragment(&mut script, 3, 100, 2, F::END_OF_FRAME, b"ONE");
    fragment(&mut script, 4, 200, 0, F::END_OF_FRAME, b"delta1");
    // seq 5 is "lost": the next delta can't be decoded and must be dropped.
    fragment(&mut script, 6, 300, 0, F::END_OF_FRAME, b"delta2");
    fragment(&mut script, 7, 400, 0, F::KEYFRAME | F::END_OF_FRAME, b"KEY2");
    fragment(&mut script, 8, 500, 0, F::END_OF_FRAME, b"delta3");

    let (stream, keyframe_requests) = spawn_scripted_phone(script.to_vec());
    let (reader, writer) = stream.into_split();
    let (events_tx, _events_rx) = mpsc::channel(16);
    let (frames_tx, mut frames_rx) = mpsc::channel::<AccessUnit>(16);

    let session = tokio::spawn(run_session(
        "3".parse().unwrap(),
        reader,
        SocketSink(writer),
        UsbSpeed::High,
        SessionConfig {
            ping_timeout: Duration::from_secs(5),
            ..fast_config()
        },
        events_tx,
        Some(frames_tx),
    ));

    let mut received = Vec::new();
    while received.len() < 5 {
        let frame = tokio::time::timeout(Duration::from_secs(2), frames_rx.recv())
            .await
            .expect("frame within 2 s")
            .expect("frame channel open");
        received.push(frame);
    }

    let payloads: Vec<&[u8]> = received.iter().map(|f| &f.data[..]).collect();
    assert_eq!(
        payloads,
        [&b"SPSPPS"[..], b"KEY-FRAME-ONE", b"delta1", b"KEY2", b"delta3"]
    );
    assert!(received[0].codec_config);
    assert!(received[1].keyframe && received[1].pts_ns == 100);

    // The gap made the host ask for a keyframe.
    keyframe_requests
        .recv_timeout(Duration::from_secs(2))
        .expect("host sent RequestKeyframe after the seq gap");

    session.abort();
}
