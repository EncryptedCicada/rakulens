//! Host side of a protocol session with one phone (Wire Protocol v1).
//!
//! A session starts once a selected device is in accessory mode and its bulk endpoints are
//! open. It runs as its own task:
//!
//! 1. Send our `Hello`, then wait (generously, see `SessionConfig::hello_timeout`) for the
//!    phone's `Hello`. Major versions must match.
//! 2. Collect `CameraList` / `CapabilityList` and forward them to the manager.
//! 3. Keep the link alive with `Ping`/`Pong` and answer the phone's pings.
//! 4. Reassemble media fragments into frames and hand them to the frame consumer (later the
//!    GStreamer pipeline). Damage, or a consumer that can't keep up, triggers a
//!    `RequestKeyframe` so decoding recovers quickly.
//!
//! Everything the session learns goes back to the manager as `SessionEvent`s; the session
//! never touches manager state.
//!
// TODO: [feature] Probe/commit and StreamStart/Stop are not handled yet.

use std::future::Future;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::BytesMut;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::mpsc;
use tokio::time::{Instant, MissedTickBehavior};
use tracing::{debug, info, warn};

use crate::aoa::driver::AoaWriter;
use crate::database::DbKey;
use crate::error::{AoaResult, SessionError, SessionResult};
use crate::wire::control::{
    CameraList, CapabilityList, ControlMessage, Hello, Ping, Pong, ProtocolVersion,
    RequestKeyframe, Role, UsbSpeed, control_message::Message,
};
use crate::wire::framing::{
    Channel, DEFAULT_MAX_PAYLOAD, EnvelopeDecoder, MediaHeader, PROTOCOL_VERSION_MAJOR,
    PROTOCOL_VERSION_MINOR, decode_control, encode_control,
};
use crate::wire::reassembly::{AccessUnit, FrameAssembler};
use tokio::sync::mpsc::error::TrySendError;

/// Largest control message we accept, advertised in our Hello.
const MAX_CONTROL_MESSAGE_SIZE: u32 = 64 * 1024;
/// Read buffer for one chunk from the transport.
const READ_CHUNK_SIZE: usize = 64 * 1024;

/// Timing knobs of a session. Tests shrink these to run fast.
#[derive(Debug, Clone, Copy)]
pub struct SessionConfig {
    /// How long to wait for the phone's Hello. Long, because the first time a phone sees
    /// our accessory, Android asks the user whether to open the Rakulens app.
    pub hello_timeout: Duration,
    /// How often we ping once the session is established.
    pub ping_interval: Duration,
    /// Session is considered dead when no Pong arrived for this long.
    pub ping_timeout: Duration,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            hello_timeout: Duration::from_secs(30),
            ping_interval: Duration::from_secs(1),
            ping_timeout: Duration::from_secs(3),
        }
    }
}

/// What a session reports back to the device manager.
#[derive(Debug)]
pub enum SessionEvent {
    /// Hello exchanged and versions compatible.
    Established { db_key: DbKey, peer: Hello },
    Cameras { db_key: DbKey, cameras: CameraList },
    Capabilities { db_key: DbKey, capabilities: CapabilityList },
    /// Session ended. Always the last event of a session.
    Closed { db_key: DbKey, reason: SessionError },
}

/// Byte sink a session writes framed messages to.
///
/// \[**NOTE**\]: Its own trait instead of `AsyncWrite` because the USB writer must end every
/// message with a short/zero-length packet (`AoaWriter::send`), which `AsyncWrite::flush`
/// can't express.
pub trait MessageSink: Send {
    /// Sends `bytes` and pushes them to the peer immediately.
    fn send(&mut self, bytes: &[u8]) -> impl Future<Output = AoaResult<()>> + Send;
}

impl MessageSink for AoaWriter {
    fn send(&mut self, bytes: &[u8]) -> impl Future<Output = AoaResult<()>> + Send {
        AoaWriter::send(self, bytes)
    }
}

/// Maps nusb's link speed onto the protocol enum.
pub fn usb_speed_to_proto(speed: Option<nusb::Speed>) -> UsbSpeed {
    match speed {
        Some(nusb::Speed::Low) => UsbSpeed::Low,
        Some(nusb::Speed::Full) => UsbSpeed::Full,
        Some(nusb::Speed::High) => UsbSpeed::High,
        Some(nusb::Speed::Super) => UsbSpeed::Super,
        Some(nusb::Speed::SuperPlus) => UsbSpeed::SuperPlus,
        _ => UsbSpeed::Unspecified,
    }
}

