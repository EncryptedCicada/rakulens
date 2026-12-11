//! Host session vs. a scripted phone, connected by a Unix socket pair instead of USB.
//!
//! The phone is a closure answering each control message with raw envelopes, so tests
//! script exactly the behaviour they need (the real phone is the Kotlin app, tested
//! against the same golden vectors in rakulens-proto).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::io::{Read, Write};
use std::os::unix::net::UnixStream as StdUnixStream;
use std::time::Duration;

use bytes::BytesMut;
use rakulens::orientation::Rotation;
use rakulens::database::DbKey;
use rakulens::error::{AoaError, AoaResult, NegotiationError, SessionError};
use rakulens::session::{
    MessageSink, SessionChannels, SessionCommand, SessionConfig, SessionEvent, run_session,
};
use rakulens::wire::control::{
    CameraFacing, CameraInfo, CameraList, CapabilityEntry, CapabilityList, CommitAck,
    ControlMessage, ErrorCode, ErrorMessage, FormatProposal, FrameRateRange, Hello, MediaFormat,
    ProbeResponse, ProtocolVersion, Resolution, Role, UsbSpeed, control_message::Message,
};
use rakulens::wire::framing::{
    Channel, EnvelopeDecoder, MediaFlags, MediaHeader, decode_control, encode_control,
    encode_media,
};
use rakulens::wire::reassembly::AccessUnit;
use tokio::io::AsyncWriteExt;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::{mpsc, oneshot};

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
        negotiation_timeout: Duration::from_millis(300),
        write_timeout: Duration::from_millis(200),
    }
}

/// Everything a test needs to drive one host session.
struct Harness {
    session: tokio::task::JoinHandle<SessionError>,
    events: mpsc::Receiver<SessionEvent>,
    frames: mpsc::Receiver<AccessUnit>,
    commands: mpsc::Sender<SessionCommand>,
}

/// Starts a host session on `stream`.
fn start_session(stream: tokio::net::UnixStream, config: SessionConfig) -> Harness {
    let (reader, writer): (OwnedReadHalf, OwnedWriteHalf) = stream.into_split();
    let (events_tx, events) = mpsc::channel(32);
    let (frames_tx, frames) = mpsc::channel(32);
    let (commands, commands_rx) = mpsc::channel(4);
    let key: DbKey = "7".parse().unwrap();

    let session = tokio::spawn(run_session(
        key,
        reader,
        SocketSink(writer),
        UsbSpeed::High,
        config,
        SessionChannels {
            events: events_tx,
            frames: Some(frames_tx),
            commands: commands_rx,
        },
    ));
    Harness {
        session,
        events,
        frames,
        commands,
    }
}

/// Next session event, failing the test if none arrives within 2 s.
async fn next_event(rx: &mut mpsc::Receiver<SessionEvent>) -> SessionEvent {
    tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("no session event within 2 s")
        .expect("session event channel closed")
}

/// Asks the session to negotiate `proposal` and waits for the answer.
async fn negotiate(
    commands: &mpsc::Sender<SessionCommand>,
    proposal: FormatProposal,
) -> Result<FormatProposal, NegotiationError> {
    let (reply, result) = oneshot::channel();
    commands
        .send(SessionCommand::ProbeAndCommit { proposal, reply })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), result)
        .await
        .expect("negotiation answered within 2 s")
        .expect("session dropped the reply")
}

fn h264(width: u32, height: u32, fps: u32) -> FormatProposal {
    FormatProposal {
        format: MediaFormat::H264 as i32,
        resolution: Some(Resolution { width, height }),
        frame_rate_fps: fps,
        ..Default::default()
    }
}

fn wrap(message: Message) -> ControlMessage {
    ControlMessage {
        message: Some(message),
    }
}

fn accessory_hello() -> ControlMessage {
    wrap(Message::Hello(Hello {
        protocol_version: Some(ProtocolVersion { major: 1, minor: 0 }),
        role: Role::Accessory as i32,
        device_id: "Scripted Phone".into(),
        ..Default::default()
    }))
}

/// Encodes control messages into one byte batch for a scripted phone to send.
fn control_bytes(messages: &[ControlMessage]) -> Vec<u8> {
    let mut out = BytesMut::new();
    for message in messages {
        encode_control(message, &mut out).unwrap();
    }
    out.to_vec()
}

/// One media fragment of a scripted stream.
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

/// Phone whose behaviour is a closure: for every control message from the host it returns
/// the raw bytes to send back (envelopes, possibly several). Pings are answered
/// automatically so sessions stay alive.
fn spawn_scripted_phone(
    mut respond: impl FnMut(Message) -> Vec<u8> + Send + 'static,
) -> tokio::net::UnixStream {
    let (host_end, mut phone) = StdUnixStream::pair().unwrap();

    std::thread::spawn(move || {
        let mut decoder = EnvelopeDecoder::default();
        let mut buf = [0u8; 4096];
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
                let Some(message) = decode_control(&envelope.payload).unwrap().message else {
                    continue;
                };
                let reply = match message {
                    Message::Ping(ping) => {
                        control_bytes(&[wrap(Message::Pong(rakulens::wire::control::Pong {
                            nonce: ping.nonce,
                        }))])
                    }
                    other => respond(other),
                };
                if !reply.is_empty() && phone.write_all(&reply).is_err() {
                    return;
                }
            }
        }
    });

    host_end.set_nonblocking(true).unwrap();
    tokio::net::UnixStream::from_std(host_end).unwrap()
}

/// What a one-camera phone reports after Hello: back camera "0", 1280x720 and 640x480,
/// 15-30 fps.
fn one_camera_lists() -> Vec<ControlMessage> {
    vec![
        wrap(Message::CameraList(CameraList {
            cameras: vec![CameraInfo {
                id: "0".into(),
                facing: CameraFacing::Back as i32,
                label: "Back camera (0)".into(),
                ..Default::default()
            }],
        })),
        wrap(Message::CapabilityList(CapabilityList {
            entries: vec![CapabilityEntry {
                format: MediaFormat::H264 as i32,
                supported_resolutions: vec![
                    Resolution { width: 1280, height: 720 },
                    Resolution { width: 640, height: 480 },
                ],
                frame_rate_range: Some(FrameRateRange { min_fps: 15, max_fps: 30 }),
                camera_id: "0".into(),
                ..Default::default()
            }],
        })),
    ]
}

/// Encodes `data` as one frame split into fragments of at most `max` bytes, like the phone's
/// fragmenter. `seq` continues from and advances the given counter.
fn fragmented_frame(seq: &mut u16, pts: u64, flags: MediaFlags, data: &[u8], max: usize) -> Vec<u8> {
    let mut out = BytesMut::new();
    let chunks: Vec<&[u8]> = data.chunks(max).collect();
    for (index, chunk) in chunks.iter().enumerate() {
        let mut fragment_flags = flags;
        if index == chunks.len() - 1 {
            fragment_flags = fragment_flags | MediaFlags::END_OF_FRAME;
        }
        fragment(&mut out, *seq, pts, index as u16, fragment_flags, chunk);
        *seq = seq.wrapping_add(1);
    }
    out.to_vec()
}

#[tokio::test]
async fn session_establishes_and_keeps_pinging() {
    let phone = spawn_scripted_phone(|message| match message {
        Message::Hello(_) => {
            let mut replies = vec![accessory_hello()];
            replies.extend(one_camera_lists());
            control_bytes(&replies)
        }
        _ => Vec::new(),
    });
    let mut h = start_session(phone, fast_config());

    match next_event(&mut h.events).await {
        SessionEvent::Established { peer, .. } => assert_eq!(peer.device_id, "Scripted Phone"),
        other => panic!("expected Established, got {other:?}"),
    }
    match next_event(&mut h.events).await {
        SessionEvent::Cameras { cameras, .. } => assert_eq!(cameras.cameras[0].label, "Back camera (0)"),
        other => panic!("expected Cameras, got {other:?}"),
    }
    assert!(matches!(next_event(&mut h.events).await, SessionEvent::Capabilities { .. }));

    // Many ping intervals and well past the ping timeout: the phone keeps answering, so
    // the session must still be alive.
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(!h.session.is_finished(), "session ended although the phone answers pings");
    h.session.abort();
}