/// Our Hello. `session_id` only has to differ between sessions so stale traffic can be told
/// apart in logs; it is not a secret, so a clock-derived value is enough.
fn host_hello(link_speed: UsbSpeed) -> ControlMessage {
    let session_id = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or_default();

    ControlMessage {
        message: Some(Message::Hello(Hello {
            protocol_version: Some(ProtocolVersion {
                major: PROTOCOL_VERSION_MAJOR,
                minor: PROTOCOL_VERSION_MINOR,
            }),
            role: Role::Host as i32,
            device_id: "rakulens-host".to_string(),
            app_version: env!("CARGO_PKG_VERSION").to_string(),
            supported_features: Vec::new(),
            max_control_message_size: MAX_CONTROL_MESSAGE_SIZE,
            max_media_fragment_size: DEFAULT_MAX_PAYLOAD as u32,
            session_id,
            usb_link_speed: link_speed as i32,
        })),
    }
}

/// Runs a session to completion over any reader/sink pair and reports through `events`.
///
/// Complete video frames go to `frames`. With `None` they are reassembled and discarded.
/// The channel should be small (a few frames): a full channel means the consumer is behind,
/// and the session then drops frames rather than letting latency grow.
///
/// Returns why the session ended; the caller turns that into `SessionEvent::Closed`.
pub async fn run_session<R, W>(
    db_key: DbKey,
    mut reader: R,
    mut writer: W,
    link_speed: UsbSpeed,
    config: SessionConfig,
    events: mpsc::Sender<SessionEvent>,
    frames: Option<mpsc::Sender<AccessUnit>>,
) -> SessionError
where
    R: AsyncRead + Unpin + Send,
    W: MessageSink,
{
    let io = SessionIo {
        events: &events,
        frames: frames.as_ref(),
    };
    match drive(db_key, &mut reader, &mut writer, link_speed, config, io).await {
        // `drive` only returns through errors; Ok is unreachable by construction.
        Ok(never) => match never {},
        Err(reason) => reason,
    }
}

/// Uninhabited type: `drive` loops until something fails.
enum Never {}

/// Where a session's output goes. Bundled so `drive` doesn't grow an argument per output.
#[derive(Clone, Copy)]
struct SessionIo<'a> {
    events: &'a mpsc::Sender<SessionEvent>,
    frames: Option<&'a mpsc::Sender<AccessUnit>>,
}

async fn drive<R, W>(
    db_key: DbKey,
    reader: &mut R,
    writer: &mut W,
    link_speed: UsbSpeed,
    config: SessionConfig,
    io: SessionIo<'_>,
) -> SessionResult<Never>
where
    R: AsyncRead + Unpin + Send,
    W: MessageSink,
{
    let mut out = BytesMut::new();
    let mut decoder = EnvelopeDecoder::default();
    let mut chunk = vec![0u8; READ_CHUNK_SIZE];
    let mut assembler = FrameAssembler::default();

    encode_control(&host_hello(link_speed), &mut out)?;
    writer.send(&out.split()).await?;
    debug!("[{db_key}] Hello sent, waiting for the phone's Hello.");

    let hello_deadline = Instant::now() + config.hello_timeout;
    let mut established = false;
    let mut last_pong = Instant::now();
    let mut nonce: u64 = 0;
    let mut ping_ticker = tokio::time::interval(config.ping_interval);
    ping_ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            // NOTE: Reading is cancel safe: nusb/tokio readers don't lose data when this
            // branch loses the race against the ticker.
            read = reader.read(&mut chunk) => {
                let n = read.map_err(crate::error::AoaError::BulkReadFailed)?;
                if n == 0 {
                    return Err(SessionError::EndOfStream);
                }
                decoder.push(&chunk[..n]);

                while let Some(envelope) = decoder.next_envelope()? {
                    match envelope.channel {
                        Channel::Control => {
                            let message = decode_control(&envelope.payload)?;
                            if let Some(reply) =
                                handle_control(db_key, message, &mut established, &mut last_pong, io.events).await?
                            {
                                encode_control(&reply, &mut out)?;
                                writer.send(&out.split()).await?;
                            }
                        }
                        Channel::Media => {
                            let mut payload = envelope.payload;
                            let header = MediaHeader::parse(&mut payload)?;
                            if let Some(frame) = assembler.push(header, payload) {
                                deliver_frame(db_key, frame, io.frames, &mut assembler);
                            }
                            if assembler.take_keyframe_request() {
                                debug!("[{db_key}] Stream damaged or consumer behind, requesting a keyframe.");
                                let request = ControlMessage {
                                    message: Some(Message::RequestKeyframe(RequestKeyframe {})),
                                };
                                encode_control(&request, &mut out)?;
                                writer.send(&out.split()).await?;
                            }
                        }
                        // Reserved channels are skipped by design (forward compatibility).
                        Channel::Reserved(id) => debug!("[{db_key}] Skipping envelope on reserved channel 0x{id:02X}."),
                    }
                }
            }

            _ = ping_ticker.tick() => {
                if !established {
                    if Instant::now() >= hello_deadline {
                        return Err(SessionError::HelloTimeout(config.hello_timeout));
                    }
                    continue;
                }

                if last_pong.elapsed() > config.ping_timeout {
                    return Err(SessionError::PingTimeout(config.ping_timeout));
                }

                nonce = nonce.wrapping_add(1);
                let ping = ControlMessage { message: Some(Message::Ping(Ping { nonce })) };
                encode_control(&ping, &mut out)?;
                writer.send(&out.split()).await?;
            }
        }
    }
}