#[tokio::test]
async fn silent_phone_times_out_waiting_for_hello() {
    // A peer that never answers: like a phone without the Rakulens app opened.
    let (host_end, _phone_end) = StdUnixStream::pair().unwrap();
    host_end.set_nonblocking(true).unwrap();
    let h = start_session(
        tokio::net::UnixStream::from_std(host_end).unwrap(),
        fast_config(),
    );

    let reason = h.session.await.unwrap();
    assert!(matches!(reason, SessionError::HelloTimeout(_)), "got {reason:?}");
}

#[tokio::test]
async fn phone_without_achievable_format_fails_negotiation_only() {
    let phone = spawn_scripted_phone(|message| match message {
        Message::Hello(_) => control_bytes(&[accessory_hello()]),
        // "Nothing close is possible" (e.g. no cameras): no achievable format.
        Message::ProbeRequest(_) => control_bytes(&[wrap(Message::ProbeResponse(ProbeResponse {
            achievable: None,
            accepted: false,
        }))]),
        _ => Vec::new(),
    });
    let mut h = start_session(phone, fast_config());
    assert!(matches!(next_event(&mut h.events).await, SessionEvent::Established { .. }));

    let result = negotiate(&h.commands, h264(1280, 720, 30)).await;
    assert!(matches!(result, Err(NegotiationError::NoAchievableFormat)), "got {result:?}");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!h.session.is_finished(), "a failed negotiation must not end the session");
    h.session.abort();
}

#[tokio::test]
async fn counter_offer_is_committed_and_frames_flow() {
    use MediaFlags as F;
    let mut stream = BytesMut::new();
    fragment(&mut stream, 0, 0, 0, F::CODEC_CONFIG | F::END_OF_FRAME, b"SPSPPS");
    fragment(&mut stream, 1, 100, 0, F::KEYFRAME, b"KEY-");
    fragment(&mut stream, 2, 100, 1, F::END_OF_FRAME, b"FRAME");
    fragment(&mut stream, 3, 200, 0, F::END_OF_FRAME, b"delta");
    let stream = stream.to_vec();

    let phone = spawn_scripted_phone(move |message| match message {
        Message::Hello(_) => control_bytes(&[accessory_hello()]),
        // Can't do 1080p: counter-offer 720p.
        Message::ProbeRequest(_) => control_bytes(&[wrap(Message::ProbeResponse(ProbeResponse {
            achievable: Some(h264(1280, 720, 30)),
            accepted: false,
        }))]),
        Message::CommitRequest(commit) => control_bytes(&[wrap(Message::CommitAck(CommitAck {
            committed: commit.proposal,
            // Held upright: the back camera's frames need a quarter turn.
            rotation_degrees: 90,
        }))]),
        Message::StreamStart(_) => stream.clone(),
        _ => Vec::new(),
    });
    let mut h = start_session(phone, fast_config());
    assert!(matches!(next_event(&mut h.events).await, SessionEvent::Established { .. }));

    let committed = negotiate(&h.commands, h264(1920, 1080, 30)).await.unwrap();
    assert_eq!(committed.resolution.unwrap().height, 720, "counter-offer committed");
    assert!(matches!(
        next_event(&mut h.events).await,
        SessionEvent::StreamStarted {
            rotation: Rotation::Clockwise90,
            ..
        }
    ));

    let mut payloads = Vec::new();
    while payloads.len() < 3 {
        let frame = tokio::time::timeout(Duration::from_secs(2), h.frames.recv())
            .await
            .expect("frame within 2 s")
            .expect("frame channel open");
        payloads.push(frame.data.to_vec());
    }
    assert_eq!(payloads, [b"SPSPPS".to_vec(), b"KEY-FRAME".to_vec(), b"delta".to_vec()]);

    // Stop: the session reports it and stays up.
    h.commands.send(SessionCommand::StopStream).await.unwrap();
    assert!(matches!(
        next_event(&mut h.events).await,
        SessionEvent::StreamStopped { .. }
    ));
    assert!(!h.session.is_finished());
    h.session.abort();
}

#[tokio::test]
async fn unanswered_probe_times_out_without_ending_session() {
    let phone = spawn_scripted_phone(|message| match message {
        Message::Hello(_) => control_bytes(&[accessory_hello()]),
        // ProbeRequest is ignored.
        _ => Vec::new(),
    });
    let mut h = start_session(phone, fast_config());
    assert!(matches!(next_event(&mut h.events).await, SessionEvent::Established { .. }));

    let result = negotiate(&h.commands, h264(1280, 720, 30)).await;
    assert!(matches!(result, Err(NegotiationError::Timeout(_))), "got {result:?}");
    assert!(!h.session.is_finished());
    h.session.abort();
}

#[tokio::test]
async fn phone_error_outside_negotiation_ends_session() {
    let phone = spawn_scripted_phone(|message| match message {
        Message::Hello(_) => control_bytes(&[
            accessory_hello(),
            wrap(Message::Error(ErrorMessage {
                code: ErrorCode::Internal as i32,
                detail: "camera service died".into(),
            })),
        ]),
        _ => Vec::new(),
    });
    let h = start_session(phone, fast_config());

    let reason = tokio::time::timeout(Duration::from_secs(2), h.session)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(reason, SessionError::PeerError { .. }), "got {reason:?}");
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
    let script = script.to_vec();

    let (keyframe_tx, keyframe_requests) = std::sync::mpsc::channel();
    let phone = spawn_scripted_phone(move |message| match message {
        // Unprompted stream right after Hello (no negotiation needed for this test).
        Message::Hello(_) => {
            let mut bytes = control_bytes(&[accessory_hello()]);
            bytes.extend_from_slice(&script);
            bytes
        }
        Message::RequestKeyframe(_) => {
            let _ = keyframe_tx.send(());
            Vec::new()
        }
        _ => Vec::new(),
    });
    let mut h = start_session(phone, fast_config());

    let mut received = Vec::new();
    while received.len() < 5 {
        let frame = tokio::time::timeout(Duration::from_secs(2), h.frames.recv())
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

    h.session.abort();
}

/// Socket sink that stops completing writes after `working` successful ones, like a phone
/// whose app froze: bulk OUT transfers then simply never finish.
struct StallingSink {
    inner: SocketSink,
    working: usize,
}

impl MessageSink for StallingSink {
    async fn send(&mut self, bytes: &[u8]) -> AoaResult<()> {
        if self.working == 0 {
            return std::future::pending().await;
        }
        self.working -= 1;
        self.inner.send(bytes).await
    }
}

#[tokio::test]
async fn phone_that_stops_reading_ends_session_promptly() {
    let phone = spawn_scripted_phone(|message| match message {
        Message::Hello(_) => control_bytes(&[accessory_hello()]),
        _ => Vec::new(),
    });
    let (reader, writer) = phone.into_split();
    let (events_tx, _events) = mpsc::channel(32);
    let (_commands, commands_rx) = mpsc::channel(4);

    // Hello goes through, then every write (the first ping) hangs forever.
    let session = run_session(
        "4".parse().unwrap(),
        reader,
        StallingSink {
            inner: SocketSink(writer),
            working: 1,
        },
        UsbSpeed::High,
        fast_config(),
        SessionChannels {
            events: events_tx,
            frames: None,
            commands: commands_rx,
        },
    );

    let reason = tokio::time::timeout(Duration::from_secs(2), session)
        .await
        .expect("a stalled write must end the session instead of freezing it");
    assert!(matches!(reason, SessionError::WriteTimeout(_)), "got {reason:?}");
}