/// Hands a frame to the consumer without ever waiting for it.
///
/// \[**NOTE**\]: Waiting here would stall USB reads (and pings) behind a slow decoder, and
/// latency would pile up. Dropping is the better failure for a live camera; the assembler is
/// told so it resyncs on the next keyframe.
fn deliver_frame(
    db_key: DbKey,
    frame: AccessUnit,
    frames: Option<&mpsc::Sender<AccessUnit>>,
    assembler: &mut FrameAssembler,
) {
    let Some(frames) = frames else {
        return;
    };
    match frames.try_send(frame) {
        Ok(()) => {}
        Err(TrySendError::Full(_)) => {
            debug!("[{db_key}] Frame consumer is behind, dropping a frame.");
            assembler.require_keyframe();
        }
        // Consumer gone (e.g. pipeline torn down); frames are simply discarded.
        Err(TrySendError::Closed(_)) => {}
    }
}

/// Reacts to one control message. Returns a reply to send, if any.
async fn handle_control(
    db_key: DbKey,
    message: ControlMessage,
    established: &mut bool,
    last_pong: &mut Instant,
    events: &mpsc::Sender<SessionEvent>,
) -> SessionResult<Option<ControlMessage>> {
    let Some(message) = message.message else {
        // Empty oneof: a message type newer than us. Ignored by design.
        debug!("[{db_key}] Ignoring control message of unknown type.");
        return Ok(None);
    };

    match message {
        Message::Hello(peer) => {
            let peer_major = peer.protocol_version.map(|v| v.major).unwrap_or_default();
            if peer_major != PROTOCOL_VERSION_MAJOR {
                return Err(SessionError::VersionMismatch {
                    peer_major,
                    host_major: PROTOCOL_VERSION_MAJOR,
                });
            }
            info!(
                "[{db_key}] Session established with '{}' (app {}).",
                peer.device_id, peer.app_version
            );
            *established = true;
            *last_pong = Instant::now();
            let _ = events.send(SessionEvent::Established { db_key, peer }).await;
        }
        Message::CameraList(cameras) => {
            info!("[{db_key}] Phone reports {} camera(s).", cameras.cameras.len());
            let _ = events.send(SessionEvent::Cameras { db_key, cameras }).await;
        }
        Message::CapabilityList(capabilities) => {
            info!(
                "[{db_key}] Phone reports {} capability entr(y/ies).",
                capabilities.entries.len()
            );
            let _ = events
                .send(SessionEvent::Capabilities { db_key, capabilities })
                .await;
        }
        Message::Pong(pong) => {
            debug!("[{db_key}] Pong {}.", pong.nonce);
            *last_pong = Instant::now();
        }
        Message::Ping(ping) => {
            return Ok(Some(ControlMessage {
                message: Some(Message::Pong(Pong { nonce: ping.nonce })),
            }));
        }
        Message::Error(error) => {
            return Err(SessionError::PeerError {
                code: error.code,
                detail: error.detail,
            });
        }
        other => warn!("[{db_key}] Unexpected control message from phone: {other:?}"),
    }

    Ok(None)
}