#[tokio::test]
async fn large_keyframe_fragmented_like_the_phone_is_reassembled() {
    // The phone splits frames into fragments of at most 256 KiB of payload; a 300 KiB
    // keyframe spans two.
    const PHONE_FRAGMENT_DATA: usize = 256 * 1024 - 16;
    let big_keyframe: Vec<u8> = (0..300 * 1024).map(|i| (i % 251) as u8).collect();
    let mut seq = 0u16;
    let mut stream = fragmented_frame(&mut seq, 0, MediaFlags::CODEC_CONFIG, b"SPSPPS", PHONE_FRAGMENT_DATA);
    stream.extend(fragmented_frame(&mut seq, 33, MediaFlags::KEYFRAME, &big_keyframe, PHONE_FRAGMENT_DATA));
    stream.extend(fragmented_frame(&mut seq, 66, MediaFlags::default(), b"delta", PHONE_FRAGMENT_DATA));

    let phone = spawn_scripted_phone(move |message| match message {
        Message::Hello(_) => control_bytes(&[accessory_hello()]),
        Message::ProbeRequest(probe) => control_bytes(&[wrap(Message::ProbeResponse(ProbeResponse {
            achievable: probe.proposal,
            accepted: true,
        }))]),
        Message::CommitRequest(commit) => control_bytes(&[wrap(Message::CommitAck(CommitAck {
            committed: commit.proposal,
            rotation_degrees: 0,
        }))]),
        Message::StreamStart(_) => stream.clone(),
        _ => Vec::new(),
    });
    let mut h = start_session(phone, fast_config());
    assert!(matches!(next_event(&mut h.events).await, SessionEvent::Established { .. }));
    negotiate(&h.commands, h264(1280, 720, 30)).await.unwrap();

    let mut received = Vec::new();
    while received.len() < 3 {
        let frame = tokio::time::timeout(Duration::from_secs(2), h.frames.recv())
            .await
            .expect("frame within 2 s")
            .expect("frame channel open");
        received.push(frame);
    }
    assert!(received[0].codec_config);
    assert!(received[1].keyframe);
    assert_eq!(received[1].data.as_ref(), big_keyframe.as_slice(), "keyframe reassembled intact");
    assert_eq!(received[2].data.as_ref(), b"delta");
    h.session.abort();
}

#[tokio::test]
async fn shutdown_stops_the_stream_and_ends_the_session() {
    let saw_stream_stop = Arc::new(AtomicBool::new(false));
    let seen = saw_stream_stop.clone();
    let phone = spawn_scripted_phone(move |message| match message {
        Message::Hello(_) => control_bytes(&[accessory_hello()]),
        Message::ProbeRequest(probe) => control_bytes(&[wrap(Message::ProbeResponse(ProbeResponse {
            achievable: probe.proposal,
            accepted: true,
        }))]),
        Message::CommitRequest(commit) => control_bytes(&[wrap(Message::CommitAck(CommitAck {
            committed: commit.proposal,
            rotation_degrees: 0,
        }))]),
        Message::StreamStop(_) => {
            seen.store(true, Ordering::SeqCst);
            Vec::new()
        }
        _ => Vec::new(),
    });
    let mut h = start_session(phone, fast_config());
    assert!(matches!(next_event(&mut h.events).await, SessionEvent::Established { .. }));
    negotiate(&h.commands, h264(1280, 720, 30)).await.unwrap();
    assert!(matches!(next_event(&mut h.events).await, SessionEvent::StreamStarted { .. }));

    // Deselect: the phone is told to stop, then the session ends on its own.
    h.commands.send(SessionCommand::Shutdown).await.unwrap();
    assert!(matches!(next_event(&mut h.events).await, SessionEvent::StreamStopped { .. }));
    let reason = tokio::time::timeout(Duration::from_secs(2), h.session)
        .await
        .expect("session ends promptly")
        .unwrap();
    assert!(matches!(reason, SessionError::Shutdown), "got {reason:?}");

    // The scripted phone handles messages on its own task: give it a moment.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    while !saw_stream_stop.load(Ordering::SeqCst) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(saw_stream_stop.load(Ordering::SeqCst), "phone received StreamStop");
}
